//! Shared object-store range reader. Credentials come from provider chains, never URIs.
use crate::{
    ScanMetrics, ScanPartition,
    parquet_reader::{
        bloom_prune_async, matching_row_groups, projection_indices, record_selection_metrics,
        validate_predicate,
    },
    scan_predicate::{LateMaterialisation, RowFilterPlan},
};
use arrow::{datatypes::SchemaRef, record_batch::RecordBatch};
use futures::StreamExt;
use kaveon_core::{BatchSource, KaveonError, Result, StoragePredicate};
use object_store::{
    GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOpts,
    PutOptions, PutPayload, PutResult, Result as ObjectStoreResult, aws::AmazonS3Builder,
    path::Path,
};
use parquet::arrow::{
    ParquetRecordBatchStreamBuilder, ProjectionMask,
    arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions},
    async_reader::ParquetObjectReader,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

/// A successful object-store response can still fail while its ranged body is
/// being decoded. Retry only transient transport/service failures at the
/// range boundary; missing objects and authorization failures remain final.
const RANGE_READ_RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(900),
];

pub(crate) fn is_transient_range_read_error(error: &object_store::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    [
        "error decoding response body",
        "error sending request",
        "connection reset",
        "connection closed before message completed",
        "broken pipe",
        "unexpected end of file",
        "timed out",
        "operationtimedout",
        "serverbusy",
        "too many requests",
        "service unavailable",
        "internal server error",
        "request is throttled",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Collect an object-store response with a bounded retry around both the
/// request and body consumption. Some cloud stores return response headers
/// successfully and surface transient transport failures only while the body
/// stream is being decoded.
pub(crate) async fn get_opts_bytes_with_retry(
    store: &dyn ObjectStore,
    location: &Path,
    options: GetOptions,
) -> ObjectStoreResult<bytes::Bytes> {
    let mut attempt = 0;
    loop {
        let result = match store.get_opts(location, options.clone()).await {
            Ok(result) => result,
            Err(failure)
                if is_transient_range_read_error(&failure)
                    && attempt < RANGE_READ_RETRY_BACKOFF.len() =>
            {
                tokio::time::sleep(RANGE_READ_RETRY_BACKOFF[attempt]).await;
                attempt += 1;
                continue;
            }
            Err(failure) => return Err(failure),
        };
        match result.bytes().await {
            Ok(bytes) => return Ok(bytes),
            Err(failure)
                if is_transient_range_read_error(&failure)
                    && attempt < RANGE_READ_RETRY_BACKOFF.len() =>
            {
                tokio::time::sleep(RANGE_READ_RETRY_BACKOFF[attempt]).await;
                attempt += 1;
            }
            Err(failure) => return Err(failure),
        }
    }
}

#[derive(Clone)]
pub struct ObjectLocation {
    pub store: Arc<dyn ObjectStore>,
    pub path: Path,
}

impl ObjectLocation {
    pub fn from_uri(uri: &str) -> Result<Self> {
        if uri.contains(['?', '#', '\\']) {
            return Err(error(
                "object URI cannot contain query, fragment, or backslash",
            ));
        }
        if let Some(rest) = uri.strip_prefix("s3://") {
            let (bucket, key) = rest
                .split_once('/')
                .ok_or_else(|| error("S3 URI requires bucket/key"))?;
            if bucket.is_empty() || bucket.contains('@') {
                return Err(error("invalid S3 bucket authority"));
            }
            let path = relative_path(key)?;
            let store = AmazonS3Builder::from_env()
                .with_bucket_name(bucket)
                .build()
                .map_err(storage_error)?;
            return Ok(Self {
                store: Arc::new(store),
                path,
            });
        }
        let rest = uri
            .strip_prefix("abfss://")
            .ok_or_else(|| error("expected s3:// or abfss:// object URI"))?;
        let (authority, key) = rest
            .split_once('/')
            .ok_or_else(|| error("ADLS URI requires an object path"))?;
        let (container, host) = authority
            .split_once('@')
            .ok_or_else(|| error("ADLS URI requires container@account authority"))?;
        let account = host
            .strip_suffix(".dfs.core.windows.net")
            .ok_or_else(|| error("ADLS URI requires dfs.core.windows.net"))?;
        if container.is_empty()
            || account.is_empty()
            || !account.bytes().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(error("invalid ADLS authority"));
        }
        let path = relative_path(key)?;
        let store = crate::adls_reader::uri_adls_store(account, container)?;
        Ok(Self { store, path })
    }
}

pub(crate) fn relative_path(value: &str) -> Result<Path> {
    if value.is_empty()
        || value.starts_with('/')
        || value.contains(['\\', '?', '#'])
        || value.split('/').any(|part| matches!(part, ".." | "." | ""))
    {
        return Err(error(
            "object path must be a nonempty normalized relative path",
        ));
    }
    Path::parse(value).map_err(storage_error)
}

#[derive(Clone)]
pub struct ObjectParquetReader {
    location: ObjectLocation,
    batch_size: usize,
    columns: Option<Vec<String>>,
    dictionary_keys: Vec<String>,
    predicate: Option<StoragePredicate>,
    partition: Option<ScanPartition>,
    /// The schema the catalog serves for the table, for the partition
    /// columns of a directory table at this location.
    catalog_schema: Option<SchemaRef>,
    metrics: ScanMetrics,
    late_materialisation: LateMaterialisation,
}

pub struct ObjectBatchSource {
    schema: SchemaRef,
    receiver: mpsc::Receiver<Result<Option<RecordBatch>>>,
    metrics: ScanMetrics,
    exhausted: bool,
    start: Option<mpsc::SyncSender<()>>,
    runtime_predicate: Option<Arc<Mutex<Option<StoragePredicate>>>>,
}

/// Adds byte accounting to the generic Parquet object-reader path. The
/// parquet crate reads through `ObjectStore`, so instrumenting only the ADLS
/// specific reader leaves S3 and ADLS Delta scans reporting zero bytes.
#[derive(Clone)]
struct MeteredObjectStore {
    inner: Arc<dyn ObjectStore>,
    metrics: ScanMetrics,
}

impl MeteredObjectStore {
    async fn get_range_with_retry(
        &self,
        location: &Path,
        range: std::ops::Range<usize>,
    ) -> ObjectStoreResult<bytes::Bytes> {
        let mut attempt = 0;
        loop {
            match self.inner.get_range(location, range.clone()).await {
                Ok(bytes) => return Ok(bytes),
                Err(failure)
                    if is_transient_range_read_error(&failure)
                        && attempt < RANGE_READ_RETRY_BACKOFF.len() =>
                {
                    tokio::time::sleep(RANGE_READ_RETRY_BACKOFF[attempt]).await;
                    attempt += 1;
                }
                Err(failure) => return Err(failure),
            }
        }
    }

    async fn get_ranges_with_retry(
        &self,
        location: &Path,
        ranges: &[std::ops::Range<usize>],
    ) -> ObjectStoreResult<Vec<bytes::Bytes>> {
        let mut attempt = 0;
        loop {
            match self.inner.get_ranges(location, ranges).await {
                Ok(bytes) => return Ok(bytes),
                Err(failure)
                    if is_transient_range_read_error(&failure)
                        && attempt < RANGE_READ_RETRY_BACKOFF.len() =>
                {
                    tokio::time::sleep(RANGE_READ_RETRY_BACKOFF[attempt]).await;
                    attempt += 1;
                }
                Err(failure) => return Err(failure),
            }
        }
    }
}

impl std::fmt::Debug for MeteredObjectStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MeteredObjectStore")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for MeteredObjectStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(formatter)
    }
}

