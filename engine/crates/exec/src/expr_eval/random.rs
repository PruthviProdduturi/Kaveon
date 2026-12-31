use super::*;
use rand::Rng;

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    if args.len() > 2
        || args
            .iter()
            .any(|arg| !arg.data_type().is_signed_integer() && arg.data_type() != &DataType::Null)
    {
        let types = args
            .iter()
            .map(|arg| arg.data_type().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(KaveonError::FunctionNotFound(format!("{name}({types})")));
    }
    let mut rng = rand::thread_rng();
    let Some((stop, start)) = args.split_last() else {
        return Ok(Arc::new(Float64Array::from_iter_values(
            (0..n).map(|_| rng.r#gen::<f64>()),
        )));
    };
    // Unknown arguments resolve to the narrowest matching signed overload.
    let ty = args
        .iter()
        .map(|arg| arg.data_type())
        .filter(|ty| ty.is_signed_integer())
        .max_by_key(|ty| ty.primitive_width())
        .unwrap_or(&DataType::Int8);
    if args.iter().any(|arg| arg.data_type() == &DataType::Null) {
        return Ok(arrow::array::new_null_array(ty, n));
    }
    if args.iter().any(|arg| arg.len() != n) {
        return Err(KaveonError::Execution(format!(
            "{name} input length differs from batch"
        )));
    }
    let stop = compute::cast(stop, &DataType::Int64)?;
    let stop = stop.as_primitive::<Int64Type>();
    let start = start
        .first()
        .map(|arg| compute::cast(arg, &DataType::Int64))
        .transpose()?;
    let start = start.as_ref().map(|arg| arg.as_primitive::<Int64Type>());
    let mut result = Int64Builder::with_capacity(n);
    for row in 0..n {
        if stop.is_null(row) || start.is_some_and(|values| values.is_null(row)) {
            result.append_null();
            continue;
        }
        let low = start.map_or(0, |values| values.value(row));
        let high = stop.value(row);
        if low >= high {
            let message = if start.is_some() {
                "start value must be less than stop value"
            } else {
                "bound must be positive"
            };
            return Err(KaveonError::InvalidFunctionArgument(message.into()));
        }
        // Sample directly from the half-open range. Computing high - low in
        // signed arithmetic would overflow for bounds spanning most of BIGINT.
        result.append_value(rng.gen_range(low..high));
    }
    Ok(compute::cast(&result.finish(), ty)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_produce_unit_interval_doubles_and_empty_batches() {
        for name in ["RAND", "RANDOM"] {
            let out = evaluate(name, &[], 128).unwrap();
            assert_eq!(out.data_type(), &DataType::Float64);
            assert_eq!(out.null_count(), 0);
            assert!(
                out.as_primitive::<Float64Type>()
                    .values()
                    .iter()
                    .all(|x| (0.0..1.0).contains(x))
            );
            assert!(evaluate(name, &[], 0).unwrap().is_empty());
        }
    }

    #[test]
    fn integer_overloads_widen_bounds_and_propagate_nulls() {
        let tiny: ArrayRef = Arc::new(Int8Array::from(vec![Some(1), None]));
        let out = evaluate("RAND", std::slice::from_ref(&tiny), 2).unwrap();
        assert_eq!(
            out.as_primitive::<Int8Type>().iter().collect::<Vec<_>>(),
            vec![Some(0), None]
        );
        let small: ArrayRef = Arc::new(Int16Array::from(vec![2, -1]));
        let out = evaluate("RANDOM", &[tiny, small], 2).unwrap();
        assert_eq!(
            out.as_primitive::<Int16Type>().iter().collect::<Vec<_>>(),
            vec![Some(1), None]
        );
        let null: ArrayRef = Arc::new(arrow::array::NullArray::new(2));
        let out = evaluate("RAND", std::slice::from_ref(&null), 2).unwrap();
        assert_eq!(out.data_type(), &DataType::Int8);
        assert_eq!(out.null_count(), 2);
        let out = evaluate("RAND", &[Arc::new(Int32Array::from(vec![0, 1])), null], 2).unwrap();
        assert_eq!(out.data_type(), &DataType::Int32);
        assert_eq!(out.null_count(), 2);
    }

    #[test]
    fn ranges_include_the_lower_bound_and_exclude_the_upper_bound_at_extremes() {
        let low: ArrayRef = Arc::new(Int64Array::from(vec![i64::MIN, i64::MAX - 1, i64::MIN]));
        let high: ArrayRef = Arc::new(Int64Array::from(vec![i64::MIN + 1, i64::MAX, i64::MAX]));
        let out = evaluate("RANDOM", &[low, high], 3).unwrap();
        let values = out.as_primitive::<Int64Type>();
        assert_eq!(values.value(0), i64::MIN);
        assert_eq!(values.value(1), i64::MAX - 1);
        assert!(values.value(2) < i64::MAX);
    }

    #[test]
    fn invalid_bounds_and_signatures_are_distinct_errors() {
        let zero: ArrayRef = Arc::new(Int32Array::from(vec![0]));
        assert!(matches!(evaluate("RAND", std::slice::from_ref(&zero), 1),
            Err(KaveonError::InvalidFunctionArgument(msg)) if msg == "bound must be positive"));
        assert!(matches!(evaluate("RANDOM", &[zero.clone(),zero], 1),
            Err(KaveonError::InvalidFunctionArgument(msg)) if msg == "start value must be less than stop value"));
        assert!(matches!(
            evaluate("RAND", &[Arc::new(Float64Array::from(vec![1.0]))], 1),
            Err(KaveonError::FunctionNotFound(_))
        ));
    }
}
