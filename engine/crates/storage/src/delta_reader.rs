use crate::{ParquetBatchIterator, ParquetFileMetadata, ParquetReader, ScanMetrics, ScanPartition};
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use kaveon_core::{BatchSource, KaveonError, Result, ScalarValue, StoragePredicate};
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Instant;

const DEFAULT_BATCH_SIZE: usize = 8_192;
const MAX_LOCAL_PARALLEL_READERS: usize = 8;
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
    batch_size: usize,
    columns: Option<Vec<String>>,
    predicate: Option<StoragePredicate>,
    partition: Option<ScanPartition>,
    metrics: ScanMetrics,
    parallelism: usize,
}

impl DeltaTableReader {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            version: None,
            batch_size: DEFAULT_BATCH_SIZE,
            columns: None,
            predicate: None,
            partition: None,
            metrics: ScanMetrics::default(),
            parallelism: 1,
        }
    }

    pub fn with_version(mut self, version: u64) -> Self {
        self.version = Some(version);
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

    pub fn with_predicate(mut self, predicate: StoragePredicate) -> Self {
        self.predicate = Some(predicate);
        self
    }

    pub fn with_metrics(mut self, metrics: ScanMetrics) -> Self {
        self.metrics = metrics;
        self
    }

    /// Read independent active files concurrently with bounded batch buffering.
    /// The default remains sequential to preserve the existing resource profile.
    pub fn with_parallelism(mut self, readers: usize) -> Self {
        self.parallelism = readers.clamp(1, MAX_LOCAL_PARALLEL_READERS);
        self
    }

    /// The resolved snapshot: the version, its active files and the
    /// logical schema, from the transaction log alone.
    pub fn snapshot(&self) -> Result<crate::delta_snapshot::DeltaSnapshot> {
        local_snapshot(&self.path, self.version)
    }

    pub fn metadata(&self) -> Result<ParquetFileMetadata> {
        let snapshot = local_snapshot(&self.path, self.version)?;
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
            crate::delta_snapshot::validate_physical_schema(&schema, &metadata.schema)?;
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
        let snapshot_started = Instant::now();
        let snapshot = local_snapshot(&self.path, self.version)?;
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
                parallelism: self.parallelism,
                parallel_receiver: None,
                parallel_workers: Vec::new(),
                parallel_finished: false,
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
        let files: Vec<_> = all_files
            .into_iter()
            .enumerate()
            .filter(|(index, _)| {
                self.partition
                    .is_none_or(|partition| partition.contains(*index))
            })
            .filter_map(|(index, path)| {
                if admitted[index] {
                    Some(path)
                } else {
                    skipped += 1;
                    None
                }
            })
            .collect();
        metrics.files_skipped(skipped);
        // Keep the first file unopened until the first batch. A partitioned
        // join can then push its exact build-side keys into this iterator
        // before any footer/row-group reader is created.
        let (physical, dictionary_keys) = ParquetReader::new(&schema_file).grouped_schema(keys)?;
        let logical = if let Some(schema) = snapshot.schema {
            crate::delta_snapshot::validate_physical_schema(&schema, &physical)?;
            schema
        } else {
            physical
        };
        let projected = projected_schema(logical, self.columns.as_deref())?;
        let schema = crate::parquet_reader::dictionary_key_schema(&projected, &dictionary_keys);
        Ok(DeltaBatchIterator {
            files,
            next_file: 0,
            current: None,
            schema,
            dictionary_keys,
            batch_size: self.batch_size,
            columns: self.columns.clone(),
            predicate: self.predicate.clone(),
            metrics,
            parallelism: self.parallelism,
            parallel_receiver: None,
            parallel_workers: Vec::new(),
            parallel_finished: false,
        })
    }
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
    files: Vec<PathBuf>,
    next_file: usize,
    current: Option<ParquetBatchIterator>,
    schema: SchemaRef,
    batch_size: usize,
    columns: Option<Vec<String>>,
    predicate: Option<StoragePredicate>,
    metrics: ScanMetrics,
    parallelism: usize,
    parallel_receiver: Option<Receiver<Result<RecordBatch>>>,
    parallel_workers: Vec<JoinHandle<()>>,
    parallel_finished: bool,
}

