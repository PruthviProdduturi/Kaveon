use crate::{ParquetBatchIterator, ParquetFileMetadata, ParquetReader, ScanMetrics, ScanPartition};
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use kaveon_core::{BatchSource, KaveonError, Result, ScalarValue, StoragePredicate};
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

const DEFAULT_BATCH_SIZE: usize = 8_192;
const MAX_CONFIGURED_BATCH_SIZE: usize = 65_536;
pub(crate) const BATCH_SIZE_ENV: &str = "KAVEON_DELTA_BATCH_SIZE";
#[cfg(test)]
const DELTA_VERSION_WIDTH: usize = 20;

/// A synchronous reader for a local Delta Lake table backed by Parquet files.
///
/// The reader replays JSON transaction-log actions to select the active files in
/// the latest snapshot. It deliberately rejects incomplete log histories rather
/// than returning a partial table.
pub struct DeltaTableReader {
    path: PathBuf,
    version: Option<u64>,
    snapshot: Option<Arc<crate::delta_snapshot::DeltaSnapshot>>,
    batch_size: usize,
    columns: Option<Vec<String>>,
    predicate: Option<StoragePredicate>,
    partition: Option<ScanPartition>,
    partition_file_range: Option<(usize, usize)>,
    metrics: ScanMetrics,
}

