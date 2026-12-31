use super::{binary_value, is_integer, text_value};
use arrow::array::{Array, ArrayRef, AsArray, StringBuilder};
use arrow::datatypes::{DataType, Int64Type};
use kaveon_core::{KaveonError, Result};
use std::sync::Arc;

// Trino groups a malformed lead byte with its continuation bytes, even for
// overlong encodings, surrogates and obsolete five- or six-byte sequences.
fn repair(mut bytes: &[u8], replacement: Option<char>, out: &mut String) {
    out.clear();
    while !bytes.is_empty() {
        match std::str::from_utf8(bytes) {
            Ok(tail) => {
                out.push_str(tail);
                break;
            }
            Err(error) => {
                let (prefix, bad) = bytes.split_at(error.valid_up_to());
                out.push_str(std::str::from_utf8(prefix).expect("validated UTF-8 prefix"));
                if let Some(ch) = replacement {
                    out.push(ch);
                }
                let width = match bad[0].leading_ones() {
                    n @ 2..=6 => n as usize,
                    _ => 1,
                };
                let count = bad[1..]
                    .iter()
                    .take(width - 1)
                    .take_while(|&&b| b & 0xc0 == 0x80)
                    .count();
                bytes = &bad[1 + count..];
            }
        }
    }
}

pub(crate) fn from_utf8(args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    if !(1..=2).contains(&args.len()) {
        return Err(KaveonError::Execution(
            "FROM_UTF8 requires one or two arguments".into(),
        ));
    }
    if args.iter().any(|arg| arg.data_type() == &DataType::Null) {
        return Ok(arrow::array::new_null_array(&DataType::Utf8, n));
    }
    let codes = args
        .get(1)
        .filter(|arg| is_integer(arg.data_type()))
        .map(|arg| arrow::compute::cast(arg, &DataType::Int64))
        .transpose()?;
    let mut result = StringBuilder::with_capacity(n, 0);
    let mut buffer = String::new();
    for row in 0..n {
        let Some(bytes) = binary_value(&args[0], row)? else {
            result.append_null();
            continue;
        };
        let replacement = match (args.get(1), codes.as_ref()) {
            (None, _) => Some(char::REPLACEMENT_CHARACTER),
            (Some(arg), _) if arg.is_null(row) => {
                result.append_null();
                continue;
            }
            (Some(_), Some(codes)) => {
                let values = codes.as_primitive::<Int64Type>();
                let code = values.value(row);
                // Reject invalid Unicode scalars without narrowing or wrapping a BIGINT.
                Some(
                    u32::try_from(code)
                        .ok()
                        .and_then(char::from_u32)
                        .filter(|_| !values.is_null(row))
                        .ok_or_else(|| {
                            KaveonError::InvalidFunctionArgument(
                                "Invalid replacement character".into(),
                            )
                        })?,
                )
            }
            (Some(arg), None) => {
                let mut chars = text_value(arg, row)?.unwrap_or_default().chars();
                let ch = chars.next();
                if chars.next().is_some() {
                    return Err(KaveonError::InvalidFunctionArgument(
                        "Replacement character string must empty or a single character".into(),
                    ));
                }
                ch
            }
        };
        match std::str::from_utf8(bytes) {
            Ok(text) => result.append_value(text),
            Err(_) => {
                repair(bytes, replacement, &mut buffer);
                result.append_value(&buffer);
            }
        }
    }
    Ok(Arc::new(result.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{BinaryArray, Int32Array, StringArray};

    fn binary(values: Vec<Option<&[u8]>>) -> ArrayRef {
        Arc::new(BinaryArray::from(values))
    }

    #[test]
    fn malformed_sequences_follow_trino_boundaries() {
        let bytes = binary(vec![
            Some(b"a\xc0\x80\xed\xa0\x80b"),
            Some(b"\xe1\xbfA\x80\xfe"),
            Some(b"\xf8\x80\x80\x80\x80\xfd\x80\x80\x80\x80\x80"),
            Some(b"\xf0\x9f"),
            None,
        ]);
        let output = from_utf8(&[bytes], 5).unwrap();
        let expected = StringArray::from(vec![
            Some("a\u{fffd}\u{fffd}b"),
            Some("\u{fffd}A\u{fffd}\u{fffd}"),
            Some("\u{fffd}\u{fffd}"),
            Some("\u{fffd}"),
            None,
        ]);
        assert_eq!(output.as_string::<i32>(), &expected);
    }

    #[test]
    fn replacement_is_a_scalar_empty_or_null() {
        let input = binary(vec![Some(b"x\xff"), Some(b"a\xffb"), Some(b"c"), None]);
        let text = Arc::new(StringArray::from(vec![
            Some("\u{1f600}"),
            Some(""),
            None,
            Some("ab"),
        ]));
        let output = from_utf8(&[input.clone(), text], 4).unwrap();
        assert_eq!(
            output.as_string::<i32>(),
            &StringArray::from(vec![Some("x\u{1f600}"), Some("ab"), None, None])
        );
        let codes = Arc::new(Int32Array::from(vec![
            Some(65),
            Some(0),
            None,
            Some(0xd800),
        ]));
        let output = from_utf8(&[input, codes], 4).unwrap();
        assert_eq!(
            output.as_string::<i32>(),
            &StringArray::from(vec![Some("xA"), Some("a\0b"), None, None])
        );
    }

    #[test]
    fn validates_replacements_even_with_clean_input() {
        let bad: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec!["ab"])),
            Arc::new(Int32Array::from(vec![-1])),
            Arc::new(Int32Array::from(vec![0xd800])),
            Arc::new(Int32Array::from(vec![0x110000])),
        ];
        for arg in bad {
            assert!(matches!(
                from_utf8(&[binary(vec![Some(b"ok")]), arg], 1),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
    }
}
