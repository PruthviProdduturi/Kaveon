//! The part of a scan's predicate the storage layer evaluates itself, and
//! the two places it runs: inside the Parquet decoder as a row filter
//! (late materialisation — the predicate's columns are decoded first and
//! the rest only for the rows that survive), and on decoded batches before
//! they leave a decoder lane. Both run the same compiled predicate over the
//! same Arrow kernels the executor uses (`cmp`, `like`, `is_null`), so a
//! row admitted here and a row admitted by the executor's filter agree on
//! every shape this module accepts; the executor still evaluates the whole
//! predicate on what arrives, which keeps it the single source of truth.
//!
//! Soundness rule: a compiled predicate is implied by the scan's predicate.
//! A conjunct the storage layer cannot evaluate is left out (weaker is
//! fine); a disjunction or negation is compiled whole or not at all.
use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};

use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, Datum, Int32Array, Scalar, StringArray, StringViewArray,
};
use arrow::compute::kernels::cmp;
use arrow::compute::kernels::comparison::{ilike, like, nilike, nlike};
use arrow::datatypes::{DataType, Int32Type, SchemaRef};
use arrow::error::ArrowError;
use arrow::record_batch::RecordBatch;
use kaveon_core::{CompareOp, ScalarValue, StoragePredicate};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ArrowPredicate, RowFilter};
use parquet::file::metadata::ParquetMetaData;
use parquet::schema::types::SchemaDescriptor;

use crate::ScanMetrics;

const DICTIONARY_UTF8_EQ_KEY_FAST_PATH_ENV: &str = "KAVEON_DICTIONARY_UTF8_EQ_KEY_FAST_PATH";
static DICTIONARY_UTF8_EQ_KEY_FAST_PATH: OnceLock<bool> = OnceLock::new();

/// Over object storage a row filter fetches the predicate's columns and
/// the rest of the projection in two rounds per row group. That pays when
/// the rest is large: the rows the filter rejects are never decoded for
/// those columns, and a row group it empties is never fetched for them.
/// For a narrow projection the second round costs more than the decode it
/// saves (measured on the cluster: 1.7x slower on aggregate shapes whose
/// predicate column was one of two projected; on the wide benchmark in
/// `scan_bench`, a two-column projection over an in-memory store 42 → 54 ms
/// with the filter, 100 columns of plain text 467 → 331 ms), so the filter
/// is applied only when the remaining projection carries at least this many
/// times the predicate columns' compressed bytes.
pub(crate) const LATE_MATERIALISATION_RATIO: u64 = 4;

/// One comparison, match, or null test over a column of a batch, or a
/// boolean composition of them. Column indices address the batch the
/// predicate is compiled against.
#[derive(Clone)]
pub(crate) enum CompiledPredicate {
    Compare {
        column: usize,
        op: CompareOp,
        literal: Scalar<ArrayRef>,
    },
    Like {
        column: usize,
        pattern: Scalar<ArrayRef>,
        negated: bool,
        case_insensitive: bool,
    },
    IsNull {
        column: usize,
    },
    IsNotNull {
        column: usize,
    },
    In {
        column: usize,
        comparison: InComparison,
    },
    And(Vec<CompiledPredicate>),
    Or(Vec<CompiledPredicate>),
    Not(Box<CompiledPredicate>),
}

#[derive(Clone)]
pub(crate) enum InComparison {
    Set(InLookup),
    Comparisons(Vec<Scalar<ArrayRef>>),
}

#[derive(Clone)]
pub(crate) enum InLookup {
    Int64(HashSet<i64>),
    Utf8(HashSet<String>),
    Boolean(HashSet<bool>),
}

impl InLookup {
    fn compile(values: &[ScalarValue], data_type: &DataType) -> Option<Self> {
        let data_type = match data_type {
            DataType::Dictionary(_, value_type) => value_type.as_ref(),
            other => other,
        };
        match data_type {
            DataType::Int64 => values
                .iter()
                .map(|value| match value {
                    ScalarValue::Int64(value) => Some(*value),
                    _ => None,
                })
                .collect::<Option<HashSet<_>>>()
                .map(Self::Int64),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => values
                .iter()
                .map(|value| match value {
                    ScalarValue::Utf8(value) => Some(value.clone()),
                    _ => None,
                })
                .collect::<Option<HashSet<_>>>()
                .map(Self::Utf8),
            DataType::Boolean => values
                .iter()
                .map(|value| match value {
                    ScalarValue::Bool(value) => Some(*value),
                    _ => None,
                })
                .collect::<Option<HashSet<_>>>()
                .map(Self::Boolean),
            _ => None,
        }
    }

    fn evaluate(&self, column: &ArrayRef) -> Result<BooleanArray, ArrowError> {
        if let DataType::Dictionary(key_type, _) = column.data_type()
            && key_type.as_ref() == &DataType::Int32
        {
            let dictionary = column.as_dictionary::<Int32Type>();
            let values = self.evaluate(dictionary.values())?;
            let gathered = arrow::compute::take(&values, dictionary.keys(), None)?;
            return Ok(gathered.as_boolean().clone());
        }

        let verdicts = match self {
            Self::Int64(set) if column.data_type() == &DataType::Int64 => {
                let values = column.as_primitive::<arrow::datatypes::Int64Type>();
                BooleanArray::from_iter(
                    values
                        .iter()
                        .map(|value| value.map(|value| set.contains(&value))),
                )
            }
            Self::Utf8(set) => match column.data_type() {
                DataType::Utf8 => {
                    let values = column.as_string::<i32>();
                    BooleanArray::from_iter(
                        values
                            .iter()
                            .map(|value| value.map(|value| set.contains(value))),
                    )
                }
                DataType::LargeUtf8 => {
                    let values = column.as_string::<i64>();
                    BooleanArray::from_iter(
                        values
                            .iter()
                            .map(|value| value.map(|value| set.contains(value))),
                    )
                }
                DataType::Utf8View => {
                    let values = column
                        .as_any()
                        .downcast_ref::<StringViewArray>()
                        .ok_or_else(|| {
                            ArrowError::ComputeError("Utf8View IN column downcast failed".into())
                        })?;
                    BooleanArray::from_iter(
                        values
                            .iter()
                            .map(|value| value.map(|value| set.contains(value))),
                    )
                }
                _ => return Err(ArrowError::ComputeError("IN lookup type mismatch".into())),
            },
            Self::Boolean(set) if column.data_type() == &DataType::Boolean => {
                let values = column.as_boolean();
                BooleanArray::from_iter(
                    values
                        .iter()
                        .map(|value| value.map(|value| set.contains(&value))),
                )
            }
            _ => return Err(ArrowError::ComputeError("IN lookup type mismatch".into())),
        };
        Ok(verdicts)
    }
}

