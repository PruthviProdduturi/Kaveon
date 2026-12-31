use super::*;

// The client protocol supports signed 52-bit epoch milliseconds.
fn epoch_millis(seconds: f64) -> Result<i64> {
    let value = seconds * 1000.0;
    // Java Math.round breaks ties toward positive infinity and maps NaN to 0.
    // Test the fraction separately so a value just below 0.5 stays below it.
    let floor = value.floor();
    let millis = if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    } as i64;
    if !((i64::MIN >> 12)..=(i64::MAX >> 12)).contains(&millis) {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Millis overflow: {millis}"
        )));
    }
    Ok(millis)
}

fn decimal_nanos(raw: i128, scale: i8) -> Result<i64> {
    let overflow = || KaveonError::InvalidFunctionArgument("long overflow".into());
    if raw == 0 {
        return Ok(0);
    }
    let factor = 10_i128
        .checked_pow(u32::from(scale.unsigned_abs()))
        .ok_or_else(overflow)?;
    let nanos = if scale > 0 {
        // Decimal nanoseconds round half away from zero. Keep all the digits
        // of the integer part even for timestamps beyond f64's exact range.
        let whole = raw / factor;
        if (raw % factor).abs() >= factor / 2 {
            whole + raw.signum()
        } else {
            whole
        }
    } else {
        raw.checked_mul(factor).ok_or_else(overflow)?
    };
    i64::try_from(nanos).map_err(|_| overflow())
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], num_rows: usize) -> Result<ArrayRef> {
    if let Some(zone) = name.strip_prefix("__KAVEON_CURRENT_ZONE_") {
        check_arity("CURRENT_TIMEZONE", args, 0)?;
        return Ok(Arc::new(StringArray::from(vec![zone; num_rows])));
    }
    if let Some(zone) = name.strip_prefix("__KAVEON_EPOCH_MS_") {
        timezone_identity(zone)?;
        check_arity("FROM_UNIXTIME", args, 1)?;
        let ty = args[0].data_type();
        if !ty.is_numeric() && ty != &DataType::Null {
            return Err(KaveonError::FunctionNotFound(format!(
                "FROM_UNIXTIME({ty})"
            )));
        }
        let seconds = compute::cast(&args[0], &DataType::Float64)?;
        let values = seconds
            .as_primitive::<Float64Type>()
            .iter()
            .map(|value| value.map(epoch_millis).transpose())
            .collect::<Result<Vec<_>>>()?;
        return Ok(Arc::new(
            TimestampMillisecondArray::from(values).with_timezone(zone),
        ));
    }
    if let Some(zone) = name.strip_prefix("__KAVEON_EPOCH_NS_") {
        timezone_identity(zone)?;
        check_arity("FROM_UNIXTIME_NANOS", args, 1)?;
        let values = match args[0].data_type() {
            DataType::Null => TimestampNanosecondArray::new_null(num_rows),
            DataType::Decimal128(_, scale) => {
                let values = args[0]
                    .as_primitive::<Decimal128Type>()
                    .iter()
                    .map(|value| value.map(|raw| decimal_nanos(raw, *scale)).transpose())
                    .collect::<Result<Vec<_>>>()?;
                TimestampNanosecondArray::from(values)
            }
            ty if ty.is_integer() => {
                let input = strict_cast(&args[0], &DataType::Int64)?;
                let input = input.as_primitive::<Int64Type>();
                TimestampNanosecondArray::new(input.values().clone(), input.nulls().cloned())
            }
            ty => {
                return Err(KaveonError::FunctionNotFound(format!(
                    "FROM_UNIXTIME_NANOS({ty})"
                )));
            }
        };
        return Ok(Arc::new(values.with_timezone(zone)));
    }
    Err(KaveonError::FunctionNotFound(name.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_second_ties_round_up_with_the_original_zone() {
        let input = Float64Array::from(vec![
            Some(-0.0015),
            Some(-0.0005),
            Some(0.0005),
            Some(f64::NAN),
            None,
        ]);
        let out = evaluate(
            "__KAVEON_EPOCH_MS_America/Los_Angeles",
            &[Arc::new(input)],
            5,
        )
        .unwrap();
        assert_eq!(
            out.data_type(),
            &DataType::Timestamp(TimeUnit::Millisecond, Some("America/Los_Angeles".into()))
        );
        assert_eq!(
            out.as_primitive::<TimestampMillisecondType>()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(-1), Some(0), Some(1), Some(0), None]
        );
        assert_eq!(
            epoch_millis(-2_251_799_813_685.248).unwrap(),
            i64::MIN >> 12
        );
        for value in [2_251_799_813_685.248, f64::NEG_INFINITY, f64::INFINITY] {
            assert!(matches!(
                epoch_millis(value),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
    }

    #[test]
    fn epoch_decimal_nanos_round_exactly_and_reject_overflow() {
        let input = Decimal128Array::from(vec![
            Some(-15),
            Some(14),
            Some(10_000_000_000_000_000_005),
            None,
        ])
        .with_precision_and_scale(20, 1)
        .unwrap();
        let out = evaluate("__KAVEON_EPOCH_NS_+05:30", &[Arc::new(input)], 4).unwrap();
        assert_eq!(
            out.data_type(),
            &DataType::Timestamp(TimeUnit::Nanosecond, Some("+05:30".into()))
        );
        assert_eq!(
            out.as_primitive::<TimestampNanosecondType>()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(-2), Some(1), Some(1_000_000_000_000_000_001), None]
        );
        assert!(decimal_nanos(i128::from(i64::MAX) * 10 + 5, 1).is_err());
        assert!(matches!(
            evaluate(
                "__KAVEON_EPOCH_NS_UTC",
                &[Arc::new(Float64Array::from(vec![1.0]))],
                1
            ),
            Err(KaveonError::FunctionNotFound(_))
        ));
    }

    #[test]
    fn epoch_integer_nanos_and_current_zone_preserve_values() {
        let input = Int64Array::from(vec![Some(i64::MIN), None, Some(i64::MAX)]);
        let out = evaluate("__KAVEON_EPOCH_NS_UTC", &[Arc::new(input)], 3).unwrap();
        assert_eq!(
            out.as_primitive::<TimestampNanosecondType>()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(i64::MIN), None, Some(i64::MAX)]
        );
        let zones = evaluate("__KAVEON_CURRENT_ZONE_Asia/Kolkata", &[], 2).unwrap();
        assert_eq!(
            zones.as_string::<i32>().iter().collect::<Vec<_>>(),
            vec![Some("Asia/Kolkata"); 2]
        );
    }
}
