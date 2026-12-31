//! Trino-compatible HyperLogLog wire sketch support.
//!
//! Trino's `HyperLogLog` value is Airlift's serialized HLL v2 format. Keep
//! this representation separate from [`crate::sketch::HllSketch`], which is
//! Kaveon's statistics sketch with different hashing and encoding.

use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{DataType, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type};
use std::collections::BTreeMap;

const INDEX_BITS: u8 = 12;
const EXTENDED_INDEX_BITS: u32 = 26;
const SPARSE_V2_TAG: u8 = 2;
const DENSE_V2_TAG: u8 = 3;
const DENSE_REGISTER_COUNT: usize = 1 << INDEX_BITS;
const DENSE_ENTRY_THRESHOLD: usize = 512;

/// Airlift HLL used by Trino's `APPROX_SET` result type.
///
/// The SQL aggregate layer can fold supported Trino scalar values into this
/// state and return [`Self::serialize`] as the opaque `HyperLogLog` value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrinoHyperLogLog {
    /// Sparse HLL entries keyed by the 26-bit extended bucket index.
    entries: BTreeMap<u32, u8>,
    dense: Option<DenseHll>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DenseHll {
    baseline: u8,
    deltas: Vec<u8>,
    overflows: BTreeMap<u16, u8>,
}

impl Default for DenseHll {
    fn default() -> Self {
        Self {
            baseline: 0,
            deltas: vec![0; DENSE_REGISTER_COUNT / 2],
            overflows: BTreeMap::new(),
        }
    }
}

impl DenseHll {
    fn value(&self, bucket: usize) -> u8 {
        let shift = if bucket.is_multiple_of(2) { 4 } else { 0 };
        let delta = (self.deltas[bucket / 2] >> shift) & 0x0f;
        self.baseline
            + delta
            + if delta == 15 {
                self.overflows.get(&(bucket as u16)).copied().unwrap_or(0)
            } else {
                0
            }
    }

    fn insert(&mut self, bucket: usize, value: u8) {
        if value <= self.value(bucket) {
            return;
        }
        let shift = if bucket.is_multiple_of(2) { 4 } else { 0 };
        let mut delta = value.saturating_sub(self.baseline);
        if delta > 15 {
            self.overflows.insert(bucket as u16, delta - 15);
            delta = 15;
        } else {
            self.overflows.remove(&(bucket as u16));
        }
        self.deltas[bucket / 2] =
            (self.deltas[bucket / 2] & !(0x0f << shift)) | ((delta & 0x0f) << shift);
    }

    fn from_sparse(entries: &BTreeMap<u32, u8>) -> Self {
        let mut dense = Self::default();
        let bits = EXTENDED_INDEX_BITS - u32::from(INDEX_BITS);
        for (&extended_bucket, &sparse_rank) in entries {
            let bucket = (extended_bucket >> bits) as usize;
            let encoded = (extended_bucket << 6) | u32::from(sparse_rank);
            let zeros = (encoded << INDEX_BITS).leading_zeros();
            let zeros = if zeros >= bits {
                bits + u32::from(sparse_rank)
            } else {
                zeros
            };
            dense.insert(bucket, (zeros + 1) as u8);
        }
        dense
    }

    fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2053 + self.overflows.len() * 3);
        out.extend([DENSE_V2_TAG, INDEX_BITS, self.baseline]);
        out.extend_from_slice(&self.deltas);
        out.extend_from_slice(&(self.overflows.len() as u16).to_le_bytes());
        for bucket in self.overflows.keys() {
            out.extend_from_slice(&bucket.to_le_bytes());
        }
        out.extend(self.overflows.values().copied());
        out
    }

    fn merge(&mut self, other: &Self) {
        for bucket in 0..DENSE_REGISTER_COUNT {
            self.insert(bucket, other.value(bucket));
        }
    }
}

impl TrinoHyperLogLog {
    pub fn is_empty(&self) -> bool {
        self.dense.is_none() && self.entries.is_empty()
    }

    /// Sparse sketches count occupied extended buckets. Dense sketches
    /// switch from linear counting to the harmonic register estimate.
    pub fn cardinality(&self) -> i64 {
        let linear = |buckets: f64, empty: f64| (buckets * (buckets / empty).ln()).round() as i64;
        let Some(dense) = &self.dense else {
            let buckets = (1u64 << EXTENDED_INDEX_BITS) as f64;
            return linear(buckets, buckets - self.entries.len() as f64);
        };
        let values: [u8; DENSE_REGISTER_COUNT] = std::array::from_fn(|i| dense.value(i));
        crate::sketch::estimate_dense(INDEX_BITS, &values) as i64
    }

