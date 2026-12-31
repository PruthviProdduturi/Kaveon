use super::*;

fn date_field(text: &str, width: usize) -> Option<u32> {
    if text.len() > width || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

pub(super) fn parse_date(text: &str, iso: bool) -> Option<i32> {
    let text = if iso { text } else { text.trim() };
    let sign = usize::from(text.starts_with(['+', '-']));
    let end = text[sign..].find('-').map_or(text.len(), |n| n + sign);
    if end - sign > 9 {
        return None;
    }
    let year = text[..end].parse::<i32>().ok()?;
    if end == text.len() {
        return iso.then(|| ymd_to_days(year, 1, 1))?.try_into().ok();
    }
    let rest = &text[end + 1..];
    let (field, last) = rest
        .split_once('-')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    let days = if iso && field.starts_with(['W', 'w']) {
        let week = date_field(&field[1..], 2)?;
        let weekday = date_field(last.unwrap_or("1"), 1)?;
        if !(1..=53).contains(&week) || !(1..=7).contains(&weekday) {
            return None;
        }
        // January 4 always belongs to ISO week one.
        let jan4 = ymd_to_days(year, 1, 4);
        let monday = jan4 - (jan4 + 3).rem_euclid(7);
        let days = monday + i64::from(7 * (week - 1) + weekday - 1);
        if week == 53 && iso_week_number(days) != 53 {
            return None;
        }
        days
    } else if iso && field.len() == 3 && last.is_none() {
        let ordinal = date_field(field, 3)?;
        let days_in_year = if days_in_month(year, 2) == 29 {
            366
        } else {
            365
        };
        if !(1..=days_in_year).contains(&ordinal) {
            return None;
        }
        ymd_to_days(year, 1, 1) + i64::from(ordinal) - 1
    } else {
        let month = date_field(field, 2)?;
        let day = date_field(last.or(iso.then_some("1"))?, 2)?;
        if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
            return None;
        }
        ymd_to_days(year, month, day)
    };
    days.try_into().ok()
}

pub(super) fn evaluate_calendar(
    name: &str,
    args: &[ArrayRef],
    num_rows: usize,
) -> Result<ArrayRef> {
    check_arity(name, args, 1)?;
    let source = &args[0];
    let iso = name == "FROM_ISO8601_DATE";
    let zone = match source.data_type() {
        DataType::Null => return Ok(Arc::new(Date32Array::new_null(num_rows))),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => None,
        other if iso => {
            return Err(KaveonError::Execution(format!(
                "{name} requires VARCHAR, got {other}"
            )));
        }
        DataType::Date32 => return Ok(Arc::clone(source)),
        DataType::Timestamp(_, Some(name)) => Some(name.as_ref()),
        DataType::Date64 | DataType::Int64 | DataType::Timestamp(_, None) => None,
        other => {
            return Err(KaveonError::Execution(format!(
                "DATE requires VARCHAR, DATE or timestamp, got {other}"
            )));
        }
    };
    let overflow = || KaveonError::Execution("DATE value out of range".into());
    let mut result = Date32Builder::with_capacity(num_rows);
    for row in 0..num_rows {
        if source.is_null(row) {
            result.append_null();
            continue;
        }
        let days = match source.data_type() {
            // The planner represents DATE literals as epoch days.
            DataType::Int64 => source.as_primitive::<Int64Type>().value(row),
            DataType::Date64 => source
                .as_primitive::<Date64Type>()
                .value(row)
                .div_euclid(86_400_000),
            DataType::Timestamp(_, _) => {
                let micros = timestamp_value_micros(source, row)?.ok_or_else(overflow)?;
                wall_clock_micros(micros, zone)?.div_euclid(86_400_000_000)
            }
            _ => {
                let value = text_value(source, row)?.ok_or_else(overflow)?;
                i64::from(parse_date(value, iso).ok_or_else(|| {
                    let msg = format!("{name} invalid date: {value:?}");
                    if iso {
                        KaveonError::InvalidFunctionArgument(msg)
                    } else {
                        KaveonError::InvalidCastArgument(msg)
                    }
                })?)
            }
        };
        result.append_value(i32::try_from(days).map_err(|_| overflow())?);
    }
    Ok(Arc::new(result.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates_include_ordinals_and_week_year_boundaries() {
        let input = StringArray::from(vec![
            Some("2024-060"),
            Some("2019-W01"),
            Some("2015-w53-7"),
            Some("2024-02"),
            None,
        ]);
        let result = evaluate_calendar("FROM_ISO8601_DATE", &[Arc::new(input)], 5).unwrap();
        let expected = [(2024, 2, 29), (2018, 12, 31), (2016, 1, 3), (2024, 2, 1)];
        let values = result.as_primitive::<Date32Type>();
        for (row, (y, m, d)) in expected.into_iter().enumerate() {
            assert_eq!(i64::from(values.value(row)), ymd_to_days(y, m, d));
        }
        assert!(values.is_null(4));
    }

    #[test]
    fn date_and_iso_enforce_distinct_input_formats() {
        assert_eq!(parse_date(" 1970-1-1 ", false), Some(0));
        for (name, value) in [
            ("DATE", "2024-060"),
            ("DATE", "2023-02-29"),
            ("FROM_ISO8601_DATE", "2023-366"),
            ("FROM_ISO8601_DATE", "2021-W53-1"),
            ("FROM_ISO8601_DATE", "2024-W01-0"),
            ("FROM_ISO8601_DATE", " 1970-01-01 "),
        ] {
            let input = Arc::new(StringArray::from(vec![value]));
            assert!(
                evaluate_calendar(name, &[input], 1).is_err(),
                "{name}({value})"
            );
        }
    }

    #[test]
    fn date_uses_timestamp_zone_and_preserves_nulls() {
        for zone in ["America/Los_Angeles", "-08:00"] {
            let input =
                TimestampSecondArray::from(vec![Some(0), Some(28_800), None]).with_timezone(zone);
            let result = evaluate_calendar("DATE", &[Arc::new(input)], 3).unwrap();
            assert_eq!(
                result.as_primitive::<Date32Type>(),
                &Date32Array::from(vec![Some(-1), Some(0), None])
            );
        }
    }
}
