//! Order-independent SQL checksum. NULL rows contribute a constant, while
//! NULL members of a composite contribute zero to that composite's hash.
use super::*;
use twox_hash::XxHash64;

const PRIME: u64 = 0x9e37_79b1_85eb_ca87;

fn word(v: i64, field: bool) -> u64 {
    if field {
        // Row fields use the integer hash operator, including nested lists.
        (v as u64)
            .wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
            .rotate_left(31)
            .wrapping_mul(PRIME)
    } else {
        XxHash64::oneshot(0, &v.to_le_bytes())
    }
}

fn hash(a: &ArrayRef, i: usize, field: bool) -> Result<u64> {
    if a.is_null(i) || a.data_type() == &DataType::Null {
        return Ok(0);
    }
    let int = |v| word(v, field);
    let bytes = |v: &[u8]| XxHash64::oneshot(0, v);
    let list = |values: &ArrayRef, start: usize, end: usize| {
        (start..end).try_fold(0u64, |h, j| {
            Ok::<_, KaveonError>(h.wrapping_mul(31).wrapping_add(hash(values, j, field)?))
        })
    };
    Ok(match a.data_type() {
        DataType::Boolean => word(i64::from(a.as_boolean().value(i)), false),
        DataType::Int8 => int(i64::from(a.as_primitive::<Int8Type>().value(i))),
        DataType::Int16 => int(i64::from(a.as_primitive::<Int16Type>().value(i))),
        DataType::Int32 => int(i64::from(a.as_primitive::<Int32Type>().value(i))),
        DataType::Int64 => int(a.as_primitive::<Int64Type>().value(i)),
        DataType::Date32 => int(i64::from(a.as_primitive::<Date32Type>().value(i))),
        DataType::Timestamp(TimeUnit::Microsecond, None) => {
            int(a.as_primitive::<TimestampMicrosecondType>().value(i))
        }
        DataType::Timestamp(TimeUnit::Millisecond, None) => int(a
            .as_primitive::<TimestampMillisecondType>()
            .value(i)
            .wrapping_mul(1000)),
        DataType::Float32 => {
            let v = a.as_primitive::<Float32Type>().value(i);
            int(if v == 0.0 {
                0
            } else if v.is_nan() {
                0x7fc0_0000
            } else {
                i64::from(v.to_bits() as i32)
            })
        }
        DataType::Float64 => {
            let v = a.as_primitive::<Float64Type>().value(i);
            int(if v == 0.0 {
                0
            } else if v.is_nan() {
                0x7ff8_0000_0000_0000
            } else {
                v.to_bits() as i64
            })
        }
        DataType::Decimal128(p, _) => {
            let v = a.as_primitive::<Decimal128Type>().value(i);
            if *p <= 18 {
                int(v as i64)
            } else {
                word((v >> 64) as i64, false) ^ word(v as i64, false)
            }
        }
        DataType::Utf8 => bytes(a.as_string::<i32>().value(i).as_bytes()),
        DataType::LargeUtf8 => bytes(a.as_string::<i64>().value(i).as_bytes()),
        DataType::Utf8View => bytes(a.as_string_view().value(i).as_bytes()),
        DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView
        | DataType::FixedSizeBinary(_) => bytes(binary_value(a, i)?.unwrap_or_default()),
        DataType::List(_) => {
            let l = a.as_list::<i32>();
            list(
                l.values(),
                l.value_offsets()[i] as usize,
                l.value_offsets()[i + 1] as usize,
            )?
        }
        DataType::LargeList(_) => {
            let l = a.as_list::<i64>();
            list(
                l.values(),
                l.value_offsets()[i] as usize,
                l.value_offsets()[i + 1] as usize,
            )?
        }
        DataType::Map(_, _) => {
            let m = a.as_map();
            let mut h = 0u64;
            for j in m.value_offsets()[i] as usize..m.value_offsets()[i + 1] as usize {
                h = h.wrapping_add(hash(m.keys(), j, field)? ^ hash(m.values(), j, field)?);
            }
            h
        }
        DataType::Struct(_)
            if !crate::geometry::is_geometry(a.data_type())
                && !crate::geometry::is_geography(a.data_type()) =>
        {
            let mut h = 1u64;
            for col in a.as_struct().columns() {
                h = h.wrapping_mul(31).wrapping_add(hash(col, i, true)?);
            }
            h
        }
        t => {
            return Err(KaveonError::FunctionNotFound(format!(
                "Unsupported checksum input {t}"
            )));
        }
    })
}

pub(super) fn evaluate(input: &ArrayRef, finish: bool) -> Result<ArrayRef> {
    if finish {
        if input.data_type() != &DataType::Decimal128(38, 0) {
            return Err(KaveonError::Execution(format!(
                "Unexpected checksum accumulator {:?}",
                input.data_type()
            )));
        }
        let mut result = BinaryBuilder::with_capacity(input.len(), input.len().saturating_mul(8));
        for value in input.as_primitive::<Decimal128Type>() {
            result.append_option(value.map(|n| (n as u64).to_le_bytes()));
        }
        return Ok(Arc::new(result.finish()));
    }
    // Every signed 64-bit term fits in 19 digits. SUM widens to 38
    // digits and can use the compact decimal grouping path.
    let mut terms =
        Decimal128Builder::with_capacity(input.len()).with_precision_and_scale(19, 0)?;
    // Resolve the physical array once on the common BIGINT identifier path.
    if input.data_type() == &DataType::Int64 {
        for value in input.as_primitive::<Int64Type>() {
            let term = value.map_or(PRIME, |v| word(v, false).wrapping_mul(PRIME));
            terms.append_value(i128::from(term as i64));
        }
        return Ok(Arc::new(terms.finish()));
    }
    for i in 0..input.len() {
        let term = if input.is_null(i) || input.data_type() == &DataType::Null {
            PRIME
        } else {
            hash(input, i, false)?.wrapping_mul(PRIME)
        };
        terms.append_value(i128::from(term as i64));
    }
    Ok(Arc::new(terms.finish()))
}
