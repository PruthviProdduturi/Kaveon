use super::{binary_value, codec_bytes};
use arrow::array::{ArrayRef, BinaryBuilder, StringBuilder};
use arrow::datatypes::DataType;
use kaveon_core::{KaveonError, Result};
use std::sync::Arc;

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn encode(input: &[u8]) -> String {
    let width = input.len().div_ceil(5) * 8;
    let mut out = String::with_capacity(width);
    let mut bits = 0_u16;
    let mut available = 0;
    for &byte in input {
        bits = (bits << 8) | u16::from(byte);
        available += 8;
        while available >= 5 {
            available -= 5;
            out.push(char::from(ALPHABET[usize::from((bits >> available) & 31)]));
        }
    }
    if available != 0 {
        out.push(char::from(
            ALPHABET[usize::from((bits << (5 - available)) & 31)],
        ));
    }
    while out.len() < width {
        out.push('=');
    }
    out
}

fn decode(input: &[u8]) -> Result<Vec<u8>> {
    // Trino strips trailing padding and checks the UTF-16 length before
    // validating the alphabet. It also accepts nonzero unused trailing bits.
    let text = String::from_utf8_lossy(input);
    let text = text.trim_end_matches('=');
    let len = if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    };
    if matches!(len % 8, 1 | 3 | 6) {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Invalid input length {len}"
        )));
    }
    let mut out = Vec::with_capacity(len * 5 / 8);
    let mut bits = 0_u16;
    let mut available = 0;
    for ch in text.encode_utf16() {
        let value = match ch {
            65..=90 => ch - 65,
            50..=55 => ch - 50 + 26,
            _ => {
                let display = if (33..=126).contains(&ch) {
                    char::from(ch as u8).to_string()
                } else {
                    format!("0x{ch:x}")
                };
                return Err(KaveonError::InvalidFunctionArgument(format!(
                    "Unrecognized character: {display}"
                )));
            }
        };
        bits = (bits << 5) | value;
        available += 5;
        if available >= 8 {
            available -= 8;
            out.push((bits >> available) as u8);
        }
    }
    Ok(out)
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || {
        KaveonError::FunctionNotFound(format!(
            "{name}({})",
            args.iter()
                .map(|a| a.data_type().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };
    let [source] = args else {
        return Err(invalid());
    };
    let binary = matches!(
        source.data_type(),
        DataType::Binary
            | DataType::BinaryView
            | DataType::LargeBinary
            | DataType::FixedSizeBinary(_)
            | DataType::Null
    );
    let text = matches!(
        source.data_type(),
        DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8
    );
    if n > source.len() {
        return Err(KaveonError::Execution(format!(
            "{name} input is shorter than the batch"
        )));
    }
    let encoding = name.eq_ignore_ascii_case("TO_BASE32") && binary;
    if !(encoding || name.eq_ignore_ascii_case("FROM_BASE32") && (binary || text)) {
        return Err(invalid());
    }
    // Count padded groups before allocating. Views may repeat a large slice.
    let mut bytes = 0_u64;
    for row in 0..n {
        if let Some(input) = codec_bytes(source, row)? {
            let length = input.len() as u64;
            bytes = bytes.saturating_add(if encoding {
                length.div_ceil(5).saturating_mul(8)
            } else {
                length.saturating_mul(5) / 8
            });
        }
    }
    super::reserve_string_expansion(bytes, n)?;
    if encoding {
        let mut out = StringBuilder::with_capacity(n, bytes as usize);
        for row in 0..n {
            out.append_option(binary_value(source, row)?.map(encode));
        }
        Ok(Arc::new(out.finish()))
    } else {
        let mut out = BinaryBuilder::with_capacity(n, bytes as usize);
        for row in 0..n {
            out.append_option(codec_bytes(source, row)?.map(decode).transpose()?);
        }
        Ok(Arc::new(out.finish()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, AsArray, BinaryArray};

    #[test]
    fn base32_rfc4648_vectors_with_optional_padding() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "MY======"),
            ("fo", "MZXQ===="),
            ("foo", "MZXW6==="),
            ("foob", "MZXW6YQ="),
            ("fooba", "MZXW6YTB"),
            ("foobar", "MZXW6YTBOI======"),
        ] {
            assert_eq!(encode(plain.as_bytes()), encoded);
            assert_eq!(decode(encoded.as_bytes()).unwrap(), plain.as_bytes());
            assert_eq!(
                decode(encoded.trim_end_matches('=').as_bytes()).unwrap(),
                plain.as_bytes()
            );
        }
        assert_eq!(decode(b"MZ=").unwrap(), b"f");
        assert_eq!(decode(b"MY========").unwrap(), b"f");
        assert!(decode(b"====").unwrap().is_empty());
    }

    #[test]
    fn base32_checks_length_before_invalid_characters() {
        for (input, message) in [
            (&b"!=="[..], "Invalid input length 1"),
            (&b"MY!"[..], "Invalid input length 3"),
            (&b"MZXW6Y"[..], "Invalid input length 6"),
            (&b"my======"[..], "Unrecognized character: m"),
            (&b"M "[..], "Unrecognized character: 0x20"),
            (&b"M\xff"[..], "Unrecognized character: 0xfffd"),
            (&b"MY=M"[..], "Unrecognized character: ="),
            ("\u{1f600}".as_bytes(), "Unrecognized character: 0xd83d"),
        ] {
            assert!(
                matches!(decode(input), Err(KaveonError::InvalidFunctionArgument(msg)) if msg == message)
            );
        }
    }

    #[test]
    fn base32_accepts_binary_and_text_decoding_with_nulls() {
        let source: ArrayRef = Arc::new(BinaryArray::from(vec![Some(&b"\xff"[..]), None]));
        let text = evaluate("TO_BASE32", &[source], 2).unwrap();
        assert_eq!(text.as_string::<i32>().value(0), "74======");
        assert!(text.is_null(1));
        let bytes: ArrayRef = Arc::new(BinaryArray::from(vec![Some(&b"74"[..]), None]));
        for input in [bytes, text] {
            let out = evaluate("FROM_BASE32", &[input], 2).unwrap();
            assert_eq!(out.as_binary::<i32>().value(0), b"\xff");
            assert!(out.is_null(1));
        }
    }
}