    /// Add a Trino BIGINT value. Airlift hashes the typed 64-bit value with
    /// Murmur3-128's 64-bit result, treating the value as little endian.
    pub fn add_i64(&mut self, value: i64) {
        self.add_hash(murmur3_hash64_i64(value));
    }

    /// Add a Trino VARCHAR value, hashing its UTF-8 bytes with Murmur3-128.
    pub fn add_str(&mut self, value: &str) {
        self.add_hash(murmur3_hash64(value.as_bytes()));
    }

    /// Add a Trino DOUBLE value. Trino converts IEEE-754 values to their
    /// canonical `doubleToLongBits` form before hashing them as a BIGINT.
    pub fn add_f64(&mut self, value: f64) {
        self.add_i64(if value.is_nan() {
            f64::NAN.to_bits() as i64
        } else {
            value.to_bits() as i64
        });
    }

    /// Fold one non-null value from the scalar types accepted by Trino's
    /// `APPROX_SET` overloads and SQL coercions: integer→BIGINT, REAL and
    /// DECIMAL→DOUBLE, plus VARCHAR.
    pub fn fold_row(&mut self, array: &ArrayRef, row: usize) -> crate::Result<()> {
        if array.data_type() == &DataType::Null || array.is_null(row) {
            return Ok(());
        }
        match array.data_type() {
            DataType::Int8 => self.add_i64(i64::from(array.as_primitive::<Int8Type>().value(row))),
            DataType::Int16 => {
                self.add_i64(i64::from(array.as_primitive::<Int16Type>().value(row)))
            }
            DataType::Int32 => {
                self.add_i64(i64::from(array.as_primitive::<Int32Type>().value(row)))
            }
            DataType::Int64 => self.add_i64(array.as_primitive::<Int64Type>().value(row)),
            DataType::Float32 => self.add_f64(f64::from(
                array
                    .as_any()
                    .downcast_ref::<arrow::array::Float32Array>()
                    .expect("Float32 datatype")
                    .value(row),
            )),
            DataType::Float64 => self.add_f64(array.as_primitive::<Float64Type>().value(row)),
            // Trino resolves DECIMAL inputs to APPROX_SET(DOUBLE). Use Arrow's
            // SQL decimal-to-double cast before applying the same canonical
            // double hash as the DOUBLE overload.
            DataType::Decimal128(_, _) | DataType::Decimal256(_, _) => {
                let cast = arrow::compute::cast(array, &DataType::Float64)?;
                self.fold_row(&cast, row)?;
            }
            DataType::Utf8 => self.add_str(array.as_string::<i32>().value(row)),
            DataType::LargeUtf8 => self.add_str(array.as_string::<i64>().value(row)),
            DataType::Utf8View => {
                let values = array
                    .as_any()
                    .downcast_ref::<arrow::array::StringViewArray>()
                    .ok_or_else(|| {
                        crate::KaveonError::Execution("invalid Utf8View array".into())
                    })?;
                self.add_str(values.value(row));
            }
            DataType::Dictionary(_, value) => {
                let cast = arrow::compute::cast(array, value.as_ref())?;
                return self.fold_row(&cast, row);
            }
            other => {
                return Err(crate::KaveonError::Execution(format!(
                    "APPROX_SET does not support input type {other}"
                )));
            }
        }
        Ok(())
    }

    /// Merge another HLL state. Precision is fixed to Trino's default
    /// 4096 buckets for this SQL type.
    pub fn merge(&mut self, other: &Self) {
        if self.dense.is_none() && other.dense.is_none() {
            for (&bucket, &rank) in &other.entries {
                self.entries
                    .entry(bucket)
                    .and_modify(|old| *old = (*old).max(rank))
                    .or_insert(rank);
            }
            self.maybe_dense();
            return;
        }
        if self.dense.is_none() {
            self.dense = Some(DenseHll::from_sparse(&self.entries));
            self.entries.clear();
        }
        let other_dense = other
            .dense
            .clone()
            .unwrap_or_else(|| DenseHll::from_sparse(&other.entries));
        self.dense
            .as_mut()
            .expect("dense initialized")
            .merge(&other_dense);
    }

    /// The conservative retained-state estimate used by the aggregate memory
    /// reservation path.
    pub fn memory_bytes(&self) -> usize {
        self.dense.as_ref().map_or_else(
            || self.entries.len().saturating_mul(4).saturating_add(64),
            |dense| {
                dense
                    .deltas
                    .len()
                    .saturating_add(dense.overflows.len() * 3)
                    .saturating_add(64)
            },
        )
    }