impl DeltaTableReader {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            version: None,
            snapshot: None,
            batch_size: configured_batch_size(std::env::var(BATCH_SIZE_ENV).ok().as_deref()),
            columns: None,
            predicate: None,
            partition: None,
            partition_file_range: None,
            metrics: ScanMetrics::default(),
        }
    }

    pub fn with_version(mut self, version: u64) -> Self {
        self.version = Some(version);
        if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.version != version)
        {
            self.snapshot = None;
        }
        self
    }

    /// Reuse the immutable snapshot already pinned by the query planner.
    /// This avoids replaying the same Delta transaction log for each split
    /// reader while keeping snapshot lifetime scoped to the owning query.
    pub fn with_snapshot(mut self, snapshot: Arc<crate::delta_snapshot::DeltaSnapshot>) -> Self {
        self.version = Some(snapshot.version);
        self.snapshot = Some(snapshot);
        self
    }

    pub fn snapshot_version(&self) -> Result<u64> {
        Ok(local_snapshot(&self.path, self.version)?.version)
    }

    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size;
        self
    }

    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = Some(columns);
        self
    }

    pub fn with_partition(mut self, partition: ScanPartition) -> Self {
        self.partition = Some(partition);
        self
    }

    /// Restrict this reader to a contiguous range within its assigned files.
    ///
    /// Distributed local read-ahead uses contiguous ranges so parallel readers
    /// can run concurrently while their batches are consumed in the same file
    /// order as one serial reader. The half-open bounds are checked against the
    /// files assigned by `with_partition` when the reader is opened.
    pub fn with_partition_file_range(mut self, start: usize, end: usize) -> Self {
        self.partition_file_range = Some((start, end));
        self
    }

    pub fn with_predicate(mut self, predicate: StoragePredicate) -> Self {
        self.predicate = Some(predicate);
        self
    }

    pub fn with_metrics(mut self, metrics: ScanMetrics) -> Self {
        self.metrics = metrics;
        self
    }

    /// The resolved snapshot: the version, its active files and the
    /// logical schema, from the transaction log alone.
    pub fn snapshot(&self) -> Result<crate::delta_snapshot::DeltaSnapshot> {
        match &self.snapshot {
            Some(snapshot) => Ok(snapshot.as_ref().clone()),
            None => local_snapshot(&self.path, self.version),
        }
    }

    pub fn metadata(&self) -> Result<ParquetFileMetadata> {
        let snapshot = self.snapshot()?;
        self.metadata_for_snapshot(snapshot)
    }

    /// Exact file statistics for an already resolved snapshot: every active
    /// file's footer, summed and merged, checked against the logical schema.
    pub fn metadata_for_snapshot(
        &self,
        snapshot: crate::delta_snapshot::DeltaSnapshot,
    ) -> Result<ParquetFileMetadata> {
        let files = snapshot
            .files
            .iter()
            .map(|path| self.path.join(path.as_ref()))
            .collect::<Vec<_>>();
        if files.is_empty() {
            return Ok(ParquetFileMetadata {
                schema: snapshot
                    .schema
                    .ok_or_else(|| delta_error("empty Delta snapshot has no logical schema"))?,
                row_count: 0,
                row_group_count: 0,
                profile: crate::FooterProfile::default(),
            });
        }
        let first = files
            .first()
            .ok_or_else(|| delta_error("Delta snapshot has no active files"))?;
        let mut metadata = ParquetReader::new(first).metadata()?;
        for path in files.iter().skip(1) {
            let next = ParquetReader::new(path).metadata()?;
            if next.schema != metadata.schema {
                return Err(delta_error(format!(
                    "Delta snapshot contains incompatible Parquet schema in '{}'",
                    path.display()
                )));
            }
            metadata.row_count = metadata
                .row_count
                .checked_add(next.row_count)
                .ok_or_else(|| delta_error("Delta row count overflow"))?;
            metadata.row_group_count = metadata
                .row_group_count
                .saturating_add(next.row_group_count);
            metadata.profile.merge(next.profile);
        }
        if let Some(schema) = snapshot.schema {
            crate::delta_snapshot::validate_mapped_physical_schema(
                &schema,
                &metadata.schema,
                &snapshot.physical_columns,
            )?;
            metadata.schema = schema;
        }
        Ok(metadata)
    }

    /// Resolves the latest local snapshot into its deterministic active-file order.
    ///
    /// This is intentionally metadata-only so coordinators can create distributed
    /// scan splits without opening or decoding every data file.
    pub fn active_file_paths(&self) -> Result<Vec<PathBuf>> {
        active_files_at(&self.path, self.version)
    }

    pub fn read(&self) -> Result<DeltaBatchIterator> {
        self.read_for_grouping(&[])
    }

    /// The immediate aggregate can consume dictionary keys directly. Other
    /// readers, including metadata and result projections, use logical types.
    pub fn read_for_grouping(&self, keys: &[String]) -> Result<DeltaBatchIterator> {
        if self.batch_size == 0 {
            return Err(delta_error("batch size must be greater than zero"));
        }
        if self
            .partition_file_range
            .is_some_and(|(start, end)| start > end)
        {
            return Err(delta_error("Delta partition file range start exceeds end"));
        }
        let snapshot_started = Instant::now();
        let snapshot = self.snapshot()?;
        let physical_columns = snapshot.physical_columns.clone();
        let all_files = snapshot
            .files
            .iter()
            .map(|path| self.path.join(path.as_ref()))
            .collect::<Vec<_>>();
        let snapshot_elapsed = snapshot_started.elapsed();
        if all_files.is_empty() {
            let schema = projected_schema(
                snapshot
                    .schema
                    .ok_or_else(|| delta_error("empty Delta snapshot has no logical schema"))?,
                self.columns.as_deref(),
            )?;
            return Ok(DeltaBatchIterator {
                files: vec![],
                dictionary_keys: Vec::new(),
                next_file: 0,
                current: None,
                schema,
                batch_size: self.batch_size,
                columns: self.columns.clone(),
                predicate: self.predicate.clone(),
                metrics: self.metrics.clone(),
                physical_columns,
            });
        }
        let schema_file = all_files
            .first()
            .cloned()
            .ok_or_else(|| delta_error("Delta snapshot has no active files"))?;
        // The add actions' stats rule files out before any footer is read.
        let admitted = match &self.predicate {
            Some(predicate) => snapshot.files_may_match(predicate),
            None => vec![true; all_files.len()],
        };
        let metrics = self.metrics.clone();
        metrics.snapshot_time(snapshot_elapsed);
        let mut skipped = 0u64;
        // File-level fan-out leaves workers idle when a Delta snapshot has
        // fewer active files than workers. Split those files by Parquet row
        // group instead, assigning every group to exactly one task partition.
        let split_row_groups = self
            .partition
            .filter(|partition| all_files.len() < partition.count);
        let mut files = Vec::new();
        let mut partition_ordinal = 0usize;
        for (index, path) in all_files.into_iter().enumerate() {
            if split_row_groups.is_none()
                && self
                    .partition
                    .is_some_and(|partition| !partition.contains(index))
            {
                continue;
            }
            let assigned_ordinal = partition_ordinal;
            partition_ordinal += 1;
            if self
                .partition_file_range
                .is_some_and(|(start, end)| assigned_ordinal < start || assigned_ordinal >= end)
            {
                continue;
            }
            if !admitted[index] {
                skipped += 1;
                continue;
            }
            let row_groups = match split_row_groups {
                Some(partition) => {
                    let count = ParquetReader::new(&path).metadata()?.row_group_count;
                    let groups = (0..count)
                        .filter(|group| partition.contains(*group))
                        .collect::<Vec<_>>();
                    if groups.is_empty() {
                        continue;
                    }
                    Some(groups)
                }
                None => None,
            };
            files.push(DeltaFileSlice { path, row_groups });
        }
        metrics.files_skipped(skipped);
        // Keep the first file unopened until the first batch. A partitioned
        // join can then push its exact build-side keys into this iterator
        // before any footer/row-group reader is created.
        let mut dictionary_candidates = keys.to_vec();
        if let Some(predicate) = &self.predicate {
            dictionary_candidates.extend(crate::scan_predicate::hidden_text_equality_columns(
                predicate,
                self.columns.as_deref(),
            ));
        }
        dictionary_candidates.sort_unstable();
        dictionary_candidates.dedup();
        let physical_candidates = dictionary_candidates
            .iter()
            .map(|name| crate::delta_snapshot::physical_name(name, &physical_columns).to_owned())
            .collect::<Vec<_>>();
        let (physical, physical_dictionary_keys) =
            ParquetReader::new(&schema_file).grouped_schema(&physical_candidates)?;
        let logical = if let Some(schema) = snapshot.schema {
            crate::delta_snapshot::validate_mapped_physical_schema(
                &schema,
                &physical,
                &physical_columns,
            )?;
            schema
        } else {
            physical
        };
        let logical_dictionary_keys = physical_dictionary_keys
            .iter()
            .map(|physical| {
                physical_columns
                    .iter()
                    .find_map(|(logical, mapped)| (mapped == physical).then(|| logical.clone()))
                    .unwrap_or_else(|| physical.clone())
            })
            .collect::<Vec<_>>();
        let projected = projected_schema(logical, self.columns.as_deref())?;
        let schema =
            crate::parquet_reader::dictionary_key_schema(&projected, &logical_dictionary_keys);
        Ok(DeltaBatchIterator {
            files,
            next_file: 0,
            current: None,
            schema,
            dictionary_keys: physical_dictionary_keys,
            batch_size: self.batch_size,
            columns: self.columns.clone(),
            predicate: self.predicate.clone(),
            metrics,
            physical_columns,
        })
    }
}

