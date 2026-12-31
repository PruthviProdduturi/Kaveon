//! Width-preserving logical shifts and bit indexing. Integer byte order here
//! is big endian so bit zero always belongs to the rightmost byte.
use super::*;
use arrow::array::{BinaryArray, Int8Array, Int16Array};

fn invalid(message: &str) -> KaveonError {
    KaveonError::InvalidFunctionArgument(message.into())
}

fn shift(bytes: &mut [u8], amount: i64, left: bool) {
    let magnitude = amount.unsigned_abs();
    if magnitude >= bytes.len() as u64 * 8 {
        bytes.fill(0);
        return;
    }
    let n = bytes.len();
    let whole = (magnitude / 8) as usize;
    let bits = (magnitude % 8) as u32;
    if left != (amount < 0) {
        bytes.copy_within(whole.., 0);
        bytes[n - whole..].fill(0);
        if bits != 0 {
            for i in 0..n {
                bytes[i] =
                    (bytes[i] << bits) | (bytes.get(i + 1).copied().unwrap_or(0) >> (8 - bits));
            }
        }
    } else {
        bytes.copy_within(..n - whole, whole);
        bytes[..whole].fill(0);
        if bits != 0 {
            for i in (0..n).rev() {
                bytes[i] = (bytes[i] >> bits) | if i > 0 { bytes[i - 1] << (8 - bits) } else { 0 };
            }
        }
    }
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    let arity = match name {
        "BIT_COUNT" => 1,
        "SET_BIT" if args.len() == 3 => 3,
        _ => 2,
    };
    check_arity(name, args, arity)?;
    let numbers = args
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, a)| {
            if !(a.data_type().is_integer()
                || a.data_type() == &DataType::Null
                || (i == 2 && a.data_type() == &DataType::Boolean))
            {
                return Err(invalid(
                    "expected an integer bit offset, shift or bit value",
                ));
            }
            strict_cast(a, &DataType::Int64)
        })
        .collect::<Result<Vec<_>>>()?;
    let values = &args[0];
    let mut counts = Int64Builder::new();
    let mut flags = BooleanBuilder::new();
    let mut apply = |i: usize, bytes: &mut [u8]| -> Result<bool> {
        if args.iter().any(|a| a.is_null(i)) {
            match name {
                "BIT_COUNT" => counts.append_null(),
                "GET_BIT" => flags.append_null(),
                _ => {}
            }
            return Ok(false);
        }
        let arg = |k: usize| numbers[k].as_primitive::<Int64Type>().value(i);
        match name {
            "BIT_COUNT" => {
                counts.append_value(bytes.iter().map(|b| i64::from(b.count_ones())).sum())
            }
            "GET_BIT" | "SET_BIT" => {
                let bit = arg(0);
                if bit < 0 || bit as u64 >= bytes.len() as u64 * 8 {
                    return Err(invalid("bit offset outside input width"));
                }
                let index = bytes.len() - 1 - (bit / 8) as usize;
                let mask = 1u8 << (bit % 8);
                if name == "GET_BIT" {
                    flags.append_value(bytes[index] & mask != 0);
                } else {
                    match if arity == 3 { arg(1) } else { 1 } {
                        0 => bytes[index] &= !mask,
                        1 => bytes[index] |= mask,
                        _ => return Err(invalid("SET_BIT requires zero or one")),
                    }
                }
            }
            _ => shift(bytes, arg(0), name == "LEFT_SHIFT"),
        }
        Ok(true)
    };
    let returns_input = !matches!(name, "BIT_COUNT" | "GET_BIT");
    macro_rules! integer {
        ($array:ty,$ty:ty) => {{
            let input = values.as_any().downcast_ref::<$array>().unwrap();
            let mut out = <$array>::builder(if returns_input { rows } else { 0 });
            for i in 0..rows {
                let mut bytes = input.value(i).to_be_bytes();
                let valid = apply(i, &mut bytes)?;
                if returns_input {
                    out.append_option(valid.then(|| <$ty>::from_be_bytes(bytes)));
                }
            }
            if returns_input {
                return Ok(Arc::new(out.finish()));
            }
        }};
    }
    match values.data_type() {
        DataType::Int8 => integer!(Int8Array, i8),
        DataType::Int16 => integer!(Int16Array, i16),
        DataType::Int32 => integer!(Int32Array, i32),
        DataType::Int64 => integer!(Int64Array, i64),
        DataType::Binary => {
            let input = values.as_any().downcast_ref::<BinaryArray>().unwrap();
            let mut out = BinaryBuilder::new();
            let mut buf = Vec::new();
            for i in 0..rows {
                buf.clear();
                buf.extend_from_slice(input.value(i));
                let valid = apply(i, &mut buf)?;
                if returns_input {
                    out.append_option(valid.then_some(buf.as_slice()));
                }
            }
            if returns_input {
                return Ok(Arc::new(out.finish()));
            }
        }
        DataType::Null => {
            return Ok(arrow::array::new_null_array(
                &match name {
                    "GET_BIT" => DataType::Boolean,
                    "BIT_COUNT" => DataType::Int64,
                    _ => DataType::Int32,
                },
                rows,
            ));
        }
        _ => return Err(invalid("expected a signed integer or binary input")),
    }
    if name == "GET_BIT" {
        Ok(Arc::new(flags.finish()))
    } else {
        Ok(Arc::new(counts.finish()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logical_shift_matches_unsigned_reference() {
        for value in [0u64, 1, 0xdead_beef_0102_0304, u64::MAX, 1 << 63] {
            for amount in (-70i64..=70).chain([i64::MIN, i64::MAX]) {
                for left in [true, false] {
                    let mut bytes = value.to_be_bytes();
                    shift(&mut bytes, amount, left);
                    let expected = if amount.unsigned_abs() >= 64 {
                        0
                    } else if left != (amount < 0) {
                        value << amount.unsigned_abs()
                    } else {
                        value >> amount.unsigned_abs()
                    };
                    assert_eq!(u64::from_be_bytes(bytes), expected);
                }
            }
        }
    }
    #[test]
    fn widths_nulls_and_invalid_offsets() {
        let x = Arc::new(Int16Array::from(vec![Some(-1), None])) as ArrayRef;
        let n = |v| Arc::new(Int64Array::from(vec![v, v])) as ArrayRef;
        let read = |f: &str, args: Vec<ArrayRef>| evaluate(f, &args, 2);
        for bad in [-1, 16, i64::MAX] {
            assert!(read("GET_BIT", vec![x.clone(), n(bad)]).is_err());
        }
        assert!(read("SET_BIT", vec![x.clone(), n(0), n(2)]).is_err());
        let count = read("BIT_COUNT", vec![x.clone()]).unwrap();
        assert_eq!(
            count.as_primitive::<Int64Type>(),
            &Int64Array::from(vec![Some(16), None])
        );
        let cleared = read("SET_BIT", vec![x.clone(), n(15), n(0)]).unwrap();
        assert_eq!(
            cleared.as_primitive::<Int16Type>(),
            &Int16Array::from(vec![Some(32767), None])
        );
        let input = Arc::new(BinaryArray::from(vec![Some(&[0, 1][..]), None])) as ArrayRef;
        let set = read("SET_BIT", vec![input, n(8)]).unwrap();
        let result = read("GET_BIT", vec![set, n(8)]).unwrap();
        assert_eq!(
            result.as_boolean(),
            &BooleanArray::from(vec![Some(true), None])
        );
    }
}