#[async_trait::async_trait]
impl ObjectStore for MeteredObjectStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        options: PutOptions,
    ) -> ObjectStoreResult<PutResult> {
        self.inner.put_opts(location, payload, options).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        options: PutMultipartOpts,
    ) -> ObjectStoreResult<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, options).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> ObjectStoreResult<GetResult> {
        self.inner.get_opts(location, options).await
    }

    async fn get_range(
        &self,
        location: &Path,
        range: std::ops::Range<usize>,
    ) -> ObjectStoreResult<bytes::Bytes> {
        let result = self.get_range_with_retry(location, range).await?;
        self.metrics.remote_bytes_read(result.len());
        Ok(result)
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[std::ops::Range<usize>],
    ) -> ObjectStoreResult<Vec<bytes::Bytes>> {
        let results = self.get_ranges_with_retry(location, ranges).await?;
        self.metrics
            .remote_bytes_read(results.iter().map(bytes::Bytes::len).sum());
        Ok(results)
    }

    async fn delete(&self, location: &Path) -> ObjectStoreResult<()> {
        self.inner.delete(location).await
    }

    fn list(
        &self,
        prefix: Option<&Path>,
    ) -> futures::stream::BoxStream<'_, ObjectStoreResult<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> ObjectStoreResult<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy(&self, from: &Path, to: &Path) -> ObjectStoreResult<()> {
        self.inner.copy(from, to).await
    }

    async fn copy_if_not_exists(&self, from: &Path, to: &Path) -> ObjectStoreResult<()> {
        self.inner.copy_if_not_exists(from, to).await
    }
}

pub(crate) fn metered_store(
    store: Arc<dyn ObjectStore>,
    metrics: &ScanMetrics,
) -> Arc<dyn ObjectStore> {
    Arc::new(MeteredObjectStore {
        inner: store,
        metrics: metrics.clone(),
    })
}

impl ObjectBatchSource {
    pub fn metrics(&self) -> ScanMetrics {
        self.metrics.clone()
    }
}

