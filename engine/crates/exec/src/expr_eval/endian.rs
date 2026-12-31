use arrow::array::{ArrayRef, Float32Array, Float64Array, Int32Array, Int64Array};
use arrow::datatypes::DataType;
use kaveon_core::{KaveonError, Result};
use std::sync::Arc;

fn decode<const N: usize, T>(bytes: &[u8], floating: bool, convert: fn([u8; N]) -> T) -> Result<T> {
    let value = bytes.try_into().map_err(|_| {
        KaveonError::InvalidFunctionArgument(if floating {
            format!("Input floating-point value must be exactly {N} bytes long")
        } else {
            format!("expected {N}-byte input, but got instead: {}", bytes.len())
        })
    })?;
    Ok(convert(value))
}

pub(crate) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || {
        KaveonError::FunctionNotFound(format!(
            "{name}({})",
            args.iter()
                .map(|arg| arg.data_type().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };
    let [source] = args else {
        return Err(invalid());
    };
    if n > source.len() {
        return Err(KaveonError::Execution(format!(
            "{name} input is shorter than the batch"
        )));
    }
    if !matches!(
        source.data_type(),
        DataType::Binary
            | DataType::LargeBinary
            | DataType::FixedSizeBinary(_)
            | DataType::BinaryView
            | DataType::Null
    ) {
        return Err(invalid());
    }
    macro_rules! decode_column {
        ($array:ty, $floating:literal, $convert:path) => {{
            let mut out = <$array>::builder(n);
            for row in 0..n {
                match super::binary_value(source, row)? {
                    None => out.append_null(),
                    Some(bytes) => out.append_value(decode(bytes, $floating, $convert)?),
                }
            }
            Ok(Arc::new(out.finish()) as ArrayRef)
        }};
    }
    match name.to_ascii_uppercase().as_str() {
        "FROM_BIG_ENDIAN_32" => decode_column!(Int32Array, false, i32::from_be_bytes),
        "FROM_BIG_ENDIAN_64" => decode_column!(Int64Array, false, i64::from_be_bytes),
        "FROM_IEEE754_32" => decode_column!(Float32Array, true, f32::from_be_bytes),
        "FROM_IEEE754_64" => decode_column!(Float64Array, true, f64::from_be_bytes),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, AsArray, BinaryArray, NullArray};
    use arrow::datatypes::{Float32Type, Float64Type, Int32Type, Int64Type};

    fn column(bytes: &[u8]) -> ArrayRef {
        Arc::new(BinaryArray::from(vec![Some(bytes), None]))
    }

    #[test]
    fn signed_big_endian_decoding_preserves_nulls() {
        let out = evaluate(
            "FROM_BIG_ENDIAN_32",
            &[column(&[0xff, 0xff, 0xff, 0xfe])],
            2,
        )
        .unwrap();
        assert_eq!(out.as_primitive::<Int32Type>().value(0), -2);
        assert!(out.is_null(1));
        let out = evaluate("FROM_BIG_ENDIAN_64", &[column(&i64::MIN.to_be_bytes())], 2).unwrap();
        assert_eq!(out.as_primitive::<Int64Type>().value(0), i64::MIN);
        assert!(out.is_null(1));
    }

    #[test]
    fn ieee_decoding_preserves_signed_zero_and_nan_bits() {
        let out = evaluate(
            "FROM_IEEE754_32",
            &[column(&0xffc12345_u32.to_be_bytes())],
            2,
        )
        .unwrap();
        assert_eq!(
            out.as_primitive::<Float32Type>().value(0).to_bits(),
            0xffc12345
        );
        let out = evaluate(
            "FROM_IEEE754_64",
            &[column(&[0x80, 0, 0, 0, 0, 0, 0, 0])],
            2,
        )
        .unwrap();
        assert_eq!(
            out.as_primitive::<Float64Type>().value(0).to_bits(),
            (-0.0_f64).to_bits()
        );
        assert!(out.is_null(1));
    }

    #[test]
    fn invalid_lengths_and_untyped_nulls_match_trino() {
        for (name, expected, ty) in [
            (
                "FROM_BIG_ENDIAN_32",
                "expected 4-byte input, but got instead: 1",
                DataType::Int32,
            ),
            (
                "FROM_BIG_ENDIAN_64",
                "expected 8-byte input, but got instead: 1",
                DataType::Int64,
            ),
            (
                "FROM_IEEE754_32",
                "Input floating-point value must be exactly 4 bytes long",
                DataType::Float32,
            ),
            (
                "FROM_IEEE754_64",
                "Input floating-point value must be exactly 8 bytes long",
                DataType::Float64,
            ),
        ] {
            assert!(
                matches!(evaluate(name, &[column(&[0])], 2), Err(KaveonError::InvalidFunctionArgument(msg)) if msg == expected)
            );
            let out = evaluate(name, &[Arc::new(NullArray::new(1))], 1).unwrap();
            assert_eq!(out.data_type(), &ty);
            assert!(out.is_null(0));
        }
    }
}
