//! Weighted percentiles retain weighted observations without replicating rows.
//! Small groups are lossless. Above a bounded buffer, coalesce neighbouring
//! values by mass, keeping the extreme ranks separate for interpolation.
use super::*;
use arrow::array::StructArray;

const MAGIC: &[u8; 4] = b"KWP\x01";

#[derive(Debug, Clone, PartialEq)]
pub enum PercentileSketch {
    Plain(KllSketch),
    Weighted(Weighted),
}
#[derive(Debug, Clone, PartialEq)]
pub struct Weighted {
    accuracy: Option<f64>,
    points: Vec<(f64, f64)>,
}

pub(super) fn value_type(input: &DataType) -> &DataType {
    if let DataType::Struct(fields) = input
        && matches!(fields.len(), 2 | 3)
        && fields[0].name() == "value"
        && fields[1].name() == "weight"
        && (fields.len() == 2 || fields[2].name() == "accuracy")
        && fields
            .iter()
            .skip(1)
            .all(|f| f.data_type() == &DataType::Float64)
    {
        return fields[0].data_type();
    }
    input
}
pub(super) fn input(array: &ArrayRef) -> Result<Option<&StructArray>> {
    if !matches!(array.data_type(), DataType::Struct(_)) {
        return Ok(None);
    }
    if value_type(array.data_type()) == array.data_type() {
        return Err(exec_err("invalid percentile input"));
    }
    Ok(Some(array.as_struct()))
}
fn invalid(msg: &str) -> KaveonError {
    KaveonError::InvalidFunctionArgument(msg.into())
}

impl PercentileSketch {
    pub(super) fn plain(&mut self) -> Result<&mut KllSketch> {
        match self {
            Self::Plain(s) => Ok(s),
            _ => Err(exec_err("mixed percentile inputs")),
        }
    }
    pub(super) fn push(&mut self, a: &StructArray, row: usize) -> Result<()> {
        if a.is_null(row) || a.columns().iter().any(|c| c.is_null(row)) {
            return Ok(());
        }
        let value = a.column(0);
        check_percentile_value(value, row)?;
        let weight = extract_f64(a.column(1), row)?;
        let accuracy = a
            .columns()
            .get(2)
            .map(|c| extract_f64(c, row))
            .transpose()?;
        if accuracy.is_some_and(|v| !(v > 0. && v < 1.)) {
            return Err(invalid("accuracy must be between zero and one"));
        }
        if weight.is_nan()
            || (accuracy.is_none() && weight.is_infinite())
            || weight <= 0.
            || (accuracy.is_none() && weight < 1.)
        {
            return Err(invalid("invalid percentile weight"));
        }
        if matches!(self,Self::Plain(s) if s.is_empty()) {
            *self = Self::Weighted(Weighted {
                accuracy,
                points: vec![],
            })
        }
        let Self::Weighted(s) = self else {
            return Err(exec_err("mixed percentile inputs"));
        };
        if s.accuracy != accuracy {
            return Err(invalid("accuracy must be constant within a group"));
        }
        s.add((extract_f64(value, row)?, weight))
    }
    pub(super) fn memory_bytes(&self) -> usize {
        match self {
            Self::Plain(s) => s.memory_bytes(),
            Self::Weighted(s) => s.points.capacity() * size_of::<(f64, f64)>(),
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Plain(s) => s.is_empty(),
            Self::Weighted(s) => s.points.is_empty(),
        }
    }
    pub(super) fn merge(&mut self, other: &Self) -> Result<()> {
        if other.is_empty() {
            return Ok(());
        }
        if self.is_empty() {
            *self = other.clone();
            return Ok(());
        }
        match (self, other) {
            (Self::Plain(a), Self::Plain(b)) => a.merge(b),
            (Self::Weighted(a), Self::Weighted(b)) if a.accuracy == b.accuracy => {
                b.points.iter().try_for_each(|&point| a.add(point))
            }
            _ => Err(invalid("incompatible percentile states")),
        }
    }
    pub(super) fn quantiles(&self, f: &[f64]) -> Vec<Option<f64>> {
        let s = match self {
            Self::Plain(p) => return p.quantiles(f),
            Self::Weighted(s) => s,
        };
        if s.points.is_empty() {
            return vec![None; f.len()];
        }
        let mut points = s.points.clone();
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        let total = points.iter().map(|p| p.1).sum::<f64>();
        // The upper-tail shortcut applies when the first rank remaining
        // after the lower tail already falls in the last unit of mass.
        // A batch spanning interior ranks interpolates up to the last centre.
        let interior = f.iter().any(|p| {
            let rank = p * total;
            rank >= 1. && rank > points[0].1 / 2. && rank < total - 1.
        });
        f.iter()
            .map(|p| {
                Some(quantile(
                    &points,
                    total,
                    p * total,
                    s.accuracy.is_some(),
                    interior,
                ))
            })
            .collect()
    }
    pub(super) fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::Plain(s) => s.to_bytes(),
            Self::Weighted(s) => {
                let mut bytes = MAGIC.to_vec();
                bytes.extend(s.accuracy.unwrap_or_default().to_le_bytes());
                bytes.extend((s.points.len() as u32).to_le_bytes());
                for (x, w) in &s.points {
                    bytes.extend(x.to_le_bytes());
                    bytes.extend(w.to_le_bytes())
                }
                bytes
            }
        }
    }
    pub(super) fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if !bytes.starts_with(MAGIC) {
            return KllSketch::from_bytes(bytes).map(Self::Plain);
        }
        let corrupt = || exec_err("invalid weighted percentile state");
        if bytes.len() < 16 {
            return Err(corrupt());
        }
        let read = |b: &[u8]| f64::from_le_bytes(b[..8].try_into().unwrap());
        let a = read(&bytes[4..]);
        if !(0.0..1.0).contains(&a) {
            return Err(corrupt());
        }
        let mut s = Weighted {
            accuracy: (a != 0.).then_some(a),
            points: vec![],
        };
        let n = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        if n == 0 || n >= s.limit() || bytes.len() != 16 + n * 16 {
            return Err(corrupt());
        }
        for p in bytes[16..].as_chunks::<16>().0 {
            let (x, w) = (read(p), read(&p[8..]));
            if !x.is_finite()
                || w.is_nan()
                || (a == 0. && w.is_infinite())
                || w <= 0.
                || (a == 0. && w < 1.)
            {
                return Err(corrupt());
            }
            s.points.push((x, w))
        }
        Ok(Self::Weighted(s))
    }
}

