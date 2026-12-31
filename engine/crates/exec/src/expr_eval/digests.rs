//! SQL binary compatibility functions. Legacy algorithms are available for
//! existing data formats only. Delegate the primitives to established libraries.
use super::binary_value;
use arrow::{
    array::{Array, ArrayRef, BinaryBuilder},
    datatypes::DataType,
};
use hmac::{Hmac, Mac};
use kaveon_core::{KaveonError, Result};
use md5::{Digest, Md5};
use ring::{digest, hmac as ring_mac};
use std::sync::Arc;

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid =
        || KaveonError::FunctionNotFound(format!("No matching VARBINARY overload for {name}"));
    let keyed = name.starts_with("HMAC_");
    if args.len() != 1 + usize::from(keyed)
        || args.iter().any(|a| {
            !matches!(
                a.data_type(),
                DataType::Binary
                    | DataType::BinaryView
                    | DataType::LargeBinary
                    | DataType::FixedSizeBinary(_)
                    | DataType::Null
            )
        })
    {
        return Err(invalid());
    }
    if args.iter().any(|a| a.len() != n) {
        return Err(KaveonError::Execution(
            "Binary argument length mismatch".into(),
        ));
    }
    let algorithm = name.strip_prefix("HMAC_").unwrap_or(name);
    let (width, sha) = match algorithm {
        "MD5" => (16, None),
        "SHA1" => (
            20,
            Some((
                &digest::SHA1_FOR_LEGACY_USE_ONLY,
                ring_mac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            )),
        ),
        "SHA256" => (32, Some((&digest::SHA256, ring_mac::HMAC_SHA256))),
        "SHA512" => (64, Some((&digest::SHA512, ring_mac::HMAC_SHA512))),
        _ => return Err(invalid()),
    };
    let mut out = BinaryBuilder::with_capacity(n, n.saturating_mul(width));
    for i in 0..n {
        let Some(input) = binary_value(&args[0], i)? else {
            out.append_null();
            continue;
        };
        let key = if keyed {
            let Some(key) = binary_value(&args[1], i)? else {
                out.append_null();
                continue;
            };
            if key.is_empty() {
                return Err(KaveonError::InvalidFunctionArgument(
                    "HMAC key must not be empty".into(),
                ));
            }
            Some(key)
        } else {
            None
        };
        match (sha, key) {
            (Some((hash, _)), None) => out.append_value(digest::digest(hash, input)),
            (Some((_, mac)), Some(key)) => {
                let k = ring_mac::Key::new(mac, key);
                out.append_value(ring_mac::sign(&k, input))
            }
            (None, None) => out.append_value(Md5::digest(input)),
            (None, Some(key)) => {
                let mut mac = Hmac::<Md5>::new_from_slice(key)
                    .map_err(|_| KaveonError::InvalidFunctionArgument("Invalid HMAC key".into()))?;
                mac.update(input);
                out.append_value(mac.finalize().into_bytes())
            }
        }
    }
    Ok(Arc::new(out.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{AsArray, BinaryArray, BinaryViewArray, NullArray, StringArray};
    #[test]
    fn sliced_bytes_nulls_and_row_keys() {
        let input = Arc::new(BinaryViewArray::from(vec![
            Some(&b"skip"[..]),
            Some(b"abc"),
            None,
            Some(b"abc"),
        ])) as ArrayRef;
        let input = input.slice(1, 3);
        let keys = Arc::new(BinaryArray::from(vec![&b"a"[..], b"", b"b"])) as ArrayRef;
        for name in ["MD5", "SHA1", "SHA256", "SHA512"] {
            let plain = evaluate(name, std::slice::from_ref(&input), 3).unwrap();
            let bytes = plain.as_binary::<i32>();
            assert!(bytes.is_null(1));
            assert_eq!(bytes.value(0), bytes.value(2));
            let mac = evaluate(&format!("HMAC_{name}"), &[input.clone(), keys.clone()], 3).unwrap();
            let bytes = mac.as_binary::<i32>();
            assert!(bytes.is_null(1));
            assert_ne!(bytes.value(0), bytes.value(2));
        }
    }
    #[test]
    fn validate_before_row_iteration() {
        let text = Arc::new(StringArray::from(Vec::<&str>::new())) as ArrayRef;
        assert!(matches!(
            evaluate("SHA256", &[text], 0),
            Err(KaveonError::FunctionNotFound(_))
        ));
        assert_eq!(
            evaluate("SHA512", &[Arc::new(NullArray::new(2))], 2)
                .unwrap()
                .null_count(),
            2
        );
    }
}
