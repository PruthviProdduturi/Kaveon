use super::*;

fn format_number(value: i64) -> String {
    let (divisor, suffix) = match value.unsigned_abs() {
        0..=999 => return value.to_string(),
        1_000..=999_999 => (1e3, 'K'),
        1_000_000..=999_999_999 => (1e6, 'M'),
        1_000_000_000..=999_999_999_999 => (1e9, 'B'),
        1_000_000_000_000..=999_999_999_999_999 => (1e12, 'T'),
        _ => (1e15, 'Q'),
    };
    let scaled = value as f64 / divisor;
    // Trino selects precision by the signed scaled value, before rounding.
    let (factor, places) = if scaled < 10.0 {
        (100, 2)
    } else if scaled < 100.0 {
        (10, 1)
    } else {
        (1, 0)
    };
    // DecimalFormat rounds the exact binary64 value half up. For magnitudes
    // >= 1 the fractional part is an exact multiple of 2^-52. Scaling that
    // integer avoids a second floating point rounding near decimal ties.
    const UNIT: u64 = 1 << 52;
    let magnitude = scaled.abs();
    let fractional = (magnitude.fract() * UNIT as f64) as u64;
    let rounded = magnitude as u64 * factor + (fractional * factor + UNIT / 2) / UNIT;
    let sign = if value < 0 { "-" } else { "" };
    let whole = rounded / factor;
    let remainder = rounded % factor;
    if remainder == 0 {
        return format!("{sign}{whole}{suffix}");
    }
    let digits = format!("{remainder:0places$}");
    format!("{sign}{whole}.{}{suffix}", digits.trim_end_matches('0'))
}

pub(super) fn evaluate(args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    check_arity("FORMAT_NUMBER", args, 1)?;
    let source = &args[0];
    let mut output = StringBuilder::with_capacity(n, 0);
    match source.data_type() {
        DataType::Null => return Ok(arrow::array::new_null_array(&DataType::Utf8, n)),
        ty if is_integer(ty) => {
            let values = compute::cast(source, &DataType::Int64)?;
            let values = values.as_primitive::<Int64Type>();
            for row in 0..n {
                if source.is_null(row) {
                    output.append_null();
                } else if values.is_null(row) {
                    return Err(KaveonError::InvalidFunctionArgument(
                        "FORMAT_NUMBER value exceeds BIGINT range".into(),
                    ));
                } else {
                    output.append_value(format_number(values.value(row)));
                }
            }
        }
        DataType::Float32 | DataType::Float64 | DataType::Decimal128(_, _) => {
            let values = compute::cast(source, &DataType::Float64)?;
            let values = values.as_primitive::<Float64Type>();
            for row in 0..n {
                if values.is_null(row) {
                    output.append_null();
                } else {
                    // Java and Rust both truncate toward zero, saturating
                    // infinities and mapping NaN to zero for this cast.
                    output.append_value(format_number(values.value(row) as i64));
                }
            }
        }
        other => {
            return Err(KaveonError::Execution(format!(
                "FORMAT_NUMBER requires BIGINT or DOUBLE, got {other}"
            )));
        }
    }
    Ok(Arc::new(output.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffixes_precede_rounding_and_stop_at_quadrillions() {
        for (value, expected) in [
            (999, "999"),
            (1_000, "1K"),
            (999_500, "1000K"),
            (1_000_000, "1M"),
            (1_000_000_000, "1B"),
            (1_000_000_000_000, "1T"),
            (1_000_000_000_000_000, "1Q"),
            (i64::MAX, "9223Q"),
            (i64::MIN, "-9223.37Q"),
        ] {
            assert_eq!(format_number(value), expected, "{value}");
        }
    }

    #[test]
    fn precision_and_exact_half_up_rounding() {
        for (value, expected) in [
            (1_005, "1K"),
            (1_125, "1.13K"),
            (-1_125, "-1.13K"),
            (1_100, "1.1K"),
            (9_995, "9.99K"),
            (10_050, "10.1K"),
            (10_350, "10.3K"),
            (100_500, "101K"),
            (-12_345, "-12.35K"),
            (-123_456, "-123.46K"),
        ] {
            assert_eq!(format_number(value), expected, "{value}");
        }
    }

    #[test]
    fn doubles_truncate_before_formatting_and_preserve_nulls() {
        let input = Float64Array::from(vec![
            Some(999.99),
            Some(-1.99),
            Some(1124.999),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
            None,
        ]);
        let result = evaluate(&[Arc::new(input)], 7).unwrap();
        let expected = StringArray::from(vec![
            Some("999"),
            Some("-1"),
            Some("1.12K"),
            Some("0"),
            Some("9223Q"),
            Some("-9223.37Q"),
            None,
        ]);
        assert_eq!(result.as_string::<i32>(), &expected);
    }

    #[test]
    fn bigint_input_preserves_nulls() {
        let input = Int64Array::from(vec![Some(-123_456), None]);
        let result = evaluate(&[Arc::new(input)], 2).unwrap();
        assert_eq!(
            result.as_string::<i32>(),
            &StringArray::from(vec![Some("-123.46K"), None])
        );
    }
}
