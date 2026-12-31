use std::collections::HashSet;

use ahash::{AHashMap, AHashSet};
use arrow::array::{
    Array, ArrayRef, AsArray, LargeListArray, ListArray, MapArray, RecordBatch, StringViewArray,
    StructArray,
};
use arrow::datatypes::{
    DataType, Date32Type, Int8Type, Int16Type, Int32Type, Int64Type, SchemaRef, UInt8Type,
    UInt16Type, UInt32Type, UInt64Type,
};
use kaveon_core::{
    BatchOperator, KaveonError, MemoryReservation, OperatorMemoryAccount, ReservationSlab, Result,
};

use crate::columnar_aggregate::ColumnarGroups;

use crate::aggregate::AggregateValue;

/// A row of up to two columns as fixed-width words plus a null mask: integers
/// and dates as their bits, text through the operator's interner. No
/// allocation per row, one hash per row.
type CompactKey = (u64, u64, u8);
const COMPACT_KEY_BYTES: u64 = 40;

pub struct DistinctOperator {
    source: Box<dyn BatchOperator>,
    int_words: AHashMap<i64, u64>,
    group_words: AHashMap<(u64, i64), u64>,
    int_storage: Option<MemoryReservation>,
    seen: HashSet<Vec<AggregateValue>>,
    compact: AHashSet<CompactKey>,
    /// Text values seen so far, each with the word that stands for it in a
    /// compact key; dictionary codes resolve through it per batch, so equal
    /// text compares equal across batches whose dictionaries differ.
    interned: AHashMap<Box<str>, u64>,
    /// The columnar table for every column set the columnar aggregate
    /// carries (up to eight keys of integer, date, boolean, text or
    /// dictionary type): DISTINCT is the grouped aggregate with nothing to
    /// accumulate. `None` before the first batch; `Some(None)` once a
    /// batch showed a shape it does not carry.
    columnar: Option<Option<ColumnarGroups>>,
    growth: Option<MemoryReservation>,
    growth_reserved_at: usize,
    memory: Option<OperatorMemoryAccount>,
    reservations: ReservationSlab,
}

impl DistinctOperator {
    /// A signed word index and six low bits identify every i64. The
    /// shifted index can never equal i64::MIN, leaving a separate word
    /// for NULL within each group. Retain first occurrences in input order.
    fn keep_words<K: Copy + Eq + std::hash::Hash>(
        array: &ArrayRef,
        words: &mut AHashMap<K, u64>,
        storage: &mut Option<MemoryReservation>,
        memory: Option<&OperatorMemoryAccount>,
        key_at: impl Fn(usize, i64) -> K,
    ) -> Result<Vec<u32>> {
        let values = array.as_primitive::<Int64Type>();
        let keys = values.values();
        let mut keep = Vec::new();
        let mut row = 0;
        while row < keys.len() {
            let index = if values.is_null(row) {
                i64::MIN
            } else {
                keys[row] >> 6
            };
            let key = key_at(row, index);
            if words.len() == words.capacity() && !words.contains_key(&key) {
                // Reserve the replacement while the old allocation is live.
                let slots = (words.len() as u64 + 1)
                    .next_power_of_two()
                    .saturating_mul(2)
                    .max(4);
                let slot_bytes = std::mem::size_of::<(K, u64)>() as u64 + 1;
                let next = memory
                    .map(|m| m.reserve(slots.saturating_mul(slot_bytes).saturating_add(64)))
                    .transpose()?;
                words.reserve(1);
                *storage = next;
            }
            let word = words.entry(key).or_default();
            if index == i64::MIN {
                if *word == 0 {
                    *word = 1;
                    keep.push(row as u32);
                }
                row += 1;
                continue;
            }
            loop {
                let bit = 1u64 << (keys[row] & 63);
                if *word & bit == 0 {
                    *word |= bit;
                    keep.push(row as u32);
                }
                row += 1;
                if row == keys.len()
                    || keys[row] >> 6 != index
                    || values.is_null(row)
                    || key_at(row, index) != key
                {
                    break;
                }
            }
        }
        Ok(keep)
    }

    fn keep_int64(&mut self, array: &ArrayRef) -> Result<Vec<u32>> {
        Self::keep_words(
            array,
            &mut self.int_words,
            &mut self.int_storage,
            self.memory.as_ref(),
            |_, index| index,
        )
    }

    fn keep_grouped_int64(&mut self, batch: &RecordBatch) -> Result<Option<Vec<u32>>> {
        if batch.num_columns() != 2 {
            return Ok(None);
        }
        let (ids, labels) = match (batch.column(0).data_type(), batch.column(1).data_type()) {
            (DataType::Int64, _) => (batch.column(0), batch.column(1)),
            (_, DataType::Int64) => (batch.column(1), batch.column(0)),
            _ => return Ok(None),
        };
        // Only intern referenced labels. A sliced dictionary can still
        // reference a large backing array, with different codes per batch.
        let groups = match labels.data_type() {
            DataType::Utf8 => self.label_ids(labels.as_string::<i32>().iter())?,
            DataType::Utf8View => self.label_ids(
                labels
                    .as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("Utf8View label array")
                    .iter(),
            )?,
            DataType::Dictionary(key, value)
                if **key == DataType::Int32 && **value == DataType::Utf8 =>
            {
                let dict = labels.as_dictionary::<Int32Type>();
                let values = dict.values().as_string::<i32>();
                self.label_ids(dict.keys().iter().map(|code| {
                    let i = code? as usize;
                    values.is_valid(i).then(|| values.value(i))
                }))?
            }
            _ => return Ok(None),
        };
        Self::keep_words(
            ids,
            &mut self.group_words,
            &mut self.int_storage,
            self.memory.as_ref(),
            |row, index| (groups[row], index),
        )
        .map(Some)
    }