impl CompiledPredicate {
    /// The evaluable part of `predicate` over batches of `schema`, or None
    /// when nothing in it can be evaluated on those columns.
    pub(crate) fn compile(predicate: &StoragePredicate, schema: &SchemaRef) -> Option<Self> {
        compile(predicate, schema, false)
    }

    /// The verdict per row, three-valued: a null is a comparison with a
    /// null, which SQL never selects.
    pub(crate) fn evaluate(&self, batch: &RecordBatch) -> Result<BooleanArray, ArrowError> {
        match self {
            CompiledPredicate::Compare {
                column,
                op,
                literal,
            } => compare_column(batch.column(*column), *op, literal),
            CompiledPredicate::Like {
                column,
                pattern,
                negated,
                case_insensitive,
            } => {
                let values = batch.column(*column);
                match (negated, case_insensitive) {
                    (false, false) => like(values, pattern),
                    (true, false) => nlike(values, pattern),
                    (false, true) => ilike(values, pattern),
                    (true, true) => nilike(values, pattern),
                }
            }
            CompiledPredicate::IsNull { column } => arrow::compute::is_null(batch.column(*column)),
            CompiledPredicate::IsNotNull { column } => {
                arrow::compute::is_not_null(batch.column(*column))
            }
            CompiledPredicate::In { column, comparison } => {
                let values = batch.column(*column);
                match comparison {
                    InComparison::Set(lookup) => lookup.evaluate(values),
                    InComparison::Comparisons(literals) => {
                        let mut verdict: Option<BooleanArray> = None;
                        for literal in literals {
                            let this = compare_column(values, CompareOp::Eq, literal)?;
                            verdict = Some(match verdict {
                                None => this,
                                Some(previous) => arrow::compute::or_kleene(&previous, &this)?,
                            });
                        }
                        Ok(verdict
                            .unwrap_or_else(|| BooleanArray::from(vec![false; batch.num_rows()])))
                    }
                }
            }
            CompiledPredicate::And(children) => {
                let mut verdict: Option<BooleanArray> = None;
                for child in children {
                    let this = child.evaluate(batch)?;
                    verdict = Some(match verdict {
                        None => this,
                        Some(previous) => arrow::compute::and_kleene(&previous, &this)?,
                    });
                }
                Ok(verdict.unwrap_or_else(|| BooleanArray::from(vec![true; batch.num_rows()])))
            }
            CompiledPredicate::Or(children) => {
                let mut verdict: Option<BooleanArray> = None;
                for child in children {
                    let this = child.evaluate(batch)?;
                    verdict = Some(match verdict {
                        None => this,
                        Some(previous) => arrow::compute::or_kleene(&previous, &this)?,
                    });
                }
                Ok(verdict.unwrap_or_else(|| BooleanArray::from(vec![false; batch.num_rows()])))
            }
            CompiledPredicate::Not(inner) => arrow::compute::not(&inner.evaluate(batch)?),
        }
    }

    /// The rows to keep: the verdict with nulls as false.
    pub(crate) fn selection(&self, batch: &RecordBatch) -> Result<BooleanArray, ArrowError> {
        let verdict = self.evaluate(batch)?;
        Ok(if verdict.null_count() > 0 {
            arrow::compute::prep_null_mask_filter(&verdict)
        } else {
            verdict
        })
    }
}

/// Hidden UTF-8 equality columns can stay dictionary encoded while the scan
/// evaluates the predicate. The caller excludes output columns so the
/// representation change cannot alter the result schema exposed upstream.
pub(crate) fn hidden_text_equality_columns(
    predicate: &StoragePredicate,
    output_columns: Option<&[String]>,
) -> Vec<String> {
    fn collect(predicate: &StoragePredicate, columns: &mut Vec<String>) {
        match predicate {
            StoragePredicate::Compare {
                column,
                op: CompareOp::Eq,
                value: ScalarValue::Utf8(_),
            } => columns.push(column.clone()),
            StoragePredicate::And(children) | StoragePredicate::Or(children) => {
                for child in children {
                    collect(child, columns);
                }
            }
            StoragePredicate::Not(child) => collect(child, columns),
            _ => {}
        }
    }

    let mut candidates = Vec::new();
    collect(predicate, &mut candidates);
    candidates.sort_unstable();
    candidates.dedup();
    if let Some(output_columns) = output_columns {
        candidates.retain(|candidate| {
            !output_columns
                .iter()
                .any(|output| output.eq_ignore_ascii_case(candidate))
        });
    }
    candidates
}

fn compile(
    predicate: &StoragePredicate,
    schema: &SchemaRef,
    exact: bool,
) -> Option<CompiledPredicate> {
    match predicate {
        StoragePredicate::Compare { column, op, value } => {
            let index = schema.index_of(column).ok()?;
            let literal = comparison_literal(value, schema.field(index).data_type())?;
            Some(CompiledPredicate::Compare {
                column: index,
                op: *op,
                literal: Scalar::new(literal),
            })
        }
        StoragePredicate::Like {
            column,
            pattern,
            negated,
            case_insensitive,
        } => {
            let index = schema.index_of(column).ok()?;
            let pattern = text_literal(pattern, schema.field(index).data_type())?;
            Some(CompiledPredicate::Like {
                column: index,
                pattern: Scalar::new(pattern),
                negated: *negated,
                case_insensitive: *case_insensitive,
            })
        }
        StoragePredicate::IsNull { column } => Some(CompiledPredicate::IsNull {
            column: schema.index_of(column).ok()?,
        }),
        StoragePredicate::IsNotNull { column } => Some(CompiledPredicate::IsNotNull {
            column: schema.index_of(column).ok()?,
        }),
        StoragePredicate::In { column, values } => {
            let index = schema.index_of(column).ok()?;
            let data_type = schema.field(index).data_type();
            if let Some(lookup) = InLookup::compile(values, data_type) {
                return Some(CompiledPredicate::In {
                    column: index,
                    comparison: InComparison::Set(lookup),
                });
            }
            let literals = values
                .iter()
                .map(|value| comparison_literal(value, data_type).map(Scalar::new))
                .collect::<Option<Vec<_>>>()?;
            Some(CompiledPredicate::In {
                column: index,
                comparison: InComparison::Comparisons(literals),
            })
        }
        StoragePredicate::And(children) => {
            let compiled = children
                .iter()
                .map(|child| compile(child, schema, exact))
                .collect::<Vec<_>>();
            if exact && compiled.iter().any(Option::is_none) {
                return None;
            }
            let compiled = compiled.into_iter().flatten().collect::<Vec<_>>();
            match compiled.len() {
                0 => None,
                1 => compiled.into_iter().next(),
                _ => Some(CompiledPredicate::And(compiled)),
            }
        }
        StoragePredicate::Or(children) => {
            let compiled = children
                .iter()
                .map(|child| compile(child, schema, exact))
                .collect::<Option<Vec<_>>>()?;
            match compiled.len() {
                0 => None,
                1 => compiled.into_iter().next(),
                _ => Some(CompiledPredicate::Or(compiled)),
            }
        }
        StoragePredicate::Not(inner) => {
            compile(inner, schema, true).map(|inner| CompiledPredicate::Not(Box::new(inner)))
        }
    }
}

