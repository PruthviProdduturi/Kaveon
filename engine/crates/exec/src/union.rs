use arrow::compute;
use arrow::datatypes::{DataType, Schema, SchemaRef};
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
                let can_widen =
                    batch.num_columns() == self.schema.fields().len()
                        && batch.columns().iter().zip(self.schema.fields()).all(
                            |(column, field)| {
                                column.data_type() == field.data_type()
                                    || common_type(column.data_type(), field.data_type()).as_ref()
                                        == Some(field.data_type())
                            },
                        );
                if !can_widen {
                    // Leave unrelated mismatches on their existing path. This
                    // operator owns only the explicit numeric UNION coercions
                    // implemented here.
                    return Ok(Some(batch));
                }
                let columns = batch
                    .columns()
                    .iter()
                    .zip(self.schema.fields())
                    .map(|(column, field)| {
                        if column.data_type() == field.data_type() {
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
            for input in inputs.iter().skip(1) {
                let Some(field) = input.schema().fields().get(index) else {
                    continue;
                };
                nullable |= field.is_nullable();
                if let Some(common) = common_type(&data_type, field.data_type()) {
                    data_type = common;
                }
            }
            Arc::new(
                first_field
                    .as_ref()
                    .clone()
                    .with_data_type(data_type)
                    .with_nullable(nullable),
            )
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

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{AsArray, Decimal128Array, Int32Array, Int64Array};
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
}
