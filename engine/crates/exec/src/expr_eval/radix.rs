use super::*;

// Java Long.parseLong calls Character.digit on individual UTF-16 code units.
// Only BMP decimal digits and ASCII/fullwidth Latin letters are accepted.
pub(super) fn ascii_digit(ch: char) -> Option<char> {
    const ZEROES: &[u32] = &[
        0x0660, 0x06f0, 0x07c0, 0x0966, 0x09e6, 0x0a66, 0x0ae6, 0x0b66, 0x0be6, 0x0c66, 0x0ce6,
        0x0d66, 0x0de6, 0x0e50, 0x0ed0, 0x0f20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0,
        0x1a80, 0x1a90, 0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0,
        0xaa50, 0xabf0, 0xff10,
    ];
    match ch {
        c if c.is_ascii() => Some(c),
        '\u{ff21}'..='\u{ff3a}' | '\u{ff41}'..='\u{ff5a}' => char::from_u32(ch as u32 - 0xfee0),
        _ => {
            let code = ch as u32;
            let index = ZEROES.partition_point(|&zero| zero <= code);
            let zero = ZEROES[index.checked_sub(1)?];
            char::from_digit(code - zero, 10)
        }
    }
}

fn parse_number(value: &str, radix: u32) -> Result<i64> {
    let invalid = || {
        KaveonError::InvalidFunctionArgument(format!("Not a valid base-{radix} number: {value}"))
    };
    let normalized;
    let text = if value.is_ascii() {
        value
    } else {
        normalized = value
            .chars()
            .map(ascii_digit)
            .collect::<Option<String>>()
            .ok_or_else(invalid)?;
        &normalized
    };
    i64::from_str_radix(text, radix).map_err(|_| invalid())
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    check_arity(name, args, 2)?;
    let to_base = name == "TO_BASE";
    if args.iter().any(|arg| arg.data_type() == &DataType::Null) {
        let output = if to_base {
            DataType::Utf8
        } else {
            DataType::Int64
        };
        return Ok(arrow::array::new_null_array(&output, n));
    }
    if !is_integer(args[1].data_type()) || (to_base && !is_integer(args[0].data_type())) {
        return Err(KaveonError::Execution(format!(
            "{name} requires integer numeric arguments"
        )));
    }
    let bases = compute::cast(&args[1], &DataType::Int64)?;
    let bases = bases.as_primitive::<Int64Type>();
    let radix = |row| -> Result<Option<u32>> {
        if args[0].is_null(row) || args[1].is_null(row) {
            return Ok(None);
        }
        if bases.is_null(row) || !(2..=36).contains(&bases.value(row)) {
            return Err(KaveonError::InvalidFunctionArgument(
                "Radix must be between 2 and 36".into(),
            ));
        }
        Ok(Some(bases.value(row) as u32))
    };
    if to_base {
        let values = compute::cast(&args[0], &DataType::Int64)?;
        let values = values.as_primitive::<Int64Type>();
        let mut output = StringBuilder::with_capacity(n, 0);
        for row in 0..n {
            let Some(base) = radix(row)? else {
                output.append_null();
                continue;
            };
            if values.is_null(row) {
                return Err(KaveonError::InvalidFunctionArgument(
                    "TO_BASE value exceeds BIGINT range".into(),
                ));
            }
            output.append_value(format_integer_in_base(values.value(row), base));
        }
        Ok(Arc::new(output.finish()))
    } else {
        let mut output = Int64Builder::with_capacity(n);
        for row in 0..n {
            match radix(row)? {
                Some(base) => output.append_option(
                    text_value(&args[0], row)?
                        .map(|s| parse_number(s, base))
                        .transpose()?,
                ),
                None => output.append_null(),
            }
        }
        Ok(Arc::new(output.finish()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_bigint_round_trip() {
        let numbers: ArrayRef = Arc::new(Int64Array::from(vec![i64::MIN, i64::MAX, -35, 0]));
        let bases: ArrayRef = Arc::new(Int32Array::from(vec![16, 10, 36, 2]));
        let result = evaluate("TO_BASE", &[numbers.clone(), bases.clone()], 4).unwrap();
        assert_eq!(
            result.as_string::<i32>(),
            &StringArray::from(vec!["-8000000000000000", "9223372036854775807", "-z", "0"])
        );
        let parsed = evaluate("FROM_BASE", &[result, bases], 4).unwrap();
        assert_eq!(
            parsed.as_primitive::<Int64Type>(),
            numbers.as_primitive::<Int64Type>()
        );
    }

    #[test]
    fn single_sign_java_digits_and_overflow() {
        assert_eq!(parse_number("+AbC", 16).unwrap(), 2748);
        assert_eq!(parse_number("\u{ff21}\u{ff46}\u{0661}", 16).unwrap(), 0xaf1);
        for text in [
            "",
            "--1",
            "-+1",
            "++1",
            " 1",
            "1 ",
            "0xff",
            "\u{1d7cf}",
            "8000000000000000",
            "-8000000000000001",
        ] {
            assert!(
                matches!(
                    parse_number(text, 16),
                    Err(KaveonError::InvalidFunctionArgument(_))
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn null_rows_skip_radix_checks() {
        let args: [ArrayRef; 2] = [
            Arc::new(StringArray::from(vec![None, Some("invalid")])),
            Arc::new(Int64Array::from(vec![Some(1), None])),
        ];
        assert_eq!(evaluate("FROM_BASE", &args, 2).unwrap().null_count(), 2);
        let bad: [ArrayRef; 2] = [
            Arc::new(Int64Array::from(vec![0])),
            Arc::new(Int64Array::from(vec![4294967298])),
        ];
        assert!(
            matches!(evaluate("TO_BASE",&bad,1), Err(KaveonError::InvalidFunctionArgument(msg)) if msg == "Radix must be between 2 and 36")
        );
    }
}
