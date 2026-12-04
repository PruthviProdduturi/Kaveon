use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::compute;
use arrow::datatypes::{DataType, Schema, SchemaRef};
use kaveon_core::{BatchOperator, KaveonError, Result};

/// A plan-level adapter for SQL set operations. Branches can have different
/// physical Arrow types even when SQL's common-type rules make the set
/// operation valid (for example INTEGER UNION BIGINT or DECIMAL(8,2) UNION
/// DECIMAL(10,4)). Normalize both values and schema before comparing rows.
pub struct CoerceOperator {
    input: Box<dyn BatchOperator>,
    schema: SchemaRef,
}

impl CoerceOperator {
    pub fn new(input: Box<dyn BatchOperator>, schema: SchemaRef) -> Self {
        Self { input, schema }
    }
}

impl BatchOperator for CoerceOperator {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        let Some(batch) = self.input.next_batch()? else {
            return Ok(None);
        };
        let arrays = batch
            .columns()
            .iter()
            .zip(self.schema.fields())
            .map(|(array, field)| {
                if array.data_type() == field.data_type() {
                    Ok(array.clone())
                } else {
                    compute::cast(array, field.data_type()).map_err(|error| {
                        KaveonError::Execution(format!(
                            "set operation cannot coerce {} to {}: {error}",
                            array.data_type(),
                            field.data_type()
                        ))
                    })
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(RecordBatch::try_new(self.schema.clone(), arrays)?))
    }
}

/// Resolve the common output schema for SQL UNION/INTERSECT/EXCEPT branches.
/// The output names follow the left-most branch and nullability is the union
/// of branch nullability. Complex values are accepted only when their types
/// agree exactly, leaving unsupported cross-branch coercions explicit.
pub fn common_setop_schema(schemas: &[SchemaRef]) -> Result<SchemaRef> {
    let Some(first) = schemas.first() else {
        return Err(KaveonError::Execution(
            "set operation requires at least one input".into(),
        ));
    };
    if schemas
        .iter()
        .any(|schema| schema.fields().len() != first.fields().len())
    {
        return Err(KaveonError::Execution(
            "set operation inputs must have the same number of columns".into(),
        ));
    }
    let fields = first
        .fields()
        .iter()
        .enumerate()
        .map(|(index, first_field)| {
            let mut data_type = normalized_type(first_field.data_type());
            let mut nullable = first_field.is_nullable();
            for schema in schemas.iter().skip(1) {
                let field = &schema.fields()[index];
                data_type = common_type(&data_type, &normalized_type(field.data_type()))?;
                nullable |= field.is_nullable();
            }
            Ok(Arc::new(
                first_field
                    .as_ref()
                    .clone()
                    .with_data_type(data_type)
                    .with_nullable(nullable),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Arc::new(Schema::new(fields)))
}

fn normalized_type(data_type: &DataType) -> DataType {
    match data_type {
        DataType::Dictionary(_, value) => normalized_type(value),
        DataType::Utf8View => DataType::Utf8,
        other => other.clone(),
    }
}

pub(crate) fn common_type(left: &DataType, right: &DataType) -> Result<DataType> {
    use DataType::*;
    if left == right {
        return Ok(left.clone());
    }
    if left == &Null {
        return Ok(right.clone());
    }
    if right == &Null {
        return Ok(left.clone());
    }
    if matches!(left, Utf8 | LargeUtf8) && matches!(right, Utf8 | LargeUtf8) {
        return Ok(if left == &LargeUtf8 || right == &LargeUtf8 {
            LargeUtf8
        } else {
            Utf8
        });
    }
    if let (List(left_field), List(right_field)) = (left, right) {
        let element_type = common_type(left_field.data_type(), right_field.data_type())?;
        return Ok(List(Arc::new(
            left_field
                .as_ref()
                .clone()
                .with_data_type(element_type)
                .with_nullable(left_field.is_nullable() || right_field.is_nullable()),
        )));
    }

    if let (Some((left_signed, left_bits)), Some((right_signed, right_bits))) =
        (integer_shape(left), integer_shape(right))
    {
        if left_signed == right_signed {
            return Ok(integer_type(left_signed, left_bits.max(right_bits)));
        }
        let (signed_bits, unsigned_bits) = if left_signed {
            (left_bits, right_bits)
        } else {
            (right_bits, left_bits)
        };
        if signed_bits > unsigned_bits {
            return Ok(integer_type(true, signed_bits));
        }
        if signed_bits < 64 && unsigned_bits < 64 {
            return Ok(integer_type(true, 64));
        }
        return decimal_common(left, right);
    }

    if matches!(left, Float32 | Float64) && is_numeric(right)
        || matches!(right, Float32 | Float64) && is_numeric(left)
    {
        return Ok(Float64);
    }
    if (is_decimal(left) || is_decimal(right)) && is_numeric(left) && is_numeric(right) {
        return decimal_common(left, right);
    }

    Err(KaveonError::Execution(format!(
        "set operation input column types {left} and {right} have no supported common type"
    )))
}

fn integer_shape(data_type: &DataType) -> Option<(bool, u8)> {
    use DataType::*;
    match data_type {
        Int8 => Some((true, 8)),
        Int16 => Some((true, 16)),
        Int32 => Some((true, 32)),
        Int64 => Some((true, 64)),
        UInt8 => Some((false, 8)),
        UInt16 => Some((false, 16)),
        UInt32 => Some((false, 32)),
        UInt64 => Some((false, 64)),
        _ => None,
    }
}

fn integer_type(signed: bool, bits: u8) -> DataType {
    use DataType::*;
    match (signed, bits) {
        (true, 8) => Int8,
        (true, 16) => Int16,
        (true, 32) => Int32,
        (true, _) => Int64,
        (false, 8) => UInt8,
        (false, 16) => UInt16,
        (false, 32) => UInt32,
        (false, _) => UInt64,
    }
}

fn is_decimal(data_type: &DataType) -> bool {
    matches!(data_type, DataType::Decimal128(_, _))
}

fn is_numeric(data_type: &DataType) -> bool {
    integer_shape(data_type).is_some()
        || matches!(
            data_type,
            DataType::Float32 | DataType::Float64 | DataType::Decimal128(_, _)
        )
}

fn decimal_shape(data_type: &DataType) -> Option<(u8, i8)> {
    match data_type {
        DataType::Decimal128(precision, scale) => Some((*precision, *scale)),
        data_type => integer_shape(data_type).map(|(signed, bits)| {
            let precision = match (signed, bits) {
                (true, 8) => 3,
                (true, 16) => 5,
                (true, 32) => 10,
                (true, 64) => 19,
                (false, 8) => 3,
                (false, 16) => 5,
                (false, 32) => 10,
                (false, 64) => 20,
                _ => unreachable!(),
            };
            (precision, 0)
        }),
    }
}

fn decimal_common(left: &DataType, right: &DataType) -> Result<DataType> {
    let (left_precision, left_scale) = decimal_shape(left).ok_or_else(|| {
        KaveonError::Execution(format!("cannot coerce {left} to a common decimal type"))
    })?;
    let (right_precision, right_scale) = decimal_shape(right).ok_or_else(|| {
        KaveonError::Execution(format!("cannot coerce {right} to a common decimal type"))
    })?;
    let scale = left_scale.max(right_scale);
    let integral = (left_precision as i16 - left_scale as i16)
        .max(right_precision as i16 - right_scale as i16);
    let precision = integral + scale as i16;
    if !(1..=38).contains(&precision) || !(-38..=38).contains(&scale) {
        return Err(KaveonError::Execution(format!(
            "set operation common decimal type exceeds DECIMAL(38): {left} and {right}"
        )));
    }
    Ok(DataType::Decimal128(precision as u8, scale))
}

#[cfg(test)]
mod tests {
    use arrow::array::{ArrayRef, AsArray, Decimal128Array, Int32Array, Int64Array};
    use arrow::datatypes::{Field, Schema};

    use super::*;

    struct Source {
        schema: SchemaRef,
        batch: Option<RecordBatch>,
    }

    impl BatchOperator for Source {
        fn schema(&self) -> &SchemaRef {
            &self.schema
        }

        fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
            Ok(self.batch.take())
        }
    }

    fn source(name: &str, array: ArrayRef) -> Box<dyn BatchOperator> {
        let schema = Arc::new(Schema::new(vec![Field::new(
            name,
            array.data_type().clone(),
            true,
        )]));
        let batch = RecordBatch::try_new(schema.clone(), vec![array]).unwrap();
        Box::new(Source {
            schema,
            batch: Some(batch),
        })
    }

    #[test]
    fn common_schema_widens_integers_and_null_branches() {
        let left = source("value", Arc::new(Int32Array::from(vec![Some(1), None])));
        let right = source("other_name", Arc::new(Int64Array::from(vec![Some(2)])));
        let mut union = crate::union::UnionOperator::new_coercing(vec![left, right]).unwrap();
        assert_eq!(union.schema().field(0).data_type(), &DataType::Int64);
        let first = union.next_batch().unwrap().unwrap();
        assert_eq!(first.schema().as_ref(), union.schema().as_ref());
        assert_eq!(
            first
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(0),
            1
        );
        assert!(first.column(0).is_null(1));
        let second = union.next_batch().unwrap().unwrap();
        assert_eq!(
            second
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(0),
            2
        );
    }

    #[test]
    fn common_schema_reconciles_decimal_integral_digits_and_scale() {
        let left_type = DataType::Decimal128(8, 2);
        let right_type = DataType::Decimal128(10, 4);
        let schema = common_setop_schema(&[
            Arc::new(Schema::new(vec![Field::new("left_value", left_type, true)])),
            Arc::new(Schema::new(vec![Field::new(
                "right_value",
                right_type,
                true,
            )])),
        ])
        .unwrap();
        assert_eq!(schema.field(0).data_type(), &DataType::Decimal128(10, 4));
        assert_eq!(schema.field(0).name(), "left_value");

        let left = Decimal128Array::from(vec![Some(12345_i128)])
            .with_precision_and_scale(8, 2)
            .unwrap();
        let right = Decimal128Array::from(vec![Some(5000_i128)])
            .with_precision_and_scale(10, 4)
            .unwrap();
        let mut union = crate::union::UnionOperator::new_coercing(vec![
            source("left_value", Arc::new(left)),
            source("right_value", Arc::new(right)),
        ])
        .unwrap();
        let first = union.next_batch().unwrap().unwrap();
        assert_eq!(first.column(0).data_type(), &DataType::Decimal128(10, 4));
        assert_eq!(
            first
                .column(0)
                .as_primitive::<arrow::datatypes::Decimal128Type>()
                .value(0),
            1_234_500
        );
    }

    #[test]
    fn common_schema_rejects_unequal_column_counts() {
        let left = Arc::new(Schema::new(vec![Field::new("a", DataType::Int32, true)]));
        let right = Arc::new(Schema::new(vec![
            Field::new("a", DataType::Int32, true),
            Field::new("b", DataType::Int32, true),
        ]));
        assert!(common_setop_schema(&[left, right]).is_err());
    }
}
