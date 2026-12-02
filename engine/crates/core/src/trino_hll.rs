//! Airlift/Trino HyperLogLog wire encoding.
//!
//! Trino exposes `approx_set` values as an Airlift HyperLogLog, not as the
//! private Kaveon statistics sketch. This type implements the two Airlift V2
//! encodings so the Engine can preserve that client-visible value type.

use std::collections::BTreeMap;

const PRECISION: u8 = 12;
const BUCKETS: usize = 1 << PRECISION;
const SPARSE_PREFIX_BITS: u32 = 26;
const SPARSE_TAG: u8 = 2;
const DENSE_TAG: u8 = 3;

/// A Trino-compatible HyperLogLog using Airlift's default 4096 buckets.
///
/// Values are added as BIGINTs, matching Trino's `HyperLogLog.add(long)`.
/// Sparse entries retain Airlift's 26-bit extended prefix; larger sketches
/// transition to the Airlift dense V2 nibble/overflow representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrinoHyperLogLog {
    sparse: BTreeMap<u32, u8>,
    dense: Option<Vec<u8>>,
}

impl Default for TrinoHyperLogLog {
    fn default() -> Self {
        Self::new()
    }
}

impl TrinoHyperLogLog {
    /// Create an empty Airlift sketch with 4096 buckets.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sparse: BTreeMap::new(),
            dense: None,
        }
    }

    /// Add one BIGINT using Airlift Slice's Murmur3 128-bit hash convention.
    pub fn add_i64(&mut self, value: i64) {
        let hash = airlift_murmur3_hash64_long(value as u64);
        if let Some(registers) = &mut self.dense {
            let bucket = (hash >> (64 - u32::from(PRECISION))) as usize;
            let rank = leading_zeros_after(hash, u32::from(PRECISION)) + 1;
            registers[bucket] = registers[bucket].max(rank);
            return;
        }

        let bucket = (hash >> (64 - SPARSE_PREFIX_BITS)) as u32;
        let rank = leading_zeros_after(hash, SPARSE_PREFIX_BITS);
        self.sparse
            .entry(bucket)
            .and_modify(|current| *current = (*current).max(rank))
            .or_insert(rank);

        // Airlift changes representation once sparse storage is larger than
        // the packed dense register array. Keep this threshold byte-based.
        if self.sparse.len() * 4 > BUCKETS / 2 {
            self.densify();
        }
    }

    /// Serialize in Airlift's SPARSE_V2 or DENSE_V2 format.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        if let Some(registers) = &self.dense {
            return serialize_dense(registers);
        }

        let mut bytes = Vec::with_capacity(4 + self.sparse.len() * 4);
        bytes.push(SPARSE_TAG);
        bytes.push(PRECISION);
        bytes.extend_from_slice(&(self.sparse.len() as u16).to_le_bytes());
        for (&bucket, &rank) in &self.sparse {
            bytes.extend_from_slice(&((bucket << 6) | u32::from(rank)).to_le_bytes());
        }
        bytes
    }

    fn densify(&mut self) {
        let mut registers = vec![0; BUCKETS];
        for (&prefix, &rank_after_prefix) in &self.sparse {
            let entry = (prefix << 6) | u32::from(rank_after_prefix);
            let bucket = (entry >> (u32::BITS - u32::from(PRECISION))) as usize;
            let mut zeros = (entry << PRECISION).leading_zeros();
            let bits = SPARSE_PREFIX_BITS - u32::from(PRECISION);
            if zeros >= bits {
                zeros = bits + u32::from(rank_after_prefix);
            }
            let rank = (zeros + 1).min(u32::from(u8::MAX)) as u8;
            registers[bucket] = registers[bucket].max(rank);
        }
        self.sparse.clear();
        self.dense = Some(registers);
    }
}

fn leading_zeros_after(hash: u64, prefix_bits: u32) -> u8 {
    let shifted = hash.wrapping_shl(prefix_bits) | (1_u64 << (prefix_bits - 1));
    shifted.leading_zeros() as u8
}

fn airlift_murmur3_hash64_long(value: u64) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    let h2 = 8_u64;
    let h1 = h2.wrapping_add(h2 ^ value.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2));
    mix64(h1).wrapping_add(mix64(h1.wrapping_add(h2)))
}

fn mix64(mut value: u64) -> u64 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    value = value.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    value ^ (value >> 33)
}

fn serialize_dense(registers: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(4 + BUCKETS / 2 + 2 + BUCKETS / 2);
    bytes.extend_from_slice(&[DENSE_TAG, PRECISION, 0]); // tag, p, baseline = 0
    for pair in registers.as_chunks::<2>().0 {
        let high = pair[0].min(15);
        let low = pair[1].min(15);
        bytes.push((high << 4) | low);
    }
    let overflows = registers.iter().filter(|&&value| value > 15).count();
    bytes.extend_from_slice(&(overflows as u16).to_le_bytes());
    for (bucket, &value) in registers.iter().enumerate() {
        if value > 15 {
            bytes.extend_from_slice(&(bucket as u16).to_le_bytes());
        }
    }
    for &value in registers {
        if value > 15 {
            bytes.push(value - 15);
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::TrinoHyperLogLog;

    #[test]
    fn matches_airlift_sparse_v2_for_trino_approx_set_fixture() {
        let mut sketch = TrinoHyperLogLog::new();
        sketch.add_i64(1);
        sketch.add_i64(2);
        sketch.add_i64(2);

        assert_eq!(
            sketch.serialize(),
            [
                0x02, 0x0c, 0x02, 0x00, 0x80, 0x03, 0x44, 0x00, 0x80, 0x20, 0x08, 0xde,
            ]
        );
    }

    #[test]
    fn dense_v2_encoding_has_a_valid_empty_overflow_tail() {
        let mut sketch = TrinoHyperLogLog::new();
        for value in 0..600 {
            sketch.add_i64(value);
        }
        let serialized = sketch.serialize();
        assert_eq!(serialized[0], 3);
        assert_eq!(serialized[1], 12);
        assert_eq!(serialized.len(), 3 + (1 << 12) / 2 + 2);
        assert_eq!(&serialized[2..3], &[0]);
        assert_eq!(&serialized[3 + (1 << 12) / 2..], &[0, 0]);
    }
}