/// Whether the scan reader can evaluate every part of this predicate against
/// the table schema. This matches the reader's literal coercion and compiler;
/// it is deliberately stricter than the partial predicate used for pruning.
pub fn can_evaluate_exactly(predicate: &StoragePredicate, schema: &SchemaRef) -> bool {
    let coerced = predicate.coerced_for(schema);
    compile(&coerced, schema, true).is_some()
}

/// Compare a column with a literal. A dictionary column is compared through
/// its dictionary — once per distinct value — and the verdicts are taken
/// through the keys rather than comparing every row's text independently.
fn compare_column(
    column: &ArrayRef,
    op: CompareOp,
    literal: &Scalar<ArrayRef>,
) -> Result<BooleanArray, ArrowError> {
    let compare = |values: &dyn Datum| match op {
        CompareOp::Eq => cmp::eq(values, literal),
        CompareOp::Ne => cmp::neq(values, literal),
        CompareOp::Lt => cmp::lt(values, literal),
        CompareOp::Le => cmp::lt_eq(values, literal),
        CompareOp::Gt => cmp::gt(values, literal),
        CompareOp::Ge => cmp::gt_eq(values, literal),
    };
    if let DataType::Dictionary(key_type, _) = column.data_type()
        && key_type.as_ref() == &DataType::Int32
    {
        let dictionary = column.as_dictionary::<Int32Type>();
        if let Some(result) = compare_dictionary_utf8_key(dictionary, op, literal) {
            return result;
        }
        let verdicts = compare(dictionary.values())?;
        let gathered = arrow::compute::take(&verdicts, dictionary.keys(), None)?;
        return Ok(gathered.as_boolean().clone());
    }
    compare(column)
}

/// For a dictionary with unique, non-null UTF-8 values, equality against one
/// literal is equality against its resolved Int32 key. This avoids building a
/// Boolean array for each dictionary value and then gathering it once per row.
/// Fall back for duplicate or null dictionary values so SQL null and duplicate
/// semantics remain identical to the general value-compare-and-gather path.
fn compare_dictionary_utf8_key(
    dictionary: &arrow::array::DictionaryArray<Int32Type>,
    op: CompareOp,
    literal: &Scalar<ArrayRef>,
) -> Option<Result<BooleanArray, ArrowError>> {
    if !dictionary_utf8_eq_key_fast_path_enabled()
        || !matches!(op, CompareOp::Eq | CompareOp::Ne)
        || dictionary.values().data_type() != &DataType::Utf8
        || dictionary.values().null_count() != 0
    {
        return None;
    }

    let (literal_array, is_scalar) = literal.get();
    if !is_scalar || literal_array.data_type() != &DataType::Utf8 || literal_array.is_null(0) {
        return None;
    }
    let literal_value = literal_array
        .as_any()
        .downcast_ref::<StringArray>()?
        .value(0);
    let values = dictionary.values().as_any().downcast_ref::<StringArray>()?;

    let mut matching_key = None;
    for (index, value) in values.iter().enumerate() {
        if value == Some(literal_value) {
            // A non-canonical dictionary may contain the same value at more
            // than one key. The general path handles that without assumptions.
            if matching_key.is_some() {
                return None;
            }
            matching_key = Some(i32::try_from(index).ok()?);
        }
    }

    // An out-of-range key is a safe sentinel when the literal is absent.
    // DictionaryArray validates every non-null key against `values.len()`.
    let key = matching_key.unwrap_or(i32::try_from(values.len()).ok()?);
    let key_literal = Scalar::new(Arc::new(Int32Array::from(vec![key])) as ArrayRef);
    Some(match op {
        CompareOp::Eq => cmp::eq(dictionary.keys(), &key_literal),
        CompareOp::Ne => cmp::neq(dictionary.keys(), &key_literal),
        _ => unreachable!("only equality operators use the dictionary-key path"),
    })
}

fn dictionary_utf8_eq_key_fast_path_enabled() -> bool {
    *DICTIONARY_UTF8_EQ_KEY_FAST_PATH.get_or_init(|| {
        std::env::var(DICTIONARY_UTF8_EQ_KEY_FAST_PATH_ENV)
            .map(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
            })
            .unwrap_or(true)
    })
}