impl BatchSource for ObjectBatchSource {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }
    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        if self.exhausted {
            return Ok(None);
        }
        if let Some(start) = self.start.take() {
            start
                .send(())
                .map_err(|_| error("object reader terminated before decoding started"))?;
        }
        let batch = self
            .receiver
            .recv()
            .map_err(|_| error("object reader terminated without an end-of-stream marker"))??;
        self.exhausted = batch.is_none();
        Ok(batch)
    }

    fn apply_runtime_filter(
        &mut self,
        column: &str,
        values: &[kaveon_core::ScalarValue],
    ) -> Result<bool> {
        let Some(shared) = &self.runtime_predicate else {
            return Ok(false);
        };
        if self.start.is_none() || values.is_empty() {
            return Ok(false);
        }
        let predicate = StoragePredicate::In {
            column: column.to_owned(),
            values: values.to_vec(),
        };
        let mut guard = shared
            .lock()
            .map_err(|_| error("object reader runtime-filter state was poisoned"))?;
        *guard = Some(match guard.take() {
            Some(existing) => StoragePredicate::And(vec![existing, predicate]),
            None => predicate,
        });
        self.metrics.runtime_filter_applied(values.len());
        Ok(true)
    }
}

impl ObjectParquetReader {
    pub fn new(store: Arc<dyn ObjectStore>, path: Path) -> Self {
        Self {
            location: ObjectLocation { store, path },
            batch_size: 8_192,
            columns: None,
            dictionary_keys: Vec::new(),
            predicate: None,
            partition: None,
            catalog_schema: None,
            metrics: ScanMetrics::default(),
            late_materialisation: LateMaterialisation::from_environment(),
        }
    }
    pub fn from_uri(uri: &str) -> Result<Self> {
        let location = ObjectLocation::from_uri(uri)?;
        Ok(Self::new(location.store, location.path))
    }
    pub fn with_batch_size(mut self, value: usize) -> Self {
        self.batch_size = value;
        self
    }
    pub fn with_columns(mut self, value: Vec<String>) -> Self {
        self.columns = Some(value);
        self
    }
    pub(crate) fn with_dictionary_keys(mut self, value: Vec<String>) -> Self {
        self.dictionary_keys = value;
        self
    }
    pub fn with_predicate(mut self, value: StoragePredicate) -> Self {
        self.predicate = Some(match self.predicate.take() {
            Some(previous) => StoragePredicate::And(vec![previous, value]),
            None => value,
        });
        self
    }
    pub fn with_partition(mut self, value: ScanPartition) -> Self {
        self.partition = Some(value);
        self
    }
    /// The schema the catalog serves for the table: when the location is a
    /// directory table, a partition column it names is read as the type it
    /// gives.
    pub fn with_catalog_schema(mut self, value: SchemaRef) -> Self {
        self.catalog_schema = Some(value);
        self
    }
    pub fn with_metrics(mut self, value: ScanMetrics) -> Self {
        self.metrics = value;
        self
    }
    /// Whether the predicate's evaluable part runs inside the decoder
    /// (see [`LateMaterialisation`]); the process default otherwise.
    pub fn with_late_materialisation(mut self, mode: LateMaterialisation) -> Self {
        self.late_materialisation = mode;
        self
    }

    pub async fn metadata(&self) -> Result<crate::ParquetFileMetadata> {
        let meta = self
            .location
            .store
            .head(&self.location.path)
            .await
            .map_err(storage_error)?;
        let file_bytes = meta.size as u64;
        let last_modified_ms = meta.last_modified.timestamp_millis();
        let reader = ParquetObjectReader::new(
            metered_store(self.location.store.clone(), &self.metrics),
            meta,
        );
        let builder = ParquetRecordBatchStreamBuilder::new(reader)
            .await
            .map_err(storage_error)?;
        Ok(crate::ParquetFileMetadata {
            schema: builder.schema().clone(),
            row_count: u64::try_from(builder.metadata().file_metadata().num_rows())
                .map_err(storage_error)?,
            row_group_count: builder.metadata().num_row_groups(),
            profile: crate::FooterProfile::from_parquet(
                builder.metadata(),
                file_bytes,
                Some(last_modified_ms),
            ),
        })
    }

    /// Inspect a file footer once to decide which text grouping keys can use
    /// Parquet's dictionary pages as Arrow dictionary arrays.
    pub(crate) async fn grouped_schema(
        self,
        candidates: Vec<String>,
    ) -> Result<(SchemaRef, Vec<String>)> {
        let meta = self
            .location
            .store
            .head(&self.location.path)
            .await
            .map_err(storage_error)?;
        let reader = ParquetObjectReader::new(
            metered_store(self.location.store.clone(), &self.metrics),
            meta,
        );
        let builder = ParquetRecordBatchStreamBuilder::new(reader)
            .await
            .map_err(storage_error)?;
        let schema = builder.schema().clone();
        let keys = crate::parquet_reader::dictionary_grouping_keys(
            &schema,
            builder.metadata(),
            &candidates,
        );
        Ok((schema, keys))
    }

