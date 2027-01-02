//! Delta snapshot reconciliation shared by local and cloud readers.
//! Unsupported reader features fail explicitly; they are never silently ignored.
use crate::object_reader::{error, relative_path, storage_error};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use arrow::json::LineDelimitedWriter;
use arrow::record_batch::RecordBatch;
use futures::TryStreamExt;
use kaveon_core::{FileColumnStatistics, FileStatistics, Result, StoragePredicate};
use object_store::{ObjectStore, path::Path};
use parquet::arrow::{ParquetRecordBatchStreamBuilder, async_reader::ParquetObjectReader};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_LOG_BYTES: usize = 64 * 1024 * 1024;
const MAX_METADATA_OBJECTS: usize = 100_000;
const MAX_ACTIVE_PATH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DeltaSnapshot {
    pub version: u64,
    pub files: Vec<Path>,
    pub schema: Option<SchemaRef>,
    /// What the add action recorded about each active file, in the order
    /// of `files`.
    pub details: Vec<DeltaFileDetail>,
    /// Delta logical field name to Parquet physical field name. Empty when
    /// the table uses the ordinary name-preserving layout.
    pub physical_columns: BTreeMap<String, String>,
}

pub(crate) fn physical_name<'a>(
    logical: &'a str,
    mapping: &'a BTreeMap<String, String>,
) -> &'a str {
    mapping.get(logical).map_or(logical, String::as_str)
}

pub(crate) fn physical_predicate(
    predicate: &StoragePredicate,
    mapping: &BTreeMap<String, String>,
) -> StoragePredicate {
    let physical = |column: &str| physical_name(column, mapping).to_owned();
    match predicate {
        StoragePredicate::Compare { column, op, value } => StoragePredicate::Compare {
            column: physical(column),
            op: *op,
            value: value.clone(),
        },
        StoragePredicate::IsNull { column } => StoragePredicate::IsNull {
            column: physical(column),
        },
        StoragePredicate::IsNotNull { column } => StoragePredicate::IsNotNull {
            column: physical(column),
        },
        StoragePredicate::In { column, values } => StoragePredicate::In {
            column: physical(column),
            values: values.clone(),
        },
        StoragePredicate::Like {
            column,
            pattern,
            negated,
            case_insensitive,
        } => StoragePredicate::Like {
            column: physical(column),
            pattern: pattern.clone(),
            negated: *negated,
            case_insensitive: *case_insensitive,
        },
        StoragePredicate::And(children) => StoragePredicate::And(
            children
                .iter()
                .map(|child| physical_predicate(child, mapping))
                .collect(),
        ),
        StoragePredicate::Or(children) => StoragePredicate::Or(
            children
                .iter()
                .map(|child| physical_predicate(child, mapping))
                .collect(),
        ),
        StoragePredicate::Not(child) => {
            StoragePredicate::Not(Box::new(physical_predicate(child, mapping)))
        }
    }
}

pub(crate) fn remap_batch(
    batch: RecordBatch,
    logical_schema: &SchemaRef,
    physical_columns: &BTreeMap<String, String>,
) -> Result<RecordBatch> {
    if logical_schema.fields().len() != batch.num_columns() {
        return Err(error(
            "Delta projected schema differs from its Parquet batch",
        ));
    }
    for (logical, actual) in logical_schema.fields().iter().zip(batch.schema().fields()) {
        let expected_name = physical_name(logical.name(), physical_columns);
        let logical_type = match logical.data_type() {
            DataType::Dictionary(_, value) => value.as_ref(),
            value => value,
        };
        let actual_type = match actual.data_type() {
            DataType::Dictionary(_, value) => value.as_ref(),
            value => value,
        };
        if actual.name() != expected_name || logical_type != actual_type {
            return Err(error(format!(
                "Delta mapped field '{}' does not match its Parquet batch",
                logical.name()
            )));
        }
    }
    RecordBatch::try_new(logical_schema.clone(), batch.columns().to_vec()).map_err(Into::into)
}

/// The facts a Delta add action carries about one data file besides its
/// path; each is absent when the writer did not record it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaFileDetail {
    pub size: Option<u64>,
    pub modification_time_ms: Option<i64>,
    /// The action's `stats` JSON text (`numRecords`, `minValues`,
    /// `maxValues`, `nullCount`).
    pub stats: Option<String>,
}

