use super::*;

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    match name {
        "LENGTH" => {
            check_arity(name, args, 1)?;
            let mut out = Int64Builder::with_capacity(n);
            for row in 0..n {
                out.append_option(binary_value(&args[0], row)?.map(|v| v.len() as i64));
            }
            return Ok(Arc::new(out.finish()));
        }
        "REVERSE" => check_arity(name, args, 1)?,
        "LPAD" | "RPAD" => check_arity(name, args, 3)?,
        "CONCAT" => {
            if args.len() < 2 {
                return Err(KaveonError::InvalidFunctionArgument(
                    "There must be two or more concatenation arguments".into(),
                ));
            }
        }
        _ => {
            return Err(KaveonError::Execution(format!(
                "Unsupported binary function {name}"
            )));
        }
    }
    if args.iter().any(|arg| arg.data_type() == &DataType::Null) {
        return Ok(arrow::array::new_null_array(&DataType::Binary, n));
    }
    let widths = if matches!(name, "LPAD" | "RPAD") {
        if !is_integer(args[1].data_type()) {
            return Err(KaveonError::InvalidFunctionArgument(
                "padding length must be an integer".into(),
            ));
        }
        Some(compute::cast(&args[1], &DataType::Int64)?)
    } else {
        None
    };
    let widths = widths
        .as_ref()
        .map(|array| array.as_primitive::<Int64Type>());
    // Validate and reserve the whole batch before allocating any value buffers.
    let mut bytes = 0_u64;
    for row in 0..n {
        if args.iter().any(|arg| arg.is_null(row)) {
            continue;
        }
        if let Some(widths) = widths {
            let width = widths.value(row);
            if widths.is_null(row) || !(0..=i64::from(i32::MAX)).contains(&width) {
                return Err(KaveonError::InvalidFunctionArgument(
                    "Target length must be in the range [0..2147483647]".into(),
                ));
            }
            if binary_value(&args[2], row)?.is_some_and(<[u8]>::is_empty) {
                return Err(KaveonError::InvalidFunctionArgument(
                    "Padding bytes must not be empty".into(),
                ));
            }
            bytes = bytes.saturating_add(width as u64);
        } else {
            for arg in args {
                if let Some(value) = binary_value(arg, row)? {
                    bytes = bytes.saturating_add(value.len() as u64);
                }
            }
        }
    }
    reserve_string_expansion(bytes, n)?;
    let mut output = BinaryBuilder::with_capacity(n, bytes as usize);
    let mut buffer = Vec::new();
    for row in 0..n {
        if args.iter().any(|arg| arg.is_null(row)) {
            output.append_null();
            continue;
        }
        buffer.clear();
        if let Some(widths) = widths {
            let width = widths.value(row) as usize;
            let value = binary_value(&args[0], row)?.unwrap_or_default();
            let pad = binary_value(&args[2], row)?.unwrap_or_default();
            if width <= value.len() {
                output.append_value(&value[..width]);
                continue;
            }
            let count = width - value.len();
            if name == "RPAD" {
                buffer.extend_from_slice(value);
            }
            buffer.extend(pad.iter().copied().cycle().take(count));
            if name == "LPAD" {
                buffer.extend_from_slice(value);
            }
        } else {
            for arg in args {
                buffer.extend_from_slice(binary_value(arg, row)?.unwrap_or_default());
            }
            if name == "REVERSE" {
                buffer.reverse();
            }
        }
        output.append_value(&buffer);
    }
    Ok(Arc::new(output.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::BinaryArray;

    fn binary(values: Vec<Option<&[u8]>>) -> ArrayRef {
        Arc::new(BinaryArray::from(values))
    }

    #[test]
    fn length_and_reverse_count_raw_bytes() {
        let input = [binary(vec![Some(b"\xc3\x80\0"), None, Some(b"")])];
        let lengths = evaluate("LENGTH", &input, 3).unwrap();
        assert_eq!(
            lengths.as_primitive::<Int64Type>(),
            &Int64Array::from(vec![Some(3), None, Some(0)])
        );
        let reversed = evaluate("REVERSE", &input, 3).unwrap();
        assert_eq!(reversed.as_binary::<i32>().value(0), b"\0\x80\xc3");
        assert!(reversed.is_null(1));
        assert!(reversed.as_binary::<i32>().value(2).is_empty());
    }

    #[test]
    fn padding_repeats_partial_bytes_and_truncates_the_right_edge() {
        let args = [
            binary(vec![Some(b"12"), Some(b"12"), Some(b""), None]),
            Arc::new(Int32Array::from(vec![5, 1, 0, -1])),
            binary(vec![Some(b"ab"), Some(b"ab"), Some(b"a"), Some(b"")]),
        ];
        for (name, first) in [("LPAD", b"aba12"), ("RPAD", b"12aba")] {
            let out = evaluate(name, &args, 4).unwrap();
            let expected = binary(vec![Some(first), Some(b"1"), Some(b""), None]);
            assert_eq!(out.as_binary::<i32>(), expected.as_binary::<i32>());
        }
    }

    #[test]
    fn invalid_or_oversized_padding_fails_before_allocation() {
        for (width, pad) in [(0, b"".as_slice()), (-1, b"a"), (i32::MAX, b"a")] {
            let args = [
                binary(vec![Some(b"x")]),
                Arc::new(Int32Array::from(vec![width])),
                binary(vec![Some(pad)]),
            ];
            assert!(evaluate("LPAD", &args, 1).is_err());
        }
    }

    #[test]
    fn concat_preserves_nulls_and_byte_order() {
        let args = [
            binary(vec![Some(b"a"), Some(b"b")]),
            binary(vec![Some(b"\xff"), None]),
            binary(vec![Some(b"z"), Some(b"z")]),
        ];
        let out = evaluate("CONCAT", &args, 2).unwrap();
        assert_eq!(out.as_binary::<i32>().value(0), b"a\xffz");
        assert!(out.is_null(1));
        assert!(evaluate("CONCAT", &args[..1], 2).is_err());
    }
}
