use super::*;

pub(super) fn evaluate_duration(
    name: &str,
    args: &[ArrayRef],
    num_rows: usize,
) -> Result<ArrayRef> {
    check_arity(name, args, 1)?;
    let input = &args[0];
    if name.eq_ignore_ascii_case("PARSE_DURATION") {
        if input.data_type() == &DataType::Null {
            return Ok(Arc::new(DurationMicrosecondArray::new_null(num_rows)));
        }
        if !matches!(
            input.data_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        ) {
            return Err(KaveonError::FunctionNotFound(format!(
                "{name}({})",
                input.data_type()
            )));
        }
        let mut result = DurationMicrosecondArray::builder(num_rows);
        for row in 0..num_rows {
            result.append_option(text_value(input, row)?.map(parse_duration).transpose()?);
        }
        return Ok(Arc::new(result.finish()));
    }
    if !name.eq_ignore_ascii_case("HUMAN_READABLE_SECONDS")
        || !(input.data_type().is_numeric() || input.data_type() == &DataType::Null)
    {
        return Err(KaveonError::FunctionNotFound(format!(
            "{name}({})",
            input.data_type()
        )));
    }
    let seconds = compute::cast(input, &DataType::Float64)?;
    let mut result = StringBuilder::with_capacity(num_rows, 0);
    for value in seconds.as_primitive::<Float64Type>().iter() {
        match value {
            Some(value) => result.append_value(human_readable_seconds(value)?),
            None => result.append_null(),
        }
    }
    Ok(Arc::new(result.finish()))
}

fn human_readable_seconds(seconds: f64) -> Result<String> {
    if !seconds.is_finite() {
        let value = if seconds.is_nan() {
            "NaN"
        } else if seconds.is_sign_negative() {
            "-Infinity"
        } else {
            "Infinity"
        };
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Invalid argument found: {value}"
        )));
    }
    let mut remaining = seconds.abs().round() as i64;
    if remaining == 0 {
        return Ok("0 seconds".into());
    }
    let mut parts = Vec::new();
    for (size, unit) in [
        (604_800, "week"),
        (86_400, "day"),
        (3_600, "hour"),
        (60, "minute"),
        (1, "second"),
    ] {
        let count = remaining / size;
        remaining %= size;
        if count != 0 {
            let plural = if count == 1 { "" } else { "s" };
            parts.push(format!("{count} {unit}{plural}"));
        }
    }
    Ok(parts.join(", "))
}

fn parse_duration(raw: &str) -> Result<i64> {
    if raw.is_empty() {
        return Err(KaveonError::InvalidFunctionArgument(
            "duration is empty".into(),
        ));
    }
    let invalid = || {
        KaveonError::InvalidFunctionArgument(format!(
            "duration is not a valid data duration string: {raw}"
        ))
    };
    let text = raw.trim_ascii();
    let number = text.trim_end_matches(|ch: char| ch.is_ascii_alphabetic());
    let unit = &text[number.len()..];
    let value = number
        .trim_ascii_end()
        .parse::<f64>()
        .map_err(|_| invalid())?;
    if !value.is_finite() || value < 0.0 || unit.is_empty() {
        return Err(invalid());
    }
    let nanos = match unit {
        "ns" => 1.0,
        "us" => 1_000.0,
        "ms" => 1_000_000.0,
        "s" => 1_000_000_000.0,
        "m" => 60_000_000_000.0,
        "h" => 3_600_000_000_000.0,
        "d" => 86_400_000_000_000.0,
        _ => {
            return Err(KaveonError::InvalidFunctionArgument(format!(
                "Unknown time unit: {unit}"
            )));
        }
    };
    // Round to whole milliseconds before storing the interval.
    // Kaveon's day-to-second interval uses Arrow microseconds.
    let millis = (value * nanos / 1_000_000.0 + 0.5).floor() as i64;
    millis
        .checked_mul(1_000)
        .ok_or_else(|| KaveonError::InvalidFunctionArgument("interval overflow".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_rounded_absolute_seconds_and_skips_zero_units() {
        let input = Float64Array::from(vec![
            Some(0.49),
            Some(-59.5),
            Some(694_861.0),
            Some(120.5),
            None,
        ]);
        let out = evaluate_duration("HUMAN_READABLE_SECONDS", &[Arc::new(input)], 5).unwrap();
        assert_eq!(
            out.as_string::<i32>().iter().collect::<Vec<_>>(),
            vec![
                Some("0 seconds"),
                Some("1 minute"),
                Some("1 week, 1 day, 1 hour, 1 minute, 1 second"),
                Some("2 minutes, 1 second"),
                None
            ]
        );
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                human_readable_seconds(value),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
    }

    #[test]
    fn parses_millisecond_intervals_as_arrow_microseconds() {
        let input = StringArray::from(vec![
            Some("499999ns"),
            Some("500us"),
            Some("1.5ms"),
            Some("1e-3s"),
            Some("  1.25 m "),
            Some(".1h"),
            Some("3.81 d"),
            None,
        ]);
        let out = evaluate_duration("PARSE_DURATION", &[Arc::new(input)], 8).unwrap();
        assert_eq!(
            out.as_primitive::<arrow::datatypes::DurationMicrosecondType>()
                .iter()
                .collect::<Vec<_>>(),
            vec![
                Some(0),
                Some(1000),
                Some(2000),
                Some(1000),
                Some(75_000_000),
                Some(360_000_000),
                Some(329_184_000_000),
                None
            ]
        );
    }

    #[test]
    fn rejects_invalid_or_unrepresentable_durations() {
        for input in [
            "", "  ", "1", "-2s", "1h30m", "2S", "3days", "1e309ms", "1e20d",
        ] {
            assert!(
                matches!(
                    parse_duration(input),
                    Err(KaveonError::InvalidFunctionArgument(_))
                ),
                "{input}"
            );
        }
    }
}