/// Keep 8K as the Engine default: a broader Trino exactness replay found that
/// larger batches can change floating-point SUM accumulation order on bounded
/// joined plans. The environment override remains available for controlled
/// workload qualification and is capped at 64K to bound batch allocation.
pub(crate) fn configured_batch_size(value: Option<&str>) -> usize {
    value
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|size| (1..=MAX_CONFIGURED_BATCH_SIZE).contains(size))
        .unwrap_or(DEFAULT_BATCH_SIZE)
}

fn projected_schema(schema: SchemaRef, columns: Option<&[String]>) -> Result<SchemaRef> {
    let Some(columns) = columns else {
        return Ok(schema);
    };
    let indices = crate::parquet_reader::projection_indices(&schema, columns)?;
    Ok(std::sync::Arc::new(schema.project(&indices)?))
}

pub struct DeltaBatchIterator {
    dictionary_keys: Vec<String>,
    files: Vec<DeltaFileSlice>,
    next_file: usize,
    current: Option<ParquetBatchIterator>,
    schema: SchemaRef,
    batch_size: usize,
    columns: Option<Vec<String>>,
    predicate: Option<StoragePredicate>,
    metrics: ScanMetrics,
    physical_columns: std::collections::BTreeMap<String, String>,
}

struct DeltaFileSlice {
    path: PathBuf,
    row_groups: Option<Vec<usize>>,
}

impl BatchSource for DeltaBatchIterator {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        loop {
            if let Some(reader) = self.current.as_mut()
                && let Some(batch) = reader.next_batch()?
            {
                return crate::delta_snapshot::remap_batch(
                    batch,
                    &self.schema,
                    &self.physical_columns,
                )
                .map(Some);
            }
            let Some(file) = self.files.get(self.next_file) else {
                return Ok(None);
            };
            let path = file.path.clone();
            let columns = self.columns.clone().unwrap_or_else(|| {
                self.schema
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect()
            });
            self.current = Some(
                configured_reader(
                    &path,
                    self.batch_size,
                    Some(&columns),
                    self.predicate.as_ref(),
                    self.metrics.clone(),
                    file.row_groups.as_deref(),
                    &self.physical_columns,
                )
                .with_dictionary_keys(&self.dictionary_keys)
                .read()?,
            );
            self.next_file += 1;
        }
    }

    fn apply_runtime_filter(&mut self, column: &str, values: &[ScalarValue]) -> Result<bool> {
        // The iterator has not opened a file when a partitioned join pushes
        // its build keys. Once a file is active, changing the predicate would
        // invalidate the pinned reader and is deliberately declined.
        if self.current.is_some() || values.is_empty() {
            return Ok(false);
        }
        let predicate = StoragePredicate::In {
            column: column.to_owned(),
            values: values.to_vec(),
        };
        self.predicate = Some(match self.predicate.take() {
            Some(existing) => StoragePredicate::And(vec![existing, predicate]),
            None => predicate,
        });
        self.metrics.runtime_filter_applied(values.len());
        Ok(true)
    }
}

