use arrow::array::{Array, LargeStringArray, StringArray};
use arrow::compute;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use kaveon_core::{BatchOperator, Result};
use std::sync::Arc;

pub struct UnionOperator {
    inputs: Vec<Box<dyn BatchOperator>>,
    current: usize,
    schema: SchemaRef,
}

impl UnionOperator {
    pub fn new(inputs: Vec<Box<dyn BatchOperator>>) -> Self {
        let schema = union_schema(&inputs);
        Self {
            inputs,
            current: 0,
            schema,
        }
    }
}

impl BatchOperator for UnionOperator {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        while self.current < self.inputs.len() {
            if let Some(batch) = self.inputs[self.current].next_batch()? {
                if batch.schema().as_ref() == self.schema.as_ref() {
                    return Ok(Some(batch));
                }
                let can_widen = batch.num_columns() == self.schema.fields().len()
                    && batch
                        .columns()
                        .iter()
                        .zip(batch.schema().fields())
                        .zip(self.schema.fields())
                        .all(|((column, source_field), field)| {
                            can_coerce_field(column.data_type(), source_field, field)
                        });
                if !can_widen {
                    // Leave unrelated mismatches on their existing path. This
                    // operator owns only the explicit numeric UNION coercions
                    // implemented here.
                    return Ok(Some(batch));
                }
                let columns = batch
                    .columns()
                    .iter()
                    .zip(batch.schema().fields())
                    .zip(self.schema.fields())
                    .map(|((column, source_field), field)| {
                        let source_char = declared_char_width(source_field);
                        let output_char = declared_char_width(field);
                        if let (Some(source_width), Some(output_width)) = (source_char, output_char)
                            && output_width > source_width
                        {
                            pad_char_array(column, output_width)
                        } else if source_char.is_some() && output_char.is_none() {
                            trim_char_padding(column)
                        } else if column.data_type() == field.data_type() {
                            Ok(Arc::clone(column))
                        } else if common_type(column.data_type(), field.data_type()).as_ref()
                            == Some(field.data_type())
                        {
                            compute::cast(column, field.data_type()).map_err(Into::into)
                        } else {
                            unreachable!("all output columns were validated for UNION coercion")
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                return Ok(Some(RecordBatch::try_new(self.schema.clone(), columns)?));
            }
            self.current += 1;
        }
        Ok(None)
    }
}

fn union_schema(inputs: &[Box<dyn BatchOperator>]) -> SchemaRef {
    let first = inputs[0].schema();
    let fields = first
        .fields()
        .iter()
        .enumerate()
        .map(|(index, first_field)| {
            let mut data_type = first_field.data_type().clone();
            let mut nullable = first_field.is_nullable();
            let mut char_width = declared_char_width(first_field);
            for input in inputs.iter().skip(1) {
                let Some(field) = input.schema().fields().get(index) else {
                    continue;
                };
                nullable |= field.is_nullable();
                if let (Some(current), Some(next)) = (char_width, declared_char_width(field)) {
                    char_width = Some(current.max(next));
                    continue;
                }
                if char_width.is_some() || declared_char_width(field).is_some() {
                    char_width = None;
                }
                if let Some(common) = common_type(&data_type, field.data_type()) {
                    data_type = common;
                }
            }
            let mut output = first_field
                .as_ref()
                .clone()
                .with_data_type(data_type)
                .with_nullable(nullable);
            if let Some(width) = char_width {
                let string_type = kaveon_core::DeclaredStringType::Char { width: Some(width) };
                let mut metadata = output.metadata().clone();
                metadata.insert(
                    kaveon_core::DeclaredStringType::ARROW_METADATA_KEY.to_owned(),
                    string_type.arrow_metadata_value(),
                );
                output = output.with_metadata(metadata);
            } else if declared_char_width(first_field).is_some() {
                let mut metadata = output.metadata().clone();
                metadata.remove(kaveon_core::DeclaredStringType::ARROW_METADATA_KEY);
                output = output.with_metadata(metadata);
            }
            Arc::new(output)
        })
        .collect::<Vec<_>>();
    Arc::new(Schema::new_with_metadata(fields, first.metadata().clone()))
}

/// Trino's common type for signed integer UNION branches is the widest input
/// integer type. Keep this promotion narrow: unrelated type coercions remain
/// the responsibility of the SQL binder and retain their existing behavior.
fn common_integer_type(left: &DataType, right: &DataType) -> Option<DataType> {
    fn width(data_type: &DataType) -> Option<u8> {
        match data_type {
            DataType::Int8 => Some(8),
            DataType::Int16 => Some(16),
            DataType::Int32 => Some(32),
            DataType::Int64 => Some(64),
            _ => None,
        }
    }

    let width = width(left)?.max(width(right)?);
    Some(match width {
        8 => DataType::Int8,
        16 => DataType::Int16,
        32 => DataType::Int32,
        64 => DataType::Int64,
        _ => unreachable!("only supported signed integer widths are returned"),
    })
}

fn common_decimal_type(left: &DataType, right: &DataType) -> Option<DataType> {
    let (
        DataType::Decimal128(left_precision, left_scale),
        DataType::Decimal128(right_precision, right_scale),
    ) = (left, right)
    else {
        return None;
    };
    let scale = i16::from((*left_scale).max(*right_scale));
    let integer_digits = (i16::from(*left_precision) - i16::from(*left_scale))
        .max(i16::from(*right_precision) - i16::from(*right_scale));
    let precision = integer_digits + scale;
    let (precision, scale) = if precision > 38 {
        (38, scale.min((38 - integer_digits).max(0)))
    } else {
        (precision, scale)
    };
    Some(DataType::Decimal128(precision as u8, scale as i8))
}

fn common_type(left: &DataType, right: &DataType) -> Option<DataType> {
    common_integer_type(left, right).or_else(|| common_decimal_type(left, right))
}

fn declared_char_width(field: &Field) -> Option<u32> {
    match field
        .metadata()
        .get(kaveon_core::DeclaredStringType::ARROW_METADATA_KEY)
        .and_then(|value| kaveon_core::DeclaredStringType::from_arrow_metadata(value))
    {
        Some(kaveon_core::DeclaredStringType::Char { width: Some(width) }) => Some(width),
        _ => None,
    }
}

fn can_coerce_field(data_type: &DataType, source: &Field, target: &Field) -> bool {
    if data_type != target.data_type() {
        return common_type(data_type, target.data_type()).as_ref() == Some(target.data_type());
    }
    match (declared_char_width(source), declared_char_width(target)) {
        (Some(source), Some(target)) => target >= source,
        (Some(_), None) => matches!(target.data_type(), DataType::Utf8 | DataType::LargeUtf8),
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn trim_char_padding(array: &arrow::array::ArrayRef) -> Result<arrow::array::ArrayRef> {
    match array.data_type() {
        DataType::Utf8 => {
            let values = array
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("Utf8 data type has StringArray storage")
                .iter()
                .map(|value| value.map(|value| value.trim_end_matches(' ')))
                .collect::<Vec<_>>();
            Ok(Arc::new(StringArray::from(values)))
        }
        DataType::LargeUtf8 => {
            let values = array
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .expect("LargeUtf8 data type has LargeStringArray storage")
                .iter()
                .map(|value| value.map(|value| value.trim_end_matches(' ')))
                .collect::<Vec<_>>();
            Ok(Arc::new(LargeStringArray::from(values)))
        }
        other => Err(kaveon_core::KaveonError::Execution(format!(
            "CHAR to VARCHAR UNION coercion does not support {other}"
        ))),
    }
}

fn pad_char_array(array: &arrow::array::ArrayRef, width: u32) -> Result<arrow::array::ArrayRef> {
    let width = usize::try_from(width)
        .map_err(|_| kaveon_core::KaveonError::Execution("CHAR width exceeds host size".into()))?;
    match array.data_type() {
        DataType::Utf8 => {
            let values = array
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("Utf8 data type has StringArray storage")
                .iter()
                .map(|value| {
                    value.map(|value| {
                        let padding = width.saturating_sub(value.chars().count());
                        format!("{value}{}", " ".repeat(padding))
                    })
                })
                .collect::<Vec<_>>();
            Ok(Arc::new(StringArray::from(values)))
        }
        DataType::LargeUtf8 => {
            let values = array
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .expect("LargeUtf8 data type has LargeStringArray storage")
                .iter()
                .map(|value| {
                    value.map(|value| {
                        let padding = width.saturating_sub(value.chars().count());
                        format!("{value}{}", " ".repeat(padding))
                    })
                })
                .collect::<Vec<_>>();
            Ok(Arc::new(LargeStringArray::from(values)))
        }
        other => Err(kaveon_core::KaveonError::Execution(format!(
            "CHAR UNION coercion does not support {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{AsArray, Decimal128Array, Int32Array, Int64Array, StringArray};
    use arrow::datatypes::Field;

    struct OneBatch {
        schema: SchemaRef,
        batch: Option<RecordBatch>,
    }

    impl BatchOperator for OneBatch {
        fn schema(&self) -> &SchemaRef {
            &self.schema
        }

        fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
            Ok(self.batch.take())
        }
    }

    fn int32_batch(value: i32) -> OneBatch {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int32,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int32Array::from(vec![value]))],
        )
        .unwrap();
        OneBatch {
            schema,
            batch: Some(batch),
        }
    }

    fn int64_batch(value: Option<i64>) -> OneBatch {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            true,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![value]))],
        )
        .unwrap();
        OneBatch {
            schema,
            batch: Some(batch),
        }
    }