impl BatchSource for DeltaBatchIterator {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        if self.parallel_receiver.is_some() {
            return self.next_parallel_batch();
        }
        if self.parallel_finished {
            return Ok(None);
        }
        if self.parallelism > 1 && self.files.len() > 1 {
            self.start_parallel_readers()?;
            return self.next_parallel_batch();
        }
        loop {
            if let Some(reader) = self.current.as_mut()
                && let Some(batch) = reader.next_batch()?
            {
                crate::delta_snapshot::validate_physical_schema(&self.schema, &batch.schema())?;
                return Ok(Some(RecordBatch::try_new(
                    self.schema.clone(),
                    batch.columns().to_vec(),
                )?));
            }
            let Some(path) = self.files.get(self.next_file) else {
                return Ok(None);
            };
            self.current = Some(
                configured_reader(
                    path,
                    self.batch_size,
                    self.columns.as_ref(),
                    self.predicate.as_ref(),
                    self.metrics.clone(),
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
        if self.current.is_some()
            || self.parallel_receiver.is_some()
            || self.parallel_finished
            || values.is_empty()
        {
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

    fn start_parallel_readers(&mut self) -> Result<()> {
        let worker_count = self.parallelism.min(self.files.len());
        if worker_count <= 1 {
            return Ok(());
        }

        // Assign the largest files first to the currently lightest reader so
        // uneven Delta files do not leave one thread holding the whole tail.
        let mut assignments = (0..worker_count)
            .map(|_| (0u64, Vec::<PathBuf>::new()))
            .collect::<Vec<_>>();
        for path in std::mem::take(&mut self.files) {
            let weight = path.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            let target = assignments
                .iter()
                .enumerate()
                .min_by_key(|(_, (bytes, _))| *bytes)
                .map(|(index, _)| index)
                .expect("at least one parallel reader");
            assignments[target].0 = assignments[target].0.saturating_add(weight);
            assignments[target].1.push(path);
        }

        // Keep the decoded-batch queue bounded as reader concurrency grows.
        // At most eight batches wait in the channel, in addition to at most
        // one batch held by each active reader thread.
        let queue_capacity = (worker_count * 2).min(8);
        let (channel_sender, receiver) = mpsc::sync_channel::<Result<RecordBatch>>(queue_capacity);
        let mut workers = Vec::with_capacity(worker_count);
        for (index, (_, files)) in assignments.into_iter().enumerate() {
            let worker_sender = channel_sender.clone();
            let schema = self.schema.clone();
            let dictionary_keys = self.dictionary_keys.clone();
            let columns = self.columns.clone();
            let predicate = self.predicate.clone();
            let metrics = self.metrics.clone();
            let batch_size = self.batch_size;
            let worker = thread::Builder::new()
                .name(format!("kaveon-delta-reader-{index}"))
                .spawn(move || {
                    for path in files {
                        let reader = configured_reader(
                            &path,
                            batch_size,
                            columns.as_ref(),
                            predicate.as_ref(),
                            metrics.clone(),
                        )
                        .with_dictionary_keys(&dictionary_keys)
                        .read();
                        let mut reader = match reader {
                            Ok(reader) => reader,
                            Err(error) => {
                                let _ = worker_sender.send(Err(error));
                                return;
                            }
                        };
                        loop {
                            let result = {
                                let _active_call = metrics.parallel_reader_call();
                                reader.next_batch()
                            };
                            let batch = match result {
                                Ok(Some(batch)) => batch,
                                Ok(None) => break,
                                Err(error) => {
                                    let _ = worker_sender.send(Err(error));
                                    return;
                                }
                            };
                            let batch = crate::delta_snapshot::validate_physical_schema(
                                &schema,
                                &batch.schema(),
                            )
                            .and_then(|()| {
                                RecordBatch::try_new(schema.clone(), batch.columns().to_vec())
                                    .map_err(KaveonError::from)
                            });
                            if worker_sender.send(batch).is_err() {
                                return;
                            }
                        }
                    }
                })
                .map_err(|error| {
                    delta_error(format!("could not start local Delta reader: {error}"))
                });
            match worker {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    drop(channel_sender);
                    drop(receiver);
                    for worker in workers {
                        let _ = worker.join();
                    }
                    return Err(error);
                }
            }
        }
        drop(channel_sender);
        self.metrics.parallel_reader_threads(workers.len());
        self.parallel_receiver = Some(receiver);
        self.parallel_workers = workers;
        Ok(())
    }

    fn next_parallel_batch(&mut self) -> Result<Option<RecordBatch>> {
        let received = self
            .parallel_receiver
            .as_ref()
            .expect("parallel readers have a result channel")
            .recv();
        match received {
            Ok(Ok(batch)) => Ok(Some(batch)),
            Ok(Err(error)) => {
                self.parallel_receiver.take();
                self.join_parallel_readers()?;
                self.parallel_finished = true;
                Err(error)
            }
            Err(_) => {
                self.parallel_receiver.take();
                self.join_parallel_readers()?;
                self.parallel_finished = true;
                Ok(None)
            }
        }
    }

    fn join_parallel_readers(&mut self) -> Result<()> {
        for worker in self.parallel_workers.drain(..) {
            worker
                .join()
                .map_err(|_| delta_error("a local Delta reader thread terminated unexpectedly"))?;
        }
        Ok(())
    }
}

impl Drop for DeltaBatchIterator {
    fn drop(&mut self) {
        // Closing the bounded channel releases producers blocked on send before
        // joining them, so abandoning a query cannot strand scan threads.
        self.parallel_receiver.take();
        for worker in self.parallel_workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn configured_reader(
    path: &Path,
    batch_size: usize,
    columns: Option<&Vec<String>>,
    predicate: Option<&StoragePredicate>,
    metrics: ScanMetrics,
) -> ParquetReader {
    let mut reader = ParquetReader::new(path)
        .with_batch_size(batch_size)
        .with_metrics(metrics);
    if let Some(predicate) = predicate {
        reader = reader.with_predicate(predicate.clone());
    }
    match columns {
        Some(columns) => reader.with_columns(columns.clone()),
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
    fn local_parallel_reader_count_is_bounded_to_eight() {
        let table = test_table();
        assert_eq!(
            DeltaTableReader::new(&table)
                .with_parallelism(0)
                .parallelism,
            1
        );
        assert_eq!(
            DeltaTableReader::new(&table)
                .with_parallelism(8)
                .parallelism,
            8
        );
        assert_eq!(
            DeltaTableReader::new(&table)
                .with_parallelism(usize::MAX)
                .parallelism,
            8
        );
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
        let mut source = DeltaTableReader::new(&table)
            .with_parallelism(2)
            .read_for_grouping(&["region".into()])
            .unwrap();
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
        actual.sort();
        let mut expected = expected
            .into_iter()
            .map(|value| value.map(str::to_owned))
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(actual, expected);
        let scan = source.metrics().snapshot();
        assert_eq!(scan.files_opened, 2);
        assert_eq!(scan.rows_emitted, 24_000);
        // File b has plain pages. A snapshot containing only b retains
        // ordinary strings even when the aggregate can consume dictionaries.
        write_commit(&table, 1, r#"{"remove":{"path":"a.parquet"}}"#);
        assert_eq!(
            DeltaTableReader::new(&table)
                .read_for_grouping(&["region".into()])
                .unwrap()
                .schema(),
            &schema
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
            .with_parallelism(2)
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
        let first = source.next_batch().unwrap().unwrap();
        assert!(
            !source
                .apply_runtime_filter("id", &[ScalarValue::Int64(0)])
                .unwrap()
        );
        values.extend(
            first
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .iter()
                .copied(),
        );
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