impl DeltaFileDetail {
    fn from_add(add: &Value) -> Self {
        Self {
            size: add.get("size").and_then(Value::as_u64),
            modification_time_ms: add.get("modificationTime").and_then(Value::as_i64),
            stats: match add.get("stats") {
                Some(Value::String(text)) => Some(text.clone()),
                Some(Value::Object(parsed)) => Some(Value::Object(parsed.clone()).to_string()),
                _ => match add.get("stats_parsed") {
                    Some(Value::Object(parsed)) => Some(Value::Object(parsed.clone()).to_string()),
                    _ => None,
                },
            },
        }
    }
}

impl DeltaSnapshot {
    /// For each active file, whether its add action's `stats` admit a row
    /// matching `predicate` (coerced for the logical schema): `false` only
    /// when the recorded bounds or null counts prove no row can match. A
    /// file without stats, or a snapshot without a schema, keeps every
    /// file.
    pub fn files_may_match(&self, predicate: &StoragePredicate) -> Vec<bool> {
        if !self.physical_columns.is_empty() {
            return vec![true; self.files.len()];
        }
        let Some(schema) = &self.schema else {
            return vec![true; self.files.len()];
        };
        let predicate = predicate.coerced_for(schema);
        let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        self.details
            .iter()
            .map(|detail| {
                let Some((rows, columns)) = crate::source_statistics::column_facts_from_delta_stats(
                    schema,
                    std::slice::from_ref(detail),
                ) else {
                    return true;
                };
                let file = FileStatistics {
                    path: String::new(),
                    rows,
                    bytes: 0,
                    columns: columns
                        .into_iter()
                        .map(|column| FileColumnStatistics {
                            min: column.min,
                            max: column.max,
                            null_count: column.nulls,
                        })
                        .collect(),
                };
                file.may_match(&names, &predicate)
            })
            .collect()
    }

    /// Whether every row in the pinned snapshot is proven to satisfy the
    /// predicate using only complete per-file Delta statistics. Missing or
    /// incomparable facts fail closed so callers can safely retain the
    /// ordinary filter operator.
    pub fn all_rows_match(&self, predicate: &StoragePredicate) -> bool {
        if !self.physical_columns.is_empty() {
            return false;
        }
        let Some(schema) = &self.schema else {
            return false;
        };
        if self.files.len() != self.details.len() {
            return false;
        }
        let predicate = predicate.coerced_for(schema);
        let names: Vec<String> = schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect();
        self.details.iter().all(|detail| {
            let Some((rows, columns)) = crate::source_statistics::column_facts_from_delta_stats(
                schema,
                std::slice::from_ref(detail),
            ) else {
                return false;
            };
            let file = FileStatistics {
                path: String::new(),
                rows,
                bytes: 0,
                columns: columns
                    .into_iter()
                    .map(|column| FileColumnStatistics {
                        min: column.min,
                        max: column.max,
                        null_count: column.nulls,
                    })
                    .collect(),
            };
            file.all_rows_match(&names, &predicate)
        })
    }
}

fn join_path(root: &Path, relative: &str) -> Result<Path> {
    Path::parse(if root.as_ref().is_empty() {
        relative.to_owned()
    } else {
        format!("{root}/{relative}")
    })
    .map_err(storage_error)
}

#[derive(Default)]
struct SnapshotState {
    timestamp_ntz: bool,
    column_mapping_protocol: bool,
    column_mapping_enabled: bool,
    files: BTreeMap<Path, DeltaFileDetail>,
    path_bytes: usize,
    schema: Option<SchemaRef>,
    physical_columns: BTreeMap<String, String>,
}

impl SnapshotState {
    // Metadata and protocol actions can appear in either order within a
    // commit or checkpoint. Validate after the entire version is applied.
    fn validate_features(&self) -> Result<()> {
        if self.column_mapping_enabled && !self.column_mapping_protocol {
            return Err(error(
                "Delta name-based column mapping requires its reader protocol feature",
            ));
        }
        if !self.timestamp_ntz
            && self.schema.as_ref().is_some_and(|s| {
                s.fields()
                    .iter()
                    .any(|f| matches!(f.data_type(), DataType::Timestamp(_, None)))
            })
        {
            return Err(error(
                "Delta timestamp_ntz requires the timestampNtz reader and writer feature",
            ));
        }
        Ok(())
    }