    fn char_batch(value: Option<&str>, width: u32) -> OneBatch {
        let string_type = kaveon_core::DeclaredStringType::Char { width: Some(width) };
        let field = Field::new("value", DataType::Utf8, true).with_metadata(
            [(
                kaveon_core::DeclaredStringType::ARROW_METADATA_KEY.to_owned(),
                string_type.arrow_metadata_value(),
            )]
            .into(),
        );
        let schema = Arc::new(Schema::new(vec![field]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vec![value]))],
        )
        .unwrap();
        OneBatch {
            schema,
            batch: Some(batch),
        }
    }

    fn varchar_batch(value: Option<&str>) -> OneBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("value", DataType::Utf8, true)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vec![value]))],
        )
        .unwrap();
        OneBatch {
            schema,
            batch: Some(batch),
        }
    }

    #[test]
    fn union_widens_integer_inputs_and_preserves_nulls() {
        let mut union = UnionOperator::new(vec![
            Box::new(int32_batch(1)),
            Box::new(int64_batch(Some(2))),
            Box::new(int64_batch(None)),
        ]);
        assert_eq!(union.schema().field(0).data_type(), &DataType::Int64);
        assert!(union.schema().field(0).is_nullable());
        for expected in [Some(1), Some(2), None] {
            let batch = union.next_batch().unwrap().unwrap();
            assert_eq!(batch.schema().as_ref(), union.schema().as_ref());
            assert_eq!(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .value(0),
                expected.unwrap_or_default()
            );
            assert_eq!(batch.column(0).is_null(0), expected.is_none());
        }
        assert!(union.next_batch().unwrap().is_none());
    }

    #[test]
    fn union_reconciles_decimal_precision_and_scale() {
        let decimal_batch = |value: i128, precision, scale| {
            let data_type = DataType::Decimal128(precision, scale);
            let schema = Arc::new(Schema::new(vec![Field::new("amount", data_type, false)]));
            let array = Decimal128Array::from(vec![value])
                .with_precision_and_scale(precision, scale)
                .unwrap();
            let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(array)]).unwrap();
            OneBatch {
                schema,
                batch: Some(batch),
            }
        };

        let mut union = UnionOperator::new(vec![
            Box::new(decimal_batch(120, 5, 2)),
            Box::new(decimal_batch(3456, 8, 3)),
        ]);
        assert_eq!(
            union.schema().field(0).data_type(),
            &DataType::Decimal128(8, 3)
        );
        for (expected, expected_scale) in [(1200, 3), (3456, 3)] {
            let batch = union.next_batch().unwrap().unwrap();
            let array = batch
                .column(0)
                .as_primitive::<arrow::datatypes::Decimal128Type>();
            assert_eq!(array.value(0), expected);
            assert_eq!(array.scale(), expected_scale);
        }
        assert!(union.next_batch().unwrap().is_none());
    }

    #[test]
    fn union_widens_char_fields_and_pads_earlier_branches() {
        let mut union = UnionOperator::new(vec![
            Box::new(char_batch(Some("a "), 2)),
            Box::new(char_batch(Some("b   "), 4)),
            Box::new(char_batch(None, 3)),
        ]);
        assert_eq!(union.schema().field(0).data_type(), &DataType::Utf8);
        assert_eq!(
            union.schema().field(0).metadata()[kaveon_core::DeclaredStringType::ARROW_METADATA_KEY],
            "char:4"
        );
        for expected in [Some("a   "), Some("b   "), None] {
            let batch = union.next_batch().unwrap().unwrap();
            let values = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert_eq!(values.value(0), expected.unwrap_or_default());
            assert_eq!(values.is_null(0), expected.is_none());
            assert_eq!(batch.schema().as_ref(), union.schema().as_ref());
        }
        assert!(union.next_batch().unwrap().is_none());
    }

    #[test]
    fn union_coercing_char_to_varchar_removes_only_char_padding() {
        let char_then_varchar = || {
            UnionOperator::new(vec![
                Box::new(char_batch(Some("a   "), 4)),
                Box::new(varchar_batch(Some("b "))),
            ])
        };
        let varchar_then_char = || {
            UnionOperator::new(vec![
                Box::new(varchar_batch(Some("b "))),
                Box::new(char_batch(Some("a   "), 4)),
            ])
        };

        for mut union in [char_then_varchar(), varchar_then_char()] {
            let field = union.schema().field(0);
            assert_eq!(field.data_type(), &DataType::Utf8);
            assert!(
                !field
                    .metadata()
                    .contains_key(kaveon_core::DeclaredStringType::ARROW_METADATA_KEY)
            );
            let mut observed = Vec::new();
            for _ in 0..2 {
                let batch = union.next_batch().unwrap().unwrap();
                let values = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap();
                observed.push(values.value(0).to_owned());
                assert_eq!(batch.schema().as_ref(), union.schema().as_ref());
            }
            observed.sort();
            assert_eq!(observed, ["a", "b "]);
            assert!(union.next_batch().unwrap().is_none());
        }
    }
}
