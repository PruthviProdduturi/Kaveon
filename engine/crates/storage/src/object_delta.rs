use crate::{
    ObjectBatchSource, ObjectLocation, ObjectParquetReader, ParquetFileMetadata, ScanMetrics,
    ScanPartition,
    delta_reader::{BATCH_SIZE_ENV, configured_batch_size},
    delta_snapshot::{DeltaFileDetail, DeltaSnapshot, blocking, resolve_snapshot},
    object_reader::error,
};
use arrow::{datatypes::SchemaRef, record_batch::RecordBatch};
use futures::{StreamExt, stream};
use kaveon_core::{BatchSource, Result, StoragePredicate};
use object_store::{ObjectStore, path::Path};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

const METADATA_READ_CONCURRENCY: usize = 16;
const MAX_DELTA_SNAPSHOT_CACHE_ENTRIES: usize = 128;

#[derive(Clone)]
struct CachedDeltaSnapshot {
    store: Arc<dyn ObjectStore>,
    snapshot: Arc<DeltaSnapshot>,
}

static DELTA_SNAPSHOT_CACHE: OnceLock<Mutex<HashMap<String, CachedDeltaSnapshot>>> =
    OnceLock::new();

#[derive(Clone)]
pub struct ObjectDeltaReader {
    location: ObjectLocation,
    version: Option<u64>,
    snapshot: Option<Arc<DeltaSnapshot>>,
    columns: Option<Vec<String>>,
    predicate: Option<StoragePredicate>,
    partition: Option<ScanPartition>,
    partition_file_range: Option<(usize, usize)>,
    batch_size: usize,
    grouping_keys: Vec<String>,
    metrics: ScanMetrics,
}
impl ObjectDeltaReader {
    pub fn new(store: Arc<dyn ObjectStore>, path: Path) -> Self {
        Self {
            location: ObjectLocation { store, path },
            version: None,
            snapshot: None,
            columns: None,
            predicate: None,
            partition: None,
            partition_file_range: None,
            batch_size: configured_batch_size(std::env::var(BATCH_SIZE_ENV).ok().as_deref()),
            grouping_keys: Vec::new(),
            metrics: ScanMetrics::default(),
        }
    }
    pub fn from_uri(uri: &str) -> Result<Self> {
        let location = ObjectLocation::from_uri(uri.trim_end_matches('/'))?;
        Ok(Self::new(location.store, location.path))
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
    /// Reuse the immutable Delta snapshot already pinned by the query planner.
    /// This avoids replaying the transaction log for each bounded file reader.
    pub fn with_snapshot(mut self, snapshot: Arc<DeltaSnapshot>) -> Self {
        self.version = Some(snapshot.version);
        self.snapshot = Some(snapshot);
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
    /// Restrict this reader to a contiguous range within its files assigned
    /// by `with_partition`. The half-open range preserves file order when
    /// several bounded readers scan one worker's share concurrently.
    pub fn with_partition_file_range(mut self, start: usize, end: usize) -> Self {
        self.partition_file_range = Some((start, end));
        self
    }
    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size;
        self
    }
    /// Prefer Parquet dictionary pages for compact UTF-8 GROUP BY keys when
    /// the first active file proves that the representation is economical.
    pub fn read_for_grouping(mut self, keys: &[String]) -> Result<ObjectDeltaSource> {
        self.grouping_keys = keys.to_vec();
        self.read_blocking()
    }
    pub fn with_predicate(mut self, predicate: StoragePredicate) -> Self {
        self.predicate = Some(predicate);
        self
    }

    pub fn with_metrics(mut self, metrics: ScanMetrics) -> Self {
        self.metrics = metrics;
        self
    }
    pub fn snapshot(&self) -> Result<DeltaSnapshot> {
        if let Some(snapshot) = &self.snapshot {
            return Ok(snapshot.as_ref().clone());
        }
        if let Some(snapshot) = self.cached_snapshot()? {
            return Ok(snapshot.as_ref().clone());
        }
        let location = self.location.clone();
        let version = self.version;
        let snapshot = Arc::new(blocking(async move {
            resolve_snapshot(location.store, &location.path, version).await
        })?);
        self.cache_snapshot(Arc::clone(&snapshot));
        Ok(snapshot.as_ref().clone())
    }

    fn cached_snapshot(&self) -> Result<Option<Arc<DeltaSnapshot>>> {
        let key = self.location.path.to_string();
        let cached = DELTA_SNAPSHOT_CACHE
            .get_or_init(Default::default)
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).cloned());
        let Some(cached) = cached else {
            return Ok(None);
        };
        if !Arc::ptr_eq(&cached.store, &self.location.store) {
            return Ok(None);
        }
        if self.version == Some(cached.snapshot.version)
            || (self.version.is_none() && self.is_latest_version(cached.snapshot.version)?)
        {
            return Ok(Some(cached.snapshot));
        }
        Ok(None)
    }

    fn cache_snapshot(&self, snapshot: Arc<DeltaSnapshot>) {
        let key = self.location.path.to_string();
        let Ok(mut cache) = DELTA_SNAPSHOT_CACHE.get_or_init(Default::default).lock() else {
            return;
        };
        if cache.len() >= MAX_DELTA_SNAPSHOT_CACHE_ENTRIES
            && !cache.contains_key(&key)
            && let Some(oldest_key) = cache.keys().next().cloned()
        {
            cache.remove(&oldest_key);
        }
        cache.insert(
            key,
            CachedDeltaSnapshot {
                store: Arc::clone(&self.location.store),
                snapshot,
            },
        );
    }

    /// Returns whether `version` is still the latest committed Delta version.
    ///
    /// Delta commit files are immutable and their numeric versions are
    /// consecutive. A successful, strongly consistent `HEAD` for version
    /// `N + 1` therefore invalidates a cached version `N`; `NotFound`
    /// establishes that `N` is current at the time of the request unless log
    /// cleanup has replaced newer JSON commits with a checkpoint. Reading
    /// `_last_checkpoint` after the probe covers that valid cleanup case.
    pub(crate) fn is_latest_version(&self, version: u64) -> Result<bool> {
        let Some(next) = version.checked_add(1) else {
            return Ok(true);
        };
        let location = self.location.clone();
        blocking(async move {
            let path = location
                .path
                .child("_delta_log")
                .child(format!("{next:020}.json"));
            match location.store.head(&path).await {
                Ok(_) => return Ok(false),
                Err(object_store::Error::NotFound { .. }) => {}
                Err(source) => return Err(error(source.to_string())),
            }
            let checkpoint = location.path.child("_delta_log").child("_last_checkpoint");
            let result = match location.store.get(&checkpoint).await {
                Ok(result) => result,
                Err(object_store::Error::NotFound { .. }) => return Ok(true),
                Err(source) => return Err(error(source.to_string())),
            };
            if result.meta.size > 64 * 1024 {
                return Err(error("Delta _last_checkpoint exceeds 64 KiB"));
            }
            let bytes = result
                .bytes()
                .await
                .map_err(|source| error(source.to_string()))?;
            let checkpoint_version = serde_json::from_slice::<serde_json::Value>(&bytes)
                .map_err(|source| error(source.to_string()))?
                .get("version")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| error("Delta _last_checkpoint has no valid version"))?;
            Ok(checkpoint_version <= version)
        })
    }
    pub fn metadata(&self) -> Result<ParquetFileMetadata> {
        let snapshot = self.snapshot()?;
        self.metadata_for_snapshot(snapshot)
    }

    /// Reads exact file statistics for an already resolved immutable snapshot.
    /// Reusing the snapshot prevents a second transaction-log traversal and
    /// bounded concurrency avoids one network round trip per active file in
    /// series without allowing large tables to create unbounded requests.
    pub(crate) fn metadata_for_snapshot(
        &self,
        snapshot: DeltaSnapshot,
    ) -> Result<ParquetFileMetadata> {
        if snapshot.files.is_empty() {
            return Ok(ParquetFileMetadata {
                schema: snapshot
                    .schema
                    .ok_or_else(|| error("empty Delta snapshot has no logical schema"))?,
                row_count: 0,
                row_group_count: 0,
                profile: crate::FooterProfile::default(),
            });
        }
        let store = self.location.store.clone();
        blocking(async move {
            let mut metadata = stream::iter(snapshot.files.into_iter().map(|path| {
                let store = store.clone();
                async move { ObjectParquetReader::new(store, path).metadata().await }
            }))
            .buffered(METADATA_READ_CONCURRENCY);
            let mut combined = metadata
                .next()
                .await
                .ok_or_else(|| error("Delta snapshot has no active files"))??;
            while let Some(next) = metadata.next().await {
                let next = next?;
                if next.schema != combined.schema {
                    return Err(error("Delta snapshot has incompatible physical schemas"));
                }
                combined.row_count = combined
                    .row_count
                    .checked_add(next.row_count)
                    .ok_or_else(|| error("Delta row count overflow"))?;
                combined.row_group_count = combined
                    .row_group_count
                    .checked_add(next.row_group_count)
                    .ok_or_else(|| error("Delta row-group count overflow"))?;
                combined.profile.merge(next.profile);
            }
            if let Some(schema) = snapshot.schema {
                crate::delta_snapshot::validate_mapped_physical_schema(
                    &schema,
                    &combined.schema,
                    &snapshot.physical_columns,
                )?;
                combined.schema = schema;
            }
            Ok(combined)
        })
    }
    pub fn read_blocking(self) -> Result<ObjectDeltaSource> {
        if self.batch_size == 0 {
            return Err(error("batch size must be greater than zero"));
        }
        if self
            .partition_file_range
            .is_some_and(|(start, end)| start > end)
        {
            return Err(error("Delta partition file range start exceeds end"));
        }
        let started = std::time::Instant::now();
        let snapshot = self.snapshot()?;
        let physical_columns = snapshot.physical_columns.clone();
        if snapshot.files.is_empty() {
            let schema = snapshot
                .schema
                .ok_or_else(|| error("empty Delta snapshot has no logical schema"))?;
            let (schema, _) =
                crate::parquet_reader::ordered_projection(schema, self.columns.as_deref())?;
            return Ok(ObjectDeltaSource {
                store: self.location.store,
                files: Vec::new(),
                file_details: Vec::new(),
                next_file: 0,
                schema,
                current: None,
                columns: self.columns,
                dictionary_keys: Vec::new(),
                predicate: self.predicate,
                row_group_partition: None,
                batch_size: self.batch_size,
                metrics: self.metrics.clone(),
                physical_columns,
            });
        }
        let first = snapshot
            .files
            .first()
            .cloned()
            .ok_or_else(|| error("Delta snapshot has no active files"))?;
        let metrics = self.metrics.clone();
        metrics.snapshot_time(started.elapsed());
        let mut dictionary_candidates = self.grouping_keys.clone();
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
        // The Delta log already supplies the logical schema. Avoid opening a
        // Parquet footer solely to discover dictionary keys when the query has
        // no text grouping/filter candidate; each file's actual schema is
        // validated when its reader is initialized below.
        let (physical_schema, physical_dictionary_keys) = match (
            physical_candidates.is_empty() && physical_columns.is_empty(),
            snapshot.schema.as_ref(),
        ) {
            (true, Some(schema)) => (Arc::clone(schema), Vec::new()),
            _ => blocking(
                ObjectParquetReader::new(self.location.store.clone(), first.clone())
                    .with_metrics(self.metrics.clone())
                    .grouped_schema(physical_candidates),
            )?,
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
        // The add actions' stats rule files out before any footer is read.
        let admitted = match &self.predicate {
            Some(predicate) => snapshot.files_may_match(predicate),
            None => vec![true; snapshot.files.len()],
        };
        let admitted_files = admitted.iter().filter(|keep| **keep).count();
        let row_group_partition = self
            .partition
            .filter(|partition| admitted_files < partition.count);
        let schema = if let Some(logical_schema) = snapshot.schema {
            crate::delta_snapshot::validate_mapped_physical_schema(
                &logical_schema,
                &physical_schema,
                &physical_columns,
            )?;
            let projected =
                crate::parquet_reader::ordered_projection(logical_schema, self.columns.as_deref())?
                    .0;
            crate::parquet_reader::dictionary_key_schema(&projected, &logical_dictionary_keys)
        } else {
            let projected = crate::parquet_reader::ordered_projection(
                physical_schema,
                self.columns.as_deref(),
            )?
            .0;
            crate::parquet_reader::dictionary_key_schema(&projected, &logical_dictionary_keys)
        };
        let mut skipped = 0u64;
        let mut files = Vec::new();
        let mut file_details = Vec::new();
        let mut assigned_ordinal = 0usize;
        for (i, path) in snapshot.files.into_iter().enumerate() {
            let unassigned_file = row_group_partition.is_none()
                && !self.partition.is_none_or(|partition| partition.contains(i));
            if unassigned_file {
                if self
                    .partition_file_range
                    .is_none_or(|(start, _)| start == 0)
                {
                    skipped += 1;
                }
                continue;
            }
            let lane_ordinal = assigned_ordinal;
            assigned_ordinal += 1;
            if self
                .partition_file_range
                .is_some_and(|(start, end)| lane_ordinal < start || lane_ordinal >= end)
            {
                continue;
            }
            if !admitted[i] {
                skipped += 1;
                continue;
            }
            files.push(path);
            file_details.push(snapshot.details[i].clone());
        }
        metrics.files_skipped(skipped);
        Ok(ObjectDeltaSource {
            store: self.location.store,
            files,
            file_details,
            next_file: 0,
            schema,
            current: None,
            columns: self.columns,
            dictionary_keys: physical_dictionary_keys,
            predicate: self.predicate,
            row_group_partition,
            batch_size: self.batch_size,
            metrics,
            physical_columns,
        })
    }
}
pub struct ObjectDeltaSource {
    store: Arc<dyn ObjectStore>,
    files: Vec<Path>,
    file_details: Vec<DeltaFileDetail>,
    next_file: usize,
    schema: SchemaRef,
    current: Option<ObjectBatchSource>,
    columns: Option<Vec<String>>,
    dictionary_keys: Vec<String>,
    predicate: Option<StoragePredicate>,
    row_group_partition: Option<ScanPartition>,
    batch_size: usize,
    metrics: ScanMetrics,
    physical_columns: std::collections::BTreeMap<String, String>,
}
impl ObjectDeltaSource {
    pub fn metrics(&self) -> ScanMetrics {
        self.metrics.clone()
    }
}
impl BatchSource for ObjectDeltaSource {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn apply_runtime_filter(
        &mut self,
        column: &str,
        values: &[kaveon_core::ScalarValue],
    ) -> Result<bool> {
        // Delta has not opened a file until the first batch. Preserve the
        // exact build-side keys in the snapshot predicate so object readers
        // can prune before fetching or decoding a file.
        if self.current.is_some() || values.is_empty() || self.next_file >= self.files.len() {
            return Ok(false);
        }
        let predicate = StoragePredicate::In {
            column: column.to_owned(),
            values: values.to_vec(),
        };
        let predicate = match self.predicate.take() {
            Some(existing) => StoragePredicate::And(vec![existing, predicate]),
            None => predicate,
        };
        let remaining = DeltaSnapshot {
            version: 0,
            files: self.files[self.next_file..].to_vec(),
            schema: Some(self.schema.clone()),
            details: self.file_details[self.next_file..].to_vec(),
            physical_columns: self.physical_columns.clone(),
        };
        let admitted = remaining.files_may_match(&predicate);
        let mut kept_files = Vec::new();
        let mut kept_details = Vec::new();
        let mut skipped = 0u64;
        for ((path, detail), keep) in remaining
            .files
            .into_iter()
            .zip(remaining.details)
            .zip(admitted)
        {
            if keep {
                kept_files.push(path);
                kept_details.push(detail);
            } else {
                skipped += 1;
            }
        }
        self.files.truncate(self.next_file);
        self.files.extend(kept_files);
        self.file_details.truncate(self.next_file);
        self.file_details.extend(kept_details);
        self.predicate = Some(predicate);
        self.metrics.files_skipped(skipped);
        self.metrics.runtime_filter_applied(values.len());
        Ok(true)
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        loop {
            if let Some(current) = &mut self.current {
                if let Some(batch) = current.next_batch()? {
                    return crate::delta_snapshot::remap_batch(
                        batch,
                        &self.schema,
                        &self.physical_columns,
                    )
                    .map(Some);
                }
                self.current = None;
            }
            let Some(path) = self.files.get(self.next_file).cloned() else {
                return Ok(None);
            };
            self.next_file += 1;
            let columns = self.columns.clone().unwrap_or_else(|| {
                self.schema
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect()
            });
            let mut reader = ObjectParquetReader::new(self.store.clone(), path)
                .with_batch_size(self.batch_size)
                .with_metrics(self.metrics.clone())
                .with_dictionary_keys(self.dictionary_keys.clone());
            reader = reader.with_columns(
                columns
                    .iter()
                    .map(|name| {
                        crate::delta_snapshot::physical_name(name, &self.physical_columns)
                            .to_owned()
                    })
                    .collect(),
            );
            if let Some(predicate) = &self.predicate {
                reader = reader.with_predicate(crate::delta_snapshot::physical_predicate(
                    predicate,
                    &self.physical_columns,
                ));
            }
            if let Some(partition) = self.row_group_partition {
                reader = reader.with_partition(partition);
            }
            let source = reader.read_blocking()?;
            self.current = Some(source);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::{
        array::{Array, ArrayRef, AsArray, Int32DictionaryArray, Int64Array, StringArray},
        datatypes::{DataType, Field, Schema},
    };
    use object_store::memory::InMemory;

    #[test]
    fn object_delta_name_mapping_projects_and_filters_logical_columns() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::compute::cast;
        use parquet::arrow::ArrowWriter;
        use serde_json::json;

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let runtime = tokio::runtime::Runtime::new().unwrap();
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
        let properties = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_size(1)
            .build();
        let mut writer =
            ArrowWriter::try_new(Vec::new(), physical_schema, Some(properties)).unwrap();
        writer.write(&batch).unwrap();
        let bytes = writer.into_inner().unwrap();
        runtime
            .block_on(store.put(&Path::from("table/mapped.parquet"), bytes.into()))
            .unwrap();
        let schema = json!({
            "type":"struct",
            "fields":[
                {"name":"label","type":"string","nullable":true,"metadata":{"delta.columnMapping.id":2,"delta.columnMapping.physicalName":"col-label"}},
                {"name":"amount","type":"long","nullable":true,"metadata":{"delta.columnMapping.id":1,"delta.columnMapping.physicalName":"col-amount"}}
            ]
        });
        let actions = format!(
            "{}\n{}\n{}",
            json!({"metaData":{"schemaString":schema.to_string(),"configuration":{"delta.columnMapping.mode":"name"}}}),
            json!({"protocol":{"minReaderVersion":2,"minWriterVersion":5}}),
            json!({"add":{"path":"mapped.parquet"}}),
        );
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                actions.into_bytes().into(),
            ))
            .unwrap();