    fn restore_checkpoint_action(&mut self, action: &Value) -> Result<()> {
        // A checkpoint is a reconciled set, not an ordered transaction log.
        // Remove actions are retained tombstones, never operations to replay.
        let mut active = action.clone();
        if let Some(fields) = active.as_object_mut() {
            fields.remove("remove");
        }
        self.apply(&active)
    }
    fn apply(&mut self, action: &Value) -> Result<()> {
        if let Some(protocol) = action.get("protocol").filter(|v| !v.is_null()) {
            let minimum = protocol
                .get("minReaderVersion")
                .and_then(Value::as_u64)
                .ok_or_else(|| error("Delta protocol is missing minReaderVersion"))?;
            let mut column_mapping = false;
            self.timestamp_ntz = match minimum {
                1 if protocol
                    .get("readerFeatures")
                    .is_none_or(|f| f.is_null() || f.as_array().is_some_and(Vec::is_empty)) =>
                {
                    false
                }
                2 if matches!(
                    protocol.get("minWriterVersion").and_then(Value::as_u64),
                    Some(5 | 6)
                ) =>
                {
                    column_mapping = true;
                    false
                }
                2 if protocol.get("minWriterVersion").and_then(Value::as_u64) == Some(7) => {
                    let writers = protocol
                        .get("writerFeatures")
                        .and_then(Value::as_array)
                        .ok_or_else(|| error("Delta writer protocol 7 requires writerFeatures"))?;
                    if writers.iter().any(|feature| !feature.is_string()) {
                        return Err(error("Delta writerFeatures must contain strings"));
                    }
                    column_mapping = writers.iter().any(|f| f.as_str() == Some("columnMapping"));
                    false
                }
                3 if protocol.get("minWriterVersion").and_then(Value::as_u64) == Some(7) => {
                    let readers = protocol
                        .get("readerFeatures")
                        .and_then(Value::as_array)
                        .ok_or_else(|| error("Delta reader protocol 3 requires readerFeatures"))?;
                    let writers = protocol
                        .get("writerFeatures")
                        .and_then(Value::as_array)
                        .ok_or_else(|| error("Delta writer protocol 7 requires writerFeatures"))?;
                    if writers.iter().any(|feature| !feature.is_string()) {
                        return Err(error("Delta writerFeatures must contain strings"));
                    }
                    if readers
                        .iter()
                        .any(|f| !matches!(f.as_str(), Some("timestampNtz" | "columnMapping")))
                    {
                        return Err(error(
                            "unsupported Delta reader feature; supported features are timestampNtz and columnMapping",
                        ));
                    }
                    for feature in ["timestampNtz", "columnMapping"] {
                        let reader_declares = readers.iter().any(|f| f.as_str() == Some(feature));
                        let writer_declares = writers.iter().any(|f| f.as_str() == Some(feature));
                        if reader_declares != writer_declares {
                            return Err(error(format!(
                                "invalid Delta {feature} feature declarations"
                            )));
                        }
                    }
                    column_mapping = readers.iter().any(|f| f.as_str() == Some("columnMapping"));
                    readers
                        .iter()
                        .any(|feature| feature.as_str() == Some("timestampNtz"))
                }
                _ => {
                    return Err(error(
                        "unsupported Delta reader protocol or invalid feature list",
                    ));
                }
            };
            self.column_mapping_protocol = column_mapping;
        }
        if action.get("sidecar").is_some_and(|v| !v.is_null())
            || action
                .get("checkpointMetadata")
                .is_some_and(|v| !v.is_null())
        {
            return Err(error("Delta v2 checkpoint sidecars are not supported"));
        }
        if let Some(metadata) = action.get("metaData").filter(|v| !v.is_null()) {
            let schema_text = metadata.get("schemaString").and_then(Value::as_str);
            if metadata
                .pointer("/format/provider")
                .and_then(Value::as_str)
                .is_some_and(|s| s != "parquet")
            {
                return Err(error("Delta data format must be Parquet"));
            }
            let mapping_mode = metadata
                .pointer("/configuration/delta.columnMapping.mode")
                .and_then(Value::as_str)
                .unwrap_or("none");
            self.column_mapping_enabled = match mapping_mode {
                "none" => false,
                "name" => true,
                "id" => return Err(error("Delta id-based column mapping is not supported")),
                _ => return Err(error("invalid Delta column mapping mode")),
            };
            if let Some(schema) = schema_text {
                self.schema = Some(parse_schema(schema)?);
                self.physical_columns =
                    parse_physical_columns(schema, self.column_mapping_enabled)?;
            }
            if metadata
                .get("partitionColumns")
                .and_then(Value::as_array)
                .is_some_and(|v| !v.is_empty())
            {
                return Err(error(
                    "Delta partition-column reconstruction is not yet supported; refusing an incomplete schema",
                ));
            }
        }
        if let Some(add) = action.get("add").filter(|v| !v.is_null()) {
            if add.get("deletionVector").is_some_and(|v| !v.is_null()) {
                return Err(error("Delta deletion vectors are not supported"));
            }
            if add
                .get("partitionValues")
                .and_then(Value::as_object)
                .is_some_and(|v| !v.is_empty())
            {
                return Err(error(
                    "Delta partition-column reconstruction is not yet supported",
                ));
            }
            let path = action_path(add)?;
            let detail = DeltaFileDetail::from_add(add);
            if let Some(existing) = self.files.get_mut(&path) {
                *existing = detail;
            } else {
                let bytes = path
                    .as_ref()
                    .len()
                    .checked_add(128)
                    .and_then(|n| self.path_bytes.checked_add(n))
                    .ok_or_else(|| error("Delta active-file metadata size overflow"))?;
                if bytes > MAX_ACTIVE_PATH_BYTES {
                    return Err(error(
                        "Delta active-file metadata exceeds its 64 MiB budget",
                    ));
                }
                self.path_bytes = bytes;
                self.files.insert(path, detail);
            }
        }
        if let Some(remove) = action.get("remove").filter(|v| !v.is_null()) {
            let path = action_path(remove)?;
            if self.files.remove(&path).is_some() {
                self.path_bytes -= path.as_ref().len() + 128;
            }
        }
        Ok(())
    }
}