    fn label_ids<'a>(&mut self, labels: impl Iterator<Item = Option<&'a str>>) -> Result<Vec<u64>> {
        // Intern IDs start at zero. Reserve the otherwise unreachable
        // u64::MAX for NULL, distinct from the empty string.
        let mut previous = None;
        let mut id = u64::MAX;
        let mut ids = Vec::with_capacity(labels.size_hint().0);
        for label in labels {
            if previous != label {
                id = match label {
                    Some(text) => self.intern(text)?,
                    None => u64::MAX,
                };
                previous = label;
            }
            ids.push(id);
        }
        Ok(ids)
    }

    /// The rows of `batch` that are new to this operator, through the
    /// columnar table, or None when the batch has a shape it does not
    /// carry.
    fn keep_by_columnar(&mut self, batch: &RecordBatch) -> Result<Option<Vec<u32>>> {
        if self.columnar.is_none() {
            let types = batch
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type().clone())
                .collect::<Vec<_>>();
            let carried = !types.is_empty()
                && types.len() <= crate::columnar_aggregate::MAX_KEYS
                && types.iter().all(crate::columnar_aggregate::supports_key);
            self.columnar = Some(if carried {
                ColumnarGroups::new(&types, &[])
            } else {
                None
            });
        }
        let Some(Some(groups)) = self.columnar.as_mut() else {
            return Ok(None);
        };
        let rows = batch.num_rows();
        let slot_bytes = groups.slot_bytes();
        // The batch's worst case — every row a new key, plus its text — is
        // held while it is applied; the actual cost is charged after.
        let worst = if let Some(memory) = &self.memory {
            let doubling = groups.growth_bytes(rows);
            if doubling != 0 && groups.capacity() != self.growth_reserved_at {
                drop(self.growth.take());
                self.growth = Some(memory.reserve(doubling)?);
                self.growth_reserved_at = groups.capacity();
            }
            let key_bytes = batch
                .columns()
                .iter()
                .map(|array| array.get_array_memory_size() as u64)
                .sum::<u64>();
            Some(
                memory.reserve(
                    (rows as u64)
                        .saturating_mul(slot_bytes)
                        .saturating_add(groups.auxiliary_bytes())
                        .saturating_add(key_bytes),
                )?,
            )
        } else {
            None
        };
        let (kept, new_bytes) = groups.push_batch_new_rows(batch.columns(), rows)?;
        if let Some(memory) = &self.memory {
            self.reservations.reserve(
                memory,
                (kept.len() as u64)
                    .saturating_mul(slot_bytes)
                    .saturating_add(new_bytes),
            )?;
        }
        drop(worst);
        Ok(Some(kept))
    }

    pub fn new(source: Box<dyn BatchOperator>) -> Self {
        Self {
            source,
            int_words: AHashMap::new(),
            group_words: AHashMap::new(),
            int_storage: None,
            seen: HashSet::new(),
            compact: AHashSet::new(),
            interned: AHashMap::new(),
            memory: None,
            columnar: None,
            growth: None,
            growth_reserved_at: 0,
            reservations: ReservationSlab::default(),
        }
    }

    fn intern(&mut self, text: &str) -> Result<u64> {
        if let Some(word) = self.interned.get(text) {
            return Ok(*word);
        }
        if let Some(memory) = &self.memory {
            self.reservations.reserve(memory, 64 + text.len() as u64)?;
        }
        let word = self.interned.len() as u64;
        self.interned.insert(Box::from(text), word);
        Ok(word)
    }

    /// One word per row for a column the compact path can carry, or None
    /// when the column's type needs the general path.
    fn column_words(&mut self, array: &ArrayRef) -> Result<Option<Vec<Option<u64>>>> {
        let rows = array.len();
        macro_rules! primitive {
            ($t:ty) => {{
                let values = array.as_primitive::<$t>();
                Some(
                    (0..rows)
                        .map(|row| (!values.is_null(row)).then(|| values.value(row) as i64 as u64))
                        .collect(),
                )
            }};
        }
        Ok(match array.data_type() {
            DataType::Int8 => primitive!(Int8Type),
            DataType::Int16 => primitive!(Int16Type),
            DataType::Int32 => primitive!(Int32Type),
            DataType::Int64 => primitive!(Int64Type),
            DataType::UInt8 => primitive!(UInt8Type),
            DataType::UInt16 => primitive!(UInt16Type),
            DataType::UInt32 => primitive!(UInt32Type),
            DataType::UInt64 => primitive!(UInt64Type),
            DataType::Date32 => primitive!(Date32Type),
            DataType::Boolean => {
                let values = array.as_boolean();
                Some(
                    (0..rows)
                        .map(|row| (!values.is_null(row)).then(|| values.value(row) as u64))
                        .collect(),
                )
            }
            DataType::Utf8 => {
                let values = array.as_string::<i32>();
                let mut words = Vec::with_capacity(rows);
                for row in 0..rows {
                    words.push(if values.is_null(row) {
                        None
                    } else {
                        Some(self.intern(values.value(row))?)
                    });
                }
                Some(words)
            }
            DataType::Utf8View => {
                let values = array
                    .as_any()
                    .downcast_ref::<StringViewArray>()
                    .expect("Utf8View array");
                let mut words = Vec::with_capacity(rows);
                for row in 0..rows {
                    words.push(if values.is_null(row) {
                        None
                    } else {
                        Some(self.intern(values.value(row))?)
                    });
                }
                Some(words)
            }
            DataType::Dictionary(key_type, values)
                if key_type.as_ref() == &DataType::Int32 && values.as_ref() == &DataType::Utf8 =>
            {
                let dictionary = array.as_dictionary::<Int32Type>();
                let values = dictionary.values().as_string::<i32>();
                let mut by_code = Vec::with_capacity(values.len());
                for index in 0..values.len() {
                    by_code.push(if values.is_null(index) {
                        None
                    } else {
                        Some(self.intern(values.value(index))?)
                    });
                }
                let keys = dictionary.keys();
                Some(
                    (0..rows)
                        .map(|row| {
                            if keys.is_null(row) {
                                None
                            } else {
                                by_code[keys.value(row) as usize]
                            }
                        })
                        .collect(),
                )
            }
            _ => None,
        })
    }

    /// The rows of `batch` that are new to this operator, through compact
    /// keys, or None when the batch has a shape the compact path does not
    /// carry (more than two columns, or a type it cannot pack).
    fn keep_by_compact_keys(&mut self, batch: &RecordBatch) -> Result<Option<Vec<u32>>> {
        if batch.num_columns() == 0 || batch.num_columns() > 2 {
            return Ok(None);
        }
        let Some(first) = self.column_words(batch.column(0))? else {
            return Ok(None);
        };
        let second = match batch.num_columns() {
            2 => match self.column_words(batch.column(1))? {
                Some(words) => Some(words),
                None => return Ok(None),
            },
            _ => None,
        };
        let mut keep = Vec::new();
        for row in 0..batch.num_rows() {
            let (a, a_null) = first[row].map_or((0, 1), |word| (word, 0));
            let (b, b_null) = second
                .as_ref()
                .map_or((0, 0), |words| words[row].map_or((0, 2), |word| (word, 0)));
            let key = (a, b, a_null | b_null);
            if let Some(memory) = &self.memory
                && self.compact.capacity() >= 1 << 16
                && self.compact.len() == self.compact.capacity()
            {
                // The set doubles; the old table lives until the copy is done.
                self.reservations
                    .reserve(memory, (self.compact.capacity() as u64).saturating_mul(24))?;
            }
            if self.compact.insert(key) {
                if let Some(memory) = &self.memory {
                    self.reservations.reserve(memory, COMPACT_KEY_BYTES)?;
                }
                keep.push(row as u32);
            }
        }
        Ok(Some(keep))
    }

    pub fn with_memory(mut self, memory: OperatorMemoryAccount) -> Self {
        self.memory = Some(memory);
        self
    }
}

