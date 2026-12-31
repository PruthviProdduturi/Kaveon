//! Object identifiers are twelve bytes in network order. The first four
//! bytes hold epoch seconds, interpreted as signed by the SQL timestamp API.
use super::*;
use std::sync::{
    OnceLock,
    atomic::{AtomicU32, Ordering},
};

fn generate() -> [u8; 12] {
    // One process-wide random prefix and a wrapping 24-bit sequence.
    static STATE: OnceLock<([u8; 5], AtomicU32)> = OnceLock::new();
    let (prefix, counter) = STATE.get_or_init(|| (rand::random(), AtomicU32::new(rand::random())));
    let mut id = [0; 12];
    id[..4].copy_from_slice(&(chrono::Utc::now().timestamp() as i32).to_be_bytes());
    id[4..9].copy_from_slice(prefix);
    id[9..].copy_from_slice(&counter.fetch_add(1, Ordering::Relaxed).to_be_bytes()[1..]);
    id
}

fn parse(text: &str) -> Result<[u8; 12]> {
    let invalid =
        || KaveonError::InvalidFunctionArgument("ObjectId requires 24 hexadecimal digits".into());
    let mut digits = text.bytes().filter(|b| *b != b' ');
    let mut id = [0; 12];
    for byte in &mut id {
        for _ in 0..2 {
            let digit = char::from(digits.next().ok_or_else(invalid)?)
                .to_digit(16)
                .ok_or_else(invalid)?;
            *byte = (*byte << 4) | digit as u8;
        }
    }
    if digits.next().is_some() {
        return Err(invalid());
    }
    Ok(id)
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    if name == "UUID" && args.is_empty() {
        return Ok(Arc::new(StringArray::from_iter_values(
            (0..rows).map(|_| uuid::Uuid::new_v4().to_string()),
        )));
    }
    let mut ids = BinaryBuilder::with_capacity(rows, rows.saturating_mul(12));
    match (name, args) {
        ("OBJECTID", []) => {
            for _ in 0..rows {
                ids.append_value(generate());
            }
        }
        ("OBJECTID", [a])
            if matches!(
                a.data_type(),
                DataType::Null | DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
            ) =>
        {
            for row in 0..rows {
                if a.data_type() == &DataType::Null || a.is_null(row) {
                    ids.append_null();
                } else {
                    ids.append_option(text_value(a, row)?.map(parse).transpose()?);
                }
            }
        }
        ("TIMESTAMP_OBJECTID", [a])
            if matches!(a.data_type(), DataType::Timestamp(..) | DataType::Null) =>
        {
            let secs = compute::cast(a, &DataType::Timestamp(TimeUnit::Microsecond, None))?;
            for value in secs
                .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
                .iter()
            {
                if value.is_some_and(|v| v % 1_000_000 != 0) {
                    return Err(invalid());
                }
                ids.append_option(value.map(|v| {
                    let mut id = [0; 12];
                    id[..4].copy_from_slice(&((v / 1_000_000) as i32).to_be_bytes());
                    id
                }));
            }
        }
        ("OBJECTID_TIMESTAMP" | "KAVEON_OBJECTID_TEXT", [a])
            if matches!(a.data_type(), DataType::Binary | DataType::Null) =>
        {
            let bytes = |row| -> Result<Option<&[u8]>> {
                if a.data_type() == &DataType::Null || a.is_null(row) {
                    return Ok(None);
                }
                let id = binary_value(a, row)?
                    .filter(|id| id.len() == 12)
                    .ok_or_else(invalid)?;
                Ok(Some(id))
            };
            if name == "KAVEON_OBJECTID_TEXT" {
                use std::fmt::Write;
                let mut strings = arrow::array::StringBuilder::new();
                for row in 0..rows {
                    if let Some(id) = bytes(row)? {
                        for b in id {
                            write!(strings, "{b:02x}").expect("string builder");
                        }
                        strings.append_value("");
                    } else {
                        strings.append_null();
                    }
                }
                return Ok(Arc::new(strings.finish()));
            }
            let mut times = arrow::array::TimestampMillisecondBuilder::with_capacity(rows);
            for row in 0..rows {
                times.append_option(
                    bytes(row)?
                        .map(|b| i64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]])) * 1000),
                );
            }
            return Ok(Arc::new(times.finish().with_timezone("UTC")));
        }
        _ => return Err(invalid()),
    }
    Ok(Arc::new(ids.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_hex_length_and_validity() {
        assert_eq!(
            parse("00000000 00000000 00aaFF01").unwrap()[9..],
            [170, 255, 1]
        );
        for text in [
            "",
            "abcdef",
            "1234567890abcdef123456789",
            "1234567890abcdef1234567z",
            "1234567890abcdef1234567é",
        ] {
            assert!(matches!(
                parse(text),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
    }

    #[test]
    fn identifier_epoch_is_signed_and_null_propagates() {
        let strings: ArrayRef = Arc::new(StringArray::from(vec![
            Some("ffffffff0000000000000000"),
            None,
            Some("800000000000000000000000"),
        ]));
        let ids = evaluate("OBJECTID", &[strings], 3).unwrap();
        let times = evaluate("OBJECTID_TIMESTAMP", std::slice::from_ref(&ids), 3).unwrap();
        let values = times
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .unwrap();
        assert_eq!(
            values.iter().collect::<Vec<_>>(),
            vec![Some(-1000), None, Some(-2147483648000)]
        );
        let roundtrip = evaluate("TIMESTAMP_OBJECTID", &[times], 3).unwrap();
        assert_eq!(ids.to_data(), roundtrip.to_data());
    }
}