/// The literal as a one-element array of the column's own type, or None when
/// the kernels cannot compare the two. A dictionary column compares through
/// its dictionary: once per distinct value, then an index lookup per row.
fn comparison_literal(value: &ScalarValue, data_type: &DataType) -> Option<ArrayRef> {
    use arrow::array::{
        BooleanArray, Decimal128Array, Decimal256Array, Float32Array, Float64Array, Int64Array,
    };
    let data_type = match data_type {
        DataType::Dictionary(_, values) => values.as_ref(),
        other => other,
    };
    Some(match (value, data_type) {
        (ScalarValue::Int64(value), DataType::Int64) => Arc::new(Int64Array::from(vec![*value])),
        // SQL integer literals compared with a decimal column are exact when
        // represented at the column's scale. Keep the pushdown type identical
        // to the Parquet column so row-group and row predicates can evaluate
        // the same comparison as the executor.
        (ScalarValue::Int64(value), DataType::Decimal128(precision, scale)) => Arc::new(
            Decimal128Array::from(vec![rescale_decimal128(i128::from(*value), 0, *scale)?])
                .with_precision_and_scale(*precision, *scale)
                .ok()?,
        ),
        (ScalarValue::Int64(value), DataType::Decimal256(precision, scale)) => Arc::new(
            Decimal256Array::from(vec![rescale_decimal256(
                arrow::datatypes::i256::from_i128(i128::from(*value)),
                0,
                *scale,
            )?])
            .with_precision_and_scale(*precision, *scale)
            .ok()?,
        ),
        // Narrower and unsigned integer columns, and day-number dates,
        // compare against the literal cast to the column's own type; a
        // literal outside that type's range is no pushdown at all.
        (
            ScalarValue::Int64(value),
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date32
            | DataType::Date64
            | DataType::Time32(_)
            | DataType::Time64(_)
            | DataType::Timestamp(_, _),
        ) => {
            let fits = match data_type {
                DataType::Int8 => i8::try_from(*value).is_ok(),
                DataType::Int16 => i16::try_from(*value).is_ok(),
                DataType::Int32 | DataType::Date32 => i32::try_from(*value).is_ok(),
                DataType::UInt8 => u8::try_from(*value).is_ok(),
                DataType::UInt16 => u16::try_from(*value).is_ok(),
                DataType::UInt32 => u32::try_from(*value).is_ok(),
                DataType::UInt64 => u64::try_from(*value).is_ok(),
                DataType::Date64 | DataType::Time64(_) | DataType::Timestamp(_, _) => true,
                DataType::Time32(_) => i32::try_from(*value).is_ok(),
                _ => false,
            };
            if !fits {
                return None;
            }
            let literal = Int64Array::from(vec![*value]);
            arrow::compute::cast_with_options(
                &literal,
                data_type,
                &arrow::compute::CastOptions {
                    // Runtime-filter values must never wrap into a narrower
                    // or unsigned probe type. A value outside the target
                    // range leaves pushdown to the exact executor path.
                    safe: true,
                    ..Default::default()
                },
            )
            .ok()?
        }
        (ScalarValue::Float64(value), DataType::Float32) => {
            // Runtime-filter values are represented as f64 at the engine
            // boundary. Narrow only when the value is exactly representable
            // as an Arrow Float32; non-finite values and lossy rounding stay
            // on the exact executor path.
            if !value.is_finite() {
                return None;
            }
            let narrowed = *value as f32;
            if f64::from(narrowed) != *value {
                return None;
            }
            Arc::new(Float32Array::from(vec![narrowed]))
        }
        (ScalarValue::Float64(value), DataType::Float64) => {
            if !value.is_finite() {
                return None;
            }
            Arc::new(Float64Array::from(vec![*value]))
        }
        // Build-side decimal keys use precision 38 in the hash index. Retag
        // the one-value literal to the probe column's precision so Arrow's
        // decimal comparison kernels receive matching metadata. Scale must
        // agree: rescaling here would change an exact join key.
        (
            ScalarValue::Decimal128 { value, scale, .. },
            DataType::Decimal128(precision, column_scale),
        ) => Arc::new(
            Decimal128Array::from(vec![rescale_decimal128(*value, *scale, *column_scale)?])
                .with_precision_and_scale(*precision, *column_scale)
                .ok()?,
        ),
        (
            ScalarValue::Decimal256 {
                value,
                precision: _precision,
                scale,
            },
            DataType::Decimal256(column_precision, column_scale),
        ) => Arc::new(
            Decimal256Array::from(vec![rescale_decimal256(
                arrow::datatypes::i256::from_string(value)?,
                *scale,
                *column_scale,
            )?])
            .with_precision_and_scale(*column_precision, *column_scale)
            .ok()?,
        ),
        (ScalarValue::Bool(value), DataType::Boolean) => Arc::new(BooleanArray::from(vec![*value])),
        (ScalarValue::Utf8(value), data_type) => return text_literal(value, data_type),
        _ => return None,
    })
}

/// Rescale an exact decimal literal for a probe column. Reducing scale is
/// accepted only when discarded digits are zero; increasing scale is checked
/// for overflow. Returning None deliberately leaves the runtime filter at the
/// exact batch-level path when coercion would be lossy.
pub(crate) fn rescale_decimal128(value: i128, from_scale: i8, to_scale: i8) -> Option<i128> {
    let delta = i32::from(to_scale) - i32::from(from_scale);
    if delta == 0 {
        return Some(value);
    }
    if delta > 0 {
        value.checked_mul(10_i128.checked_pow(delta as u32)?)
    } else {
        let divisor = 10_i128.checked_pow((-delta) as u32)?;
        (value % divisor == 0).then(|| value / divisor)
    }
}

pub(crate) fn rescale_decimal256(
    value: arrow::datatypes::i256,
    from_scale: i8,
    to_scale: i8,
) -> Option<arrow::datatypes::i256> {
    let delta = i32::from(to_scale) - i32::from(from_scale);
    if delta == 0 {
        return Some(value);
    }
    if delta > 0 {
        value.checked_mul(arrow::datatypes::i256::from_i128(10).checked_pow(delta as u32)?)
    } else {
        let divisor = arrow::datatypes::i256::from_i128(10).checked_pow((-delta) as u32)?;
        (value % divisor == arrow::datatypes::i256::from_i128(0)).then(|| value / divisor)
    }
}

/// A text literal as a one-element array of the column's text type, through
/// a dictionary column's value type.
fn text_literal(value: &str, data_type: &DataType) -> Option<ArrayRef> {
    use arrow::array::{LargeStringArray, StringArray};
    let data_type = match data_type {
        DataType::Dictionary(_, values) => values.as_ref(),
        other => other,
    };
    Some(match data_type {
        DataType::Utf8 => Arc::new(StringArray::from(vec![value])),
        DataType::LargeUtf8 => Arc::new(LargeStringArray::from(vec![value])),
        DataType::Utf8View => Arc::new(StringViewArray::from(vec![value])),
        _ => return None,
    })
}

/// A predicate over decoded batches of one schema: the projected batch a
/// lane emits. Rows it rejects never leave the lane.
pub(crate) struct BatchPredicate {
    compiled: CompiledPredicate,
}

impl BatchPredicate {
    pub(crate) fn new(schema: &SchemaRef, predicate: &StoragePredicate) -> Option<Self> {
        CompiledPredicate::compile(predicate, schema).map(|compiled| Self { compiled })
    }

    pub(crate) fn apply(&self, batch: RecordBatch) -> parquet::errors::Result<RecordBatch> {
        let mask = self
            .compiled
            .selection(&batch)
            .map_err(|error| parquet::errors::ParquetError::External(Box::new(error)))?;
        if mask.true_count() == batch.num_rows() {
            return Ok(batch);
        }
        arrow::compute::filter_record_batch(&batch, &mask)
            .map_err(|error| parquet::errors::ParquetError::External(Box::new(error)))
    }
}