impl DeltaBatchIterator {
    pub fn metrics(&self) -> ScanMetrics {
        self.metrics.clone()
    }
}

fn configured_reader(
    path: &Path,
    batch_size: usize,
    columns: Option<&Vec<String>>,
    predicate: Option<&StoragePredicate>,
    metrics: ScanMetrics,
    row_groups: Option<&[usize]>,
    physical_columns: &std::collections::BTreeMap<String, String>,
) -> ParquetReader {
    let mut reader = ParquetReader::new(path)
        .with_batch_size(batch_size)
        .with_metrics(metrics);
    if let Some(predicate) = predicate {
        reader = reader.with_predicate(crate::delta_snapshot::physical_predicate(
            predicate,
            physical_columns,
        ));
    }
    if let Some(row_groups) = row_groups {
        reader = reader.with_row_groups(row_groups.to_vec());
    }
    let columns = columns.map(|columns| {
        columns
            .iter()
            .map(|name| crate::delta_snapshot::physical_name(name, physical_columns).to_owned())
            .collect::<Vec<_>>()
    });
    match columns {
        Some(columns) => reader.with_columns(columns),
        None => reader,
    }
}

fn local_snapshot(
    table_path: &Path,
    version: Option<u64>,
) -> Result<crate::delta_snapshot::DeltaSnapshot> {
    let table = table_path.to_path_buf();
    let store = std::sync::Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(&table)
            .map_err(crate::object_reader::storage_error)?,
    );
    crate::delta_snapshot::blocking(async move {
        crate::delta_snapshot::resolve_snapshot(
            store,
            &object_store::path::Path::default(),
            version,
        )
        .await
    })
}

fn active_files_at(table_path: &Path, version: Option<u64>) -> Result<Vec<PathBuf>> {
    Ok(local_snapshot(table_path, version)?
        .files
        .into_iter()
        .map(|path| table_path.join(path.as_ref()))
        .collect())
}

#[cfg(test)]
fn active_files(table_path: &Path) -> Result<Vec<PathBuf>> {
    active_files_at(table_path, None)
}

