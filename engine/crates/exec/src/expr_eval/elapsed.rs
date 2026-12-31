//! Day-to-second operations use elapsed time, including across zone transitions.
use super::*;
use arrow::array::DurationMicrosecondArray;
use arrow::datatypes::DurationMicrosecondType;

fn as_micros(array: &ArrayRef) -> Result<ArrayRef> {
    let DataType::Timestamp(_, zone) = array.data_type() else {
        unreachable!()
    };
    let ty = DataType::Timestamp(TimeUnit::Microsecond, zone.clone());
    if array.data_type() == &ty {
        Ok(array.clone())
    } else {
        Ok(compute::cast(array, &ty)?)
    }
}

fn delta(a: i64, b: i64, zoned: bool) -> Result<i64> {
    let (a, b) = (i128::from(a), i128::from(b));
    // Zoned timestamps carry an epoch millisecond and a separate fractional
    // component. Round their signed fractional difference before combining.
    let ms = if zoned {
        let fraction = a.rem_euclid(1000) - b.rem_euclid(1000);
        a.div_euclid(1000) - b.div_euclid(1000) + (fraction + fraction.signum() * 500) / 1000
    } else {
        (a - b + 500).div_euclid(1000)
    };
    i64::try_from(ms * 1000)
        .map_err(|_| KaveonError::InvalidFunctionArgument("timestamp difference overflow".into()))
}

pub(super) fn difference(left: &ArrayRef, right: &ArrayRef, zoned: bool) -> Result<ArrayRef> {
    let a = as_micros(left)?;
    let b = as_micros(right)?;
    let values = a
        .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
        .iter()
        .zip(
            b.as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
                .iter(),
        )
        .map(|(a, b)| a.zip(b).map(|(x, y)| delta(x, y, zoned)).transpose())
        .collect::<Result<DurationMicrosecondArray>>()?;
    Ok(Arc::new(values))
}

pub(super) fn shift(timestamp: &ArrayRef, duration: &ArrayRef, subtract: bool) -> Result<ArrayRef> {
    let values = as_micros(timestamp)?;
    let DataType::Timestamp(_, zone) = timestamp.data_type() else {
        unreachable!()
    };
    let result = values
        .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
        .iter()
        .zip(duration.as_primitive::<DurationMicrosecondType>().iter())
        .map(|(t, d)| {
            t.zip(d)
                .map(|(time, offset)| {
                    let offset = offset / 1000 * 1000;
                    (if subtract {
                        time.checked_sub(offset)
                    } else {
                        time.checked_add(offset)
                    })
                    .ok_or_else(|| {
                        KaveonError::InvalidFunctionArgument("timestamp overflow".into())
                    })
                })
                .transpose()
        })
        .collect::<Result<TimestampMicrosecondArray>>()?;
    Ok(Arc::new(result.with_timezone_opt(zone.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn difference_respects_fractional_precision_and_sign() {
        assert_eq!(delta(0, 500, false).unwrap(), 0);
        assert_eq!(delta(0, 500, true).unwrap(), -1000);
        assert_eq!(delta(1000, 500, true).unwrap(), 0);
        assert_eq!(delta(-500, 0, true).unwrap(), 0);
        assert!(delta(i64::MIN, i64::MAX, false).is_err());
    }
}