    pub fn read_blocking(mut self) -> Result<ObjectBatchSource> {
        if self.batch_size == 0 {
            return Err(error("batch size must be greater than zero"));
        }
        let (initial_tx, initial_rx) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::sync_channel(2);
        let (start_tx, start_rx) = mpsc::sync_channel(1);
        let deferred_mode = Arc::new(AtomicBool::new(false));
        let deferred_mode_for_worker = Arc::clone(&deferred_mode);
        let runtime_predicate = Arc::new(Mutex::new(self.predicate.clone()));
        let runtime_predicate_for_worker = Arc::clone(&runtime_predicate);
        std::thread::Builder::new()
            .name("kaveon-object-reader".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(failure) => {
                        let _ = initial_tx.send(Err(storage_error(failure)));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let meta = match self.location.store.head(&self.location.path).await {
                        Ok(meta) => meta,
                        Err(object_store::Error::NotFound { .. }) => {
                            // No object at the location: a directory of
                            // Parquet files is a table too.
                            let (start_tx, start_rx) = mpsc::sync_channel(1);
                            let _ = start_tx.send(());
                            self.directory_reader()
                                .run(initial_tx, tx, start_rx, Arc::new(Mutex::new(None)))
                                .await;
                            return;
                        }
                        Err(failure) => {
                            let _ = initial_tx.send(Err(storage_error(failure)));
                            return;
                        }
                    };
                    let footer_started = std::time::Instant::now();
                    let metadata_builder =
                        match ParquetRecordBatchStreamBuilder::new(ParquetObjectReader::new(
                            metered_store(self.location.store.clone(), &self.metrics),
                            meta.clone(),
                        ))
                        .await
                        {
                            Ok(builder) => builder,
                            Err(failure) => {
                                let _ = initial_tx.send(Err(storage_error(failure)));
                                return;
                            }
                        };
                    self.metrics.footer_time(footer_started.elapsed());
                    // The decoder's projection mask returns selected roots
                    // in physical file order. Build the caller-order
                    // projection against that narrowed scan schema so its
                    // indices are relative to the decoded batch. Applying
                    // indices from the full file schema to a projected batch
                    // fails (and can read the wrong field) whenever a query
                    // selects a non-leading column, such as SUM(actions).
                    let full_schema = metadata_builder.schema().clone();
                    // Keep the footer metadata already fetched to publish the
                    // schema. The streaming reader below can reuse it instead
                    // of issuing a second remote footer read for this file.
                    let parquet_metadata = metadata_builder.metadata().clone();
                    let projected_schema = match self.columns.as_deref() {
                        Some(columns) => {
                            let projected = projection_indices(&full_schema, columns).and_then(
                                |mut indices| {
                                    indices.sort_unstable();
                                    indices.dedup();
                                    full_schema
                                        .project(&indices)
                                        .map(Arc::new)
                                        .map_err(storage_error)
                                },
                            );
                            match projected {
                                Ok(schema) => schema,
                                Err(failure) => {
                                    let _ = initial_tx.send(Err(failure));
                                    return;
                                }
                            }
                        }
                        None => Arc::clone(&full_schema),
                    };
                    let (schema, output_projection) =
                        match crate::parquet_reader::ordered_projection(
                            projected_schema,
                            self.columns.as_deref(),
                        ) {
                            Ok(projection) => projection,
                            Err(failure) => {
                                let _ = initial_tx.send(Err(failure));
                                return;
                            }
                        };
                    let schema = match dictionary_reader_schema(&schema, &self.dictionary_keys) {
                        Ok(schema) => schema,
                        Err(failure) => {
                            let _ = initial_tx.send(Err(failure));
                            return;
                        }
                    };
                    deferred_mode_for_worker.store(true, Ordering::Release);
                    if initial_tx.send(Ok((schema, self.metrics.clone()))).is_err() {
                        return;
                    }
                    if start_rx.recv().is_err() {
                        return;
                    }
                    self.predicate = match runtime_predicate_for_worker.lock() {
                        Ok(guard) => guard.clone(),
                        Err(_) => {
                            let _ = tx.send(Err(error(
                                "object reader runtime-filter state was poisoned",
                            )));
                            return;
                        }
                    };
                    let built = async {
                        self.metrics.files_considered(1);
                        // With a predicate the decoder may run a row
                        // filter, which reads only the pages the selection
                        // touches when the offset index is at hand.
                        let reader = ParquetObjectReader::new(
                            metered_store(self.location.store, &self.metrics),
                            meta.clone(),
                        )
                        .with_preload_offset_index(self.predicate.is_some());
                        let output_schema =
                            dictionary_reader_schema(&full_schema, &self.dictionary_keys)?;
                        let metadata = ArrowReaderMetadata::try_new(
                            parquet_metadata,
                            ArrowReaderOptions::new().with_schema(output_schema),
                        )
                        .map_err(storage_error)?;
                        let mut builder =
                            ParquetRecordBatchStreamBuilder::new_with_metadata(reader, metadata)
                                .with_batch_size(self.batch_size);
                        self.metrics.file_opened();
                        let schema = builder.schema().clone();
                        let projection = self
                            .columns
                            .as_ref()
                            .map(|columns| projection_indices(&schema, columns))
                            .transpose()?;
                        if let Some(indices) = &projection {
                            let mask =
                                ProjectionMask::roots(builder.parquet_schema(), indices.clone());
                            builder = builder.with_projection(mask);
                        }
                        let considered = builder.metadata().num_row_groups();
                        let coerced = self
                            .predicate
                            .as_ref()
                            .map(|predicate| predicate.coerced_for(&schema));
                        let mut groups = if let Some(predicate) = &coerced {
                            validate_predicate(predicate, &schema)?;
                            matching_row_groups(builder.metadata().as_ref(), &schema, predicate)
                        } else {
                            (0..considered).collect()
                        };
                        if let Some(partition) = self.partition {
                            groups.retain(|&ordinal| partition.contains(ordinal));
                        }
                        if let Some(predicate) = &coerced {
                            groups = bloom_prune_async(
                                &mut builder,
                                &schema,
                                predicate,
                                groups,
                                &self.metrics,
                            )
                            .await?;
                        }
                        record_selection_metrics(
                            builder.metadata().as_ref(),
                            &groups,
                            projection.as_deref(),
                            &self.metrics,
                        );
                        // Late materialisation on the same terms as the
                        // ADLS reader: the predicate's evaluable part runs
                        // inside the decoder when the rest of the
                        // projection outweighs its columns.
                        let row_filter_plan = coerced
                            .as_ref()
                            .and_then(|predicate| RowFilterPlan::new(predicate, &schema))
                            .filter(|plan| {
                                self.late_materialisation.applies(
                                    builder.metadata().as_ref(),
                                    &groups,
                                    projection.as_deref(),
                                    &plan.columns(),
                                    false,
                                )
                            });
                        if let Some(mut plan) = row_filter_plan {
                            plan.order_by_bytes(builder.metadata().as_ref(), &groups);
                            let row_filter =
                                plan.row_filter(builder.parquet_schema(), &self.metrics);
                            builder = builder.with_row_filter(row_filter);
                        }
                        builder
                            .with_row_groups(groups)
                            .build()
                            .map_err(storage_error)
                    }
                    .await;
                    let mut stream = match built {
                        Ok(stream) => stream,
                        Err(failure) => {
                            let _ = initial_tx.send(Err(failure));
                            return;
                        }
                    };
                    loop {
                        let start = std::time::Instant::now();
                        let next = stream.next().await;
                        self.metrics.read_time(start.elapsed());
                        match next {
                            Some(Ok(batch)) => {
                                let batch = match &output_projection {
                                    Some(indices) => match batch.project(indices) {
                                        Ok(batch) => batch,
                                        Err(failure) => {
                                            let _ = tx.send(Err(storage_error(failure)));
                                            break;
                                        }
                                    },
                                    None => batch,
                                };
                                self.metrics.emitted(batch.num_rows());
                                if tx.send(Ok(Some(batch))).is_err() {
                                    break;
                                }
                            }
                            Some(Err(failure)) => {
                                let _ = tx.send(Err(storage_error(failure)));
                                break;
                            }
                            None => {
                                let _ = tx.send(Ok(None));
                                break;
                            }
                        }
                    }
                });
            })
            .map_err(storage_error)?;
        let (schema, metrics) = initial_rx
            .recv()
            .map_err(|_| error("object reader terminated before initialization"))??;
        Ok(ObjectBatchSource {
            schema,
            receiver: rx,
            metrics,
            exhausted: false,
            start: deferred_mode.load(Ordering::Acquire).then_some(start_tx),
            runtime_predicate: deferred_mode
                .load(Ordering::Acquire)
                .then_some(runtime_predicate),
        })
    }
}