fn delta_error(message: impl Into<String>) -> KaveonError {
    KaveonError::Storage(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_DIRECTORY_SEQUENCE: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    #[test]
    fn delta_batch_size_override_is_bounded_and_defaults_safely() {
        assert_eq!(configured_batch_size(None), DEFAULT_BATCH_SIZE);
        assert_eq!(configured_batch_size(Some(" 32768 ")), 32_768);
        assert_eq!(
            configured_batch_size(Some("65536")),
            MAX_CONFIGURED_BATCH_SIZE
        );
        for invalid in ["", "0", "65537", "not-a-number", "18446744073709551616"] {
            assert_eq!(
                configured_batch_size(Some(invalid)),
                DEFAULT_BATCH_SIZE,
                "{invalid:?}"
            );
        }
    }

    fn test_table() -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should follow the Unix epoch")
            .as_nanos();
        let sequence = TEST_DIRECTORY_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kaveon-delta-{}-{unique}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(path.join("_delta_log")).expect("test Delta log should be created");
        path
    }

    fn write_commit(table: &Path, version: usize, actions: &str) {
        let name = format!("{version:0DELTA_VERSION_WIDTH$}.json");
        fs::write(table.join("_delta_log").join(name), actions)
            .expect("test Delta commit should be written");
    }

    #[test]
    fn timestamp_ntz_preserves_epoch_micros_and_requires_both_features() {
        use arrow::array::TimestampMicrosecondArray;
        use parquet::arrow::ArrowWriter;
        use serde_json::json;
        let table = test_table();
        let batch = RecordBatch::try_from_iter([(
            "recorded",
            Arc::new(TimestampMicrosecondArray::from(vec![
                Some(-1),
                None,
                Some(1_234_567),
            ])) as arrow::array::ArrayRef,
        )])
        .unwrap();
        let mut writer = ArrowWriter::try_new(
            fs::File::create(table.join("times.parquet")).unwrap(),
            batch.schema(),
            None,
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let schema = json!({"type":"struct","fields":[{"name":"recorded","type":"timestamp_ntz","nullable":true,"metadata":{}}]});
        let meta = json!({"metaData":{"schemaString":schema.to_string()}});
        let add = json!({"add":{"path":"times.parquet"}});
        let protocol = json!({"protocol":{"minReaderVersion":3,"minWriterVersion":7,"readerFeatures":["timestampNtz"],"writerFeatures":["timestampNtz","appendOnly"]}});
        let reader = DeltaTableReader::new(&table);
        write_commit(&table, 0, &format!("{meta}\n{protocol}\n{add}"));
        let mut scan = reader.read().unwrap();
        assert_eq!(scan.next_batch().unwrap().unwrap(), batch);
        assert!(scan.next_batch().unwrap().is_none());
        drop(scan);
        for features in [
            json!([]),
            json!(["timestampNtz", "deletionVectors"]),
            json!(["columnMapping"]),
            json!([null]),
        ] {
            let mut bad = protocol.clone();
            bad["protocol"]["readerFeatures"] = features;
            write_commit(&table, 1, &bad.to_string());
            assert!(reader.snapshot().is_err());
        }
        let mut bad = protocol.clone();
        bad["protocol"]["writerFeatures"] = json!([]);
        write_commit(&table, 1, &bad.to_string());
        assert!(reader.snapshot().is_err());
        write_commit(
            &table,
            1,
            r#"{"protocol":{"minReaderVersion":1,"minWriterVersion":2}}"#,
        );
        assert!(reader.snapshot().is_err());
        write_commit(&table, 1, &meta.to_string());
        assert_eq!(reader.snapshot().unwrap().version, 1);
        fs::remove_dir_all(table).unwrap();
    }

    #[test]
    fn delta_name_column_mapping_projects_and_filters_logical_columns() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::compute::cast;
        use arrow::datatypes::{DataType, Field, Schema};
        use kaveon_core::{CompareOp, ScalarValue, StoragePredicate};
        use parquet::arrow::ArrowWriter;
        use serde_json::json;

        let table = test_table();
        let physical_schema = Arc::new(Schema::new(vec![
            Field::new("col-amount", DataType::Int64, true),
            Field::new("col-label", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            physical_schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![Some(1), Some(2), Some(3)])),
                Arc::new(StringArray::from(vec![
                    Some("one"),
                    Some("two"),
                    Some("three"),
                ])),
            ],
        )
        .unwrap();
        let mut writer = ArrowWriter::try_new(
            fs::File::create(table.join("mapped.parquet")).unwrap(),
            physical_schema,
            None,
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let schema = json!({
            "type": "struct",
            "fields": [
                {"name":"label","type":"string","nullable":true,"metadata":{"delta.columnMapping.id":2,"delta.columnMapping.physicalName":"col-label"}},
                {"name":"amount","type":"long","nullable":true,"metadata":{"delta.columnMapping.id":1,"delta.columnMapping.physicalName":"col-amount"}}
            ]
        });
        let metadata = json!({
            "metaData": {
                "schemaString": schema.to_string(),
                "configuration": {"delta.columnMapping.mode":"name"}
            }
        });
        let protocol = json!({"protocol":{"minReaderVersion":2,"minWriterVersion":5}});
        let add = json!({"add":{"path":"mapped.parquet"}});
        write_commit(&table, 0, &format!("{metadata}\n{protocol}\n{add}"));

        let mut scan = DeltaTableReader::new(&table)
            .with_columns(vec!["label".into(), "amount".into()])
            .with_predicate(StoragePredicate::Compare {
                column: "amount".into(),
                op: CompareOp::Ge,
                value: ScalarValue::Int64(2),
            })
            .read()
            .unwrap();
        assert_eq!(scan.schema().field(0).name(), "label");
        assert_eq!(scan.schema().field(1).name(), "amount");
        let result = scan.next_batch().unwrap().unwrap();
        assert_eq!(result.num_rows(), 2);
        let labels = cast(result.column(0), &DataType::Utf8).unwrap();
        let labels = labels.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(
            labels.iter().collect::<Vec<_>>(),
            vec![Some("two"), Some("three")]
        );
        assert_eq!(
            result
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values(),
            &[2, 3]
        );
        assert!(scan.next_batch().unwrap().is_none());
        let mut full_scan = DeltaTableReader::new(&table).read().unwrap();
        assert_eq!(full_scan.schema().field(0).name(), "label");
        assert_eq!(full_scan.schema().field(1).name(), "amount");
        let full_batch = full_scan.next_batch().unwrap().unwrap();
        assert_eq!(full_batch.num_rows(), 3);
        fs::remove_dir_all(table).unwrap();
    }

    #[test]
    fn grouped_delta_scan_preserves_values_across_dictionary_and_plain_files() {
        use arrow::{
            array::{Array, StringArray},
            datatypes::{DataType, Field, Schema},
        };
        use parquet::{arrow::ArrowWriter, file::properties::WriterProperties};
        use std::sync::Arc;
        let table = test_table();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "region",
            DataType::Utf8,
            true,
        )]));
        let mut expected = Vec::new();
        for (file, values) in [
            ("a", [Some("north"), None, Some("west")]),
            ("b", [None, Some("east"), Some("north")]),
        ] {
            let rows: Vec<_> = values.into_iter().cycle().take(12_000).collect();
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![Arc::new(StringArray::from(rows.clone()))],
            )
            .unwrap();
            expected.extend(rows);
            let props = WriterProperties::builder()
                .set_dictionary_enabled(file == "a")
                .set_max_row_group_size(6000)
                .build();
            let mut writer = ArrowWriter::try_new(
                fs::File::create(table.join(format!("{file}.parquet"))).unwrap(),
                schema.clone(),
                Some(props),
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }
        write_commit(
            &table,
            0,
            "{\"add\":{\"path\":\"a.parquet\"}}\n{\"add\":{\"path\":\"b.parquet\"}}",
        );
        let reader = DeltaTableReader::new(&table);
        assert_eq!(reader.read().unwrap().schema(), &schema);
        let mut source = reader.read_for_grouping(&["region".into()]).unwrap();
        assert!(matches!(
            source.schema().field(0).data_type(),
            DataType::Dictionary(_, _)
        ));
        let mut actual = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            assert_eq!(batch.schema(), *source.schema());
            let text = arrow::compute::cast(batch.column(0), &DataType::Utf8).unwrap();
            actual.extend(
                text.as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
                    .map(|s| s.map(str::to_owned)),
            );
        }
        assert!(actual.iter().map(Option::as_deref).eq(expected));
        // File b has plain pages. A snapshot containing only b retains
        // ordinary strings even when the aggregate can consume dictionaries.
        write_commit(&table, 1, r#"{"remove":{"path":"a.parquet"}}"#);
        assert_eq!(
            reader
                .read_for_grouping(&["region".into()])
                .unwrap()
                .schema(),
            &schema
        );
        fs::remove_dir_all(&table).unwrap();
    }

    #[test]
    fn split_readers_reuse_the_query_pinned_snapshot_without_replaying_log() {
        use arrow::{
            array::Int64Array,
            datatypes::{DataType, Field, Schema},
        };
        use parquet::arrow::ArrowWriter;
        let table = test_table();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        for file in 0..2 {
            let values = (file * 3..file * 3 + 3).collect::<Vec<i64>>();
            let batch =
                RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(values))])
                    .unwrap();
            let mut writer = ArrowWriter::try_new(
                fs::File::create(table.join(format!("part-{file}.parquet"))).unwrap(),
                schema.clone(),
                None,
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }
        write_commit(
            &table,
            0,
            "{\"add\":{\"path\":\"part-0.parquet\"}}\n{\"add\":{\"path\":\"part-1.parquet\"}}",
        );

        let pinned = Arc::new(DeltaTableReader::new(&table).snapshot().unwrap());
        assert_eq!(pinned.version, 0);
        assert_eq!(pinned.files.len(), 2);
        // A reader given the pinned snapshot must not consult a newer or
        // unavailable transaction log when each split is opened.
        fs::remove_file(table.join("_delta_log").join(format!(
            "{version:0width$}.json",
            version = 0,
            width = DELTA_VERSION_WIDTH
        )))
        .unwrap();

        let mut actual = Vec::new();
        for split in 0..2 {
            let reader = DeltaTableReader::new(&table)
                .with_snapshot(Arc::clone(&pinned))
                .with_partition(ScanPartition::new(split, 2).unwrap());
            let mut source = reader.read().unwrap();
            while let Some(batch) = source.next_batch().unwrap() {
                actual.extend(
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .iter()
                        .copied(),
                );
            }
        }
        assert_eq!(actual, vec![0, 1, 2, 3, 4, 5]);
        fs::remove_dir_all(&table).unwrap();
    }

    #[test]
    fn worker_partitions_split_a_single_delta_file_by_row_group() {
        use arrow::{
            array::Int64Array,
            datatypes::{DataType, Field, Schema},
        };
        use parquet::{arrow::ArrowWriter, file::properties::WriterProperties};

        let table = test_table();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let values = (0..8).collect::<Vec<i64>>();
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(values))]).unwrap();
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let mut writer = ArrowWriter::try_new(
            fs::File::create(table.join("part-0.parquet")).unwrap(),
            schema,
            Some(properties),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        write_commit(&table, 0, r#"{"add":{"path":"part-0.parquet"}}"#);

        let mut by_partition = Vec::new();
        for partition in 0..2 {
            let mut source = DeltaTableReader::new(&table)
                .with_partition(ScanPartition::new(partition, 2).unwrap())
                .read()
                .unwrap();
            let mut rows = Vec::new();
            while let Some(batch) = source.next_batch().unwrap() {
                rows.extend(
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .iter()
                        .copied(),
                );
            }
            assert_eq!(source.metrics().snapshot().row_groups_selected, 2);
            by_partition.push(rows);
        }

        assert_eq!(by_partition, vec![vec![0, 1, 4, 5], vec![2, 3, 6, 7]]);
        fs::remove_dir_all(&table).unwrap();
    }

    #[test]
    fn contiguous_ranges_preserve_partition_file_order_without_overlap() {
        use arrow::{
            array::Int64Array,
            datatypes::{DataType, Field, Schema},
        };
        use parquet::arrow::ArrowWriter;

        let table = test_table();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let mut actions = Vec::new();
        for file in 0..4 {
            let values = vec![i64::from(file * 2), i64::from(file * 2 + 1)];
            let batch =
                RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(values))])
                    .unwrap();
            let name = format!("part-{file}.parquet");
            let mut writer = ArrowWriter::try_new(
                fs::File::create(table.join(&name)).unwrap(),
                schema.clone(),
                None,
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
            actions.push(format!(r#"{{"add":{{"path":"{name}"}}}}"#));
        }
        write_commit(&table, 0, &actions.join("\n"));
        let snapshot = Arc::new(DeltaTableReader::new(&table).snapshot().unwrap());
        let partition = ScanPartition::new(1, 2).unwrap();

        let mut serial = DeltaTableReader::new(&table)
            .with_snapshot(Arc::clone(&snapshot))
            .with_partition(partition)
            .read()
            .unwrap();
        let mut expected = Vec::new();
        while let Some(batch) = serial.next_batch().unwrap() {
            expected.extend(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .iter()
                    .copied(),
            );
        }

        let mut actual = Vec::new();
        for (start, end) in [(0, 1), (1, 2)] {
            let mut source = DeltaTableReader::new(&table)
                .with_snapshot(Arc::clone(&snapshot))
                .with_partition(partition)
                .with_partition_file_range(start, end)
                .read()
                .unwrap();
            while let Some(batch) = source.next_batch().unwrap() {
                actual.extend(
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .iter()
                        .copied(),
                );
            }
        }

        assert_eq!(expected, vec![2, 3, 6, 7]);
        assert_eq!(actual, expected);
        assert!(
            DeltaTableReader::new(&table)
                .with_partition_file_range(2, 1)
                .read()
                .is_err()
        );
        fs::remove_dir_all(&table).unwrap();
    }

    #[test]
    fn predicate_prunes_row_groups_and_filters_rows_across_all_files() {
        use arrow::{
            array::Int64Array,
            datatypes::{DataType, Field, Schema},
        };
        use kaveon_core::{CompareOp, ScalarValue};
        use parquet::{arrow::ArrowWriter, file::properties::WriterProperties};
        use std::sync::Arc;
        let table = test_table();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Int64, false),
        ]));
        for file in 0..2 {
            let values = (file * 8..file * 8 + 8).collect::<Vec<i64>>();
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(Int64Array::from(values.clone())),
                    Arc::new(Int64Array::from(values)),
                ],
            )
            .unwrap();
            let mut writer = ArrowWriter::try_new(
                fs::File::create(table.join(format!("part-{file}.parquet"))).unwrap(),
                schema.clone(),
                Some(
                    WriterProperties::builder()
                        .set_max_row_group_size(4)
                        .build(),
                ),
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }
        write_commit(
            &table,
            0,
            "{\"add\":{\"path\":\"part-0.parquet\"}}\n{\"add\":{\"path\":\"part-1.parquet\"}}",
        );
        let mut source = DeltaTableReader::new(&table)
            .with_columns(vec!["payload".into()])
            .with_predicate(StoragePredicate::Compare {
                column: "id".into(),
                op: CompareOp::Lt,
                value: ScalarValue::Int64(2),
            })
            .read()
            .unwrap();
        assert!(
            source
                .apply_runtime_filter("id", &[ScalarValue::Int64(0), ScalarValue::Int64(1)])
                .unwrap()
        );
        let mut values = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            values.extend(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .iter()
                    .copied(),
            );
        }
        assert_eq!(values, vec![0, 1]);
        assert_eq!(source.metrics().snapshot().row_groups_pruned(), 3);
        // Without add-action stats every file is opened.
        assert_eq!(source.metrics().snapshot().files_skipped, 0);
        assert_eq!(source.metrics().snapshot().files_opened, 2);

        // With the log's stats a file whose bounds cannot match is never
        // opened; a file without stats is.
        let schema_string = serde_json::json!({"type":"struct","fields":[
            {"name":"id","type":"long","nullable":false,"metadata":{}},
            {"name":"payload","type":"long","nullable":false,"metadata":{}}
        ]})
        .to_string();
        let stats = |lo: i64, hi: i64| {
            serde_json::json!({"numRecords": 8, "minValues": {"id": lo, "payload": lo}, "maxValues": {"id": hi, "payload": hi}, "nullCount": {"id": 0, "payload": 0}}).to_string()
        };
        write_commit(
            &table,
            1,
            &[
                serde_json::json!({"metaData":{"id":"t","format":{"provider":"parquet"},"schemaString":schema_string,"partitionColumns":[]}}).to_string(),
                serde_json::json!({"remove":{"path":"part-0.parquet"}}).to_string(),
                serde_json::json!({"remove":{"path":"part-1.parquet"}}).to_string(),
                serde_json::json!({"add":{"path":"part-0.parquet","stats":stats(0, 7)}}).to_string(),
                serde_json::json!({"add":{"path":"part-1.parquet","stats":stats(8, 15)}}).to_string(),
            ]
            .join("\n"),
        );
        let read = |predicate: StoragePredicate| {
            let mut source = DeltaTableReader::new(&table)
                .with_columns(vec!["payload".into()])
                .with_predicate(predicate)
                .read()
                .unwrap();
            let mut values = Vec::new();
            while let Some(batch) = source.next_batch().unwrap() {
                values.extend(
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .iter()
                        .copied(),
                );
            }
            (values, source.metrics().snapshot())
        };
        let (values, metrics) = read(StoragePredicate::Compare {
            column: "id".into(),
            op: CompareOp::Ge,
            value: ScalarValue::Int64(10),
        });
        assert_eq!(values, vec![10, 11, 12, 13, 14, 15]);
        assert_eq!(metrics.files_skipped, 1);
        assert_eq!(metrics.files_opened, 1);
        assert_eq!(metrics.files_considered, 2);
        let (values, metrics) = read(StoragePredicate::Compare {
            column: "id".into(),
            op: CompareOp::Gt,
            value: ScalarValue::Int64(15),
        });
        assert!(values.is_empty());
        assert_eq!(metrics.files_skipped, 2);
        assert_eq!(metrics.files_opened, 0);
        fs::remove_dir_all(table).unwrap();
    }

    #[test]
    fn empty_snapshot_preserves_declared_schema_and_projection() {
        let table = test_table();
        let schema = serde_json::json!({"type":"struct","fields":[{"name":"id","type":"long","nullable":true},{"name":"amount","type":"decimal(20,4)","nullable":true}]}).to_string();
        write_commit(
            &table,
            0,
            &serde_json::json!({"metaData":{"schemaString":schema,"partitionColumns":[]}})
                .to_string(),
        );
        let metadata = DeltaTableReader::new(&table).metadata().unwrap();
        assert_eq!(metadata.row_count, 0);
        assert_eq!(
            metadata.schema.field(1).data_type(),
            &arrow::datatypes::DataType::Decimal128(20, 4)
        );
        let mut source = DeltaTableReader::new(&table)
            .with_columns(vec!["amount".into(), "id".into()])
            .read()
            .unwrap();
        assert_eq!(source.schema().field(0).name(), "amount");
        assert!(source.next_batch().unwrap().is_none());
        assert!(
            DeltaTableReader::new(&table)
                .with_columns(vec!["missing".into()])
                .read()
                .is_err()
        );
        fs::remove_dir_all(&table).unwrap();
    }

    #[test]
    fn snapshot_applies_add_and_remove_actions() {
        let table = test_table();
        write_commit(
            &table,
            0,
            "{\"add\":{\"path\":\"first.parquet\"}}\n{\"add\":{\"path\":\"second.parquet\"}}",
        );
        write_commit(
            &table,
            1,
            "{\"remove\":{\"path\":\"first.parquet\"}}\n{\"add\":{\"path\":\"third.parquet\"}}",
        );

        let files = active_files(&table).expect("snapshot should resolve");
        assert_eq!(
            files,
            vec![table.join("second.parquet"), table.join("third.parquet")]
        );
        fs::remove_dir_all(&table).expect("test table should be removed");
    }

    #[test]
    fn snapshot_rejects_incomplete_json_history() {
        let table = test_table();
        write_commit(&table, 1, "{\"add\":{\"path\":\"part.parquet\"}}");

        let error = active_files(&table).expect_err("incomplete history should fail");
        assert!(error.to_string().contains("incomplete at version 0"));
        fs::remove_dir_all(&table).expect("test table should be removed");
    }

    #[test]
    fn snapshot_rejects_parent_directory_paths() {
        let table = test_table();
        write_commit(&table, 0, "{\"add\":{\"path\":\"../outside.parquet\"}}");

        let error = active_files(&table).expect_err("unsafe path should fail");
        assert!(error.to_string().contains("relative path"));
        fs::remove_dir_all(&table).expect("test table should be removed");
    }
}