        let reader = ObjectDeltaReader::new(store.clone(), Path::from("table"))
            .with_columns(vec!["label".into(), "amount".into()])
            .with_predicate(StoragePredicate::Compare {
                column: "amount".into(),
                op: kaveon_core::CompareOp::Ge,
                value: kaveon_core::ScalarValue::Int64(2),
            });
        assert_eq!(
            reader
                .snapshot()
                .unwrap()
                .physical_columns
                .get("amount")
                .map(String::as_str),
            Some("col-amount")
        );
        let mut source = reader.read_blocking().unwrap();
        assert_eq!(source.schema().field(0).name(), "label");
        assert_eq!(source.schema().field(1).name(), "amount");
        let mut labels_seen = Vec::<Option<String>>::new();
        let mut amounts_seen = Vec::<i64>::new();
        while let Some(result) = source.next_batch().unwrap() {
            let labels = cast(result.column(0), &DataType::Utf8).unwrap();
            labels_seen.extend(
                labels
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
                    .map(|label| label.map(str::to_owned)),
            );
            amounts_seen.extend(
                result
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values(),
            );
        }
        assert_eq!(labels_seen, vec![Some("two".into()), Some("three".into())]);
        assert_eq!(amounts_seen, vec![2, 3]);
        let mut full_scan = ObjectDeltaReader::new(store, Path::from("table"))
            .read_blocking()
            .unwrap();
        assert_eq!(full_scan.schema().field(0).name(), "label");
        assert_eq!(full_scan.schema().field(1).name(), "amount");
        let mut full_rows = 0;
        while let Some(batch) = full_scan.next_batch().unwrap() {
            full_rows += batch.num_rows();
        }
        assert_eq!(full_rows, 3);
    }

    #[test]
    fn latest_version_probe_invalidates_on_the_next_atomic_commit() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                b"{}".to_vec().into(),
            ))
            .unwrap();
        let reader = ObjectDeltaReader::new(store.clone(), Path::from("table"));
        assert!(reader.is_latest_version(0).unwrap());

        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000001.json"),
                b"{}".to_vec().into(),
            ))
            .unwrap();
        assert!(!reader.is_latest_version(0).unwrap());
        assert!(reader.is_latest_version(1).unwrap());

        runtime
            .block_on(store.delete(&Path::from("table/_delta_log/00000000000000000001.json")))
            .unwrap();
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/_last_checkpoint"),
                br#"{"version":2,"size":1}"#.to_vec().into(),
            ))
            .unwrap();
        assert!(!reader.is_latest_version(0).unwrap());
    }

    #[test]
    fn cached_latest_snapshot_refreshes_after_a_new_delta_commit() {
        // Use a unique table path because the process-wide cache is shared by
        // all readers and intentionally outlives an individual query.
        let table = "table/cache-invalidation";
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(store.put(
                &Path::from(format!("{table}/_delta_log/00000000000000000000.json")),
                b"{}".to_vec().into(),
            ))
            .unwrap();

        let reader = ObjectDeltaReader::new(store.clone(), Path::from(table));
        assert_eq!(reader.snapshot().unwrap().version, 0);
        // A second read takes the cache path while version 0 remains current.
        assert_eq!(reader.snapshot().unwrap().version, 0);

        runtime
            .block_on(store.put(
                &Path::from(format!("{table}/_delta_log/00000000000000000001.json")),
                b"{}".to_vec().into(),
            ))
            .unwrap();
        assert_eq!(reader.snapshot().unwrap().version, 1);
    }

    #[test]
    fn empty_object_snapshot_has_schema_without_opening_data_files() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = serde_json::json!({"type":"struct","fields":[{"name":"id","type":"long","nullable":true}]}).to_string();
        let action = serde_json::json!({"metaData":{"schemaString":schema}}).to_string();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                action.into_bytes().into(),
            ))
            .unwrap();
        let reader = ObjectDeltaReader::new(store, Path::from("table"));
        assert_eq!(reader.metadata().unwrap().row_count, 0);
        let mut source = reader.read_blocking().unwrap();
        assert_eq!(source.schema().field(0).data_type(), &DataType::Int64);
        assert!(
            !source
                .apply_runtime_filter("id", &[kaveon_core::ScalarValue::Int64(1)])
                .unwrap()
        );
        assert!(source.next_batch().unwrap().is_none());
    }

    #[test]
    fn pinned_version_survives_new_commit_and_file_partitions_cover_once() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)]));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for (name, values) in [
            ("one", vec![1, 2]),
            ("two", vec![3, 4]),
            ("three", vec![5, 6, 7]),
        ] {
            let batch =
                RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(values))])
                    .unwrap();
            let mut writer =
                parquet::arrow::ArrowWriter::try_new(Vec::new(), schema.clone(), None).unwrap();
            writer.write(&batch).unwrap();
            runtime
                .block_on(store.put(
                    &Path::from(format!("table/{name}.parquet")),
                    writer.into_inner().unwrap().into(),
                ))
                .unwrap();
        }
        runtime
            .block_on(
                store.put(
                    &Path::from("table/_delta_log/00000000000000000000.json"),
                    b"{\"add\":{\"path\":\"one.parquet\"}}\n{\"add\":{\"path\":\"two.parquet\"}}"
                        .to_vec()
                        .into(),
                ),
            )
            .unwrap();
        let pinned_reader = ObjectDeltaReader::new(store.clone(), Path::from("table"));
        let pinned_snapshot = pinned_reader.snapshot().unwrap();
        let version = pinned_snapshot.version;
        runtime.block_on(store.put(&Path::from("table/_delta_log/00000000000000000001.json"), b"{\"remove\":{\"path\":\"one.parquet\"}}\n{\"add\":{\"path\":\"three.parquet\"}}".to_vec().into())).unwrap();
        assert_eq!(
            pinned_reader
                .metadata_for_snapshot(pinned_snapshot)
                .unwrap()
                .row_count,
            4
        );
        assert_eq!(
            ObjectDeltaReader::new(store.clone(), Path::from("table"))
                .metadata()
                .unwrap()
                .row_count,
            5
        );
        let mut values = Vec::new();
        for partition in 0..3 {
            let mut source = ObjectDeltaReader::new(store.clone(), Path::from("table"))
                .with_version(version)
                .with_columns(vec!["x".into()])
                .with_batch_size(1)
                .with_partition(ScanPartition::new(partition, 3).unwrap())
                .read_blocking()
                .unwrap();
            assert_eq!(source.schema(), &schema);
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
            assert!(source.next_batch().unwrap().is_none());
        }
        values.sort_unstable();
        assert_eq!(values, vec![1, 2, 3, 4]);
        let mut pruned = ObjectDeltaReader::new(store.clone(), Path::from("table"))
            .with_version(version)
            .with_predicate(StoragePredicate::Compare {
                column: "x".into(),
                op: kaveon_core::CompareOp::Lt,
                value: kaveon_core::ScalarValue::Int64(3),
            })
            .read_blocking()
            .unwrap();
        let mut selected = Vec::new();
        while let Some(batch) = pruned.next_batch().unwrap() {
            selected.extend(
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
        assert_eq!(selected, vec![1, 2]);
        assert_eq!(pruned.metrics().snapshot().row_groups_pruned(), 1);
        assert_eq!(
            ObjectDeltaReader::new(store, Path::from("table"))
                .snapshot()
                .unwrap()
                .version,
            1
        );
    }

    #[test]
    fn bounded_object_file_ranges_reuse_snapshot_and_preserve_partition_order() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut actions = Vec::new();
        for file in 0..4 {
            let values = (file * 2..file * 2 + 2).map(i64::from).collect::<Vec<_>>();
            let batch =
                RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(values))])
                    .unwrap();
            let mut writer =
                parquet::arrow::ArrowWriter::try_new(Vec::new(), schema.clone(), None).unwrap();
            writer.write(&batch).unwrap();
            let path = format!("table/part-{file}.parquet");
            runtime
                .block_on(store.put(
                    &Path::from(path.clone()),
                    writer.into_inner().unwrap().into(),
                ))
                .unwrap();
            actions.push(serde_json::json!({"add":{"path":format!("part-{file}.parquet")}}));
        }
        let log = actions
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                log.into_bytes().into(),
            ))
            .unwrap();

        let reader =
            ObjectDeltaReader::new(store, Path::from("table")).with_columns(vec!["id".into()]);
        let snapshot = Arc::new(reader.snapshot().unwrap());
        let mut all_values = Vec::new();
        for partition_index in 0..2 {
            let partition = ScanPartition::new(partition_index, 2).unwrap();
            let mut partition_values = Vec::new();
            for lane in 0..2 {
                let mut source = reader
                    .clone()
                    .with_snapshot(Arc::clone(&snapshot))
                    .with_partition(partition)
                    .with_partition_file_range(lane, lane + 1)
                    .read_blocking()
                    .unwrap();
                assert_eq!(source.schema(), &schema);
                while let Some(batch) = source.next_batch().unwrap() {
                    partition_values.extend(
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
            assert_eq!(
                partition_values,
                if partition_index == 0 {
                    vec![0, 1, 4, 5]
                } else {
                    vec![2, 3, 6, 7]
                }
            );
            all_values.extend(partition_values);
        }
        all_values.sort_unstable();
        assert_eq!(all_values, (0..8).collect::<Vec<_>>());
    }

    #[test]
    fn worker_partitions_split_a_single_object_delta_file_by_row_group() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let values = (0..8).collect::<Vec<i64>>();
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(values))]).unwrap();
        let properties = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let mut writer =
            parquet::arrow::ArrowWriter::try_new(Vec::new(), schema, Some(properties)).unwrap();
        writer.write(&batch).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(store.put(
                &Path::from("table/part-0.parquet"),
                writer.into_inner().unwrap().into(),
            ))
            .unwrap();
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                br#"{"add":{"path":"part-0.parquet"}}"#.to_vec().into(),
            ))
            .unwrap();

        let mut by_partition = Vec::new();
        for partition in 0..2 {
            let mut source = ObjectDeltaReader::new(store.clone(), Path::from("table"))
                .with_partition(ScanPartition::new(partition, 2).unwrap())
                .read_blocking()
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
    }

    #[test]
    fn object_delta_grouping_uses_compact_parquet_dictionary_keys() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("platform", DataType::Utf8, false),
            Field::new("actions", DataType::Int64, false),
        ]));
        let rows = 1_024;
        let platforms: ArrayRef = Arc::new(StringArray::from_iter_values(
            (0..rows).map(|row| if row % 2 == 0 { "Desktop" } else { "Web" }),
        ));
        let actions: ArrayRef = Arc::new(Int64Array::from(vec![1; rows]));
        let batch = RecordBatch::try_new(schema.clone(), vec![platforms, actions]).unwrap();
        let mut writer = parquet::arrow::ArrowWriter::try_new(Vec::new(), schema, None).unwrap();
        writer.write(&batch).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(store.put(
                &Path::from("table/data.parquet"),
                writer.into_inner().unwrap().into(),
            ))
            .unwrap();
        let delta_schema = serde_json::json!({"type":"struct","fields":[
            {"name":"platform","type":"string","nullable":false,"metadata":{}},
            {"name":"actions","type":"long","nullable":false,"metadata":{}}
        ]})
        .to_string();
        let log = serde_json::json!({
            "metaData": {"schemaString": delta_schema},
            "add": {"path": "data.parquet"}
        })
        .to_string();
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                log.into_bytes().into(),
            ))
            .unwrap();

        let mut source = ObjectDeltaReader::new(store, Path::from("table"))
            .with_columns(vec!["platform".into(), "actions".into()])
            .read_for_grouping(&["platform".into()])
            .unwrap();
        assert_eq!(
            source.schema().field(0).data_type(),
            &DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
        );
        let batch = source.next_batch().unwrap().unwrap();
        assert_eq!(batch.num_rows(), rows);
        let dictionary = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int32DictionaryArray>()
            .unwrap();
        let values = dictionary.values().as_string::<i32>();
        assert_eq!(values.len(), 2);
        for row in 0..rows {
            let value = values.value(dictionary.keys().value(row) as usize);
            assert_eq!(value, if row % 2 == 0 { "Desktop" } else { "Web" });
        }
        assert!(source.next_batch().unwrap().is_none());
    }

    #[test]
    fn object_delta_projects_nonleading_columns_and_restores_requested_order() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_date", DataType::Int64, false),
            Field::new("user_id", DataType::Int64, false),
            Field::new("surface", DataType::Int64, false),
            Field::new("actions", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![10, 20])),
                Arc::new(Int64Array::from(vec![100, 200])),
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(Int64Array::from(vec![7, 11])),
            ],
        )
        .unwrap();
        let mut writer = parquet::arrow::ArrowWriter::try_new(Vec::new(), schema, None).unwrap();
        writer.write(&batch).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(store.put(
                &Path::from("table/data.parquet"),
                writer.into_inner().unwrap().into(),
            ))
            .unwrap();
        let delta_schema = serde_json::json!({"type":"struct","fields":[
            {"name":"event_date","type":"long","nullable":false,"metadata":{}},
            {"name":"user_id","type":"long","nullable":false,"metadata":{}},
            {"name":"surface","type":"long","nullable":false,"metadata":{}},
            {"name":"actions","type":"long","nullable":false,"metadata":{}}
        ]})
        .to_string();
        let log = serde_json::json!({
            "metaData": {"schemaString": delta_schema},
            "add": {"path": "data.parquet"}
        })
        .to_string();
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                log.into_bytes().into(),
            ))
            .unwrap();

        // Selecting the fourth physical field used to apply file-schema
        // index 3 to the one-column decoded batch and fail with an out-of-
        // bounds schema projection. Also cover a non-physical request order.
        let mut source = ObjectDeltaReader::new(store.clone(), Path::from("table"))
            .with_columns(vec!["actions".into()])
            .read_blocking()
            .unwrap();
        assert_eq!(source.schema().field(0).name(), "actions");
        let projected = source.next_batch().unwrap().unwrap();
        assert_eq!(projected.num_columns(), 1);
        assert_eq!(
            projected
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values(),
            &[7, 11]
        );
        assert!(source.next_batch().unwrap().is_none());

        let mut reordered = ObjectDeltaReader::new(store, Path::from("table"))
            .with_columns(vec!["actions".into(), "user_id".into()])
            .read_blocking()
            .unwrap();
        assert_eq!(reordered.schema().field(0).name(), "actions");
        assert_eq!(reordered.schema().field(1).name(), "user_id");
        let projected = reordered.next_batch().unwrap().unwrap();
        assert_eq!(
            projected
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values(),
            &[7, 11]
        );
        assert_eq!(
            projected
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values(),
            &[100, 200]
        );
    }

    #[test]
    fn object_delta_grouping_handles_mixed_dictionary_and_plain_files() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("platform", DataType::Utf8, false),
            Field::new("actions", DataType::Int64, false),
        ]));
        let runtime = tokio::runtime::Runtime::new().unwrap();

        let dictionary_batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from_iter_values(
                    (0..1_024).map(|row| if row % 2 == 0 { "Desktop" } else { "Web" }),
                )),
                Arc::new(Int64Array::from((1..=1_024).collect::<Vec<_>>())),
            ],
        )
        .unwrap();
        let mut dictionary_writer =
            parquet::arrow::ArrowWriter::try_new(Vec::new(), schema.clone(), None).unwrap();
        dictionary_writer.write(&dictionary_batch).unwrap();
        let dictionary_file = dictionary_writer.into_inner().unwrap();

        let plain_batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from_iter_values(
                    (0..1_024).map(|row| if row % 2 == 0 { "Mobile" } else { "Web" }),
                )),
                Arc::new(Int64Array::from((1_025..=2_048).collect::<Vec<_>>())),
            ],
        )
        .unwrap();
        let plain_properties = parquet::file::properties::WriterProperties::builder()
            .set_dictionary_enabled(false)
            .build();
        let mut plain_writer =
            parquet::arrow::ArrowWriter::try_new(Vec::new(), schema, Some(plain_properties))
                .unwrap();
        plain_writer.write(&plain_batch).unwrap();
        let plain_file = plain_writer.into_inner().unwrap();

        runtime
            .block_on(async {
                store
                    .put(
                        &Path::from("table/data-dictionary.parquet"),
                        dictionary_file.into(),
                    )
                    .await?;
                store
                    .put(&Path::from("table/data-plain.parquet"), plain_file.into())
                    .await
            })
            .unwrap();
        let delta_schema = serde_json::json!({"type":"struct","fields":[
            {"name":"platform","type":"string","nullable":false,"metadata":{}},
            {"name":"actions","type":"long","nullable":false,"metadata":{}}
        ]})
        .to_string();
        let log = format!(
            "{}\n{}\n{}\n",
            serde_json::json!({"metaData": {"schemaString": delta_schema}}),
            serde_json::json!({"add": {"path": "data-dictionary.parquet"}}),
            serde_json::json!({"add": {"path": "data-plain.parquet"}}),
        );
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                log.into_bytes().into(),
            ))
            .unwrap();

        let mut source = ObjectDeltaReader::new(store, Path::from("table"))
            .with_columns(vec!["platform".into(), "actions".into()])
            .read_for_grouping(&["platform".into()])
            .unwrap();
        assert_eq!(
            source.schema().field(0).data_type(),
            &DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
        );
        let mut rows = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            assert_eq!(
                batch.column(0).data_type(),
                &DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
            );
            let dictionary = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int32DictionaryArray>()
                .unwrap();
            let values = dictionary.values().as_string::<i32>();
            for row in 0..batch.num_rows() {
                rows.push((
                    values
                        .value(dictionary.keys().value(row) as usize)
                        .to_owned(),
                    batch
                        .column(1)
                        .as_primitive::<arrow::datatypes::Int64Type>()
                        .value(row),
                ));
            }
        }
        assert_eq!(rows.len(), 2_048);
        assert_eq!(rows[0], ("Desktop".to_owned(), 1));
        assert_eq!(rows[1], ("Web".to_owned(), 2));
        assert_eq!(rows[1_023], ("Web".to_owned(), 1_024));
        assert_eq!(rows[1_024], ("Mobile".to_owned(), 1_025));
        assert_eq!(rows[2_047], ("Web".to_owned(), 2_048));
    }

    #[test]
    fn runtime_filter_is_accepted_before_first_object_delta_batch() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(
            std::iter::once(Field::new("x", DataType::Int64, false))
                .chain((0..4).map(|i| Field::new(format!("payload_{i}"), DataType::Utf8, false)))
                .collect::<Vec<_>>(),
        ));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for (name, values) in [
            ("part-00000.parquet", vec![1, 2]),
            ("part-00001.parquet", vec![3, 4]),
        ] {
            let batch = RecordBatch::try_new(
                schema.clone(),
                std::iter::once(Arc::new(Int64Array::from(values)) as _)
                    .chain((0..4).map(|_| {
                        Arc::new(arrow::array::StringArray::from(vec![
                            "payload-a",
                            "payload-b",
                        ])) as _
                    }))
                    .collect(),
            )
            .unwrap();
            let mut writer =
                parquet::arrow::ArrowWriter::try_new(Vec::new(), schema.clone(), None).unwrap();
            writer.write(&batch).unwrap();
            runtime
                .block_on(store.put(
                    &Path::from(format!("table/{name}")),
                    writer.into_inner().unwrap().into(),
                ))
                .unwrap();
        }
        let schema_json = serde_json::json!({"type":"struct","fields":[
            {"name":"x","type":"long","nullable":false,"metadata":{}},
            {"name":"payload_0","type":"string","nullable":false,"metadata":{}},
            {"name":"payload_1","type":"string","nullable":false,"metadata":{}},
            {"name":"payload_2","type":"string","nullable":false,"metadata":{}},
            {"name":"payload_3","type":"string","nullable":false,"metadata":{}}
        ]})
        .to_string();
        let stats = |lo: i64, hi: i64| {
            serde_json::json!({
                "numRecords": 2,
                "minValues": {"x": lo},
                "maxValues": {"x": hi},
                "nullCount": {"x": 0}
            })
            .to_string()
        };
        let delta_log = [
            serde_json::json!({
                "metaData": {"schemaString": schema_json, "partitionColumns": []}
            })
            .to_string(),
            serde_json::json!({
                "add": {"path": "part-00000.parquet", "stats": stats(1, 2)}
            })
            .to_string(),
            serde_json::json!({
                "add": {"path": "part-00001.parquet", "stats": stats(3, 4)}
            })
            .to_string(),
        ]
        .join("\n");
        runtime
            .block_on(store.put(
                &Path::from("table/_delta_log/00000000000000000000.json"),
                delta_log.into_bytes().into(),
            ))
            .unwrap();

        let mut source = ObjectDeltaReader::new(store, Path::from("table"))
            .with_columns(
                std::iter::once("x".to_owned())
                    .chain((0..4).map(|i| format!("payload_{i}")))
                    .collect(),
            )
            .read_blocking()
            .unwrap();
        assert!(
            source
                .apply_runtime_filter("x", &[kaveon_core::ScalarValue::Int64(2)],)
                .unwrap()
        );
        assert_eq!(source.metrics().snapshot().runtime_filters_applied, 1);
        assert_eq!(source.metrics().snapshot().runtime_filter_values, 1);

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
        assert_eq!(values, vec![2]);
        assert_eq!(source.metrics().snapshot().files_skipped, 1);
    }
}
