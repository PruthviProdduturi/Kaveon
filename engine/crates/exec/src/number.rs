//! Variable-scale NUMBER values. A tagged Arrow field keeps decimal text
//! distinct from ordinary strings across projection and IPC boundaries.
use arrow::{
    array::{Array, ArrayRef, AsArray, StringArray, StructArray},
    datatypes::{DataType, Field},
};
use bigdecimal::{BigDecimal, Signed, Zero, num_bigint::BigInt};
use kaveon_core::{KaveonError, Result};
use std::sync::{Arc, LazyLock};

static NUMBER: LazyLock<DataType> = LazyLock::new(|| {
    DataType::Struct(
        vec![
            Field::new("coefficient", DataType::Utf8, true)
                .with_metadata([("kaveon.logical_type".into(), "number.v1".into())].into()),
        ]
        .into(),
    )
});

pub fn is_number(ty: &DataType) -> bool {
    ty == &*NUMBER
}
pub fn strings(array: &ArrayRef) -> &StringArray {
    array.as_struct().column(0).as_string::<i32>()
}

pub fn column(values: Vec<Option<String>>) -> Result<ArrayRef> {
    let values = StringArray::from(values);
    let nulls = values.nulls().cloned();
    let DataType::Struct(fields) = &*NUMBER else {
        unreachable!()
    };
    Ok(Arc::new(StructArray::try_new(
        fields.clone(),
        vec![Arc::new(values)],
        nulls,
    )?))
}

// Bound both input and scale before aligning coefficients. Tiny exponent
// strings must never request an unbounded power of ten during addition.
const LIMIT: i64 = 4096;
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Finite(BigDecimal),
    Infinity(bool),
    Nan,
}
impl Value {
    fn parse(text: &str) -> Option<Self> {
        // Aligned partial sums can span the digits of both extreme inputs.
        Self::parse_bounded(text, LIMIT * 4)
    }
    fn parse_bounded(text: &str, limit: i64) -> Option<Self> {
        let text = text.trim();
        if text.len() > limit as usize || text.contains('_') {
            return None;
        }
        match text {
            "Infinity" | "+Infinity" => Some(Self::Infinity(false)),
            "-Infinity" => Some(Self::Infinity(true)),
            "NaN" => Some(Self::Nan),
            _ => {
                let n = text.parse::<BigDecimal>().ok()?;
                if !(-limit..=limit).contains(&n.fractional_digit_count()) {
                    return None;
                }
                Some(Self::Finite(n))
            }
        }
    }
    fn wire(&self) -> String {
        match self {
            Self::Finite(n) => {
                let (digits, scale) = n.normalized().as_bigint_and_exponent();
                format!("{digits}e{}", -scale)
            }
            Self::Infinity(false) => "Infinity".into(),
            Self::Infinity(true) => "-Infinity".into(),
            Self::Nan => "NaN".into(),
        }
    }
    fn add(&mut self, rhs: &Self) {
        match (&mut *self, rhs) {
            (Self::Finite(a), Self::Finite(b)) => *a += b,
            (Self::Infinity(a), Self::Infinity(b)) if a != b => *self = Self::Nan,
            (Self::Nan, _) | (_, Self::Finite(_)) => {}
            _ => *self = rhs.clone(),
        }
    }
}
pub fn cast(array: &ArrayRef, trying: bool) -> Result<ArrayRef> {
    if is_number(array.data_type()) {
        return Ok(array.clone());
    }
    if !(array.data_type().is_numeric()
        || matches!(
            array.data_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null
        ))
    {
        return Err(KaveonError::InvalidCastArgument(
            "unsupported input to NUMBER".into(),
        ));
    }
    let text = arrow::compute::cast(array, &DataType::Utf8)?;
    let values = text
        .as_string::<i32>()
        .iter()
        .map(|raw| {
            let Some(raw) = raw else { return Ok(None) };
            match Value::parse_bounded(raw, LIMIT) {
                Some(value) => Ok(Some(value.wire())),
                None if trying => Ok(None),
                None => Err(KaveonError::InvalidCastArgument(
                    "invalid or out-of-range NUMBER".into(),
                )),
            }
        })
        .collect::<Result<Vec<_>>>()?;
    column(values)
}