impl BatchOperator for DistinctOperator {
    fn schema(&self) -> &SchemaRef {
        self.source.schema()
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        loop {
            let Some(batch) = self.source.next_batch()? else {
                self.int_words = AHashMap::new();
                self.int_storage = None;
                self.group_words = AHashMap::new();
                self.seen = HashSet::new();
                self.compact = AHashSet::new();
                self.interned = AHashMap::new();
                self.columnar = None;
                self.growth = None;
                self.growth_reserved_at = 0;
                self.reservations.clear();
                return Ok(None);
            };
            let _workspace = self
                .memory
                .as_ref()
                .map(|memory| {
                    memory.reserve(
                        (batch.get_array_memory_size() as u64)
                            .saturating_mul(3)
                            .saturating_add((batch.num_rows() as u64).saturating_mul(32)),
                    )
                })
                .transpose()?;
            let num_cols = batch.num_columns();
            let num_rows = batch.num_rows();

            // Every column set the columnar table carries deduplicates
            // there; a batch of at most two packable columns of other types
            // through compact keys; otherwise dictionary columns first
            // collapse to one row per distinct key combination, so the
            // value extraction below touches a handful of rows instead of
            // every row.
            let kept = if num_cols == 1 && batch.column(0).data_type() == &DataType::Int64 {
                Some(self.keep_int64(batch.column(0))?)
            } else if let Some(kept) = self.keep_grouped_int64(&batch)? {
                Some(kept)
            } else {
                match self.keep_by_columnar(&batch)? {
                    Some(kept) => Some(kept),
                    None => self.keep_by_compact_keys(&batch)?,
                }
            };
            let (mut keep, candidates) = match kept {
                Some(keep) => (keep, Vec::new()),
                None => (
                    Vec::new(),
                    distinct_rows_by_code(&batch).unwrap_or_else(|| (0..num_rows as u32).collect()),
                ),
            };
            for row in candidates {
                let row = row as usize;
                let key: Vec<AggregateValue> = (0..num_cols)
                    .map(|col| extract_value(batch.column(col), row))
                    .collect::<Result<_>>()?;
                if !self.seen.contains(&key) {
                    if let Some(memory) = &self.memory {
                        let bytes = key.iter().fold(128_u64, |bytes, value| {
                            bytes.saturating_add(64).saturating_add(match value {
                                AggregateValue::Binary(value) => value.len() as u64,
                                AggregateValue::Utf8(value) => value.len() as u64,
                                _ => 0,
                            })
                        });
                        self.reservations.reserve(memory, bytes)?;
                    }
                    self.seen.insert(key);
                    keep.push(row as u32);
                }
            }

            if keep.is_empty() {
                continue;
            }

            let indices = arrow::array::UInt32Array::from(keep);
            let columns = batch
                .columns()
                .iter()
                .map(|col| {
                    arrow::compute::take(col, &indices, None)
                        .map_err(|e| KaveonError::Execution(format!("distinct take: {e}")))
                })
                .collect::<Result<Vec<_>>>()?;

            return Ok(Some(RecordBatch::try_new(batch.schema(), columns)?));
        }
    }
}

