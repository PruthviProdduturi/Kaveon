use super::*;

fn iso_date(days: i64) -> Result<String> {
    let days = i32::try_from(days)
        .map_err(|_| KaveonError::InvalidFunctionArgument("date outside DATE range".into()))?;
    let (year, month, day) = days_to_ymd(i64::from(days));
    let sign = if year < 0 { "-" } else { "" };
    Ok(format!(
        "{sign}{:04}-{month:02}-{day:02}",
        year.unsigned_abs()
    ))
}

pub(super) fn format_iso(
    source: &ArrayRef,
    precision: Option<u8>,
    rows: usize,
) -> Result<ArrayRef> {
    if rows > source.len() {
        return Err(KaveonError::Execution(
            "TO_ISO8601 input is shorter than the batch".into(),
        ));
    }
    let mut out = StringBuilder::with_capacity(rows, 0);
    let (unit, zone) = match source.data_type() {
        DataType::Null => return Ok(Arc::new(StringArray::new_null(rows))),
        DataType::Date32 | DataType::Int64 => {
            for row in 0..rows {
                if source.is_null(row) {
                    out.append_null();
                    continue;
                }
                let days = if source.data_type() == &DataType::Date32 {
                    i64::from(source.as_primitive::<Date32Type>().value(row))
                } else {
                    source.as_primitive::<Int64Type>().value(row)
                };
                out.append_value(iso_date(days)?);
            }
            return Ok(Arc::new(out.finish()));
        }
        DataType::Timestamp(unit, zone) => (unit, zone.as_deref()),
        ty => return Err(KaveonError::FunctionNotFound(format!("TO_ISO8601({ty})"))),
    };
    let stored_digits = match unit {
        TimeUnit::Second => 0,
        TimeUnit::Millisecond => 3,
        TimeUnit::Microsecond => 6,
        TimeUnit::Nanosecond => 9,
    };
    let digits = precision.unwrap_or(stored_digits);
    if digits > 12 {
        return Err(KaveonError::InvalidFunctionArgument(
            "timestamp precision exceeds 12".into(),
        ));
    }
    let ticks = 10_i64.pow(u32::from(stored_digits));
    let (_, region, fixed_micros) = timezone_identity(zone.unwrap_or("UTC"))?;
    let overflow =
        || KaveonError::InvalidFunctionArgument("timestamp outside ISO8601 range".into());
    for row in 0..rows {
        if source.is_null(row) {
            out.append_null();
            continue;
        }
        let raw = match unit {
            TimeUnit::Second => source.as_primitive::<TimestampSecondType>().value(row),
            TimeUnit::Millisecond => source.as_primitive::<TimestampMillisecondType>().value(row),
            TimeUnit::Microsecond => source.as_primitive::<TimestampMicrosecondType>().value(row),
            TimeUnit::Nanosecond => source.as_primitive::<TimestampNanosecondType>().value(row),
        };
        // Split before scaling to preserve pre-epoch fractions and avoid overflow.
        let nanos = (raw.rem_euclid(ticks) * (1_000_000_000 / ticks)) as u32;
        let utc =
            chrono::DateTime::from_timestamp(raw.div_euclid(ticks), nanos).ok_or_else(overflow)?;
        let offset = match region {
            Some(tz) => i64::from(utc.with_timezone(&tz).offset().fix().local_minus_utc()),
            None => fixed_micros / 1_000_000,
        };
        let local = utc
            .naive_utc()
            .checked_add_signed(ChronoDuration::seconds(offset))
            .ok_or_else(overflow)?;
        let mut text = local.format("%Y-%m-%dT%H:%M:%S").to_string();
        if digits != 0 {
            text.push('.');
            text.push_str(&format!("{nanos:09}000")[..usize::from(digits)]);
        }
        if zone.is_some() {
            if offset == 0 {
                text.push('Z');
            } else {
                let sign = if offset < 0 { '-' } else { '+' };
                let seconds = offset.unsigned_abs();
                let suffix = format!("{sign}{:02}:{:02}", seconds / 3600, seconds / 60 % 60);
                if seconds % 60 != 0 {
                    return Err(KaveonError::InvalidFunctionArgument(format!(
                        "Timezone with non-zero seconds offset cannot be rendered as ISO8601: {suffix}:{:02}",
                        seconds % 60
                    )));
                }
                text.push_str(&suffix);
            }
        }
        out.append_value(text);
    }
    Ok(Arc::new(out.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates_support_both_day_arrays_and_nulls() {
        let arrays: [ArrayRef; 2] = [
            Arc::new(Date32Array::from(vec![Some(-1), None])),
            Arc::new(Int64Array::from(vec![Some(-1), None])),
        ];
        for source in arrays {
            let result = format_iso(&source, None, 2).unwrap();
            assert_eq!(result.as_string::<i32>().value(0), "1969-12-31");
            assert!(result.is_null(1));
        }
        assert!(iso_date(i64::MAX).is_err());
    }

    #[test]
    fn iso_nanoseconds_preserve_negative_instants_and_zone_offsets() {
        let utc: ArrayRef = Arc::new(TimestampNanosecondArray::from(vec![-1]).with_timezone("UTC"));
        let result = format_iso(&utc, None, 1).unwrap();
        assert_eq!(
            result.as_string::<i32>().value(0),
            "1969-12-31T23:59:59.999999999Z"
        );
        let fixed: ArrayRef =
            Arc::new(TimestampNanosecondArray::from(vec![123_456_789]).with_timezone("-03:30"));
        let result = format_iso(&fixed, Some(9), 1).unwrap();
        assert_eq!(
            result.as_string::<i32>().value(0),
            "1969-12-31T20:30:00.123456789-03:30"
        );
    }

    #[test]
    fn iso_uses_the_offset_at_each_instant_and_keeps_declared_precision() {
        let source: ArrayRef = Arc::new(
            TimestampSecondArray::from(vec![0, 15_638_400]).with_timezone("America/New_York"),
        );
        let out = format_iso(&source, None, 2).unwrap();
        assert_eq!(out.as_string::<i32>().value(0), "1969-12-31T19:00:00-05:00");
        assert_eq!(out.as_string::<i32>().value(1), "1970-06-30T20:00:00-04:00");
        let naive: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![120_000]));
        let out = format_iso(&naive, Some(3), 1).unwrap();
        assert_eq!(out.as_string::<i32>().value(0), "1970-01-01T00:00:00.120");
        assert!(format_iso(&naive, Some(13), 1).is_err());
        let bad: ArrayRef = Arc::new(TimestampSecondArray::from(vec![i64::MAX]));
        assert!(format_iso(&bad, None, 1).is_err());
    }
}