    /// Restore a sparse or dense Airlift v2 payload emitted by Trino.
    pub fn from_bytes(bytes: &[u8]) -> crate::Result<Self> {
        let malformed =
            || crate::KaveonError::Execution("malformed Trino HyperLogLog payload".into());
        if bytes.len() >= 5 && bytes[0] == DENSE_V2_TAG && bytes[1] == INDEX_BITS {
            let end = 3 + DENSE_REGISTER_COUNT / 2;
            if bytes.len() < end + 2 {
                return Err(malformed());
            }
            let count = u16::from_le_bytes([bytes[end], bytes[end + 1]]) as usize;
            if bytes.len() != end + 2 + count * 3 {
                return Err(malformed());
            }
            let mut dense = DenseHll {
                baseline: bytes[2],
                deltas: bytes[3..end].to_vec(),
                overflows: BTreeMap::new(),
            };
            for i in 0..count {
                let offset = end + 2 + i * 2;
                let bucket = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
                let value = bytes[end + 2 + count * 2 + i];
                if usize::from(bucket) >= DENSE_REGISTER_COUNT
                    || value == 0
                    || dense.overflows.insert(bucket, value).is_some()
                {
                    return Err(malformed());
                }
                let shift = if bucket.is_multiple_of(2) { 4 } else { 0 };
                if ((dense.deltas[usize::from(bucket) / 2] >> shift) & 0x0f) != 15 {
                    return Err(malformed());
                }
            }
            // A 64-bit hash has at most 52 zero bits after the bucket index.
            if dense.baseline > 53
                || dense.overflows.values().any(|&n| n > 38)
                || (0..DENSE_REGISTER_COUNT).any(|i| dense.value(i) > 53)
            {
                return Err(malformed());
            }
            return Ok(Self {
                entries: BTreeMap::new(),
                dense: Some(dense),
            });
        }
        if bytes.len() < 4 || bytes[0] != SPARSE_V2_TAG || bytes[1] != INDEX_BITS {
            return Err(malformed());
        }
        let count = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
        if bytes.len() != 4 + count * 4 {
            return Err(malformed());
        }
        let mut result = Self::default();
        let mut previous = None;
        let (chunks, remainder) = bytes[4..].as_chunks::<4>();
        debug_assert!(remainder.is_empty());
        for chunk in chunks {
            let entry = u32::from_le_bytes(*chunk);
            let bucket = entry >> 6;
            let rank = (entry & 0x3f) as u8;
            if bucket >= (1 << EXTENDED_INDEX_BITS) || previous.is_some_and(|old| old >= bucket) {
                return Err(malformed());
            }
            result.entries.insert(bucket, rank);
            previous = Some(bucket);
        }
        result.maybe_dense();
        Ok(result)
    }

    /// Add a pre-hashed value using Airlift's sparse index encoding.
    pub fn add_hash(&mut self, hash: u64) {
        if let Some(dense) = &mut self.dense {
            let bucket = (hash >> (64 - INDEX_BITS)) as usize;
            let rank =
                (((hash << INDEX_BITS) | (1u64 << (INDEX_BITS - 1))).leading_zeros() + 1) as u8;
            dense.insert(bucket, rank);
            return;
        }
        let bucket = (hash >> (64 - EXTENDED_INDEX_BITS)) as u32;
        let marker = 1u64 << (EXTENDED_INDEX_BITS - 1);
        let leading_zeros = ((hash << EXTENDED_INDEX_BITS) | marker).leading_zeros();
        let rank = leading_zeros as u8;
        self.entries
            .entry(bucket)
            .and_modify(|old| *old = (*old).max(rank))
            .or_insert(rank);
        self.maybe_dense();
    }

    /// Serialize as Airlift SparseHll/DenseHll v2, the byte payload returned
    /// by Trino for the `HyperLogLog` SQL type.
    pub fn serialize(&self) -> Vec<u8> {
        if let Some(dense) = &self.dense {
            return dense.serialize();
        }
        let mut output = Vec::with_capacity(4 + self.entries.len() * 4);
        output.push(SPARSE_V2_TAG);
        output.push(INDEX_BITS);
        output.extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
        for (&bucket, &rank) in &self.entries {
            let encoded = (bucket << 6) | u32::from(rank);
            output.extend_from_slice(&encoded.to_le_bytes());
        }
        output
    }

    fn maybe_dense(&mut self) {
        if self.entries.len() >= DENSE_ENTRY_THRESHOLD {
            self.dense = Some(DenseHll::from_sparse(&self.entries));
            self.entries.clear();
        }
    }
}