/// The most dictionary cells a batch is coded through; wider combinations
/// fall back to per-row extraction.
const MAX_CODED_CELLS: usize = 1 << 16;

/// When every column is an `Int32`-keyed dictionary, the first row of each
/// distinct key combination in this batch (nulls included), in row order.
fn distinct_rows_by_code(batch: &RecordBatch) -> Option<Vec<u32>> {
    let mut dictionaries = Vec::with_capacity(batch.num_columns());
    let mut cells = 1_usize;
    for column in batch.columns() {
        if !matches!(column.data_type(), DataType::Dictionary(key, _) if key.as_ref() == &DataType::Int32)
        {
            return None;
        }
        let dictionary = column.as_dictionary::<Int32Type>();
        // One extra cell per column stands for its null key.
        cells = cells.checked_mul(dictionary.values().len() + 1)?;
        if cells > MAX_CODED_CELLS {
            return None;
        }
        dictionaries.push(dictionary);
    }
    let mut seen = vec![false; cells];
    let mut rows = Vec::new();
    for row in 0..batch.num_rows() {
        let mut code = 0_usize;
        for dictionary in &dictionaries {
            let width = dictionary.values().len() + 1;
            let keys = dictionary.keys();
            let component = if keys.is_null(row) {
                width - 1
            } else {
                keys.value(row) as usize
            };
            code = code * width + component;
        }
        if !seen[code] {
            seen[code] = true;
            rows.push(row as u32);
        }
    }
    Some(rows)
}

/// Convert a scalar cell to the canonical equality key shared by distinct
/// execution paths, including window-frame distinct aggregates.
///
/// Nested values use a stable, type-tagged textual key. Arrays retain their
/// element order, rows retain field order and names, and maps sort their
/// entry keys before encoding so logically equal maps do not depend on input
/// insertion order.
pub(crate) fn complex_value_key(array: &dyn Array, row: usize) -> Result<String> {
    Ok(format!(
        "\\0nested:{:?}:{}",
        array.data_type(),
        nested_value_token(array, row)?
    ))
}

fn nested_value_token(array: &dyn Array, row: usize) -> Result<String> {
    if array.is_null(row) {
        return Ok("null".to_owned());
    }
    match array.data_type() {
        DataType::List(_) => {
            let list = array
                .as_any()
                .downcast_ref::<ListArray>()
                .ok_or_else(|| KaveonError::Execution("LIST key is not a ListArray".into()))?;
            let values = list.value(row);
            let mut items = Vec::with_capacity(values.len());
            for index in 0..values.len() {
                items.push(nested_value_token(values.as_ref(), index)?);
            }
            Ok(format!("[{}]", items.join(",")))
        }
        DataType::LargeList(_) => {
            let list = array
                .as_any()
                .downcast_ref::<LargeListArray>()
                .ok_or_else(|| {
                    KaveonError::Execution("LARGE LIST key is not a LargeListArray".into())
                })?;
            let values = list.value(row);
            let mut items = Vec::with_capacity(values.len());
            for index in 0..values.len() {
                items.push(nested_value_token(values.as_ref(), index)?);
            }
            Ok(format!("[{}]", items.join(",")))
        }
        DataType::Struct(_) => {
            let record = array
                .as_any()
                .downcast_ref::<StructArray>()
                .ok_or_else(|| KaveonError::Execution("ROW key is not a StructArray".into()))?;
            let mut fields = Vec::with_capacity(record.num_columns());
            for (field, values) in record.fields().iter().zip(record.columns()) {
                fields.push(format!(
                    "{}={}",
                    field.name(),
                    nested_value_token(values.as_ref(), row)?
                ));
            }
            Ok(format!("{{{}}}", fields.join(",")))
        }
        DataType::Map(_, _) => {
            let map = array
                .as_any()
                .downcast_ref::<MapArray>()
                .ok_or_else(|| KaveonError::Execution("MAP key is not a MapArray".into()))?;
            let start = map.value_offsets()[row] as usize;
            let end = map.value_offsets()[row + 1] as usize;
            let mut entries = Vec::with_capacity(end.saturating_sub(start));
            for index in start..end {
                let key = nested_value_token(map.keys().as_ref(), index)?;
                let value = nested_value_token(map.values().as_ref(), index)?;
                entries.push(format!("{key}=>{value}"));
            }
            entries.sort();
            Ok(format!("{{{}}}", entries.join(",")))
        }
        _ => Ok(format!("{:?}", extract_value(array, row)?)),
    }
}

