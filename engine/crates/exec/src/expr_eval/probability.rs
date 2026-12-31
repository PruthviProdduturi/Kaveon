//! Arrow evaluation for distribution and interval functions.
use super::{distributions, normal, numeric_values_f64};
use arrow::{
    array::{Array, ArrayRef, AsArray, Float64Builder},
    compute,
    datatypes::{DataType, Float64Type, Int64Type},
};
use kaveon_core::{KaveonError, Result};
use std::sync::Arc;

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    let wilson = matches!(name, "WILSON_INTERVAL_LOWER" | "WILSON_INTERVAL_UPPER");
    let arity = if matches!(name, "T_CDF" | "T_PDF") {
        2
    } else {
        3
    };
    if args.len() != arity {
        return Err(invalid());
    }
    if args.iter().any(|v| v.len() != n) {
        return Err(KaveonError::Execution(
            "Distribution argument length mismatch".into(),
        ));
    }
    let mut output = Float64Builder::with_capacity(n);
    if wilson {
        // Validate counts as integers. Adjacent BIGINTs can round to the same double.
        let count = |a: &ArrayRef| -> Result<ArrayRef> {
            if !matches!(
                a.data_type(),
                DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Null
            ) {
                return Err(invalid());
            }
            Ok(compute::cast(a, &DataType::Int64)?)
        };
        let successes = count(&args[0])?;
        let trials = count(&args[1])?;
        let z = numeric_values_f64(&args[2])?;
        let successes = successes.as_primitive::<Int64Type>();
        let trials = trials.as_primitive::<Int64Type>();
        let z = z.as_primitive::<Float64Type>();
        for row in 0..n {
            if successes.is_null(row) || trials.is_null(row) || z.is_null(row) {
                output.append_null();
                continue;
            }
            let (a, b) = (successes.value(row), trials.value(row));
            if a > b {
                return Err(KaveonError::InvalidFunctionArgument(
                    "Successes cannot exceed trials".into(),
                ));
            }
            output.append_value(normal::evaluate(name, a as f64, b as f64, z.value(row))?);
        }
    } else {
        let arrays = args
            .iter()
            .map(numeric_values_f64)
            .collect::<Result<Vec<_>>>()?;
        let a = arrays[0].as_primitive::<Float64Type>();
        let b = arrays[1].as_primitive::<Float64Type>();
        let c = arrays.get(2).map(|v| v.as_primitive::<Float64Type>());
        let function = if matches!(name, "NORMAL_CDF" | "INVERSE_NORMAL_CDF") {
            normal::evaluate
        } else {
            distributions::evaluate
        };
        for row in 0..n {
            if a.is_null(row) || b.is_null(row) || c.is_some_and(|c| c.is_null(row)) {
                output.append_null();
                continue;
            }
            output.append_value(function(
                name,
                a.value(row),
                b.value(row),
                c.map_or(0., |v| v.value(row)),
            )?);
        }
    }
    Ok(Arc::new(output.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Float64Array, Int64Array, NullArray};
    #[test]
    fn wilson_rejects_invalid_counts_above_double_precision() {
        let args: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from(vec![i64::MAX])),
            Arc::new(Int64Array::from(vec![i64::MAX - 1])),
            Arc::new(Float64Array::from(vec![1.96])),
        ];
        assert!(matches!(
            evaluate("WILSON_INTERVAL_UPPER", &args, 1),
            Err(KaveonError::InvalidFunctionArgument(_))
        ));
    }
    #[test]
    fn skip_nulls_before_domain_validation() {
        let missing = Arc::new(NullArray::new(2)) as ArrayRef;
        let neg = Arc::new(Int64Array::from(vec![-1, -1])) as ArrayRef;
        for name in ["NORMAL_CDF", "BETA_CDF", "WILSON_INTERVAL_LOWER"] {
            let output = evaluate(name, &[missing.clone(), neg.clone(), neg.clone()], 2).unwrap();
            assert_eq!(output.null_count(), 2);
            assert_eq!(output.data_type(), &DataType::Float64);
        }
    }
}