fn parse_schema(text: &str) -> Result<SchemaRef> {
    // Delta's logical strings must match the representation requested from
    // the Parquet reader; otherwise Utf8View batches fail schema validation.
    parse_schema_with_utf8_view(text, crate::parquet_reader::utf8_views_enabled())
}

fn parse_schema_with_utf8_view(text: &str, use_utf8_view: bool) -> Result<SchemaRef> {
    let value: Value = serde_json::from_str(text).map_err(storage_error)?;
    if value.get("type").and_then(Value::as_str) != Some("struct") {
        return Err(error("Delta schema must be a struct"));
    }
    let fields = value
        .get("fields")
        .and_then(Value::as_array)
        .ok_or_else(|| error("Delta schema has no fields"))?;
    let mut names = BTreeSet::new();
    let fields = fields
        .iter()
        .map(|field| {
            let name = field
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| error("Delta schema field has no name"))?;
            if !names.insert(name) {
                return Err(error("Delta schema has duplicate fields"));
            }
            let kind = field
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| error("nested Delta logical schemas are not yet supported"))?;
            let data_type = match kind {
                "byte" => DataType::Int8,
                "short" => DataType::Int16,
                "integer" => DataType::Int32,
                "long" => DataType::Int64,
                "float" => DataType::Float32,
                "double" => DataType::Float64,
                "boolean" => DataType::Boolean,
                "string" if use_utf8_view => DataType::Utf8View,
                "string" => DataType::Utf8,
                "binary" => DataType::Binary,
                "date" => DataType::Date32,
                "timestamp_ntz" => DataType::Timestamp(TimeUnit::Microsecond, None),
                "timestamp" => DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                value if value.starts_with("decimal(") && value.ends_with(')') => {
                    let (precision, scale) = value[8..value.len() - 1]
                        .split_once(',')
                        .ok_or_else(|| error("invalid Delta decimal type"))?;
                    let precision: u8 = precision.trim().parse().map_err(storage_error)?;
                    let scale: i8 = scale.trim().parse().map_err(storage_error)?;
                    if precision == 0 || precision > 38 || scale < 0 || scale as u8 > precision {
                        return Err(error("invalid Delta decimal precision/scale"));
                    }
                    DataType::Decimal128(precision, scale)
                }
                _ => return Err(error(format!("unsupported Delta logical type {kind}"))),
            };
            Ok(Field::new(
                name,
                data_type,
                field
                    .get("nullable")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Arc::new(Schema::new(fields)))
}

/// Fail closed when a table's logical schema requires reconstruction we do not
/// yet implement; SELECT * must never silently return an older physical schema.
pub(crate) fn validate_physical_schema(logical: &SchemaRef, physical: &SchemaRef) -> Result<()> {
    if logical.fields().len() != physical.fields().len()
        || logical
            .fields()
            .iter()
            .zip(physical.fields())
            .any(|(logical, physical)| {
                logical.name() != physical.name() || logical.data_type() != physical.data_type()
            })
    {
        return Err(error(format!(
            "Delta logical schema differs from its Parquet files; schema reconstruction is required (logical: {logical:?}; physical: {physical:?})"
        )));
    }
    Ok(())
}

pub(crate) fn validate_mapped_physical_schema(
    logical: &SchemaRef,
    physical: &SchemaRef,
    physical_columns: &BTreeMap<String, String>,
) -> Result<()> {
    if physical_columns.is_empty() {
        return validate_physical_schema(logical, physical);
    }
    if logical.fields().len() != physical.fields().len() {
        return Err(error(
            "Delta mapped logical schema differs from its Parquet files",
        ));
    }
    for field in logical.fields() {
        let physical_name = physical_columns.get(field.name()).ok_or_else(|| {
            error(format!(
                "Delta field '{}' has no physical mapping",
                field.name()
            ))
        })?;
        let physical_field = physical.field_with_name(physical_name).map_err(|_| {
            error(format!(
                "Delta physical field '{physical_name}' is missing from Parquet"
            ))
        })?;
        if field.data_type() != physical_field.data_type() {
            return Err(error(format!(
                "Delta mapped field '{}' has a different Parquet type",
                field.name()
            )));
        }
    }
    Ok(())
}

fn parse_physical_columns(text: &str, enabled: bool) -> Result<BTreeMap<String, String>> {
    if !enabled {
        return Ok(BTreeMap::new());
    }
    let value: Value = serde_json::from_str(text).map_err(storage_error)?;
    let fields = value
        .get("fields")
        .and_then(Value::as_array)
        .ok_or_else(|| error("Delta schema has no fields"))?;
    let mut physical_names = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut mapping = BTreeMap::new();
    for field in fields {
        let logical = field
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| error("Delta schema field has no name"))?;
        let physical = field
            .pointer("/metadata/delta.columnMapping.physicalName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                error(format!(
                    "Delta mapped field '{logical}' has no physical name"
                ))
            })?;
        let id = field
            .pointer("/metadata/delta.columnMapping.id")
            .and_then(Value::as_i64)
            .filter(|id| i32::try_from(*id).is_ok())
            .ok_or_else(|| {
                error(format!(
                    "Delta mapped field '{logical}' has no valid column id"
                ))
            })?;
        if !ids.insert(id) {
            return Err(error("Delta schema has duplicate column mapping ids"));
        }
        if !physical_names.insert(physical) {
            return Err(error("Delta schema has duplicate physical field names"));
        }
        mapping.insert(logical.to_owned(), physical.to_owned());
    }
    Ok(mapping)
}

