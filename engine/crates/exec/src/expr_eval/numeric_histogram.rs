use super::*;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug)]
struct Bin {
    center: f64,
    weight: f64,
    prev: Option<usize>,
    next: Option<usize>,
}

fn invalid(message: &str) -> KaveonError {
    KaveonError::InvalidFunctionArgument(message.into())
}

// Weighted increase in squared error if the bin and its right neighbor merge.
// Sort nonnegative costs by their IEEE bits, breaking ties from the left.
fn candidate(bins: &[Bin], i: usize) -> Option<(u64, usize)> {
    let a = bins[i];
    let b = bins[a.next?];
    let delta = a.center - b.center;
    let cost = delta * delta * a.weight * b.weight / (a.weight + b.weight);
    Some((cost.abs().to_bits(), i))
}

// Keep a linked list in sorted order and update only the two neighboring
// costs after a merge. This avoids rescanning every bin on every iteration.
fn compress(bins: &mut [Bin], limit: usize) -> Result<()> {
    if bins.len() <= limit {
        return Ok(());
    }
    let mut costs: BTreeSet<_> = (0..bins.len()).filter_map(|i| candidate(bins, i)).collect();
    for _ in limit..bins.len() {
        let (_, i) = costs
            .pop_first()
            .ok_or_else(|| invalid("missing histogram pair"))?;
        let a = bins[i];
        let j = a
            .next
            .ok_or_else(|| invalid("missing histogram neighbor"))?;
        let b = bins[j];
        for index in [a.prev, Some(j)].into_iter().flatten() {
            if let Some(key) = candidate(bins, index) {
                costs.remove(&key);
            }
        }
        let weight = a.weight + b.weight;
        let center = (a.center * a.weight + b.center * b.weight) / weight;
        if !center.is_finite() || !weight.is_finite() || center < a.center || center > b.center {
            return Err(invalid(
                "histogram merge requires a finite center between its inputs",
            ));
        }
        bins[i] = Bin {
            center,
            weight,
            prev: a.prev,
            next: b.next,
        };
        if let Some(k) = b.next {
            bins[k].prev = Some(i);
        }
        for index in [a.prev, Some(i)].into_iter().flatten() {
            if let Some(key) = candidate(bins, index) {
                costs.insert(key);
            }
        }
    }
    Ok(())
}

// Keep the previous centroids plus a buffer of 100 new observations.
// Folding the entire input at once changes the grouping of larger samples.
const BUFFER: usize = 100;
fn compact(bins: &mut Vec<Bin>, limit: usize) -> Result<()> {
    bins.sort_unstable_by(|a, b| a.center.total_cmp(&b.center));
    bins.dedup_by(|b, a| {
        if a.center == b.center {
            a.weight += b.weight;
            true
        } else {
            false
        }
    });
    let len = bins.len();
    for (i, bin) in bins.iter_mut().enumerate() {
        bin.prev = i.checked_sub(1);
        bin.next = (i + 1 < len).then_some(i + 1);
    }
    compress(bins, limit)?;

    let mut next = Some(0);
    let mut n = 0;
    while let Some(i) = next {
        next = bins[i].next;
        bins[n] = bins[i];
        n += 1;
    }
    bins.truncate(n);
    Ok(())
}

pub(super) fn evaluate(args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    let bad = || {
        KaveonError::FunctionNotFound(
            "numeric_histogram requires a bucket count and numeric values".into(),
        )
    };
    let [counts, groups] = args else {
        return Err(bad());
    };
    if !matches!(groups.data_type(), DataType::List(_))
        || counts.len() != rows
        || groups.len() != rows
        || !(counts.data_type().is_signed_integer() || counts.data_type() == &DataType::Null)
    {
        return Err(bad());
    }
    let groups = groups.as_list::<i32>();
    if !matches!(groups.values().data_type(),DataType::Struct(fields) if fields.len()==2) {
        return Err(bad());
    }
    let pairs = groups.values().as_struct();
    let ty = if pairs.column(0).data_type() == &DataType::Float64 {
        DataType::Float64
    } else {
        DataType::Float32
    };
    if [pairs.column(0), pairs.column(1)]
        .iter()
        .any(|a| !a.data_type().is_numeric() && a.data_type() != &DataType::Null)
    {
        return Err(bad());
    }
    reserve_expansion(
        "numeric_histogram",
        pairs.column(0).len() as u64 * 192 + pairs.column(1).len() as u64 * 8,
        rows,
    )?;
    let counts = compute::cast(counts, &DataType::Int64)?;
    let counts = counts.as_primitive::<Int64Type>();
    let keys = compute::cast(pairs.column(0), &ty)?;
    let keys = compute::cast(&keys, &DataType::Float64)?;
    let keys = keys.as_primitive::<Float64Type>();
    let weights = compute::cast(pairs.column(1), &DataType::Float64)?;
    let weights = weights.as_primitive::<Float64Type>();
    let mut centers = Vec::new();
    let mut totals = Vec::new();
    let mut valid = Vec::with_capacity(rows);
    let mut offsets = vec![0i32];
    for row in 0..rows {
        let before = centers.len();
        if !groups.is_null(row) && !counts.is_null(row) {
            let mut bins = Vec::new();
            let limit = usize::try_from(counts.value(row)).unwrap_or(0);
            for i in groups.value_offsets()[row] as usize..groups.value_offsets()[row + 1] as usize
            {
                if pairs.is_null(i) || weights.is_null(i) || keys.is_null(i) {
                    continue;
                }
                let weight = weights.value(i);
                if bins.len() == limit.saturating_add(BUFFER) {
                    compact(&mut bins, limit)?;
                }
                let center = keys.value(i);
                if !center.is_finite() || !weight.is_finite() {
                    return Err(invalid("non-finite histogram input"));
                }
                if limit < 2 {
                    return Err(invalid("numeric_histogram requires at least two buckets"));
                }
                bins.push(Bin {
                    center,
                    weight,
                    prev: None,
                    next: None,
                });
            }
            if !bins.is_empty() {
                compact(&mut bins, limit)?;
                for bin in bins {
                    centers.push(bin.center);
                    totals.push(bin.weight);
                }
            }
        }
        valid.push(centers.len() != before);
        offsets
            .push(i32::try_from(centers.len()).map_err(|_| invalid("histogram output too large"))?);
    }
    // Map keys cannot have a validity mask, even an all-valid mask
    // introduced by Arrow's floating point cast on an empty batch.
    let output = |v: Vec<f64>| -> ArrayRef {
        if ty == DataType::Float32 {
            Arc::new(arrow::array::Float32Array::from_iter_values(
                v.into_iter().map(|x| x as f32),
            ))
        } else {
            Arc::new(Float64Array::from(v))
        }
    };
    map_from_columns(
        output(centers),
        output(totals),
        arrow::buffer::OffsetBuffer::new(offsets.into()),
        Some(arrow::buffer::NullBuffer::from(valid)),
    )
}