impl Weighted {
    fn limit(&self) -> usize {
        self.accuracy
            .map_or(2048, |a| (8. / a).ceil().clamp(256., 65536.) as usize)
    }
    fn add(&mut self, p: (f64, f64)) -> Result<()> {
        // In the discrete variant infinite mass leaves no cumulative
        // weight strictly above the requested rank. Only the maximum
        // can be returned, including after a partial-state merge.
        if self.accuracy.is_some()
            && (p.1.is_infinite() || self.points.first().is_some_and(|v| v.1.is_infinite()))
        {
            let max = self.points.iter().fold(p.0, |m, v| m.max(v.0));
            self.points.clear();
            self.points.push((max, f64::INFINITY));
            return Ok(());
        }
        self.points.push(p);
        if self.points.len() < self.limit() {
            return Ok(());
        }
        self.points.sort_by(|a, b| a.0.total_cmp(&b.0));
        let total = self.points.iter().map(|p| p.1).sum::<f64>();
        if !total.is_finite() {
            return Err(invalid("percentile weight sum overflow"));
        }
        let threshold = total / (self.limit() / 4) as f64;
        let mut last = 0;
        for i in 1..self.points.len() {
            let (x, w) = self.points[i];
            let (y, v) = self.points[last];
            if last > 0 && i + 1 < self.points.len() && v + w <= threshold {
                let representative = if self.accuracy.is_some() {
                    x
                } else {
                    y * (v / (v + w)) + x * (w / (v + w))
                };
                self.points[last] = (representative, v + w);
            } else {
                last += 1;
                self.points[last] = (x, w)
            }
        }
        self.points.truncate(last + 1);
        Ok(())
    }
}

fn quantile(points: &[(f64, f64)], total: f64, rank: f64, discrete: bool, interior: bool) -> f64 {
    let (min, first) = points[0];
    let max = points[points.len() - 1].0;
    if discrete {
        let mut mass = 0.;
        for &(x, w) in points {
            mass += w;
            if mass > rank {
                return x;
            }
        }
        return max;
    }
    if rank < 1. || rank <= first / 2. {
        return min;
    }
    if !interior && rank >= total - 1. {
        return max;
    }
    let mut center = first / 2.;
    for pair in points.windows(2) {
        let (x, w) = pair[0];
        let (y, v) = pair[1];
        let gap = (w + v) / 2.;
        if rank < center + gap {
            let delta = rank - center;
            let ratio = if w == 1. {
                if delta < 0.5 {
                    return x;
                }
                if v == 1. {
                    return y;
                }
                (delta - 0.5) / (v / 2.)
            } else if v == 1. {
                if delta >= w / 2. {
                    return y;
                }
                delta / (w / 2.)
            } else {
                delta / gap
            };
            return x + ratio * (y - x);
        }
        center += gap;
    }
    max
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weighted_merge_preserves_endpoints_and_bounds_state() {
        for accuracy in [None, Some(0.02)] {
            let mut left = Weighted {
                accuracy,
                points: vec![],
            };
            let mut right = left.clone();
            for i in 0..50000 {
                let target = if i % 2 == 0 { &mut left } else { &mut right };
                target.add((f64::from(i), 2.)).unwrap();
            }
            let mut s = PercentileSketch::Weighted(left);
            s.merge(&PercentileSketch::Weighted(right)).unwrap();
            let bytes = s.to_bytes();
            assert!(bytes.len() <= 2048 * 16 + 16);
            let copy = PercentileSketch::from_bytes(&bytes).unwrap();
            assert_eq!(s, copy);
            let values = copy.quantiles(&[0., 0.5, 1.]);
            assert_eq!(values[0], Some(0.));
            assert_eq!(values[2], Some(49999.));
            assert!((values[1].unwrap() - 25000.).abs() < 1000., "{values:?}");
        }
    }
    #[test]
    fn weighted_state_rejects_damage_and_incompatible_accuracy() {
        let mut s = PercentileSketch::Weighted(Weighted {
            accuracy: None,
            points: vec![(1., 2.)],
        });
        let bytes = s.to_bytes();
        for n in 0..bytes.len() {
            assert!(PercentileSketch::from_bytes(&bytes[..n]).is_err())
        }
        for i in [4, 16, 24] {
            let mut bad = bytes.clone();
            bad[i..i + 8].copy_from_slice(&f64::NAN.to_le_bytes());
            assert!(PercentileSketch::from_bytes(&bad).is_err());
        }
        let other = PercentileSketch::Weighted(Weighted {
            accuracy: Some(0.1),
            points: vec![(1., 2.)],
        });
        assert!(s.merge(&other).is_err());
    }
}
