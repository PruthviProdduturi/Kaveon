//! SQL distinct-count sketches retain a 26-bit prefix until the state becomes
//! dense. Each prefix carries the rank at the final precision, so conversion
//! and partial merges are lossless for the dense estimator.
use super::calibration::CURVES;
use super::*;
const PREFIX_BITS: u8 = 26;
const PREFIX_COUNT: usize = 1 << PREFIX_BITS;
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SqlRegisters {
    Sparse(BTreeMap<u32, u8>),
    Dense(Vec<u8>),
}

// The reference starts with one prefix slot, grows ten at a time and
// converts once the allocated array exceeds the packed dense footprint.
// The dense object has 16 extra header bytes. An odd number of four-byte
// prefix slots consumes another four bytes of array alignment padding.
fn sparse_limit(p: u8) -> usize {
    let slots = (1usize << p) / 8 + 3;
    (slots - 1) / 10 * 10 + 1
}

impl SqlRegisters {
    pub(super) fn insert(&mut self, p: u8, prefix: u32, rank: u8) {
        match self {
            Self::Sparse(map) => {
                let slot = map.entry(prefix).or_default();
                *slot = (*slot).max(rank);
                if map.len() > sparse_limit(p) {
                    self.densify(p);
                }
            }
            Self::Dense(values) => {
                let slot = &mut values[(prefix >> (PREFIX_BITS - p)) as usize];
                *slot = (*slot).max(rank);
            }
        }
    }
    fn densify(&mut self, p: u8) {
        if let Self::Sparse(map) = self {
            let mut values = vec![0u8; 1usize << p];
            for (&prefix, &rank) in map.iter() {
                let slot = &mut values[(prefix >> (PREFIX_BITS - p)) as usize];
                *slot = (*slot).max(rank);
            }
            *self = Self::Dense(values);
        }
    }
    pub(super) fn merge(&mut self, p: u8, other: &Self) {
        match other {
            Self::Sparse(map) => {
                for (&prefix, &rank) in map {
                    self.insert(p, prefix, rank);
                }
            }
            Self::Dense(values) => {
                self.densify(p);
                let Self::Dense(mine) = self else {
                    unreachable!()
                };
                for (a, b) in mine.iter_mut().zip(values) {
                    *a = (*a).max(*b);
                }
            }
        }
    }
    pub(super) fn estimate(&self, p: u8) -> u64 {
        let values = match self {
            Self::Sparse(map) => return linear(PREFIX_COUNT, PREFIX_COUNT - map.len()),
            Self::Dense(v) => v,
        };
        let zeros = values.iter().filter(|&&v| v == 0).count();
        if zeros * 5 > values.len() * 2 {
            return linear(values.len(), zeros);
        }
        let m = values.len() as f64;
        let alpha = match p {
            4 => 0.673,
            5 => 0.697,
            6 => 0.709,
            _ => 0.7213 / (1.0 + 1.079 / m),
        };
        let sum: f64 = values.iter().map(|&v| 1.0 / ((1u64 << v) as f64)).sum();
        let raw = alpha * m * m / sum;
        let curve = CURVES[usize::from(p - 4)];
        let i = curve.partition_point(|&(x, _)| x < raw);
        let bias = if i == curve.len() || raw < curve[0].0 {
            0.0
        } else if curve[i].0 == raw {
            curve[i].1
        } else {
            let (a, lo) = curve[i - 1];
            let (b, hi) = curve[i];
            lo + (hi - lo) * (raw - a) / (b - a)
        };
        (raw - bias).round() as u64
    }
    pub(super) fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Sparse(entries) => {
                out.push(2);
                for (index, rho) in entries {
                    out.extend(index.to_le_bytes());
                    out.push(*rho);
                }
            }
            Self::Dense(values) => {
                out.push(3);
                out.extend(pack6(values));
            }
        }
    }
    pub(super) fn read(p: u8, mode: u8, data: &[u8]) -> Option<Self> {
        if !(4..=16).contains(&p) {
            return None;
        }
        let m = 1usize << p;
        match mode {
            2 if data.len().is_multiple_of(5) && data.len() / 5 <= sparse_limit(p) => {
                let mut map = BTreeMap::new();
                for entry in data.as_chunks::<5>().0 {
                    let key = u32::from_le_bytes(entry[..4].try_into().ok()?);
                    if key as usize >= PREFIX_COUNT
                        || !(1..=65 - p).contains(&entry[4])
                        || map.insert(key, entry[4]).is_some()
                    {
                        return None;
                    }
                }
                Some(Self::Sparse(map))
            }
            3 => {
                let values = unpack6(data, m)?;
                values
                    .iter()
                    .all(|v| *v <= 65 - p)
                    .then_some(Self::Dense(values))
            }
            _ => None,
        }
    }
}

fn linear(buckets: usize, zeros: usize) -> u64 {
    let n = buckets as f64;
    (n * (n / zeros as f64).ln()).round() as u64
}

pub(super) fn hash(array: &ArrayRef, row: usize) -> crate::Result<u64> {
    let bytes = |value: &[u8]| twox_hash::XxHash64::oneshot(0, value);
    let long = |value: i64| bytes(&value.to_le_bytes());
    macro_rules! primitive {
        ($t:ty) => {
            array.as_primitive::<$t>().value(row)
        };
    }
    Ok(match array.data_type() {
        DataType::Boolean => long(i64::from(array.as_boolean().value(row))),
        DataType::Int8 => long(i64::from(primitive!(Int8Type))),
        DataType::Int16 => long(i64::from(primitive!(Int16Type))),
        DataType::Int32 => long(i64::from(primitive!(Int32Type))),
        DataType::Int64 => long(primitive!(Int64Type)),
        DataType::UInt8 => long(i64::from(primitive!(UInt8Type))),
        DataType::UInt16 => long(i64::from(primitive!(UInt16Type))),
        DataType::UInt32 => long(i64::from(primitive!(UInt32Type))),
        DataType::UInt64 => long(primitive!(UInt64Type) as i64),
        DataType::Date32 => long(i64::from(primitive!(Date32Type))),
        DataType::Float32 => {
            let x = primitive!(Float32Type);
            long(if x == 0.0 {
                0
            } else if x.is_nan() {
                i64::from(f32::NAN.to_bits())
            } else {
                i64::from(x.to_bits() as i32)
            })
        }
        DataType::Float64 => {
            let x = primitive!(Float64Type);
            long(if x == 0.0 {
                0
            } else if x.is_nan() {
                f64::NAN.to_bits() as i64
            } else {
                x.to_bits() as i64
            })
        }
        DataType::Decimal128(precision, _) => {
            let value = primitive!(Decimal128Type);
            if *precision <= 18 {
                long(value as i64)
            } else {
                long((value >> 64) as i64) ^ long(value as i64)
            }
        }
        DataType::Timestamp(unit, _) => long(timestamp_values(array, *unit).value(row)),
        DataType::Utf8 => bytes(array.as_string::<i32>().value(row).as_bytes()),
        DataType::LargeUtf8 => bytes(array.as_string::<i64>().value(row).as_bytes()),
        DataType::Utf8View => bytes(
            array
                .as_any()
                .downcast_ref::<StringViewArray>()
                .unwrap()
                .value(row)
                .as_bytes(),
        ),
        other => return Err(unsketchable(other)),
    })
}