/// Murmur3 x64 128-bit hash, returning h1 + h2 as used by Airlift's
/// `Murmur3Hash128.hash64(Slice)`.
fn murmur3_hash64(bytes: &[u8]) -> u64 {
    murmur3_lanes(bytes).0
}

/// Seed-zero Murmur3 x64-128, serialized in little-endian lane order.
pub fn murmur3_128(bytes: &[u8]) -> [u8; 16] {
    let (first, second) = murmur3_lanes(bytes);
    let mut out = [0; 16];
    out[..8].copy_from_slice(&first.to_le_bytes());
    out[8..].copy_from_slice(&second.to_le_bytes());
    out
}

fn murmur3_lanes(bytes: &[u8]) -> (u64, u64) {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let mut h1 = 0u64;
    let mut h2 = 0u64;

    let (chunks, tail) = bytes.as_chunks::<16>();
    for chunk in chunks {
        let mut k1 = u64::from_le_bytes(chunk[..8].try_into().expect("8-byte chunk"));
        let mut k2 = u64::from_le_bytes(chunk[8..].try_into().expect("8-byte chunk"));
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1
            .rotate_left(27)
            .wrapping_add(h2)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2
            .rotate_left(31)
            .wrapping_add(h1)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
    }

    let mut k1 = 0u64;
    let mut k2 = 0u64;
    for (index, byte) in tail.iter().copied().enumerate() {
        if index < 8 {
            k1 |= u64::from(byte) << (index * 8);
        } else {
            k2 |= u64::from(byte) << ((index - 8) * 8);
        }
    }
    if tail.len() > 8 {
        h2 ^= k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    }
    if !tail.is_empty() {
        h1 ^= k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
    }

    h1 ^= bytes.len() as u64;
    h2 ^= bytes.len() as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = mix64(h1);
    h2 = mix64(h2);
    h1 = h1.wrapping_add(h2);
    (h1, h2.wrapping_add(h1))
}

/// Murmur3's special-purpose 64-bit hash for a single little-endian `long`.
fn murmur3_hash64_i64(value: i64) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let h2 = 8u64;
    let h1 = h2.wrapping_add(
        h2 ^ (value as u64)
            .wrapping_mul(C1)
            .rotate_left(31)
            .wrapping_mul(C2),
    );
    mix64(h1).wrapping_add(mix64(h1.wrapping_add(h2)))
}

fn mix64(mut value: u64) -> u64 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    value = value.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    value ^ (value >> 33)
}

#[cfg(test)]
mod tests {
    use super::TrinoHyperLogLog;
    use arrow::array::{ArrayRef, Decimal128Array, Decimal256Array};
    use arrow::datatypes::DataType;
    use std::sync::Arc;

    #[test]
    fn cardinality_survives_merges_and_dense_round_trips() {
        let mut left = TrinoHyperLogLog::default();
        let mut right = left.clone();
        assert!(left.is_empty());
        assert_eq!(left.cardinality(), 0);
        for i in 1..=10000 {
            if i % 2 == 0 {
                left.add_i64(i);
            } else {
                right.add_i64(i);
            }
        }
        left.merge(&right);
        assert_eq!(left.cardinality(), 9905);
        let mut bytes = left.serialize();
        assert_eq!(
            TrinoHyperLogLog::from_bytes(&bytes).unwrap().cardinality(),
            9905
        );
        bytes[2] = 255;
        assert!(TrinoHyperLogLog::from_bytes(&bytes).is_err());
    }

