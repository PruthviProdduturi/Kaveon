use super::*;
use arrow::datatypes::i256;
use arrow::error::ArrowError;

fn decimal_operand(input: &ArrayRef, peer: &ArrayRef) -> Result<ArrayRef> {
    match input.data_type() {
        DataType::Decimal128(..) => Ok(input.clone()),
        DataType::Null if matches!(peer.data_type(), DataType::Decimal128(..)) => {
            Ok(arrow::array::new_null_array(peer.data_type(), input.len()))
        }
        _ => integer_as_decimal(input)?.ok_or_else(|| {
            KaveonError::FunctionNotFound(format!(
                "MOD({}, {})",
                input.data_type(),
                peer.data_type()
            ))
        }),
    }
}

fn decimal_mod(left: &ArrayRef, right: &ArrayRef) -> Result<ArrayRef> {
    let a = decimal_operand(left, right)?;
    let b = decimal_operand(right, left)?;
    let a = a.as_primitive::<Decimal128Type>();
    let b = b.as_primitive::<Decimal128Type>();
    let scale = a.scale().max(b.scale());
    let precision =
        scale as u8 + (a.precision() - a.scale() as u8).min(b.precision() - b.scale() as u8);
    let fa = 10_i128.pow((scale - a.scale()) as u32);
    let fb = 10_i128.pow((scale - b.scale()) as u32);
    let overflow = || ArrowError::ArithmeticOverflow("decimal modulo overflow".into());
    let mut out = Decimal128Builder::with_capacity(a.len());
    for (x, y) in a.iter().zip(b.iter()) {
        let (Some(x), Some(y)) = (x, y) else {
            out.append_null();
            continue;
        };
        if y == 0 {
            return Err(ArrowError::DivideByZero.into());
        }
        let remainder = if let (Some(num), Some(den)) = (x.checked_mul(fa), y.checked_mul(fb)) {
            num.checked_rem(den).ok_or_else(overflow)?
        } else {
            // Align up to 76 digits before taking the remainder. Trino's
            // decimal division limits the quotient magnitude to 128 bits.
            let num = i256::from_i128(x) * i256::from_i128(fa);
            let den = i256::from_i128(y) * i256::from_i128(fb);
            let quotient = num / den;
            let limit = i256::from_i128(1) << 128_u8;
            if quotient >= limit || quotient <= -limit {
                return Err(overflow().into());
            }
            (num % den).to_i128().ok_or_else(overflow)?
        };
        out.append_value(remainder);
    }
    Ok(Arc::new(
        out.finish().with_precision_and_scale(precision, scale)?,
    ))
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || {
        KaveonError::FunctionNotFound(format!(
            "{name}({})",
            args.iter()
                .map(|arg| arg.data_type().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };
    if args.iter().any(|arg| arg.len() != n) {
        return Err(KaveonError::Execution(format!(
            "{name} input length differs from batch"
        )));
    }
    if args.iter().any(|arg| matches!(arg.data_type(), DataType::Decimal128(p, s) if *s < 0 || *s as u8 > *p || *p > 38)) {
        return Err(invalid());
    }
    let name = name.to_ascii_uppercase();
    if name == "MOD"
        && let [left, right] = args
    {
        return decimal_mod(left, right);
    }
    let Some(source) = args
        .first()
        .filter(|arg| matches!(arg.data_type(), DataType::Decimal128(..)))
    else {
        return Err(invalid());
    };
    match (name.as_str(), args) {
        ("SIGN", [_]) => {
            let input = source.as_primitive::<Decimal128Type>();
            let out = input
                .unary::<_, Decimal128Type>(i128::signum)
                .with_precision_and_scale(1, 0)?;
            Ok(Arc::new(out))
        }
        ("ABS" | "CEIL" | "CEILING" | "FLOOR" | "ROUND" | "TRUNCATE" | "TRUNC", [_]) => {
            decimal_math(&name, source, None)
        }
        ("ROUND" | "TRUNCATE" | "TRUNC", [_, places])
            if matches!(
                places.data_type(),
                DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Null
            ) =>
        {
            decimal_math(&name, source, Some(places))
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimals(p: u8, s: i8, values: Vec<Option<i128>>) -> ArrayRef {
        Arc::new(
            Decimal128Array::from(values)
                .with_precision_and_scale(p, s)
                .unwrap(),
        )
    }

    #[test]
    fn decimal_unary_types_preserve_precision_and_nulls() {
        let input = decimals(5, 2, vec![Some(-12350), Some(0), None]);
        for (op, p, s, first) in [
            ("ABS", 5, 2, 12350),
            ("CEIL", 4, 0, -123),
            ("CEILING", 4, 0, -123),
            ("FLOOR", 4, 0, -124),
            ("ROUND", 4, 0, -124),
            ("SIGN", 1, 0, -1),
            ("TRUNC", 3, 0, -123),
            ("TRUNCATE", 3, 0, -123),
        ] {
            let out = evaluate(op, std::slice::from_ref(&input), 3).unwrap();
            assert_eq!(out.data_type(), &DataType::Decimal128(p, s));
            assert_eq!(
                out.as_primitive::<Decimal128Type>()
                    .iter()
                    .collect::<Vec<_>>(),
                vec![Some(first), Some(0), None],
                "{op}"
            );
        }
    }

    #[test]
    fn decimal_places_retain_scale_and_round_ties_away_from_zero() {
        let input = decimals(5, 2, vec![Some(-12345), Some(99999), Some(12345)]);
        let places: ArrayRef = Arc::new(Int32Array::from(vec![Some(1), Some(-2), None]));
        let args = [input, places];
        for (op, p, values) in [
            ("ROUND", 6, vec![Some(-12350), Some(100000), None]),
            ("TRUNCATE", 5, vec![Some(-12340), Some(90000), None]),
        ] {
            let out = evaluate(op, &args, 3).unwrap();
            assert_eq!(out.data_type(), &DataType::Decimal128(p, 2));
            assert_eq!(
                out.as_primitive::<Decimal128Type>()
                    .iter()
                    .collect::<Vec<_>>(),
                values
            );
        }
        let max = decimals(38, 38, vec![Some(10_i128.pow(38) - 1)]);
        let out = evaluate("CEIL", std::slice::from_ref(&max), 1).unwrap();
        assert_eq!(out.as_primitive::<Decimal128Type>().value(0), 1);
        assert!(matches!(
            evaluate("ROUND", &[max, Arc::new(Int32Array::from(vec![0]))], 1),
            Err(KaveonError::Arrow(ArrowError::ArithmeticOverflow(_)))
        ));
    }

    #[test]
    fn decimal_mod_checks_quotient_and_null_operands() {
        let a = decimals(1, 0, vec![Some(4)]);
        let b = decimals(38, 38, vec![Some(1)]);
        assert!(matches!(
            evaluate("MOD", &[a.clone(), b], 1),
            Err(KaveonError::Arrow(ArrowError::ArithmeticOverflow(_)))
        ));
        let out = evaluate("MOD", &[a, Arc::new(arrow::array::NullArray::new(1))], 1).unwrap();
        assert_eq!(out.data_type(), &DataType::Decimal128(1, 0));
        assert!(out.is_null(0));
    }

    #[test]
    fn decimal_mod_aligns_scales_before_remainder_and_checks_zero() {
        let a = decimals(5, 1, vec![Some(-12), Some(12), None]);
        let b = decimals(2, 2, vec![Some(9), Some(-9), Some(0)]);
        let out = evaluate("MOD", &[a, b], 3).unwrap();
        assert_eq!(out.data_type(), &DataType::Decimal128(2, 2));
        assert_eq!(
            out.as_primitive::<Decimal128Type>()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(-3), Some(3), None]
        );
        let a = decimals(1, 0, vec![Some(2)]);
        let b = decimals(38, 38, vec![Some(3)]);
        let out = evaluate("MOD", &[a.clone(), b], 1).unwrap();
        assert_eq!(out.as_primitive::<Decimal128Type>().value(0), 2);
        assert!(matches!(
            evaluate("MOD", &[a, Arc::new(Int32Array::from(vec![0]))], 1),
            Err(KaveonError::Arrow(ArrowError::DivideByZero))
        ));
    }
}
