use super::text_value;
use arrow::array::{ArrayRef, Decimal128Array};
use arrow::datatypes::DataType;
use arrow::error::ArrowError;
use kaveon_core::{KaveonError, Result};
use std::sync::Arc;

fn digit(ch: char) -> Option<i128> {
    super::radix::ascii_digit(ch)?.to_digit(10).map(i128::from)
}

fn parse_size(raw: &str) -> Result<i128> {
    // Limit diagnostics as well as working memory for very long inputs.
    let preview = || &raw[..raw.floor_char_boundary(256)];
    let invalid =
        || KaveonError::InvalidFunctionArgument(format!("Invalid data size: '{}'", preview()));
    let overflow = || {
        ArrowError::ArithmeticOverflow(format!("Data size exceeds DECIMAL(38,0): {}", preview()))
    };
    let body = raw.strip_suffix('B').ok_or_else(invalid)?;
    let (number, factor) = match body
        .as_bytes()
        .last()
        .and_then(|last| b"kMGTPEZY".iter().position(|unit| unit == last))
    {
        Some(i) => (&body[..body.len() - 1], 1_i128 << (10 * (i + 1))),
        None => (body, 1),
    };
    let (whole, frac) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() && frac.is_empty() {
        return Err(invalid());
    }
    let mut integral = Some(0_i128);
    for ch in whole.chars() {
        let value = digit(ch).ok_or_else(invalid)?;
        integral = integral.and_then(|x| x.checked_mul(10)?.checked_add(value));
    }
    // Multiply the fractional digits from right to left, retaining only the
    // carry. This yields floor(fraction * factor) exactly for any input length.
    let mut carry = 0_i128;
    for ch in frac.chars().rev() {
        carry = (digit(ch).ok_or_else(invalid)? * factor + carry) / 10;
    }
    let bytes = integral
        .and_then(|x| x.checked_mul(factor)?.checked_add(carry))
        .ok_or_else(overflow)?;
    if bytes >= 10_i128.pow(38) {
        return Err(ArrowError::ArithmeticOverflow(format!(
            "Value out of range: '{}' ('{bytes}B')",
            preview()
        ))
        .into());
    }
    Ok(bytes)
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
    if !name.eq_ignore_ascii_case("PARSE_DATA_SIZE")
        && !name.eq_ignore_ascii_case("PARSE_PRESTO_DATA_SIZE")
    {
        return Err(invalid());
    }
    let [source] = args else {
        return Err(invalid());
    };
    if !matches!(
        source.data_type(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null
    ) {
        return Err(invalid());
    }
    if n > source.len() {
        return Err(KaveonError::Execution(format!(
            "{name} input is shorter than the batch"
        )));
    }
    let mut out = Decimal128Array::builder(n);
    for row in 0..n {
        if source.data_type() == &DataType::Null {
            out.append_null();
        } else {
            out.append_option(text_value(source, row)?.map(parse_size).transpose()?);
        }
    }
    Ok(Arc::new(out.finish().with_precision_and_scale(38, 0)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{AsArray, StringArray};
    use arrow::datatypes::Decimal128Type;

    #[test]
    fn sizes_return_exact_decimal_bytes_for_both_names() {
        let source: ArrayRef = Arc::new(StringArray::from(vec![
            Some("1.234kB"),
            Some(".5MB"),
            Some("1.999B"),
            Some("1.B"),
            None,
        ]));
        for name in ["PARSE_DATA_SIZE", "PARSE_PRESTO_DATA_SIZE"] {
            let out = evaluate(name, std::slice::from_ref(&source), 5).unwrap();
            assert_eq!(out.data_type(), &DataType::Decimal128(38, 0));
            assert_eq!(
                out.as_primitive::<Decimal128Type>()
                    .iter()
                    .collect::<Vec<_>>(),
                vec![Some(1263), Some(524288), Some(1), Some(1), None]
            );
        }
    }

    #[test]
    fn sizes_scale_binary_units_without_floating_point_or_large_powers() {
        for (i, suffix) in ["B", "kB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"]
            .iter()
            .enumerate()
        {
            assert_eq!(
                parse_size(&format!("1{suffix}")).unwrap(),
                1_i128 << (10 * i)
            );
        }
        assert_eq!(parse_size("\u{0661}MB").unwrap(), 1 << 20);
        assert_eq!(
            parse_size(&format!(".{}YB", "9".repeat(10_000))).unwrap(),
            (1_i128 << 80) - 1
        );
        assert_eq!(
            parse_size(&format!("{}.9B", "9".repeat(38))).unwrap(),
            10_i128.pow(38) - 1
        );
    }

    #[test]
    fn sizes_distinguish_invalid_syntax_from_decimal_overflow() {
        for raw in [
            "", "B", ".B", "1.2.3B", " 1B", "1 kB", "1KB", "1KiB", "1kb", "-1B", "+2B", "1e3B",
        ] {
            assert!(
                matches!(
                    parse_size(raw),
                    Err(KaveonError::InvalidFunctionArgument(_))
                ),
                "{raw}"
            );
        }
        assert!(matches!(
            parse_size("100000000000000YB"),
            Err(KaveonError::Arrow(ArrowError::ArithmeticOverflow(_)))
        ));
        assert!(matches!(
            parse_size("1000000000000000YB"),
            Err(KaveonError::Arrow(ArrowError::ArithmeticOverflow(_)))
        ));
    }
}