/// One conjunct of the scan predicate as a decoder stage: the columns it
/// reads, and the predicate compiled against a batch of exactly those
/// columns in file order.
pub(crate) struct RowFilterStage {
    columns: Vec<usize>,
    compiled: CompiledPredicate,
}

/// The decoder-side plan for a scan predicate: the stages in the order the
/// decoder runs them, cheapest column set first so the later stages see the
/// fewest rows.
pub(crate) struct RowFilterPlan {
    stages: Vec<RowFilterStage>,
}

impl RowFilterPlan {
    /// The stages of `predicate` over files of `schema`: one per top-level
    /// conjunct with an evaluable part, or None when there is none.
    pub(crate) fn new(predicate: &StoragePredicate, schema: &SchemaRef) -> Option<Self> {
        let conjuncts = match predicate {
            StoragePredicate::And(children) => children.iter().collect::<Vec<_>>(),
            other => vec![other],
        };
        let mut stages = Vec::new();
        for conjunct in conjuncts {
            // Compile first against the full schema to learn which columns
            // the evaluable part reads, then against those columns alone.
            let Some(over_file) = CompiledPredicate::compile(conjunct, schema) else {
                continue;
            };
            let mut columns = Vec::new();
            over_file.collect_columns(&mut columns);
            columns.sort_unstable();
            columns.dedup();
            let stage_schema = Arc::new(schema.project(&columns).ok()?);
            let compiled = CompiledPredicate::compile(conjunct, &stage_schema)?;
            stages.push(RowFilterStage { columns, compiled });
        }
        (!stages.is_empty()).then_some(Self { stages })
    }

    /// Every column a stage reads, each once, in file order.
    pub(crate) fn columns(&self) -> Vec<usize> {
        let mut columns = self
            .stages
            .iter()
            .flat_map(|stage| stage.columns.iter().copied())
            .collect::<Vec<_>>();
        columns.sort_unstable();
        columns.dedup();
        columns
    }

    /// Order the stages by the compressed bytes their columns hold in the
    /// selected row groups, smallest first.
    pub(crate) fn order_by_bytes(&mut self, metadata: &ParquetMetaData, groups: &[usize]) {
        self.stages.sort_by_key(|stage| {
            stage
                .columns
                .iter()
                .map(|column| column_bytes(metadata, groups, *column))
                .sum::<u64>()
        });
    }

    /// The parquet crate's row filter for one decoder: the stages in order,
    /// each over its own projection.
    pub(crate) fn row_filter(
        &self,
        parquet_schema: &SchemaDescriptor,
        metrics: &ScanMetrics,
    ) -> RowFilter {
        let last = self.stages.len().saturating_sub(1);
        RowFilter::new(
            self.stages
                .iter()
                .enumerate()
                .map(|(index, stage)| {
                    Box::new(StagePredicate {
                        projection: ProjectionMask::roots(parquet_schema, stage.columns.clone()),
                        compiled: stage.compiled.clone(),
                        metrics: metrics.clone(),
                        first: index == 0,
                        last: index == last,
                    }) as Box<dyn ArrowPredicate>
                })
                .collect(),
        )
    }
}

/// One stage inside the decoder: the exact verdict over its columns. The
/// selection is not coarsened: measured on the wide benchmark
/// (`scan_bench`), admitting skip runs under 32 rows decoded 7.5x the rows
/// for no wall-time gain, since every admitted row is decoded for the whole
/// projection and filtered again by the executor.
struct StagePredicate {
    projection: ProjectionMask,
    compiled: CompiledPredicate,
    metrics: ScanMetrics,
    first: bool,
    last: bool,
}

impl ArrowPredicate for StagePredicate {
    fn projection(&self) -> &ProjectionMask {
        &self.projection
    }

    fn evaluate(&mut self, batch: RecordBatch) -> Result<BooleanArray, ArrowError> {
        if self.first {
            self.metrics.row_filter_examined(batch.num_rows());
        }
        let cpu_started = crate::metrics::thread_cpu_time_if_enabled();
        let selection = self.compiled.selection(&batch)?;
        self.metrics
            .decoder_filter_predicate_finished(crate::metrics::thread_cpu_elapsed_ns(cpu_started));
        if self.last {
            self.metrics.row_filter_admitted(selection.true_count());
        }
        Ok(selection)
    }
}

impl CompiledPredicate {
    fn collect_columns(&self, out: &mut Vec<usize>) {
        match self {
            CompiledPredicate::Compare { column, .. }
            | CompiledPredicate::Like { column, .. }
            | CompiledPredicate::IsNull { column }
            | CompiledPredicate::IsNotNull { column }
            | CompiledPredicate::In { column, .. } => out.push(*column),
            CompiledPredicate::And(children) | CompiledPredicate::Or(children) => {
                for child in children {
                    child.collect_columns(out);
                }
            }
            CompiledPredicate::Not(inner) => inner.collect_columns(out),
        }
    }
}

/// Compressed bytes of one column over the selected row groups.
fn column_bytes(metadata: &ParquetMetaData, groups: &[usize], column: usize) -> u64 {
    groups
        .iter()
        .map(|group| {
            metadata
                .row_group(*group)
                .column(column)
                .compressed_size()
                .max(0) as u64
        })
        .sum()
}

/// Whether a row filter over `filter_columns` pays for a projection of
/// `projected` (None: every column) over the selected row groups, by
/// `LATE_MATERIALISATION_RATIO`.
pub(crate) fn late_materialisation_pays(
    metadata: &ParquetMetaData,
    groups: &[usize],
    projected: Option<&[usize]>,
    filter_columns: &[usize],
) -> bool {
    let width = metadata.file_metadata().schema_descr().num_columns();
    let filter_bytes = filter_columns
        .iter()
        .map(|column| column_bytes(metadata, groups, *column))
        .sum::<u64>();
    let rest_bytes = (0..width)
        .filter(|column| projected.is_none_or(|projected| projected.contains(column)))
        .filter(|column| !filter_columns.contains(column))
        .map(|column| column_bytes(metadata, groups, column))
        .sum::<u64>();
    rest_bytes >= filter_bytes.saturating_mul(LATE_MATERIALISATION_RATIO)
}

/// The operator's choice for decoder-side filtering, `KAVEON_LATE_MATERIALISATION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LateMaterialisation {
    /// By the byte ratio of the projection (`late_materialisation_pays`),
    /// and always for an object held in memory, where the second round
    /// reads memory.
    Auto,
    /// Whenever the predicate has an evaluable part.
    Always,
    /// Never: the lanes filter decoded batches instead.
    Never,
}