pub(crate) fn extract_value(array: &dyn Array, row: usize) -> Result<AggregateValue> {
    if array.is_null(row) {
        return Ok(AggregateValue::Null);
    }
    match array.data_type() {
        DataType::Dictionary(key_type, _) if key_type.as_ref() == &DataType::Int32 => {
            let dictionary = array.as_dictionary::<Int32Type>();
            extract_value(
                dictionary.values().as_ref(),
                dictionary.keys().value(row) as usize,
            )
        }
        DataType::Boolean => Ok(AggregateValue::Bool(array.as_boolean().value(row))),
        DataType::Int8 => Ok(AggregateValue::Int32(
            array
                .as_primitive::<arrow::datatypes::Int8Type>()
                .value(row) as i32,
        )),
        DataType::Int16 => Ok(AggregateValue::Int32(
            array
                .as_primitive::<arrow::datatypes::Int16Type>()
                .value(row) as i32,
        )),
        DataType::Int32 => Ok(AggregateValue::Int32(
            array
                .as_primitive::<arrow::datatypes::Int32Type>()
                .value(row),
        )),
        DataType::Int64 => Ok(AggregateValue::Int64(
            array
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(row),
        )),
        DataType::UInt8 => Ok(AggregateValue::Int32(
            array
                .as_primitive::<arrow::datatypes::UInt8Type>()
                .value(row) as i32,
        )),
        DataType::UInt16 => Ok(AggregateValue::Int32(
            array
                .as_primitive::<arrow::datatypes::UInt16Type>()
                .value(row) as i32,
        )),
        DataType::UInt32 => Ok(AggregateValue::Int64(
            array
                .as_primitive::<arrow::datatypes::UInt32Type>()
                .value(row) as i64,
        )),
        DataType::UInt64 => Ok(AggregateValue::Int64(
            array
                .as_primitive::<arrow::datatypes::UInt64Type>()
                .value(row) as i64,
        )),
        DataType::List(_) | DataType::LargeList(_) | DataType::Map(_, _) | DataType::Struct(_) => {
            Ok(AggregateValue::Utf8(complex_value_key(array, row)?))
        }
        DataType::Date32 => Ok(AggregateValue::Int32(
            array
                .as_primitive::<arrow::datatypes::Date32Type>()
                .value(row),
        )),
        DataType::Date64 => Ok(AggregateValue::Int64(
            array
                .as_primitive::<arrow::datatypes::Date64Type>()
                .value(row),
        )),
        DataType::Timestamp(unit, _) => Ok(AggregateValue::Int64(match unit {
            arrow::datatypes::TimeUnit::Second => array
                .as_primitive::<arrow::datatypes::TimestampSecondType>()
                .value(row),
            arrow::datatypes::TimeUnit::Millisecond => array
                .as_primitive::<arrow::datatypes::TimestampMillisecondType>()
                .value(row),
            arrow::datatypes::TimeUnit::Microsecond => array
                .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
                .value(row),
            arrow::datatypes::TimeUnit::Nanosecond => array
                .as_primitive::<arrow::datatypes::TimestampNanosecondType>()
                .value(row),
        })),
        DataType::Decimal128(_, scale) => Ok(AggregateValue::Decimal128(
            array
                .as_primitive::<arrow::datatypes::Decimal128Type>()
                .value(row),
            *scale,
        )),
        DataType::Float32 => {
            let value = array
                .as_primitive::<arrow::datatypes::Float32Type>()
                .value(row) as f64;
            Ok(AggregateValue::Float64Bits(if value == 0.0 {
                0
            } else if value.is_nan() {
                f64::NAN.to_bits()
            } else {
                value.to_bits()
            }))
        }
        DataType::Float64 => {
            let v = array
                .as_primitive::<arrow::datatypes::Float64Type>()
                .value(row);
            Ok(AggregateValue::Float64Bits(if v == 0.0 {
                0
            } else if v.is_nan() {
                f64::NAN.to_bits()
            } else {
                v.to_bits()
            }))
        }
        DataType::Binary => Ok(AggregateValue::Binary(
            array.as_binary::<i32>().value(row).to_vec(),
        )),
        DataType::Utf8 => Ok(AggregateValue::Utf8(
            array
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("Utf8 array")
                .value(row)
                .to_owned(),
        )),
        DataType::LargeUtf8 => Ok(AggregateValue::Utf8(
            array
                .as_any()
                .downcast_ref::<arrow::array::LargeStringArray>()
                .expect("LargeUtf8 array")
                .value(row)
                .to_owned(),
        )),
        DataType::Utf8View => Ok(AggregateValue::Utf8(
            array
                .as_any()
                .downcast_ref::<StringViewArray>()
                .expect("Utf8View array")
                .value(row)
                .to_owned(),
        )),
        dt => Err(KaveonError::Execution(format!(
            "DISTINCT not supported for type {dt}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, DictionaryArray, Int32Array, StringArray, StringViewArray};
    use arrow::datatypes::{Field, Schema};

    use super::*;

    struct Input {
        schema: SchemaRef,
        batches: VecDeque<RecordBatch>,
    }

    impl BatchOperator for Input {
        fn schema(&self) -> &SchemaRef {
            &self.schema
        }
        fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
            Ok(self.batches.pop_front())
        }
    }

    fn dictionary(keys: Vec<Option<i32>>, values: &[&str]) -> ArrayRef {
        Arc::new(DictionaryArray::<Int32Type>::new(
            Int32Array::from(keys),
            Arc::new(StringArray::from(values.to_vec())),
        ))
    }

    fn rows(batches: &[RecordBatch]) -> Vec<Vec<Option<String>>> {
        let mut rows = Vec::new();
        for batch in batches {
            let columns: Vec<ArrayRef> = batch
                .columns()
                .iter()
                .map(|column| arrow::compute::cast(column, &DataType::Utf8).unwrap())
                .collect();
            for row in 0..batch.num_rows() {
                rows.push(
                    columns
                        .iter()
                        .map(|column| {
                            let column = column.as_string::<i32>();
                            (!column.is_null(row)).then(|| column.value(row).to_owned())
                        })
                        .collect(),
                );
            }
        }
        rows
    }

    #[test]
    fn dictionary_batches_are_distinct_by_value_across_differing_dictionaries() {
        let dictionary_type =
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
        let schema = Arc::new(Schema::new(vec![
            Field::new("region", dictionary_type.clone(), true),
            Field::new("platform", dictionary_type, true),
        ]));
        // The same values sit under different keys in the second batch, whose
        // dictionary also carries an entry no row references.
        let first = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                dictionary(
                    vec![Some(0), Some(1), Some(0), None, Some(0)],
                    &["Asia", "Europe"],
                ),
                dictionary(
                    vec![Some(0), Some(0), Some(0), Some(1), Some(1)],
                    &["Web", "Mobile"],
                ),
            ],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                dictionary(vec![Some(2), Some(1), None], &["Europe", "Africa", "Asia"]),
                dictionary(vec![Some(1), Some(1), Some(0)], &["Mobile", "Web"]),
            ],
        )
        .unwrap();
        let mut distinct = DistinctOperator::new(Box::new(Input {
            schema,
            batches: VecDeque::from(vec![first, second]),
        }));
        let mut output = Vec::new();
        while let Some(batch) = distinct.next_batch().unwrap() {
            output.push(batch);
        }
        let text = |value: &str| Some(value.to_owned());
        assert_eq!(
            rows(&output),
            vec![
                vec![text("Asia"), text("Web")],
                vec![text("Europe"), text("Web")],
                vec![None, text("Mobile")],
                vec![text("Asia"), text("Mobile")],
                vec![text("Africa"), text("Web")],
            ]
        );
    }

    #[test]
    fn three_columns_of_mixed_types_deduplicate_through_the_columnar_table() {
        // Text, integer and date — more columns than the compact path
        // packs — across batches whose duplicates straddle the boundary:
        // one row per distinct triple, in first-seen order, nulls distinct
        // from values; and a column type the table does not carry falls
        // back to the compact path with the same answer.
        let schema = Arc::new(Schema::new(vec![
            Field::new("phone", DataType::Utf8, true),
            Field::new("user", DataType::Int64, false),
            Field::new("day", DataType::Date32, false),
        ]));
        let batch = |phones: Vec<Option<&str>>, users: Vec<i64>, days: Vec<i32>| {
            RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(StringArray::from(phones)),
                    Arc::new(arrow::array::Int64Array::from(users)),
                    Arc::new(arrow::array::Date32Array::from(days)),
                ],
            )
            .unwrap()
        };
        let first = batch(
            vec![Some("a"), Some("a"), None, Some("b")],
            vec![1, 1, 1, 2],
            vec![10, 10, 10, 11],
        );
        let second = batch(
            vec![Some("a"), None, Some("b"), None],
            vec![1, 1, 2, 1],
            vec![10, 10, 12, 10],
        );
        let mut distinct = DistinctOperator::new(Box::new(Input {
            schema: schema.clone(),
            batches: VecDeque::from(vec![first, second]),
        }));
        let mut output = Vec::new();
        while let Some(batch) = distinct.next_batch().unwrap() {
            output.push(batch);
        }
        let text = |value: &str| Some(value.to_owned());
        assert_eq!(
            rows(&output),
            vec![
                vec![text("a"), text("1"), text("1970-01-11")],
                vec![None, text("1"), text("1970-01-11")],
                vec![text("b"), text("2"), text("1970-01-12")],
                vec![text("b"), text("2"), text("1970-01-13")],
            ]
        );
    }

    #[test]
    fn a_large_distinct_reserves_in_slabs_not_per_key() {
        // 400 000 distinct (text, integer) keys: the budget is charged in
        // 64 KiB slabs, so the pool sees hundreds of reservations, not one
        // per key, and everything is released at the end.
        let rows = 400_000;
        let schema = Arc::new(Schema::new(vec![
            Field::new("phrase", DataType::Utf8, true),
            Field::new("user", DataType::Int64, false),
        ]));
        let batches = (0..rows / 8192 + 1)
            .map(|chunk| {
                let start = chunk * 8192;
                let end = rows.min(start + 8192);
                RecordBatch::try_new(
                    schema.clone(),
                    vec![
                        Arc::new(StringArray::from_iter(
                            (start..end).map(|n| Some(format!("phrase {}", n % 50_000))),
                        )),
                        Arc::new(arrow::array::Int64Array::from_iter_values(
                            (start..end).map(|n| n as i64),
                        )),
                    ],
                )
                .unwrap()
            })
            .collect::<VecDeque<_>>();
        let pool = kaveon_core::QueryMemoryPool::new("distinct-slabs", 256 * 1024 * 1024).unwrap();
        let account = pool.operator("distinct").unwrap();
        let mut distinct =
            DistinctOperator::new(Box::new(Input { schema, batches })).with_memory(account.clone());
        let mut kept = 0;
        while let Some(batch) = distinct.next_batch().unwrap() {
            kept += batch.num_rows();
        }
        assert_eq!(kept, rows);
        let calls = account.snapshot().reservation_calls;
        assert!(calls < 2_000, "{calls} reservation calls for {rows} keys");
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn grouped_words_match_tuple_set_for_sliced_strings_and_views() {
        use arrow::array::Int64Array;
        let names = [
            None,
            Some(""),
            Some("東京"),
            Some("a long out-of-line label"),
        ];
        let mut pairs = (0..4096i64)
            .map(|i| {
                let label = names[(i as usize / 73) % names.len()];
                let value = match i % 97 {
                    0 => None,
                    1 => Some(i64::MIN),
                    2 => Some(i64::MAX),
                    _ => Some(i % 193 - 96),
                };
                (label, value)
            })
            .collect::<Vec<_>>();
        pairs.extend_from_within(..);
        let mut seen = HashSet::new();
        let expected = pairs
            .iter()
            .enumerate()
            .filter_map(|(i, pair)| seen.insert(*pair).then_some(i))
            .collect::<Vec<_>>();
        let labels = pairs.iter().map(|p| p.0).collect::<Vec<_>>();
        let ids = Int64Array::from_iter(pairs.iter().map(|p| p.1));
        for text in [
            Arc::new(StringArray::from(labels.clone())) as ArrayRef,
            Arc::new(StringViewArray::from(labels.clone())),
        ] {
            let schema = Arc::new(Schema::new(vec![
                Field::new("label", text.data_type().clone(), true),
                Field::new("id", DataType::Int64, true),
            ]));
            let batch =
                RecordBatch::try_new(schema.clone(), vec![text, Arc::new(ids.clone())]).unwrap();
            let mut op = DistinctOperator::new(Box::new(Input {
                schema,
                batches: VecDeque::new(),
            }));
            let mut actual = Vec::new();
            for offset in (0..pairs.len()).step_by(103) {
                let slice = batch.slice(offset, 103.min(pairs.len() - offset));
                let selected = op.keep_grouped_int64(&slice).unwrap().unwrap();
                actual.extend(selected.into_iter().map(|row| offset + row as usize));
            }
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn grouped_int64_preserves_nulls_and_remapped_dictionary_labels() {
        use arrow::array::Int64Array;
        for reverse in [false, true] {
            let mut fields = vec![
                Field::new(
                    "surface",
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new("id", DataType::Int64, true),
            ];
            if reverse {
                fields.reverse();
            }
            let schema = Arc::new(Schema::new(fields));
            let make = |labels: ArrayRef, ids: Vec<Option<i64>>| {
                let mut arrays = vec![labels, Arc::new(Int64Array::from(ids))];
                if reverse {
                    arrays.reverse();
                }
                RecordBatch::try_new(schema.clone(), arrays).unwrap()
            };
            let first = make(
                dictionary(
                    vec![Some(0), Some(1), Some(0), None, Some(0), Some(1), None],
                    &["a", "b"],
                ),
                vec![Some(1), Some(1), Some(1), Some(1), None, None, None],
            );
            let second = make(
                dictionary(
                    vec![Some(0), Some(1), None, None, Some(0), Some(1), Some(1)],
                    &["b", "a"],
                ),
                vec![
                    Some(1),
                    None,
                    None,
                    Some(1),
                    Some(i64::MIN),
                    Some(i64::MIN),
                    Some(i64::MAX),
                ],
            );
            let mut op = DistinctOperator::new(Box::new(Input {
                schema,
                batches: VecDeque::from([first, second]),
            }));
            let first = op.next_batch().unwrap().unwrap();
            assert_eq!(first.num_rows(), 6);
            let second = op.next_batch().unwrap().unwrap();
            let id = usize::from(!reverse);
            assert_eq!(
                second
                    .column(id)
                    .as_primitive::<Int64Type>()
                    .values()
                    .as_ref(),
                &[i64::MIN, i64::MIN, i64::MAX]
            );
            assert_eq!(
                second
                    .column(1 - id)
                    .as_dictionary::<Int32Type>()
                    .keys()
                    .values()
                    .as_ref(),
                &[0, 1, 1]
            );
            assert!(op.next_batch().unwrap().is_none());
        }
    }

    #[test]
    fn int64_words_match_first_occurrences_in_sliced_batches() {
        use arrow::array::Int64Array;
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let mut input = vec![
            None,
            Some(i64::MIN),
            Some(i64::MAX),
            Some(-1),
            Some(0),
            Some(-64),
            Some(63),
            None,
            Some(64),
            Some(-65),
            Some(-1),
        ];
        input.extend((-8192..8192).map(Some));
        input.extend((0..4096i64).map(|i| Some(i.wrapping_mul(0x6a09e667f3bcc909))));
        input.extend_from_within(..);
        let mut seen = HashSet::new();
        let expected = input
            .iter()
            .copied()
            .filter(|v| seen.insert(*v))
            .collect::<Vec<_>>();
        let array = Int64Array::from(input);
        let batches = (0..array.len())
            .step_by(151)
            .map(|offset| {
                RecordBatch::try_new(
                    schema.clone(),
                    vec![Arc::new(array.slice(offset, 151.min(array.len() - offset)))],
                )
                .unwrap()
            })
            .collect();
        // Each slice retains the full backing array in the workspace charge.
        let pool = kaveon_core::QueryMemoryPool::new("word-slices", 2 << 20).unwrap();
        let mut op = DistinctOperator::new(Box::new(Input { schema, batches }))
            .with_memory(pool.operator("words").unwrap());
        let mut actual = Vec::new();
        while let Some(batch) = op.next_batch().unwrap() {
            actual.extend(batch.column(0).as_primitive::<Int64Type>().iter());
        }
        assert_eq!(actual, expected);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn int64_sparse_growth_respects_the_pool() {
        let pool = kaveon_core::QueryMemoryPool::new("word-limit", 1024).unwrap();
        let mut op = DistinctOperator::new(Box::new(Input {
            schema: Arc::new(Schema::empty()),
            batches: VecDeque::new(),
        }))
        .with_memory(pool.operator("words").unwrap());
        let dense: ArrayRef = Arc::new(arrow::array::Int64Array::from_iter_values(0..1024));
        assert_eq!(op.keep_int64(&dense).unwrap().len(), 1024);
        assert_eq!(op.int_words.len(), 16);
        let sparse: ArrayRef = Arc::new(arrow::array::Int64Array::from_iter_values(
            (0..1024).map(|v| v * 64),
        ));
        assert!(op.keep_int64(&sparse).is_err());
        drop(op);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn compact_keys_distinguish_nulls_and_zero_across_batches() {
        use arrow::array::Int64Array;
        let schema = Arc::new(Schema::new(vec![
            Field::new("user", DataType::Int64, true),
            Field::new("day", DataType::Int32, true),
        ]));
        let batch = |users: Vec<Option<i64>>, days: Vec<Option<i32>>| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(users)),
                    Arc::new(Int32Array::from(days)),
                ],
            )
            .unwrap()
        };
        let first = batch(
            vec![Some(0), None, Some(0), Some(-1), None],
            vec![Some(0), Some(0), None, Some(0), None],
        );
        let second = batch(vec![Some(0), None, Some(7)], vec![Some(0), Some(0), None]);
        let mut distinct = DistinctOperator::new(Box::new(Input {
            schema: Arc::clone(&schema),
            batches: VecDeque::from(vec![first, second]),
        }));
        let mut output = Vec::new();
        while let Some(batch) = distinct.next_batch().unwrap() {
            output.push(batch);
        }
        let text = |value: &str| Some(value.to_owned());
        assert_eq!(
            rows(&output),
            vec![
                vec![text("0"), text("0")],
                vec![None, text("0")],
                vec![text("0"), None],
                vec![text("-1"), text("0")],
                vec![None, None],
                vec![text("7"), None],
            ]
        );
    }

    #[test]
    fn mixed_plain_and_dictionary_columns_take_the_row_path() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "region",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("day", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                dictionary(
                    vec![Some(0), Some(0), Some(1), Some(0)],
                    &["Asia", "Europe"],
                ),
                Arc::new(StringArray::from(vec!["d1", "d1", "d1", "d2"])),
            ],
        )
        .unwrap();
        assert!(distinct_rows_by_code(&batch).is_none());
        let mut distinct = DistinctOperator::new(Box::new(Input {
            schema,
            batches: VecDeque::from(vec![batch]),
        }));
        let output = distinct.next_batch().unwrap().unwrap();
        assert_eq!(output.num_rows(), 3);
        assert!(distinct.next_batch().unwrap().is_none());
    }

    #[test]
    fn utf8_view_values_are_distinct_by_text_across_batches() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "region",
            DataType::Utf8View,
            true,
        )]));
        let first = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringViewArray::from(vec![
                Some("east"),
                Some("west"),
            ]))],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringViewArray::from(vec![
                Some("east"),
                None,
                Some("north"),
            ]))],
        )
        .unwrap();
        let mut distinct = DistinctOperator::new(Box::new(Input {
            schema,
            batches: VecDeque::from(vec![first, second]),
        }));
        let mut output = Vec::new();
        while let Some(batch) = distinct.next_batch().unwrap() {
            output.push(batch);
        }

        assert_eq!(
            rows(&output),
            vec![
                vec![Some("east".into())],
                vec![Some("west".into())],
                vec![None],
                vec![Some("north".into())]
            ]
        );
    }
}