impl ObjectParquetReader {
    /// The same location read as a directory table, with this reader's
    /// projection, predicate, partition and metrics. The per-file caches are
    /// namespaced by the store's own description.
    fn directory_reader(&self) -> crate::ObjectDirectoryReader {
        let mut reader = crate::ObjectDirectoryReader::new(
            Arc::clone(&self.location.store),
            "object",
            self.location.store.to_string(),
            self.location.path.clone(),
        )
        .with_batch_size(self.batch_size)
        .with_metrics(self.metrics.clone());
        if let Some(columns) = &self.columns {
            reader = reader.with_columns(columns.clone());
        }
        if let Some(predicate) = &self.predicate {
            reader = reader.with_predicate(predicate.clone());
        }
        if let Some(partition) = self.partition {
            reader = reader.with_partition(partition);
        }
        if let Some(schema) = &self.catalog_schema {
            reader = reader.with_catalog_schema(Arc::clone(schema));
        }
        reader
    }
}

fn dictionary_reader_schema(schema: &SchemaRef, keys: &[String]) -> Result<SchemaRef> {
    for key in keys {
        let field = schema
            .field_with_name(key)
            .map_err(|_| error(format!("grouping column '{key}' is missing from Parquet")))?;
        if field.data_type() != &arrow::datatypes::DataType::Utf8 {
            return Err(error(format!("grouping column '{key}' is no longer Utf8")));
        }
    }
    Ok(crate::parquet_reader::dictionary_key_schema(schema, keys))
}