impl LateMaterialisation {
    /// The process-wide default from `KAVEON_LATE_MATERIALISATION`
    /// (`auto`, `always`, `never`; unset or unrecognised is `auto`).
    pub fn from_environment() -> Self {
        match std::env::var("KAVEON_LATE_MATERIALISATION")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("always" | "on") => Self::Always,
            Some("never" | "off") => Self::Never,
            _ => Self::Auto,
        }
    }

    /// Whether the row filter runs for this scan: `in_memory` says the
    /// object's bytes are held in the process, so a second fetch round
    /// costs nothing.
    pub(crate) fn applies(
        self,
        metadata: &ParquetMetaData,
        groups: &[usize],
        projected: Option<&[usize]>,
        filter_columns: &[usize],
        in_memory: bool,
    ) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => {
                in_memory || late_materialisation_pays(metadata, groups, projected, filter_columns)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{
        Date64Array, Int32Array, Int64Array, PrimitiveDictionaryBuilder, StringArray,
        StringDictionaryBuilder, Time64MicrosecondArray,
    };
    use arrow::datatypes::{
        Decimal128Type, Decimal256Type, Field, Int32Type, Int64Type, Schema, TimeUnit,
    };

    fn batch() -> RecordBatch {
        let mut dictionary = StringDictionaryBuilder::<Int32Type>::new();
        for value in [
            Some("google.com"),
            Some("bing.com"),
            None,
            Some("Google Maps"),
        ] {
            dictionary.append_option(value);
        }
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new("url", DataType::Utf8, true),
                Field::new(
                    "site",
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(StringArray::from(vec![
                    Some("http://google.com/a"),
                    Some("http://bing.com"),
                    None,
                    Some("http://maps.Google.com"),
                ])),
                Arc::new(dictionary.finish()),
            ],
        )
        .unwrap()
    }

    #[test]
    fn exact_scan_predicate_check_rejects_partial_compilation() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("label", DataType::Utf8, true),
        ]));
        let partial = StoragePredicate::And(vec![
            StoragePredicate::Compare {
                column: "id".into(),
                op: CompareOp::Gt,
                value: ScalarValue::Int64(10),
            },
            StoragePredicate::Compare {
                column: "label".into(),
                op: CompareOp::Eq,
                value: ScalarValue::Int64(2),
            },
        ]);
        let exact = StoragePredicate::Compare {
            column: "id".into(),
            op: CompareOp::Gt,
            value: ScalarValue::Int64(10),
        };

        assert!(!can_evaluate_exactly(&partial, &schema));
        assert!(can_evaluate_exactly(&exact, &schema));
    }

    #[test]
    fn hidden_text_equality_candidates_exclude_output_columns() {
        let predicate = StoragePredicate::And(vec![
            StoragePredicate::Compare {
                column: "region".into(),
                op: CompareOp::Eq,
                value: ScalarValue::Utf8("Europe".into()),
            },
            StoragePredicate::Compare {
                column: "actions".into(),
                op: CompareOp::Gt,
                value: ScalarValue::Int64(0),
            },
        ]);

        assert_eq!(
            hidden_text_equality_columns(&predicate, Some(&["country".into(), "actions".into()]),),
            vec!["region"]
        );
        assert!(hidden_text_equality_columns(&predicate, Some(&["REGION".into()])).is_empty());
        assert!(hidden_text_equality_columns(&predicate, None).contains(&"region".into()));
    }

    #[test]
    fn decimal_runtime_filter_rescales_only_exact_values() {
        assert_eq!(rescale_decimal128(1_250, 3, 2), Some(125));
        assert_eq!(rescale_decimal128(125, 2, 3), Some(1_250));
        assert_eq!(rescale_decimal128(1_251, 3, 2), None);

        let literal = ScalarValue::Decimal128 {
            value: 1_250,
            precision: 38,
            scale: 3,
        };
        let array = comparison_literal(&literal, &DataType::Decimal128(10, 2)).unwrap();
        assert_eq!(array.data_type(), &DataType::Decimal128(10, 2));
        assert_eq!(array.as_primitive::<Decimal128Type>().value(0), 125);

        let integer = ScalarValue::Int64(24);
        let array = comparison_literal(&integer, &DataType::Decimal128(15, 2)).unwrap();
        assert_eq!(array.data_type(), &DataType::Decimal128(15, 2));
        assert_eq!(array.as_primitive::<Decimal128Type>().value(0), 2_400);
    }

    #[test]
    fn decimal256_runtime_filter_rescales_without_narrowing() {
        let value =
            arrow::datatypes::i256::from_string("1250000000000000000000000000001250").unwrap();
        let expected =
            arrow::datatypes::i256::from_string("125000000000000000000000000000125").unwrap();
        assert_eq!(rescale_decimal256(value, 3, 2), Some(expected));
        assert_eq!(
            rescale_decimal256(arrow::datatypes::i256::from_i128(1_251), 3, 2),
            None
        );

        let literal = ScalarValue::Decimal256 {
            value: "1250000000000000000000000000001250".to_owned(),
            precision: 76,
            scale: 3,
        };
        let array = comparison_literal(&literal, &DataType::Decimal256(40, 2)).unwrap();
        assert_eq!(array.data_type(), &DataType::Decimal256(40, 2));
        assert_eq!(array.as_primitive::<Decimal256Type>().value(0), expected);
    }

    #[test]
    fn non_finite_float_runtime_literals_fail_closed() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let literal = ScalarValue::Float64(value);
            assert!(comparison_literal(&literal, &DataType::Float32).is_none());
            assert!(comparison_literal(&literal, &DataType::Float64).is_none());
        }
        let finite = ScalarValue::Float64(2.5);
        assert!(comparison_literal(&finite, &DataType::Float32).is_some());
        assert!(comparison_literal(&finite, &DataType::Float64).is_some());
    }

    #[test]
    fn dictionary_numeric_runtime_filter_uses_value_type() {
        let mut dictionary = PrimitiveDictionaryBuilder::<Int32Type, Int64Type>::new();
        dictionary.append(7).unwrap();
        dictionary.append(11).unwrap();
        dictionary.append(7).unwrap();
        let batch = RecordBatch::try_from_iter([("id", Arc::new(dictionary.finish()) as ArrayRef)])
            .unwrap();
        let predicate = StoragePredicate::In {
            column: "id".into(),
            values: vec![ScalarValue::Int64(11)],
        };
        let compiled = CompiledPredicate::compile(&predicate, &batch.schema())
            .expect("dictionary value types should compile");
        let mask = compiled.selection(&batch).unwrap();
        assert_eq!(
            mask.iter().collect::<Vec<_>>(),
            vec![Some(false), Some(true), Some(false)]
        );
    }

    #[test]
    fn dictionary_text_equality_preserves_duplicate_and_null_semantics() {
        let keys = Int32Array::from(vec![Some(0), Some(1), Some(2), None]);
        let values = Arc::new(StringArray::from(vec![Some("EU"), Some("EU"), None])) as ArrayRef;
        let dictionary = arrow::array::DictionaryArray::<Int32Type>::try_new(keys, values).unwrap();
        let batch =
            RecordBatch::try_from_iter([("region", Arc::new(dictionary) as ArrayRef)]).unwrap();

        for (op, literal, expected) in [
            (
                CompareOp::Eq,
                "EU",
                vec![Some(true), Some(true), None, None],
            ),
            (
                CompareOp::Ne,
                "EU",
                vec![Some(false), Some(false), None, None],
            ),
            (
                CompareOp::Eq,
                "APAC",
                vec![Some(false), Some(false), None, None],
            ),
            (
                CompareOp::Ne,
                "APAC",
                vec![Some(true), Some(true), None, None],
            ),
        ] {
            let predicate = StoragePredicate::Compare {
                column: "region".into(),
                op,
                value: ScalarValue::Utf8(literal.into()),
            };
            let compiled = CompiledPredicate::compile(&predicate, &batch.schema()).unwrap();
            assert_eq!(
                compiled
                    .evaluate(&batch)
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn dictionary_text_equality_uses_keys_for_unique_values_and_missing_literals() {
        let keys = Int32Array::from(vec![Some(0), Some(1), Some(0), None]);
        let values = Arc::new(StringArray::from(vec!["Europe", "Asia"])) as ArrayRef;
        let dictionary = arrow::array::DictionaryArray::<Int32Type>::try_new(keys, values).unwrap();
        let batch =
            RecordBatch::try_from_iter([("region", Arc::new(dictionary) as ArrayRef)]).unwrap();

        for (op, literal, expected) in [
            (
                CompareOp::Eq,
                "Europe",
                vec![Some(true), Some(false), Some(true), None],
            ),
            (
                CompareOp::Ne,
                "Europe",
                vec![Some(false), Some(true), Some(false), None],
            ),
            (
                CompareOp::Eq,
                "Africa",
                vec![Some(false), Some(false), Some(false), None],
            ),
            (
                CompareOp::Ne,
                "Africa",
                vec![Some(true), Some(true), Some(true), None],
            ),
        ] {
            let predicate = StoragePredicate::Compare {
                column: "region".into(),
                op,
                value: ScalarValue::Utf8(literal.into()),
            };
            let compiled = CompiledPredicate::compile(&predicate, &batch.schema()).unwrap();
            assert_eq!(
                compiled
                    .evaluate(&batch)
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn utf8_view_runtime_filter_compares_text_without_falling_back() {
        let batch = RecordBatch::try_from_iter([(
            "region",
            Arc::new(StringViewArray::from(vec![Some("EU"), Some("日本"), None])) as ArrayRef,
        )])
        .unwrap();
        let predicate = StoragePredicate::Compare {
            column: "region".into(),
            op: CompareOp::Eq,
            value: ScalarValue::Utf8("日本".into()),
        };
        let compiled = CompiledPredicate::compile(&predicate, &batch.schema())
            .expect("Utf8View text comparisons should compile");
        assert_eq!(
            compiled
                .selection(&batch)
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(false), Some(true), Some(false)]
        );
    }

    fn like(
        column: &str,
        pattern: &str,
        negated: bool,
        case_insensitive: bool,
    ) -> StoragePredicate {
        StoragePredicate::Like {
            column: column.into(),
            pattern: pattern.into(),
            negated,
            case_insensitive,
        }
    }

    fn rows(predicate: &StoragePredicate) -> Vec<i64> {
        let batch = batch();
        let compiled = CompiledPredicate::compile(predicate, &batch.schema()).expect("compiles");
        let mask = compiled.selection(&batch).unwrap();
        let kept = arrow::compute::filter_record_batch(&batch, &mask).unwrap();
        kept.column(0)
            .as_primitive::<arrow::datatypes::Int64Type>()
            .values()
            .to_vec()
    }

    #[test]
    fn timestamp_runtime_filter_compiles_exact_native_unit_in_predicates() {
        let low = -9_007_199_254_740_993;
        let high = 9_007_199_254_740_993;
        for unit in [
            TimeUnit::Second,
            TimeUnit::Millisecond,
            TimeUnit::Microsecond,
            TimeUnit::Nanosecond,
        ] {
            for timezone in [None, Some("UTC".into())] {
                let data_type = DataType::Timestamp(unit, timezone);
                let column = arrow::compute::cast(
                    &Int64Array::from(vec![Some(0), Some(low), Some(high), Some(high - 1), None]),
                    &data_type,
                )
                .unwrap();
                let batch = RecordBatch::try_from_iter([("event_time", column)]).unwrap();
                let predicate = StoragePredicate::In {
                    column: "event_time".into(),
                    values: vec![ScalarValue::Int64(low), ScalarValue::Int64(high)],
                };
                let compiled = CompiledPredicate::compile(&predicate, &batch.schema()).unwrap();
                assert_eq!(
                    compiled
                        .selection(&batch)
                        .unwrap()
                        .iter()
                        .collect::<Vec<_>>(),
                    vec![
                        Some(false),
                        Some(true),
                        Some(true),
                        Some(false),
                        Some(false)
                    ]
                );
            }
        }
    }

    #[test]
    fn compares_date64_columns_with_integer_day_millis_literals() {
        let batch = RecordBatch::try_from_iter([(
            "day",
            Arc::new(Date64Array::from(vec![
                Some(1_704_067_200_000),
                Some(1_706_745_600_000),
            ])) as ArrayRef,
        )])
        .unwrap();
        let predicate = StoragePredicate::Compare {
            column: "day".into(),
            op: CompareOp::Eq,
            value: ScalarValue::Int64(1_706_745_600_000),
        };
        let compiled = CompiledPredicate::compile(&predicate, &batch.schema())
            .expect("Date64 comparisons should compile");
        let mask = compiled.selection(&batch).unwrap();
        assert_eq!(
            mask.iter().collect::<Vec<_>>(),
            vec![Some(false), Some(true)]
        );
    }

    #[test]
    fn compares_time64_columns_with_integer_microsecond_literals() {
        let batch = RecordBatch::try_from_iter([(
            "at",
            Arc::new(Time64MicrosecondArray::from(vec![
                Some(3_600_000_000),
                Some(43_200_000_000),
            ])) as ArrayRef,
        )])
        .unwrap();
        let predicate = StoragePredicate::Compare {
            column: "at".into(),
            op: CompareOp::Eq,
            value: ScalarValue::Int64(43_200_000_000),
        };
        let compiled = CompiledPredicate::compile(&predicate, &batch.schema())
            .expect("Time64 comparisons should compile");
        let mask = compiled.selection(&batch).unwrap();
        assert_eq!(
            mask.iter().collect::<Vec<_>>(),
            vec![Some(false), Some(true)]
        );
        assert_eq!(
            batch.schema().field(0).data_type(),
            &DataType::Time64(TimeUnit::Microsecond)
        );
    }

    #[test]
    fn like_runs_on_plain_and_dictionary_text_with_sql_null_rules() {
        assert_eq!(rows(&like("url", "%google%", false, false)), vec![1]);
        assert_eq!(rows(&like("url", "%google%", false, true)), vec![1, 4]);
        // NOT LIKE never selects the null row.
        assert_eq!(rows(&like("url", "%google%", true, false)), vec![2, 4]);
        assert_eq!(rows(&like("site", "%oogle%", false, false)), vec![1, 4]);
        assert_eq!(rows(&like("site", "google%", true, true)), vec![2]);
        // LIKE over a non-text column has no storage form.
        assert!(
            CompiledPredicate::compile(&like("id", "1%", false, false), &batch().schema())
                .is_none()
        );
    }

    #[test]
    fn compositions_follow_three_valued_logic_and_soundness() {
        let is_null = StoragePredicate::IsNull {
            column: "url".into(),
        };
        let bing = StoragePredicate::Compare {
            column: "site".into(),
            op: CompareOp::Eq,
            value: ScalarValue::Utf8("bing.com".into()),
        };
        assert_eq!(rows(&is_null), vec![3]);
        assert_eq!(
            rows(&StoragePredicate::Or(vec![is_null.clone(), bing.clone()])),
            vec![2, 3]
        );
        // NOT (url LIKE '%google%') is null for the null row: not selected.
        assert_eq!(
            rows(&StoragePredicate::Not(Box::new(like(
                "url", "%google%", false, false
            )))),
            vec![2, 4]
        );
        // NOT over a conjunction with an unknown column is not compiled at
        // all; the same conjunction outside NOT keeps its known part.
        let with_unknown = StoragePredicate::And(vec![
            bing.clone(),
            StoragePredicate::IsNull {
                column: "missing".into(),
            },
        ]);
        assert!(
            CompiledPredicate::compile(
                &StoragePredicate::Not(Box::new(with_unknown.clone())),
                &batch().schema()
            )
            .is_none()
        );
        assert_eq!(rows(&with_unknown), vec![2]);
        assert_eq!(
            rows(&StoragePredicate::In {
                column: "site".into(),
                values: vec![
                    ScalarValue::Utf8("bing.com".into()),
                    ScalarValue::Utf8("Google Maps".into())
                ],
            }),
            vec![2, 4]
        );
        assert_eq!(
            rows(&StoragePredicate::Not(Box::new(StoragePredicate::In {
                column: "site".into(),
                values: vec![ScalarValue::Utf8("bing.com".into())],
            }))),
            vec![1, 4]
        );
    }

    #[test]
    fn large_int64_in_filter_uses_hash_membership_and_preserves_nulls() {
        let batch = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from(vec![
                Some(0),
                Some(99_999),
                Some(100_000),
                None,
            ])) as ArrayRef,
        )])
        .unwrap();
        let predicate = StoragePredicate::In {
            column: "id".into(),
            values: (0..100_000).map(ScalarValue::Int64).collect(),
        };
        let compiled = CompiledPredicate::compile(&predicate, &batch.schema()).unwrap();
        assert!(matches!(
            &compiled,
            CompiledPredicate::In {
                comparison: InComparison::Set(InLookup::Int64(values)),
                ..
            } if values.len() == 100_000
        ));
        let CompiledPredicate::In {
            comparison: InComparison::Set(lookup),
            ..
        } = compiled
        else {
            unreachable!("large Int64 IN lists should use a hash lookup")
        };
        assert_eq!(
            lookup
                .evaluate(batch.column(0))
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(true), Some(true), Some(false), None]
        );
    }

    #[test]
    fn stages_are_one_per_conjunct_over_their_own_columns() {
        let schema = batch().schema();
        let predicate = StoragePredicate::And(vec![
            like("url", "%google%", false, false),
            StoragePredicate::Or(vec![
                StoragePredicate::Compare {
                    column: "id".into(),
                    op: CompareOp::Gt,
                    value: ScalarValue::Int64(1),
                },
                StoragePredicate::IsNull {
                    column: "site".into(),
                },
            ]),
            StoragePredicate::IsNull {
                column: "missing".into(),
            },
        ]);
        let plan = RowFilterPlan::new(&predicate, &schema).expect("two stages");
        assert_eq!(plan.stages.len(), 2);
        assert_eq!(plan.stages[0].columns, vec![1]);
        assert_eq!(plan.stages[1].columns, vec![0, 2]);
        assert_eq!(plan.columns(), vec![0, 1, 2]);
        // Each stage evaluates against a batch of its own columns only.
        let batch = batch();
        let second = batch.project(&[0, 2]).unwrap();
        let mask = plan.stages[1].compiled.selection(&second).unwrap();
        assert_eq!(mask.true_count(), 3);
        assert!(
            RowFilterPlan::new(
                &StoragePredicate::IsNull {
                    column: "missing".into()
                },
                &schema
            )
            .is_none()
        );
    }

    #[test]
    fn narrow_integer_runtime_literals_reject_wrapping_values() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("u", DataType::UInt32, false),
            Field::new("day", DataType::Date32, false),
        ]));
        let too_large = StoragePredicate::Compare {
            column: "u".into(),
            op: CompareOp::Eq,
            value: ScalarValue::Int64(i64::from(u32::MAX) + 1),
        };
        assert!(CompiledPredicate::compile(&too_large, &schema).is_none());

        let negative = StoragePredicate::Compare {
            column: "u".into(),
            op: CompareOp::Eq,
            value: ScalarValue::Int64(-1),
        };
        assert!(CompiledPredicate::compile(&negative, &schema).is_none());

        let date_overflow = StoragePredicate::Compare {
            column: "day".into(),
            op: CompareOp::Eq,
            value: ScalarValue::Int64(i64::from(i32::MAX) + 1),
        };
        assert!(CompiledPredicate::compile(&date_overflow, &schema).is_none());
    }
}