#[derive(Clone, Debug, PartialEq)]
pub struct NumberTotal {
    average: bool,
    value: Value,
    count: u64,
}
fn invalid() -> KaveonError {
    KaveonError::Execution("invalid NUMBER aggregate state".into())
}
impl NumberTotal {
    pub(crate) fn new(average: bool) -> Self {
        Self {
            average,
            value: Value::Finite(BigDecimal::zero()),
            count: 0,
        }
    }
    pub(crate) fn add_row(&mut self, array: &ArrayRef, row: usize) -> Result<()> {
        if !is_number(array.data_type()) {
            return Err(invalid());
        }
        if array.is_null(row) {
            return Ok(());
        }
        let value = Value::parse(strings(array).value(row)).ok_or_else(invalid)?;
        self.merge(&Self {
            average: self.average,
            value,
            count: 1,
        })
    }
    pub(crate) fn merge(&mut self, other: &Self) -> Result<()> {
        if self.average != other.average {
            return Err(invalid());
        }
        self.count = self.count.checked_add(other.count).ok_or_else(invalid)?;
        self.value.add(&other.value);
        Ok(())
    }
    pub(crate) fn result(&self) -> Option<String> {
        if self.count == 0 {
            return None;
        }
        if self.average
            && let Value::Finite(sum) = &self.value
        {
            let (digits, scale) = sum.normalized().as_bigint_and_exponent();
            let target = (scale + i64::from(self.count.ilog10()) + 2).max(6);
            let numerator = digits * BigInt::from(10).pow((target - scale) as u32);
            let denominator = BigInt::from(self.count);
            let mut quotient = &numerator / &denominator;
            if (&numerator % &denominator).abs() * 2 >= denominator {
                quotient += numerator.signum();
            }
            return Some(Value::Finite(BigDecimal::new(quotient, target)).wire());
        }
        Some(self.value.wire())
    }
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = self.count.to_le_bytes().to_vec();
        bytes.push(self.average.into());
        bytes.extend_from_slice(self.value.wire().as_bytes());
        bytes
    }
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let Some((count, tail)) = bytes.split_first_chunk::<8>() else {
            return Err(invalid());
        };
        let count = u64::from_le_bytes(*count);
        let Some((&flag, text)) = tail.split_first() else {
            return Err(invalid());
        };
        let text = std::str::from_utf8(text).map_err(|_| invalid())?;
        let value = Value::parse(text).ok_or_else(invalid)?;
        if flag > 1 || value.wire() != text || (count == 0 && text != "0e0") {
            return Err(invalid());
        }
        Ok(Self {
            average: flag != 0,
            count,
            value,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_handles_extreme_alignment_and_rejects_bad_state() {
        let a = column(vec![
            Some("1e4000".into()),
            Some("1e-4000".into()),
            Some("-1e4000".into()),
            None,
        ])
        .unwrap();
        let mut total = NumberTotal::new(false);
        assert_eq!(total.result(), None);
        total.add_row(&a, 0).unwrap();
        total.add_row(&a, 1).unwrap();
        let mut merged = NumberTotal::decode(&total.encode()).unwrap();
        merged.add_row(&a, 2).unwrap();
        merged.add_row(&a, 3).unwrap();
        assert_eq!(merged.result().as_deref(), Some("1e-4000"));
        assert!(merged.merge(&NumberTotal::new(true)).is_err());
        let mut bytes = merged.encode();
        assert!(NumberTotal::decode(&bytes[..9]).is_err());
        bytes[8] = 2;
        assert!(NumberTotal::decode(&bytes).is_err());
        bytes[8] = 0;
        bytes.push(b' ');
        assert!(NumberTotal::decode(&bytes).is_err());
        merged.count = u64::MAX;
        assert!(merged.merge(&total).is_err());
        assert!(Value::parse_bounded("1e999999999", LIMIT).is_none());
    }
}