fn action_path(action: &Value) -> Result<Path> {
    let value = action
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| error("Delta file action has no path"))?;
    // Delta paths are URI encoded. Decode once, then reject separators/traversal.
    let mut decoded = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let digits = bytes
                .get(i + 1..i + 3)
                .ok_or_else(|| error("invalid Delta path escape"))?;
            let text = std::str::from_utf8(digits).map_err(storage_error)?;
            decoded.push(u8::from_str_radix(text, 16).map_err(storage_error)?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(decoded).map_err(storage_error)?;
    if decoded.contains(':') || decoded.chars().any(char::is_control) {
        return Err(error("unsafe Delta file path"));
    }
    relative_path(&decoded)
}

fn version(name: &str) -> Option<u64> {
    (name.len() == 20 && name.bytes().all(|c| c.is_ascii_digit()))
        .then(|| name.parse().ok())
        .flatten()
}

pub async fn resolve_snapshot(
    store: Arc<dyn ObjectStore>,
    root: &Path,
    target: Option<u64>,
) -> Result<DeltaSnapshot> {
    let prefix = root.child("_delta_log");
    let mut listing = store.list(Some(&prefix));
    let mut commits = BTreeMap::new();
    let mut checkpoints: BTreeMap<u64, BTreeMap<(u32, u32), Path>> = BTreeMap::new();
    let mut count = 0;
    while let Some(meta) = listing.try_next().await.map_err(storage_error)? {
        count += 1;
        if count > MAX_METADATA_OBJECTS {
            return Err(error("Delta log listing exceeds metadata object limit"));
        }
        let Some(name) = meta.location.as_ref().strip_prefix(&format!("{prefix}/")) else {
            continue;
        };
        if name.contains('/') {
            continue;
        }
        if let Some(v) = name.strip_suffix(".json").and_then(version) {
            if target.is_none_or(|target| v <= target) {
                commits.insert(v, meta.location);
            }
            continue;
        }
        let parts = name.split('.').collect::<Vec<_>>();
        if parts.len() < 3 || parts[1] != "checkpoint" {
            continue;
        }
        let Some(v) = version(parts[0]) else {
            continue;
        };
        if target.is_some_and(|target| v > target) {
            continue;
        }
        let coordinates = match parts.as_slice() {
            [_, "checkpoint", "parquet"] => Some((1, 1)),
            [_, "checkpoint", part, total, "parquet"] => {
                part.parse::<u32>().ok().zip(total.parse::<u32>().ok())
            }
            _ => None,
        };
        if let Some((part, total)) = coordinates {
            if total == 0 || total > 10_000 || part == 0 || part > total {
                return Err(error("invalid Delta checkpoint part numbering"));
            }
            checkpoints
                .entry(v)
                .or_default()
                .insert((total, part), meta.location);
        }
    }
    let complete = checkpoints.iter().rev().find_map(|(&v, pieces)| {
        // A classic checkpoint takes precedence over multipart at the same version.
        for &(total, _) in pieces.keys() {
            if (1..=total).all(|part| pieces.contains_key(&(total, part))) {
                return Some((
                    v,
                    (1..=total)
                        .map(|part| pieces[&(total, part)].clone())
                        .collect::<Vec<_>>(),
                ));
            }
        }
        None
    });
    let latest = commits
        .keys()
        .next_back()
        .copied()
        .into_iter()
        .chain(complete.as_ref().map(|(v, _)| *v))
        .max()
        .ok_or_else(|| error("Delta transaction log contains no complete snapshot"))?;
    if target.is_some_and(|target| target != latest) {
        return Err(error("requested Delta version is not available"));
    }
    let mut state = SnapshotState::default();
    let start = if let Some((v, pieces)) = complete {
        for path in pieces {
            let meta = store.head(&path).await.map_err(storage_error)?;
            let reader = ParquetObjectReader::new(store.clone(), meta);
            let mut batches = ParquetRecordBatchStreamBuilder::new(reader)
                .await
                .map_err(storage_error)?
                .with_batch_size(1_024)
                .build()
                .map_err(storage_error)?;
            while let Some(batch) = batches.try_next().await.map_err(storage_error)? {
                let mut writer = LineDelimitedWriter::new(Vec::new());
                writer.write(&batch).map_err(storage_error)?;
                writer.finish().map_err(storage_error)?;
                for line in writer
                    .into_inner()
                    .split(|b| *b == b'\n')
                    .filter(|line| !line.is_empty())
                {
                    state.restore_checkpoint_action(
                        &serde_json::from_slice::<Value>(line).map_err(storage_error)?,
                    )?;
                }
            }
        }
        state.validate_features()?;
        v.checked_add(1)
            .ok_or_else(|| error("Delta version overflow"))?
    } else {
        0
    };
    for v in start..=latest {
        let path = commits
            .get(&v)
            .ok_or_else(|| error(format!("Delta JSON history is incomplete at version {v}")))?;
        let result = store.get(path).await.map_err(storage_error)?;
        if result.meta.size > MAX_LOG_BYTES {
            return Err(error("Delta JSON commit exceeds 64 MiB limit"));
        }
        let bytes = result.bytes().await.map_err(storage_error)?;
        if bytes.len() > MAX_LOG_BYTES {
            return Err(error("Delta JSON commit exceeds 64 MiB limit"));
        }
        for line in bytes.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            state.apply(&serde_json::from_slice::<Value>(line).map_err(storage_error)?)?;
        }
        state.validate_features()?;
    }
    let mut files = Vec::with_capacity(state.files.len());
    let mut details = Vec::with_capacity(state.files.len());
    for (path, detail) in state.files {
        files.push(join_path(root, path.as_ref())?);
        details.push(detail);
    }
    Ok(DeltaSnapshot {
        version: latest,
        schema: state.schema,
        files,
        details,
        physical_columns: state.physical_columns,
    })
}