    fn base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut result = String::new();
        for chunk in bytes.chunks(3) {
            let a = chunk[0];
            let b = *chunk.get(1).unwrap_or(&0);
            let c = *chunk.get(2).unwrap_or(&0);
            result.push(ALPHABET[(a >> 2) as usize] as char);
            result.push(ALPHABET[(((a & 3) << 4) | (b >> 4)) as usize] as char);
            result.push(if chunk.len() > 1 {
                ALPHABET[(((b & 15) << 2) | (c >> 6)) as usize] as char
            } else {
                '='
            });
            result.push(if chunk.len() > 2 {
                ALPHABET[(c & 63) as usize] as char
            } else {
                '='
            });
        }
        result
    }

    fn decode_base64(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut accum = 0u32;
        let mut bits = 0;
        for byte in text.bytes().filter(|byte| *byte != b'=') {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => panic!("invalid base64 golden"),
            } as u32;
            accum = (accum << 6) | value;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((accum >> bits) as u8);
            }
        }
        out
    }

    #[test]
    fn sparse_bigint_sketch_matches_trino_483_484_wire_vector() {
        let mut sketch = TrinoHyperLogLog::default();
        sketch.add_i64(1);
        sketch.add_i64(2);
        sketch.add_i64(2);

        // SELECT APPROX_SET(x) FROM (VALUES (1),(2),(2)) t(x) on pinned
        // Trino 483 and 484 returns this exact base64 SparseHll v2 payload.
        assert_eq!(base64(&sketch.serialize()), "AgwCAIADRACAIAje");
    }

    #[test]
    fn varchar_and_double_hashes_match_trino_483_wire_vectors() {
        let mut strings = TrinoHyperLogLog::default();
        strings.add_str("foo");
        strings.add_str("bar");
        strings.add_str("bar");
        assert_eq!(base64(&strings.serialize()), "AgwCAMFYNpJBhnHi");

        let mut doubles = TrinoHyperLogLog::default();
        doubles.add_f64(1.5);
        doubles.add_f64(2.5);
        doubles.add_f64(2.5);
        assert_eq!(base64(&doubles.serialize()), "AgwCAENJ87bAyGLy");
    }

    #[test]
    fn decimal_inputs_match_trino_483_double_coercion_vector() {
        let decimal128 = Arc::new(
            Decimal128Array::from(vec![Some(120_i128), Some(230)])
                .with_precision_and_scale(3, 2)
                .unwrap(),
        ) as ArrayRef;
        let decimal256 = Arc::new(
            Decimal256Array::from(vec![
                Some(arrow::datatypes::i256::from(120_i64)),
                Some(arrow::datatypes::i256::from(230_i64)),
            ])
            .with_precision_and_scale(3, 2)
            .unwrap(),
        ) as ArrayRef;
        assert_eq!(decimal128.data_type(), &DataType::Decimal128(3, 2));
        assert_eq!(decimal256.data_type(), &DataType::Decimal256(3, 2));

        for values in [&decimal128, &decimal256] {
            let mut sketch = TrinoHyperLogLog::default();
            for row in 0..values.len() {
                sketch.fold_row(values, row).unwrap();
            }
            // Trino 483: APPROX_SET over DECIMAL '1.20', '2.30' equals
            // APPROX_SET(CAST(value AS DOUBLE)); both return this exact payload.
            assert_eq!(base64(&sketch.serialize()), "AgwCAEA9dDhAPafQ");
        }
    }

    #[test]
    fn duplicate_values_do_not_change_sparse_wire_result() {
        let mut once = TrinoHyperLogLog::default();
        once.add_str("kaveon");
        let mut repeated = once.clone();
        repeated.add_str("kaveon");
        assert_eq!(repeated.serialize(), once.serialize());
    }

    #[test]
    fn sparse_dense_transition_matches_pinned_trino_483_bytes() {
        for (count, expected) in [
            (511, include_str!("../testdata/trino_hll_511.b64").trim()),
            (512, include_str!("../testdata/trino_hll_512.b64").trim()),
        ] {
            let mut sketch = TrinoHyperLogLog::default();
            for value in 1..=count {
                sketch.add_i64(value);
            }
            let actual = sketch.serialize();
            if base64(&actual) != expected {
                let expected_bytes = decode_base64(expected);
                let diffs = actual
                    .iter()
                    .zip(&expected_bytes)
                    .enumerate()
                    .filter(|(_, (a, b))| a != b)
                    .take(12)
                    .map(|(i, (a, b))| (i, *a, *b))
                    .collect::<Vec<_>>();
                panic!("Trino HLL mismatch at {count} values; diffs={diffs:?}");
            }
            let restored = TrinoHyperLogLog::from_bytes(&actual).unwrap();
            assert_eq!(restored.serialize(), sketch.serialize());
        }
    }

    #[test]
    fn dense_merge_matches_single_pass_and_is_wire_stable() {
        let mut left = TrinoHyperLogLog::default();
        let mut right = TrinoHyperLogLog::default();
        let mut single = TrinoHyperLogLog::default();
        for value in 1..=512 {
            left.add_i64(value);
            single.add_i64(value);
        }
        for value in 513..=900 {
            right.add_i64(value);
            single.add_i64(value);
        }
        left.merge(&right);
        let left_bytes = left.serialize();
        let single_bytes = single.serialize();
        assert_eq!(
            left_bytes
                .iter()
                .zip(&single_bytes)
                .position(|(a, b)| a != b),
            None,
            "wire bytes differ; left prefix {:?}, single prefix {:?}",
            &left_bytes[..24],
            &single_bytes[..24]
        );
        let restored = TrinoHyperLogLog::from_bytes(&left.serialize()).unwrap();
        assert_eq!(restored.serialize(), left.serialize());
    }
}