pub(crate) fn error(message: impl Into<String>) -> KaveonError {
    KaveonError::Storage(message.into())
}
pub(crate) fn storage_error(failure: impl std::fmt::Display) -> KaveonError {
    error(failure.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::{
        array::{Float64Array, Int64Array},
        datatypes::{DataType, Field, Schema},
    };
    use object_store::memory::InMemory;
    use parquet::arrow::ArrowWriter;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[test]
    fn range_retry_classifier_excludes_missing_and_authorization_errors() {
        let transient = object_store::Error::Generic {
            store: "fault-injection",
            source: Box::new(std::io::Error::other("error decoding response body")),
        };
        let missing = object_store::Error::NotFound {
            path: "table/missing.parquet".into(),
            source: Box::new(std::io::Error::other("not found")),
        };
        let denied = object_store::Error::PermissionDenied {
            path: "table/private.parquet".into(),
            source: Box::new(std::io::Error::other("permission denied")),
        };

        assert!(is_transient_range_read_error(&transient));
        assert!(!is_transient_range_read_error(&missing));
        assert!(!is_transient_range_read_error(&denied));
    }

    #[tokio::test]
    async fn get_opts_body_decode_failure_is_retried_and_returns_exact_bytes() {
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("table/body-retry.bin");
        let expected = bytes::Bytes::from_static(b"exact response body");
        inner.put(&path, expected.clone().into()).await.unwrap();
        let store = FaultInjectingObjectStore {
            inner,
            fail_reads: Arc::new(AtomicBool::new(false)),
            failures_remaining: Arc::new(AtomicUsize::new(0)),
            failed_reads: Arc::new(AtomicUsize::new(0)),
            body_failures_remaining: Arc::new(AtomicUsize::new(3)),
        };

        let actual = get_opts_bytes_with_retry(&store, &path, GetOptions::default())
            .await
            .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(store.body_failures_remaining.load(Ordering::Acquire), 0);
    }

    /// Object store that can inject a transient range-read failure after the
    /// Parquet footer has been opened. This exercises scan-time failure
    /// handling rather than making reader initialization fail.
    #[derive(Clone)]
    struct FaultInjectingObjectStore {
        inner: Arc<dyn ObjectStore>,
        fail_reads: Arc<AtomicBool>,
        failures_remaining: Arc<AtomicUsize>,
        failed_reads: Arc<AtomicUsize>,
        body_failures_remaining: Arc<AtomicUsize>,
    }

    impl FaultInjectingObjectStore {
        fn maybe_fail(&self) -> ObjectStoreResult<()> {
            let one_shot_failure = self
                .failures_remaining
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok();
            if self.fail_reads.load(Ordering::Acquire) || one_shot_failure {
                self.failed_reads.fetch_add(1, Ordering::AcqRel);
                return Err(object_store::Error::Generic {
                    store: "fault-injection",
                    source: Box::new(std::io::Error::other(
                        "transient object read failure: connection reset by peer",
                    )),
                });
            }
            Ok(())
        }
    }

    impl std::fmt::Debug for FaultInjectingObjectStore {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("FaultInjectingObjectStore")
                .field("inner", &self.inner)
                .finish_non_exhaustive()
        }
    }

    impl std::fmt::Display for FaultInjectingObjectStore {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.inner.fmt(formatter)
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for FaultInjectingObjectStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            options: PutOptions,
        ) -> ObjectStoreResult<PutResult> {
            self.inner.put_opts(location, payload, options).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            options: PutMultipartOpts,
        ) -> ObjectStoreResult<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, options).await
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> ObjectStoreResult<GetResult> {
            self.maybe_fail()?;
            let result = self.inner.get_opts(location, options).await?;
            let fail_body = self
                .body_failures_remaining
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok();
            if fail_body {
                return Ok(GetResult {
                    payload: object_store::GetResultPayload::Stream(Box::pin(
                        futures::stream::once(async {
                            Err(object_store::Error::Generic {
                                store: "fault-injection",
                                source: Box::new(std::io::Error::other(
                                    "error decoding response body",
                                )),
                            })
                        }),
                    )),
                    meta: result.meta,
                    range: result.range,
                    attributes: result.attributes,
                });
            }
            Ok(result)
        }

        async fn get_range(
            &self,
            location: &Path,
            range: std::ops::Range<usize>,
        ) -> ObjectStoreResult<bytes::Bytes> {
            self.maybe_fail()?;
            self.inner.get_range(location, range).await
        }

        async fn get_ranges(
            &self,
            location: &Path,
            ranges: &[std::ops::Range<usize>],
        ) -> ObjectStoreResult<Vec<bytes::Bytes>> {
            self.maybe_fail()?;
            self.inner.get_ranges(location, ranges).await
        }

        async fn delete(&self, location: &Path) -> ObjectStoreResult<()> {
            self.inner.delete(location).await
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> futures::stream::BoxStream<'_, ObjectStoreResult<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> ObjectStoreResult<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy(&self, from: &Path, to: &Path) -> ObjectStoreResult<()> {
            self.inner.copy(from, to).await
        }

        async fn copy_if_not_exists(&self, from: &Path, to: &Path) -> ObjectStoreResult<()> {
            self.inner.copy_if_not_exists(from, to).await
        }
    }

    #[test]
    fn rejects_unsafe_uris_before_credentials_or_network() {
        for uri in [
            "s3://bucket/../data",
            "s3://bucket/data?secret=x",
            "s3://user@bucket/data",
            "abfss://c@a.invalid/data",
        ] {
            assert!(ObjectLocation::from_uri(uri).is_err(), "{uri}");
        }
    }
    #[test]
    fn object_ranges_project_and_partition_without_losing_rows() {
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from(vec![1, 2, 3, 4]))],
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
        writer.write(&batch.slice(0, 2)).unwrap();
        writer.flush().unwrap();
        writer.write(&batch.slice(2, 2)).unwrap();
        writer.close().unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("table/data.parquet");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(store.put(&path, bytes.into()))
            .unwrap();
        let mut rows = 0;
        for i in 0..2 {
            let metrics = ScanMetrics::default();
            let mut source = ObjectParquetReader::new(store.clone(), path.clone())
                .with_columns(vec!["x".into()])
                .with_partition(ScanPartition::new(i, 2).unwrap())
                .with_metrics(metrics.clone())
                .read_blocking()
                .unwrap();
            while let Some(batch) = source.next_batch().unwrap() {
                rows += batch.num_rows();
            }
            assert!(source.next_batch().unwrap().is_none());
            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.row_groups_considered, 2);
            assert_eq!(snapshot.row_groups_selected, 1);
            assert_eq!(snapshot.rows_selected, 2);
            assert!(snapshot.compressed_bytes_selected > 0);
            assert!(snapshot.remote_bytes_read > 0);
            assert_eq!(snapshot.remote_bytes_read, snapshot.compressed_bytes_read);
        }
        assert_eq!(rows, 4);
        assert!(
            ObjectParquetReader::new(store, path)
                .with_columns(vec!["missing".into()])
                .read_blocking()
                .is_err()
        );
    }

    #[test]
    fn transient_object_read_failure_fails_scan_and_full_retry_returns_exact_rows() {
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from((0_i64..128).collect::<Vec<_>>()))],
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("table/transient-read.parquet");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(inner.put(&path, bytes.into()))
            .unwrap();
        let fail_reads = Arc::new(AtomicBool::new(false));
        let failures_remaining = Arc::new(AtomicUsize::new(0));
        let failed_reads = Arc::new(AtomicUsize::new(0));
        let store: Arc<dyn ObjectStore> = Arc::new(FaultInjectingObjectStore {
            inner,
            fail_reads: Arc::clone(&fail_reads),
            failures_remaining: Arc::clone(&failures_remaining),
            failed_reads: Arc::clone(&failed_reads),
            body_failures_remaining: Arc::new(AtomicUsize::new(0)),
        });

        // Two interrupted range bodies are retried and the exact result is
        // returned once, with no duplicate or missing rows.
        let mut recovered_scan = ObjectParquetReader::new(Arc::clone(&store), path.clone())
            .with_columns(vec!["x".into()])
            .with_batch_size(16)
            .read_blocking()
            .unwrap();
        failures_remaining.store(2, Ordering::Release);
        let mut recovered_rows = Vec::new();
        while let Some(batch) = recovered_scan.next_batch().unwrap() {
            recovered_rows.extend(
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
        assert_eq!(recovered_rows, (0_i64..128).collect::<Vec<_>>());
        assert_eq!(failed_reads.load(Ordering::Acquire), 2);

        // Persistent transport faults still fail the scan after the bounded
        // retry budget; a whole-query retry remains an explicit caller action.
        let mut failed_scan = ObjectParquetReader::new(Arc::clone(&store), path.clone())
            .with_columns(vec!["x".into()])
            .with_batch_size(16)
            .read_blocking()
            .unwrap();
        fail_reads.store(true, Ordering::Release);
        let failure = failed_scan.next_batch().expect_err(
            "transient object failure must fail the scan, not return a partial success",
        );
        assert!(
            failure.to_string().contains("connection reset by peer"),
            "{failure}"
        );
        assert!(failed_reads.load(Ordering::Acquire) >= 5);

        // A whole-query retry after the transient fault clears must return all
        // rows once, in order; the failed attempt is never mistaken for a
        // successful truncated result.
        fail_reads.store(false, Ordering::Release);
        let mut retry = ObjectParquetReader::new(store, path)
            .with_columns(vec!["x".into()])
            .with_batch_size(16)
            .read_blocking()
            .unwrap();
        let mut seen = Vec::new();
        while let Some(batch) = retry.next_batch().unwrap() {
            seen.extend(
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
        assert_eq!(seen, (0_i64..128).collect::<Vec<_>>());
    }

    #[test]
    fn pushes_runtime_filter_before_object_decode() {
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from(vec![1, 2, 3, 4]))],
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("table/runtime-filter.parquet");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(store.put(&path, bytes.into()))
            .unwrap();

        let mut source = ObjectParquetReader::new(store, path)
            .with_columns(vec!["x".into()])
            .with_late_materialisation(LateMaterialisation::Always)
            .read_blocking()
            .unwrap();
        assert!(
            source
                .apply_runtime_filter(
                    "x",
                    &[
                        kaveon_core::ScalarValue::Int64(2),
                        kaveon_core::ScalarValue::Int64(4)
                    ],
                )
                .unwrap()
        );
        let mut seen = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            seen.extend(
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
        assert_eq!(seen, vec![2, 4]);
    }

    #[test]
    fn object_runtime_filter_preserves_float64_values_before_decode() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "score",
            DataType::Float64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Float64Array::from(vec![
                1.5_f64, 2.25_f64, 3.5_f64, 4.75_f64,
            ]))],
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("table/float64-runtime-filter.parquet");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(store.put(&path, bytes.into()))
            .unwrap();

        let mut source = ObjectParquetReader::new(store, path)
            .with_columns(vec!["score".into()])
            .with_late_materialisation(LateMaterialisation::Always)
            .read_blocking()
            .unwrap();
        assert!(
            source
                .apply_runtime_filter("score", &[kaveon_core::ScalarValue::Float64(2.25_f64)])
                .unwrap()
        );
        let mut seen = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            seen.extend(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .unwrap()
                    .iter()
                    .flatten(),
            );
        }
        assert_eq!(seen, vec![2.25_f64]);
    }

    /// The row filter over an object store: a LIKE over a text column
    /// admits exactly its rows, whether it runs inside the decoder or on
    /// the decoded batches, and the statistics still drop row groups first.
    #[test]
    fn row_filter_over_an_object_store_admits_exactly_the_matching_rows() {
        use arrow::array::StringArray;
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("url", DataType::Utf8, false),
        ]));
        let ids = (0..400).collect::<Vec<i64>>();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(ids.clone())),
                Arc::new(StringArray::from_iter_values(ids.iter().map(|id| {
                    if id % 25 == 0 {
                        format!("http://www.google.com/{id}")
                    } else {
                        format!("http://site-{id}.example")
                    }
                }))),
            ],
        )
        .unwrap();
        let mut bytes = Vec::new();
        let properties = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_size(100)
            .build();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, Some(properties)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("table/urls.parquet");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(store.put(&path, bytes.into()))
            .unwrap();
        let predicate = StoragePredicate::And(vec![
            StoragePredicate::Like {
                column: "url".into(),
                pattern: "%google%".into(),
                negated: false,
                case_insensitive: false,
            },
            StoragePredicate::Compare {
                column: "id".into(),
                op: kaveon_core::CompareOp::Ge,
                value: kaveon_core::ScalarValue::Int64(200),
            },
        ]);
        for (mode, examined) in [
            (LateMaterialisation::Always, 200),
            (LateMaterialisation::Never, 0),
        ] {
            let metrics = ScanMetrics::default();
            let mut source = ObjectParquetReader::new(store.clone(), path.clone())
                .with_predicate(predicate.clone())
                .with_late_materialisation(mode)
                .with_metrics(metrics.clone())
                .read_blocking()
                .unwrap();
            let mut seen = Vec::new();
            while let Some(batch) = source.next_batch().unwrap() {
                let column = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap();
                seen.extend(column.values().iter().copied());
            }
            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.row_groups_selected, 2, "{mode:?}");
            assert_eq!(snapshot.row_filter_rows_examined, examined, "{mode:?}");
            match mode {
                LateMaterialisation::Always => {
                    assert_eq!(seen, vec![200, 225, 250, 275, 300, 325, 350, 375]);
                    assert_eq!(snapshot.row_filter_rows_admitted, 8);
                }
                // Without a row filter the object reader emits the selected
                // row groups whole; the executor filters them.
                _ => assert_eq!(seen, (200..400).collect::<Vec<_>>()),
            }
        }
    }
}