pub(crate) fn blocking<T: Send + 'static>(
    future: impl std::future::Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(storage_error)?
            .block_on(future)
    })
    .join()
    .map_err(|_| error("Delta metadata worker panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaveon_core::{CompareOp, ScalarValue};
    use object_store::memory::InMemory;

    #[test]
    fn snapshot_proves_a_predicate_true_only_from_complete_file_bounds() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_date",
            DataType::Date32,
            true,
        )]));
        let make_snapshot = |stats: Option<&str>| DeltaSnapshot {
            version: 1,
            files: vec![Path::from("part.parquet")],
            schema: Some(Arc::clone(&schema)),
            details: vec![DeltaFileDetail {
                size: Some(10),
                modification_time_ms: Some(1),
                stats: stats.map(str::to_owned),
            }],
            physical_columns: BTreeMap::new(),
        };
        let in_2026 = StoragePredicate::And(vec![
            StoragePredicate::Compare {
                column: "event_date".into(),
                op: CompareOp::Ge,
                value: ScalarValue::Utf8("2026-01-01".into()),
            },
            StoragePredicate::Compare {
                column: "event_date".into(),
                op: CompareOp::Lt,
                value: ScalarValue::Utf8("2027-01-01".into()),
            },
        ]);
        let summer_only = StoragePredicate::Compare {
            column: "event_date".into(),
            op: CompareOp::Ge,
            value: ScalarValue::Utf8("2026-08-01".into()),
        };
        let complete = r#"{"numRecords":3,"minValues":{"event_date":"2026-07-04"},"maxValues":{"event_date":"2026-07-31"},"nullCount":{"event_date":0}}"#;

        let snapshot = make_snapshot(Some(complete));
        assert!(snapshot.all_rows_match(&in_2026));
        assert!(!snapshot.all_rows_match(&summer_only));
        assert!(!make_snapshot(None).all_rows_match(&in_2026));
        assert!(!make_snapshot(Some(
            r#"{"numRecords":3,"minValues":{"event_date":"2026-07-04"},"maxValues":{"event_date":"2026-07-31"}}"#
        ))
        .all_rows_match(&in_2026));
        assert!(!make_snapshot(Some(
            r#"{"numRecords":3,"minValues":{"event_date":"2026-07-04"},"maxValues":{"event_date":"2026-07-31"},"nullCount":{"event_date":1}}"#
        ))
        .all_rows_match(&in_2026));
    }

    #[test]
    fn delta_string_schema_matches_configured_parquet_utf8_representation() {
        let schema = r#"{"type":"struct","fields":[{"name":"label","type":"string","nullable":true,"metadata":{}}]}"#;
        let utf8 = parse_schema_with_utf8_view(schema, false).unwrap();
        let utf8_view = parse_schema_with_utf8_view(schema, true).unwrap();
        let physical_utf8 = Arc::new(Schema::new(vec![Field::new("label", DataType::Utf8, true)]));
        let physical_utf8_view = Arc::new(Schema::new(vec![Field::new(
            "label",
            DataType::Utf8View,
            true,
        )]));

        assert_eq!(utf8.field(0).data_type(), &DataType::Utf8);
        assert_eq!(utf8_view.field(0).data_type(), &DataType::Utf8View);
        assert!(validate_physical_schema(&utf8, &physical_utf8).is_ok());
        assert!(validate_physical_schema(&utf8_view, &physical_utf8_view).is_ok());
        assert!(validate_physical_schema(&utf8, &physical_utf8_view).is_err());
    }

    #[test]
    fn checkpoint_tombstones_do_not_replay_as_ordered_removals() {
        let mut state = SnapshotState::default();
        state
            .restore_checkpoint_action(&serde_json::json!({"add":{"path":"one.parquet"}}))
            .unwrap();
        state
            .restore_checkpoint_action(&serde_json::json!({"remove":{"path":"one.parquet"}}))
            .unwrap();
        assert_eq!(state.files.len(), 1);
        state
            .apply(&serde_json::json!({"remove":{"path":"one.parquet"}}))
            .unwrap();
        assert!(state.files.is_empty());
    }

    #[test]
    fn rejects_features_and_decoded_traversal() {
        for action in [
            serde_json::json!({"protocol":{"minReaderVersion":3}}),
            serde_json::json!({"add":{"path":"%2e%2e/escape"}}),
            serde_json::json!({"add":{"path":"file","deletionVector":{}}}),
        ] {
            assert!(SnapshotState::default().apply(&action).is_err());
        }
        let mut state = SnapshotState::default();
        state
            .apply(&serde_json::json!({"add":{"path":"data%20file.parquet"}}))
            .unwrap();
        assert!(state.files.contains_key(&Path::from("data file.parquet")));
    }

    #[test]
    fn protocol_three_column_mapping_does_not_imply_timestamp_ntz_support() {
        let protocol = serde_json::json!({
            "protocol": {
                "minReaderVersion": 3,
                "minWriterVersion": 7,
                "readerFeatures": ["columnMapping"],
                "writerFeatures": ["columnMapping"]
            }
        });
        let schema = serde_json::json!({
            "type":"struct",
            "fields":[{"name":"value","type":"long","nullable":true,"metadata":{
                "delta.columnMapping.id":1,"delta.columnMapping.physicalName":"col-value"
            }}]
        });
        let metadata = serde_json::json!({"metaData":{
            "schemaString":schema.to_string(),
            "configuration":{"delta.columnMapping.mode":"name"}
        }});
        let mut state = SnapshotState::default();
        state.apply(&protocol).unwrap();
        state.apply(&metadata).unwrap();
        assert!(state.validate_features().is_ok());
        assert_eq!(
            state.physical_columns.get("value").map(String::as_str),
            Some("col-value")
        );

        let timestamp_schema = serde_json::json!({
            "type":"struct",
            "fields":[{"name":"value","type":"timestamp_ntz","nullable":true,"metadata":{
                "delta.columnMapping.id":1,"delta.columnMapping.physicalName":"col-value"
            }}]
        });
        let timestamp_metadata = serde_json::json!({"metaData":{
            "schemaString":timestamp_schema.to_string(),
            "configuration":{"delta.columnMapping.mode":"name"}
        }});
        let mut timestamp_state = SnapshotState::default();
        timestamp_state.apply(&protocol).unwrap();
        timestamp_state.apply(&timestamp_metadata).unwrap();
        assert!(timestamp_state.validate_features().is_err());
    }
    #[tokio::test]
    async fn reconciles_versions_and_rejects_gaps() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let root = Path::from("table");
        store
            .put(
                &join_path(&root, "_delta_log/00000000000000000000.json").unwrap(),
                b"{\"add\":{\"path\":\"one.parquet\"}}".to_vec().into(),
            )
            .await
            .unwrap();
        store
            .put(
                &join_path(&root, "_delta_log/00000000000000000001.json").unwrap(),
                b"{\"remove\":{\"path\":\"one.parquet\"}}\n{\"add\":{\"path\":\"two.parquet\"}}"
                    .to_vec()
                    .into(),
            )
            .await
            .unwrap();
        assert_eq!(
            resolve_snapshot(store.clone(), &root, Some(0))
                .await
                .unwrap()
                .files,
            vec![root.child("one.parquet")]
        );
        let snapshot = resolve_snapshot(store.clone(), &root, None).await.unwrap();
        assert_eq!(snapshot.version, 1);
        assert_eq!(snapshot.files, vec![root.child("two.parquet")]);
        store
            .delete(&join_path(&root, "_delta_log/00000000000000000000.json").unwrap())
            .await
            .unwrap();
        assert!(resolve_snapshot(store, &root, None).await.is_err());
    }

    fn checkpoint(paths: Vec<&str>) -> Vec<u8> {
        use arrow::{
            array::{ArrayRef, StringArray, StructArray},
            datatypes::{DataType, Field, Schema},
            record_batch::RecordBatch,
        };
        let fields = vec![Arc::new(Field::new("path", DataType::Utf8, true))].into();
        let add: ArrayRef = Arc::new(StructArray::new(
            fields,
            vec![Arc::new(StringArray::from(paths))],
            None,
        ));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "add",
            add.data_type().clone(),
            true,
        )]));
        let batch = RecordBatch::try_new(schema.clone(), vec![add]).unwrap();
        let mut writer = parquet::arrow::ArrowWriter::try_new(Vec::new(), schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.into_inner().unwrap()
    }

    #[tokio::test]
    async fn checkpoint_restores_pruned_history_and_replays_tail() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let root = Path::from("table");
        store
            .put(
                &join_path(&root, "_delta_log/00000000000000000010.checkpoint.parquet").unwrap(),
                checkpoint(vec!["one.parquet", "sub/two.parquet"]).into(),
            )
            .await
            .unwrap();
        store
            .put(
                &join_path(&root, "_delta_log/00000000000000000011.json").unwrap(),
                b"{\"remove\":{\"path\":\"one.parquet\"}}".to_vec().into(),
            )
            .await
            .unwrap();
        let snapshot = resolve_snapshot(store.clone(), &root, None).await.unwrap();
        assert_eq!(snapshot.version, 11);
        assert_eq!(snapshot.files, vec![Path::from("table/sub/two.parquet")]);
        assert_eq!(
            resolve_snapshot(store, &root, Some(10))
                .await
                .unwrap()
                .files
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn multipart_checkpoint_requires_every_part() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let root = Path::from("table");
        store
            .put(
                &join_path(
                    &root,
                    "_delta_log/00000000000000000010.checkpoint.0000000001.0000000002.parquet",
                )
                .unwrap(),
                checkpoint(vec!["one.parquet"]).into(),
            )
            .await
            .unwrap();
        assert!(resolve_snapshot(store.clone(), &root, None).await.is_err());
        store
            .put(
                &join_path(
                    &root,
                    "_delta_log/00000000000000000010.checkpoint.0000000002.0000000002.parquet",
                )
                .unwrap(),
                checkpoint(vec!["two.parquet"]).into(),
            )
            .await
            .unwrap();
        let snapshot = resolve_snapshot(store.clone(), &root, None).await.unwrap();
        assert_eq!(snapshot.files.len(), 2);
        store
            .put(
                &join_path(&root, "_delta_log/00000000000000000012.json").unwrap(),
                b"{}".to_vec().into(),
            )
            .await
            .unwrap();
        assert!(
            resolve_snapshot(store, &root, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("version 11")
        );
    }
}
