use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::{RecordBatch, RecordBatchReader as ArrowRecordBatchReader};
use kaveon_core::{BatchSource, CompareOp, KaveonError, Result, ScalarValue, StoragePredicate};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReader,
    ParquetRecordBatchReaderBuilder,
};
use parquet::basic::Type as PhysicalType;
use parquet::bloom_filter::Sbbf;
use parquet::data_type::ByteArray;
use parquet::file::metadata::{ParquetMetaData, RowGroupMetaData};
use parquet::file::properties::ReaderProperties;
use parquet::file::reader::{ChunkReader, FileReader, Length, SerializedFileReader};
use parquet::file::serialized_reader::ReadOptionsBuilder;
use parquet::file::statistics::Statistics;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::scan_predicate::{
    CompiledPredicate, RowFilterPlan, rescale_decimal128, rescale_decimal256,
};
use crate::{ScanMetrics, ScanPartition};

// Larger batches amortize parquet decoder and aggregate dispatch overhead on
// analytic scans while remaining bounded by the query memory admission.
const DEFAULT_BATCH_SIZE: usize = 65_536;
const LOCAL_PARQUET_BUFFER_CAPACITY_ENV: &str = "KAVEON_LOCAL_PARQUET_BUFFER_CAPACITY";
const DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY: usize = 8_192;
const ADAPTIVE_WIDE_SCAN_BUFFER_CAPACITY: usize = 32_768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalParquetBufferPolicy {
    Fixed(usize),
    Adaptive,
}

fn parse_local_parquet_buffer_policy(
    value: Option<&str>,
) -> std::result::Result<LocalParquetBufferPolicy, String> {
    let Some(value) = value else {
        return Ok(LocalParquetBufferPolicy::Fixed(
            DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY,
        ));
    };
    let value = value.trim();
    if value.eq_ignore_ascii_case("auto") {
        return Ok(LocalParquetBufferPolicy::Adaptive);
    }
    match value {
        "0" => Ok(LocalParquetBufferPolicy::Fixed(0)),
        "8192" => Ok(LocalParquetBufferPolicy::Fixed(
            DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY,
        )),
        "16384" => Ok(LocalParquetBufferPolicy::Fixed(16_384)),
        "24576" => Ok(LocalParquetBufferPolicy::Fixed(24_576)),
        "32768" => Ok(LocalParquetBufferPolicy::Fixed(
            ADAPTIVE_WIDE_SCAN_BUFFER_CAPACITY,
        )),
        "65536" => Ok(LocalParquetBufferPolicy::Fixed(65_536)),
        _ => Err(format!(
            "{LOCAL_PARQUET_BUFFER_CAPACITY_ENV} must be auto, 0, 8192, 16384, 24576, 32768, or 65536 bytes"
        )),
    }
}

fn configured_local_parquet_buffer_policy() -> parquet::errors::Result<LocalParquetBufferPolicy> {
    match std::env::var(LOCAL_PARQUET_BUFFER_CAPACITY_ENV) {
        Ok(value) => parse_local_parquet_buffer_policy(Some(&value))
            .map_err(parquet::errors::ParquetError::General),
        Err(std::env::VarError::NotPresent) => Ok(LocalParquetBufferPolicy::Fixed(
            DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY,
        )),
        Err(std::env::VarError::NotUnicode(_)) => Err(parquet::errors::ParquetError::General(
            format!("{LOCAL_PARQUET_BUFFER_CAPACITY_ENV} must be valid Unicode"),
        )),
    }
}

fn adaptive_local_parquet_buffer_capacity(
    has_predicate: bool,
    projected_columns: Option<&[String]>,
    physical_columns: usize,
) -> usize {
    let narrow_projection = projected_columns.is_some_and(|columns| {
        !columns.is_empty() && columns.len().saturating_mul(2) < physical_columns
    });
    if has_predicate && narrow_projection {
        DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY
    } else {
        ADAPTIVE_WIDE_SCAN_BUFFER_CAPACITY
    }
}

#[derive(Clone, Debug)]
pub struct ParquetFileMetadata {
    pub schema: SchemaRef,
    pub row_count: u64,
    pub row_group_count: usize,
    /// Column-chunk statistics and sizes from the footer(s), merged over
    /// row groups and files.
    pub profile: crate::FooterProfile,
}

/// Streaming adapter over parquet-rs that implements the shared execution
/// contract while also remaining usable as a standard iterator. One file, or
/// the files of a directory table one after another.
pub struct ParquetBatchIterator {
    path: PathBuf,
    schema: SchemaRef,
    inner: ParquetBatchInner,
    metrics: ScanMetrics,
    output_projection: Option<Vec<usize>>,
    batch_size: usize,
    columns: Option<Vec<String>>,
    predicate: Option<StoragePredicate>,
    row_groups: Option<Vec<usize>>,
    partition: Option<ScanPartition>,
    filter_dirty: bool,
    late_filter: Option<CompiledPredicate>,
}

enum ParquetBatchInner {
    File(ParquetRecordBatchReader),
    Deferred(ParquetRecordBatchReaderBuilder<CountingFile>),
    Directory(Box<DirectoryFiles>),
    Empty,
}

/// Local Parquet reader that records bytes fetched from the local filesystem.
/// It is separate from object-store counters so diagnostics can distinguish
/// data locality without inferring a zero from an unmeasured reader.
#[derive(Clone)]
struct CountingFile {
    file: Arc<File>,
    metrics: ScanMetrics,
    buffer_capacity: usize,
}

struct CountingReader {
    reader: BufReader<File>,
    metrics: ScanMetrics,
}

impl Read for CountingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(buffer)?;
        self.metrics.local_bytes_read(read);
        Ok(read)
    }
}

impl Length for CountingFile {
    fn len(&self) -> u64 {
        self.file.metadata().map(|meta| meta.len()).unwrap_or(0)
    }
}

impl ChunkReader for CountingFile {
    type T = CountingReader;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        let mut file = self
            .file
            .try_clone()
            .map_err(|error| parquet::errors::ParquetError::General(error.to_string()))?;
        file.seek(SeekFrom::Start(start))
            .map_err(|error| parquet::errors::ParquetError::General(error.to_string()))?;
        Ok(CountingReader {
            reader: BufReader::with_capacity(self.buffer_capacity, file),
            metrics: self.metrics.clone(),
        })
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<bytes::Bytes> {
        let mut file = self
            .file
            .try_clone()
            .map_err(|error| parquet::errors::ParquetError::General(error.to_string()))?;
        file.seek(SeekFrom::Start(start))
            .map_err(|error| parquet::errors::ParquetError::General(error.to_string()))?;
        let mut buffer = vec![0; length];
        file.read_exact(&mut buffer)
            .map_err(|error| parquet::errors::ParquetError::General(error.to_string()))?;
        self.metrics.local_bytes_read(length);
        Ok(buffer.into())
    }
}

/// One file of a local directory scan, after pruning.
struct DirectoryScanFile {
    path: PathBuf,
    /// Listing-relative path, for messages.
    relative: String,
    /// How the scan partition reads the file.
    slice: crate::parquet_directory::FileSlice,
    /// What the predicate leaves to the file's own columns.
    residual: Option<StoragePredicate>,
    values: Vec<crate::parquet_directory::PartitionValue>,
}

/// The files of a local directory table this scan reads, opened lazily in
/// listing order; each is checked against the first listed file's schema as
/// it is opened, and its batches carry its partition values.
struct DirectoryFiles {
    root: PathBuf,
    first: String,
    file_schema: SchemaRef,
    files: Vec<DirectoryScanFile>,
    next: usize,
    current: Option<(ParquetBatchIterator, usize)>,
    batch_size: usize,
    columns: crate::parquet_directory::DirectoryColumns,
    partition: Option<ScanPartition>,
}

impl DirectoryFiles {
    fn apply_runtime_filter(&mut self, column: &str, values: &[ScalarValue]) -> Result<bool> {
        if values.is_empty() || self.file_schema.index_of(column).is_err() {
            return Ok(false);
        }
        // An already-open file can filter its remaining decoded batches.
        // Future files still receive the predicate before their decoder starts.
        if let Some((current, _)) = &mut self.current
            && !current.apply_runtime_filter(column, values)?
        {
            return Ok(false);
        }
        let predicate = StoragePredicate::In {
            column: column.to_owned(),
            values: values.to_vec(),
        };
        for file in &mut self.files[self.next..] {
            file.residual = Some(match file.residual.take() {
                Some(existing) => StoragePredicate::And(vec![existing, predicate.clone()]),
                None => predicate.clone(),
            });
        }
        Ok(true)
    }

    fn open_next(&mut self, metrics: &ScanMetrics) -> Result<bool> {
        let Some(file) = self.files.get(self.next) else {
            return Ok(false);
        };
        let position = self.next;
        self.next += 1;
        let mut reader = ParquetReader::new(&file.path)
            .with_batch_size(self.batch_size)
            .with_metrics(metrics.clone());
        if let Some(columns) = self.columns.file_columns() {
            reader = reader.with_columns(columns.to_vec());
        }
        if let Some(predicate) = &file.residual {
            reader = reader.with_predicate(predicate.clone());
        }
        match &file.slice {
            crate::parquet_directory::FileSlice::Whole => {}
            crate::parquet_directory::FileSlice::Partitioned => {
                if let Some(partition) = self.partition {
                    reader = reader.with_partition(partition);
                }
            }
            crate::parquet_directory::FileSlice::RowGroups(row_groups) => {
                reader = reader.with_row_groups(row_groups.clone());
            }
        }
        let footer_started = Instant::now();
        let builder = reader.open_builder()?;
        metrics.footer_time(footer_started.elapsed());
        crate::parquet_directory::check_file_schema(
            &self.root.display().to_string(),
            &self.first,
            &self.file_schema,
            &file.relative,
            builder.schema(),
        )?;
        metrics.file_opened();
        self.current = Some((reader.finish(builder, metrics.clone())?, position));
        Ok(true)
    }
}

impl Iterator for ParquetBatchIterator {
    type Item = Result<RecordBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Err(error) = self.materialize_deferred() {
            return Some(Err(error));
        }
        match &mut self.inner {
            ParquetBatchInner::File(inner) => loop {
                let started = Instant::now();
                let result = inner.next();
                self.metrics.read_time(started.elapsed());
                let batch = result?
                    .map_err(|error| storage_error(error.to_string()))
                    .and_then(|batch| match &self.output_projection {
                        Some(indices) => batch
                            .project(indices)
                            .map_err(|e| storage_error(e.to_string())),
                        None => Ok(batch),
                    })
                    .and_then(|batch| {
                        if let Some(predicate) = &self.late_filter {
                            let mask = predicate.selection(&batch)?;
                            self.metrics.row_filter_examined(batch.num_rows());
                            let filtered = arrow::compute::filter_record_batch(&batch, &mask)?;
                            self.metrics.row_filter_admitted(filtered.num_rows());
                            Ok(filtered)
                        } else {
                            Ok(batch)
                        }
                    });
                match batch {
                    Ok(batch) if batch.num_rows() == 0 && self.late_filter.is_some() => continue,
                    Ok(batch) => {
                        self.metrics.emitted(batch.num_rows());
                        return Some(Ok(batch));
                    }
                    Err(error) => return Some(Err(error)),
                }
            },
            ParquetBatchInner::Directory(directory) => loop {
                if let Some((current, position)) = directory.current.as_mut() {
                    match current.next() {
                        Some(Ok(batch)) => {
                            return Some(
                                directory
                                    .columns
                                    .assemble(&batch, &directory.files[*position].values),
                            );
                        }
                        Some(Err(error)) => return Some(Err(error)),
                        None => directory.current = None,
                    }
                }
                match directory.open_next(&self.metrics) {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(error) => return Some(Err(error)),
                }
            },
            ParquetBatchInner::Deferred(_) | ParquetBatchInner::Empty => {
                unreachable!("parquet reader state was not materialized")
            }
        }
    }
}

impl BatchSource for ParquetBatchIterator {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        self.next().transpose()
    }

    fn apply_runtime_filter(&mut self, column: &str, values: &[ScalarValue]) -> Result<bool> {
        if values.is_empty() {
            return Ok(false);
        }
        if let ParquetBatchInner::Directory(directory) = &mut self.inner {
            let current_counts_filter = directory.current.is_some();
            let accepted = directory.apply_runtime_filter(column, values)?;
            if accepted && !current_counts_filter {
                self.metrics.runtime_filter_applied(values.len());
            }
            return Ok(accepted);
        }
        let predicate = StoragePredicate::In {
            column: column.to_owned(),
            values: values.to_vec(),
        };
        if matches!(self.inner, ParquetBatchInner::File(_)) {
            // A running decoder cannot be rebuilt without replaying rows.
            // Filter only future batches, using projected columns whose exact
            // comparison is supported; decline hidden/unsupported columns.
            let Some(compiled) = CompiledPredicate::compile(&predicate, &self.schema) else {
                return Ok(false);
            };
            self.late_filter = Some(match self.late_filter.take() {
                Some(existing) => CompiledPredicate::And(vec![existing, compiled]),
                None => compiled,
            });
            self.metrics.runtime_filter_applied(values.len());
            return Ok(true);
        }
        if !matches!(self.inner, ParquetBatchInner::Deferred(_)) {
            return Ok(false);
        }
        self.predicate = Some(match self.predicate.take() {
            Some(existing) => StoragePredicate::And(vec![existing, predicate]),
            None => predicate,
        });
        self.filter_dirty = true;
        self.metrics.runtime_filter_applied(values.len());
        Ok(true)
    }
}

impl ParquetBatchIterator {
    pub fn metrics(&self) -> ScanMetrics {
        self.metrics.clone()
    }

    fn materialize_deferred(&mut self) -> Result<()> {
        let inner = std::mem::replace(&mut self.inner, ParquetBatchInner::Empty);
        let ParquetBatchInner::Deferred(builder) = inner else {
            self.inner = inner;
            return Ok(());
        };
        let reader = ParquetReader {
            // The deferred builder already carries the physical schema.
            dictionary_keys: Vec::new(),
            path: self.path.clone(),
            batch_size: self.batch_size,
            columns: self.columns.clone(),
            predicate: self.predicate.clone(),
            metrics: Some(self.metrics.clone()),
            partition: self.partition,
            row_groups: self.row_groups.clone(),
            listing: None,
            assigned: None,
            catalog_schema: None,
        };
        let builder = if self.filter_dirty {
            reader.configure_builder(builder, &self.metrics)?
        } else {
            builder
        };
        let inner = builder.build().map_err(parquet_error)?;
        let (schema, output_projection) =
            ordered_projection(inner.schema().clone(), self.columns.as_deref())?;
        self.schema = schema;
        self.output_projection = output_projection;
        self.filter_dirty = false;
        self.inner = ParquetBatchInner::File(inner);
        Ok(())
    }
}

/// Configuration for a synchronous local Parquet read: one file, or a
/// directory of files.
pub struct ParquetReader {
    dictionary_keys: Vec<String>,
    path: PathBuf,
    batch_size: usize,
    columns: Option<Vec<String>>,
    predicate: Option<StoragePredicate>,
    metrics: Option<ScanMetrics>,
    partition: Option<ScanPartition>,
    /// The row groups to read of one file, decided by the caller; the
    /// partition, if set, applies among them.
    row_groups: Option<Vec<usize>>,
    listing: Option<Arc<crate::DirectoryListing>>,
    assigned: Option<Arc<crate::AssignedFiles>>,
    catalog_schema: Option<SchemaRef>,
}

pub(crate) fn dictionary_key_schema(schema: &SchemaRef, keys: &[String]) -> SchemaRef {
    if keys.is_empty() {
        return Arc::clone(schema);
    }
    let fields = schema
        .fields()
        .iter()
        .map(|field| {
            if field.data_type() == &DataType::Utf8 && keys.contains(field.name()) {
                Arc::new(field.as_ref().clone().with_data_type(DataType::Dictionary(
                    Box::new(DataType::Int32),
                    Box::new(DataType::Utf8),
                )))
            } else {
                Arc::clone(field)
            }
        })
        .collect::<Vec<_>>();
    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
}

impl ParquetReader {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            dictionary_keys: Vec::new(),
            path: path.as_ref().to_path_buf(),
            batch_size: DEFAULT_BATCH_SIZE,
            columns: None,
            predicate: None,
            metrics: None,
            partition: None,
            row_groups: None,
            listing: None,
            assigned: None,
            catalog_schema: None,
        }
    }

    /// Read a directory table at a listing already taken for this query.
    pub fn with_listing(mut self, listing: Arc<crate::DirectoryListing>) -> Self {
        self.listing = Some(listing);
        self
    }

    /// Read a directory table at exactly the files the coordinator
    /// assigned to this task, at the row groups it assigned, listing
    /// nothing; the partition, if set, applies to nothing.
    pub fn with_assigned_files(mut self, value: Arc<crate::AssignedFiles>) -> Self {
        self.assigned = Some(value);
        self
    }

    /// Read only these row groups of one file (the footer's statistics,
    /// Bloom filters and the partition still prune among them).
    pub fn with_row_groups(mut self, value: Vec<usize>) -> Self {
        self.row_groups = Some(value);
        self
    }

    /// The schema the catalog serves for the table: a partition column of a
    /// directory table it names is read as the type it gives, not the
    /// inferred one.
    pub fn with_catalog_schema(mut self, schema: SchemaRef) -> Self {
        self.catalog_schema = Some(schema);
        self
    }

    /// The pinned listing, the assignment's files, or the directory listed
    /// now.
    fn listing(&self) -> Result<Arc<crate::DirectoryListing>> {
        match (&self.listing, &self.assigned) {
            (Some(listing), _) => Ok(Arc::clone(listing)),
            (None, Some(assigned)) => assigned
                .listing_under(&object_store::path::Path::default())
                .map(Arc::new),
            (None, None) => local_directory_listing(&self.path).map(Arc::new),
        }
    }

    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size;
        self
    }

    pub(crate) fn with_dictionary_keys(mut self, keys: &[String]) -> Self {
        self.dictionary_keys = keys.to_vec();
        self
    }

    /// Select a physical representation for a downstream grouped aggregate.
    /// A dictionary page plus less than one uncompressed byte per row is a
    /// cheap indication of repeated keys. This estimate affects speed only.
    pub(crate) fn grouped_schema(&self, candidates: &[String]) -> Result<(SchemaRef, Vec<String>)> {
        let builder = self.open_builder()?;
        let schema = Arc::clone(builder.schema());
        let metadata = builder.metadata();
        if metadata.file_metadata().num_rows() < 0 {
            return Err(storage_error(
                "Parquet metadata contains a negative row count",
            ));
        }
        let keys = candidates
            .iter()
            .filter(|name| {
                schema
                    .field_with_name(name)
                    .is_ok_and(|f| f.data_type() == &DataType::Utf8)
                    && !metadata.row_groups().is_empty()
                    && metadata.row_groups().iter().all(|group| {
                        group.columns().iter().any(|column| {
                            column.column_path().parts() == std::slice::from_ref(*name)
                                && column.dictionary_page_offset().is_some()
                                && column.uncompressed_size() > 0
                                && column.uncompressed_size() < group.num_rows()
                        })
                    })
            })
            .cloned()
            .collect();
        Ok((schema, keys))
    }

    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = Some(columns);
        self
    }

    pub fn with_predicate(mut self, predicate: StoragePredicate) -> Self {
        self.predicate = Some(match self.predicate.take() {
            Some(existing) => StoragePredicate::And(vec![existing, predicate]),
            None => predicate,
        });
        self
    }

    pub fn with_partition(mut self, partition: ScanPartition) -> Self {
        self.partition = Some(partition);
        self
    }

    pub fn with_metrics(mut self, metrics: ScanMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    pub fn read(&self) -> Result<ParquetBatchIterator> {
        if self.batch_size == 0 {
            return Err(storage_error("batch size must be greater than zero"));
        }
        let metrics = self.metrics.clone().unwrap_or_default();
        if self.path.is_dir() {
            return self.read_directory(metrics);
        }
        metrics.files_considered(1);
        let footer_started = Instant::now();
        let builder = self.open_builder()?;
        metrics.footer_time(footer_started.elapsed());
        metrics.file_opened();
        let builder = self.configure_builder(builder, &metrics)?;
        let (schema, _) = ordered_projection(builder.schema().clone(), self.columns.as_deref())?;
        Ok(ParquetBatchIterator {
            path: self.path.clone(),
            schema,
            inner: ParquetBatchInner::Deferred(builder),
            metrics,
            output_projection: None,
            batch_size: self.batch_size,
            columns: self.columns.clone(),
            predicate: self.predicate.clone(),
            row_groups: self.row_groups.clone(),
            partition: self.partition,
            filter_dirty: false,
            late_filter: None,
        })
    }

    /// The scan over an opened footer: projection, pruning, the partition's
    /// row groups, and the caller's column order.
    fn finish(
        &self,
        builder: ParquetRecordBatchReaderBuilder<CountingFile>,
        metrics: ScanMetrics,
    ) -> Result<ParquetBatchIterator> {
        let builder = self.configure_builder(builder, &metrics)?;
        let inner = builder.build().map_err(parquet_error)?;
        let (schema, output_projection) =
            ordered_projection(inner.schema(), self.columns.as_deref())?;
        Ok(ParquetBatchIterator {
            path: self.path.clone(),
            schema,
            inner: ParquetBatchInner::File(inner),
            metrics,
            output_projection,
            batch_size: self.batch_size,
            columns: self.columns.clone(),
            predicate: self.predicate.clone(),
            row_groups: self.row_groups.clone(),
            partition: self.partition,
            filter_dirty: false,
            late_filter: None,
        })
    }

    /// The path read as a directory table: the listing rule, the partition
    /// columns, the pruning, the file assignment and the schema check are
    /// those of the object-store path. When every file is pruned the first
    /// listed file's footer still supplies the schema.
    fn read_directory(&self, metrics: ScanMetrics) -> Result<ParquetBatchIterator> {
        let listing_started = Instant::now();
        let listing = self.listing()?;
        metrics.snapshot_time(listing_started.elapsed());
        if listing.files.is_empty() {
            return Err(storage_error(format!(
                "directory '{}' holds no Parquet data files",
                self.path.display()
            )));
        }
        let crate::parquet_directory::DirectoryScan {
            listing,
            layout,
            files,
            first,
        } = crate::parquet_directory::plan_directory_scan(
            listing,
            self.catalog_schema.as_ref(),
            self.predicate.as_ref(),
            self.partition,
            self.assigned.as_deref(),
            &metrics,
        )?;
        let first = &listing.files[first];
        let head = ParquetReader::new(self.path.join(first.path.as_ref())).metadata()?;
        let file_schema = head.schema;
        crate::parquet_directory::check_partition_columns_absent(
            &self.path.display().to_string(),
            first.path.as_ref(),
            &file_schema,
            &layout.columns,
        )?;
        let columns = crate::parquet_directory::DirectoryColumns::plan(
            &file_schema,
            &layout,
            self.columns.as_deref(),
            &head.profile,
        )?;
        let files = files
            .into_iter()
            .map(|(kept, slice)| {
                let relative = listing.files[kept.index].path.to_string();
                DirectoryScanFile {
                    path: self.path.join(&relative),
                    relative,
                    slice,
                    residual: kept.residual,
                    values: layout.values[kept.index].clone(),
                }
            })
            .collect();
        Ok(ParquetBatchIterator {
            path: self.path.clone(),
            schema: Arc::clone(columns.schema()),
            inner: ParquetBatchInner::Directory(Box::new(DirectoryFiles {
                root: self.path.clone(),
                first: first.path.to_string(),
                file_schema,
                files,
                next: 0,
                current: None,
                batch_size: self.batch_size,
                columns,
                partition: self.partition,
            })),
            metrics,
            output_projection: None,
            batch_size: self.batch_size,
            columns: self.columns.clone(),
            predicate: self.predicate.clone(),
            row_groups: self.row_groups.clone(),
            partition: self.partition,
            filter_dirty: false,
            late_filter: None,
        })
    }

    /// Convenience method for callers that explicitly want materialization.
    pub fn read_batches(&self) -> Result<Vec<RecordBatch>> {
        self.read()?.collect()
    }

    /// Exact metadata: one file's, or a directory table's summed over every
    /// file with each checked against the first listed file's schema.
    pub fn metadata(&self) -> Result<ParquetFileMetadata> {
        if self.path.is_dir() {
            return self.directory_metadata();
        }
        let builder = self.open_builder()?;
        let row_count = u64::try_from(builder.metadata().file_metadata().num_rows())
            .map_err(|_| storage_error("Parquet metadata contains a negative row count"))?;
        let file = std::fs::metadata(&self.path)?;
        Ok(ParquetFileMetadata {
            schema: Arc::clone(builder.schema()),
            row_count,
            row_group_count: builder.metadata().num_row_groups(),
            profile: crate::FooterProfile::from_parquet(
                builder.metadata(),
                file.len(),
                file.modified().ok().and_then(|modified| {
                    modified
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .and_then(|since| i64::try_from(since.as_millis()).ok())
                }),
            ),
        })
    }

    fn directory_metadata(&self) -> Result<ParquetFileMetadata> {
        let listing = self.listing()?;
        let Some(first) = listing.files.first() else {
            return Err(storage_error(format!(
                "directory '{}' holds no Parquet data files",
                self.path.display()
            )));
        };
        let layout =
            crate::parquet_directory::PartitionLayout::of(&listing, self.catalog_schema.as_ref())?;
        let mut combined = ParquetReader::new(self.path.join(first.path.as_ref())).metadata()?;
        crate::parquet_directory::check_partition_columns_absent(
            &self.path.display().to_string(),
            first.path.as_ref(),
            &combined.schema,
            &layout.columns,
        )?;
        for file in listing.files.iter().skip(1) {
            let next = ParquetReader::new(self.path.join(file.path.as_ref())).metadata()?;
            crate::parquet_directory::check_file_schema(
                &self.path.display().to_string(),
                first.path.as_ref(),
                &combined.schema,
                file.path.as_ref(),
                &next.schema,
            )?;
            combined.row_count = combined
                .row_count
                .checked_add(next.row_count)
                .ok_or_else(|| storage_error("Parquet directory row count overflow"))?;
            combined.row_group_count =
                combined
                    .row_group_count
                    .checked_add(next.row_group_count)
                    .ok_or_else(|| storage_error("Parquet directory row-group count overflow"))?;
            combined.profile.merge(next.profile);
        }
        combined.schema = crate::parquet_directory::table_schema(&combined.schema, &layout);
        Ok(combined)
    }

    fn open_builder(&self) -> Result<ParquetRecordBatchReaderBuilder<CountingFile>> {
        if self.batch_size == 0 {
            return Err(storage_error("batch size must be greater than zero"));
        }
        // The path is the fact a reader of the error needs: a table whose
        // file moved answers "cannot open /data/x.parquet", not "os error 2".
        let file = File::open(&self.path).map_err(|error| {
            storage_error(format!(
                "cannot open '{}': {}",
                self.path.display(),
                io_reason(&error)
            ))
        })?;
        // With a predicate the decoder runs a row filter; the offset index,
        // when the file carries one, lets it skip whole pages the selection
        // never touches instead of decompressing them. The footer decides:
        // parquet-rs refuses to load a page index from a file that carries
        // a column index but no offset index (a writer with page statistics
        // and the offset index disabled), so the index is loaded only when
        // every column chunk has one.
        let buffer_policy = configured_local_parquet_buffer_policy().map_err(parquet_error)?;
        let mut file = CountingFile {
            file: Arc::new(file),
            metrics: self.metrics.clone().unwrap_or_default(),
            buffer_capacity: DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY,
        };
        let metadata = parquet::file::metadata::ParquetMetaDataReader::new()
            .parse_and_finish(&file)
            .map_err(parquet_error)?;
        file.buffer_capacity = match buffer_policy {
            LocalParquetBufferPolicy::Fixed(capacity) => capacity,
            LocalParquetBufferPolicy::Adaptive => {
                let physical_columns = metadata
                    .file_metadata()
                    .schema_descr()
                    .columns()
                    .iter()
                    .filter_map(|column| column.path().parts().first())
                    .collect::<HashSet<_>>()
                    .len();
                adaptive_local_parquet_buffer_capacity(
                    self.predicate.is_some(),
                    self.columns.as_deref(),
                    physical_columns,
                )
            }
        };
        let metadata = if self.predicate.is_some() && carries_offset_index(&metadata) {
            let mut reader =
                parquet::file::metadata::ParquetMetaDataReader::new_with_metadata(metadata)
                    .with_page_indexes(true);
            reader.read_page_indexes(&file).map_err(parquet_error)?;
            reader.finish().map_err(parquet_error)?
        } else {
            metadata
        };
        let options = if !self.dictionary_keys.is_empty() {
            let schema = parquet::arrow::parquet_to_arrow_schema(
                metadata.file_metadata().schema_descr(),
                metadata.file_metadata().key_value_metadata(),
            )
            .map_err(parquet_error)?;
            // Preserve schema drift errors even if the changed column happens
            // to have the same type as the internal dictionary representation.
            for key in &self.dictionary_keys {
                if schema
                    .field_with_name(key)
                    .is_ok_and(|f| f.data_type() != &DataType::Utf8)
                {
                    return Err(storage_error(format!(
                        "grouping column '{key}' is no longer Utf8"
                    )));
                }
            }
            ArrowReaderOptions::new().with_schema(dictionary_key_schema(
                &Arc::new(schema),
                &self.dictionary_keys,
            ))
        } else if std::env::var_os("KAVEON_USE_UTF8_VIEW").is_some() {
            Self::utf8_view_reader_options(&metadata)
        } else {
            ArrowReaderOptions::new()
        };
        let arrow_metadata =
            ArrowReaderMetadata::try_new(Arc::new(metadata), options).map_err(parquet_error)?;
        Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
            file,
            arrow_metadata,
        ))
    }

    /// Experimental ClickBench switch: ask parquet-rs for Arrow UTF-8 views
    /// so decoded strings can refer to their backing buffers rather than being
    /// copied into a fresh offsets/value array for each batch.
    fn utf8_view_reader_options(metadata: &ParquetMetaData) -> ArrowReaderOptions {
        let Ok(schema) = parquet::arrow::parquet_to_arrow_schema(
            metadata.file_metadata().schema_descr(),
            metadata.file_metadata().key_value_metadata(),
        ) else {
            return ArrowReaderOptions::new();
        };
        let fields: Vec<Field> = schema
            .fields()
            .iter()
            .map(|field| {
                if matches!(field.data_type(), DataType::Utf8) {
                    Field::new(field.name(), DataType::Utf8View, field.is_nullable())
                        .with_metadata(field.metadata().clone())
                } else {
                    field.as_ref().clone()
                }
            })
            .collect();
        if !fields
            .iter()
            .any(|field| field.data_type() == &DataType::Utf8View)
        {
            return ArrowReaderOptions::new();
        }
        ArrowReaderOptions::new().with_schema(Arc::new(Schema::new_with_metadata(
            fields,
            schema.metadata().clone(),
        )))
    }

    fn configure_builder<T: ChunkReader>(
        &self,
        mut builder: ParquetRecordBatchReaderBuilder<T>,
        metrics: &ScanMetrics,
    ) -> Result<ParquetRecordBatchReaderBuilder<T>> {
        let schema = Arc::clone(builder.schema());
        builder = builder.with_batch_size(self.batch_size);

        let projection = self
            .columns
            .as_ref()
            .map(|columns| projection_indices(&schema, columns))
            .transpose()?;

        if let Some(projection) = projection.as_ref() {
            let mask = ProjectionMask::roots(builder.parquet_schema(), projection.clone());
            builder = builder.with_projection(mask);
        }

        // Literals meet their columns' types here, once the schema is known.
        let coerced = self
            .predicate
            .as_ref()
            .map(|predicate| predicate.coerced_for(&schema));
        let mut groups = if let Some(predicate) = &coerced {
            validate_predicate(predicate, &schema)?;
            matching_row_groups(builder.metadata().as_ref(), &schema, predicate)
        } else {
            (0..builder.metadata().num_row_groups()).collect()
        };
        if let Some(row_groups) = &self.row_groups {
            groups.retain(|group| row_groups.contains(group));
        }
        if let Some(partition) = self.partition {
            groups.retain(|group| partition.contains(*group));
        }
        if let Some(predicate) = &coerced {
            groups = self.bloom_prune(
                builder.metadata().as_ref(),
                &schema,
                predicate,
                groups,
                metrics,
            )?;
        }
        record_selection_metrics(
            builder.metadata().as_ref(),
            &groups,
            projection.as_deref(),
            metrics,
        );
        // The evaluable part of the predicate runs inside the decoder: the
        // rows it rejects are never decoded for the other projected columns.
        // A local file costs nothing to read twice, so every evaluable
        // predicate is a row filter here.
        if let Some(mut plan) = coerced
            .as_ref()
            .and_then(|predicate| RowFilterPlan::new(predicate, &schema))
        {
            plan.order_by_bytes(builder.metadata().as_ref(), &groups);
            let row_filter = plan.row_filter(builder.parquet_schema(), metrics);
            builder = builder.with_row_filter(row_filter);
        }
        if self.predicate.is_some() || self.partition.is_some() || self.row_groups.is_some() {
            builder = builder.with_row_groups(groups);
        }
        Ok(builder)
    }
}

impl ParquetReader {
    /// The row groups of `groups` a Bloom filter does not rule out: for
    /// every group whose equality columns carry a filter, the filters are
    /// read from the file (parquet-rs reads a row group's filters together)
    /// and the predicate is asked again. A file without filters costs
    /// nothing here.
    fn bloom_prune(
        &self,
        metadata: &ParquetMetaData,
        schema: &SchemaRef,
        predicate: &StoragePredicate,
        groups: Vec<usize>,
        metrics: &ScanMetrics,
    ) -> Result<Vec<usize>> {
        let probes = groups
            .iter()
            .map(|group| bloom_probes(metadata.row_group(*group), schema, predicate))
            .collect::<Vec<_>>();
        if probes.iter().all(Vec::is_empty) {
            return Ok(groups);
        }
        let file = File::open(&self.path).map_err(|error| {
            storage_error(format!(
                "cannot open {}: {}",
                self.path.display(),
                io_reason(&error)
            ))
        })?;
        let options = ReadOptionsBuilder::new()
            .with_reader_properties(
                ReaderProperties::builder()
                    .set_read_bloom_filter(true)
                    .build(),
            )
            .build();
        let reader =
            SerializedFileReader::new_with_options(file, options).map_err(parquet_error)?;
        let mut kept = Vec::with_capacity(groups.len());
        let (mut filters_read, mut bytes_read, mut pruned) = (0_u64, 0_u64, 0_u64);
        for (group, probes) in groups.into_iter().zip(probes) {
            if probes.is_empty() {
                kept.push(group);
                continue;
            }
            let row_group = reader.get_row_group(group).map_err(parquet_error)?;
            let group_metadata = metadata.row_group(group);
            let filters = probes
                .iter()
                .filter_map(|column| {
                    row_group
                        .get_column_bloom_filter(*column)
                        .map(|filter| (*column, filter))
                })
                .collect::<HashMap<usize, &Sbbf>>();
            filters_read += filters.len() as u64;
            bytes_read += filters
                .keys()
                .filter_map(|column| group_metadata.column(*column).bloom_filter_length())
                .map(|length| u64::try_from(length).unwrap_or_default())
                .sum::<u64>();
            if bloom_can_match(group_metadata, schema, predicate, &|column| {
                filters.get(&column).copied()
            }) {
                kept.push(group);
            } else {
                pruned += 1;
            }
        }
        metrics.bloom_filters(filters_read, bytes_read, pruned);
        Ok(kept)
    }
}

/// The object readers' Bloom pruning: the row groups of `groups` the
/// filters `builder` fetches (one range request per filter, only the
/// filters the predicate consults) do not rule out.
pub(crate) async fn bloom_prune_async<T>(
    builder: &mut parquet::arrow::async_reader::ParquetRecordBatchStreamBuilder<T>,
    schema: &SchemaRef,
    predicate: &StoragePredicate,
    groups: Vec<usize>,
    metrics: &ScanMetrics,
) -> Result<Vec<usize>>
where
    T: parquet::arrow::async_reader::AsyncFileReader + Send + 'static,
{
    let metadata = Arc::clone(builder.metadata());
    let mut kept = Vec::with_capacity(groups.len());
    let (mut filters_read, mut bytes_read, mut pruned) = (0_u64, 0_u64, 0_u64);
    for group in groups {
        let group_metadata = metadata.row_group(group);
        let probes = bloom_probes(group_metadata, schema, predicate);
        if probes.is_empty() {
            kept.push(group);
            continue;
        }
        let mut filters = HashMap::new();
        for column in probes {
            if let Some(filter) = builder
                .get_row_group_column_bloom_filter(group, column)
                .await
                .map_err(parquet_error)?
            {
                filters_read += 1;
                bytes_read += group_metadata
                    .column(column)
                    .bloom_filter_length()
                    .and_then(|length| u64::try_from(length).ok())
                    .unwrap_or_default();
                filters.insert(column, filter);
            }
        }
        if bloom_can_match(group_metadata, schema, predicate, &|column| {
            filters.get(&column)
        }) {
            kept.push(group);
        } else {
            pruned += 1;
        }
    }
    metrics.bloom_filters(filters_read, bytes_read, pruned);
    Ok(kept)
}

/// Whether every column chunk of every row group carries an offset index:
/// what loading the page index requires.
fn carries_offset_index(metadata: &ParquetMetaData) -> bool {
    metadata.num_row_groups() > 0
        && metadata
            .row_groups()
            .iter()
            .flat_map(|group| group.columns())
            .all(|column| column.offset_index_offset().is_some())
}

pub(crate) fn record_selection_metrics(
    metadata: &ParquetMetaData,
    groups: &[usize],
    projection: Option<&[usize]>,
    metrics: &ScanMetrics,
) {
    metrics.row_groups(metadata.num_row_groups() as u64, groups.len() as u64);
    let mut rows = 0_u64;
    let mut bytes = 0_u64;
    for index in groups {
        let group = metadata.row_group(*index);
        rows = rows.saturating_add(group.num_rows().max(0) as u64);
        for (column_index, column) in group.columns().iter().enumerate() {
            if projection.is_none_or(|indices| indices.contains(&column_index)) {
                bytes = bytes.saturating_add(column.compressed_size().max(0) as u64);
            }
        }
    }
    metrics.selected(rows, bytes);
}

/// Parquet ProjectionMask selects columns in physical file order. Reorder the
/// decoded arrays and advertised schema together to honor requested scan order.
pub(crate) fn ordered_projection(
    schema: SchemaRef,
    columns: Option<&[String]>,
) -> Result<(SchemaRef, Option<Vec<usize>>)> {
    let Some(columns) = columns else {
        return Ok((schema, None));
    };
    let indices = projection_indices(&schema, columns)?;
    if indices.iter().copied().eq(0..schema.fields().len()) {
        return Ok((schema, None));
    }
    let output = Arc::new(
        schema
            .project(&indices)
            .map_err(|e| storage_error(e.to_string()))?,
    );
    // Parquet's projection mask emits selected columns in physical file
    // order.  `indices` are positions in the full source schema, so they
    // cannot be applied directly to that already-projected batch (a sparse
    // request such as column 16 would otherwise address past its one-column
    // batch).  Translate the caller's order into positions in the emitted
    // physical-order projection.
    let mut physical = indices.clone();
    physical.sort_unstable();
    let output_projection = indices
        .iter()
        .map(|index| {
            physical
                .binary_search(index)
                .expect("projection index came from the source schema")
        })
        .collect();
    Ok((output, Some(output_projection)))
}

pub(crate) fn projection_indices(schema: &SchemaRef, columns: &[String]) -> Result<Vec<usize>> {
    if columns.is_empty() {
        return Err(storage_error("projection must contain at least one column"));
    }
    let mut seen = HashSet::with_capacity(columns.len());
    columns
        .iter()
        .map(|column| {
            if !seen.insert(column.as_str()) {
                return Err(storage_error(format!(
                    "projection contains duplicate column '{column}'"
                )));
            }
            schema.index_of(column).map_err(|_| {
                storage_error(format!("projection references unknown column '{column}'"))
            })
        })
        .collect()
}

pub(crate) fn validate_predicate(predicate: &StoragePredicate, schema: &SchemaRef) -> Result<()> {
    match predicate {
        StoragePredicate::Compare { column, value, .. } => {
            validate_column_value(column, value, schema)
        }
        StoragePredicate::IsNull { column }
        | StoragePredicate::IsNotNull { column }
        | StoragePredicate::Like { column, .. } => validate_column(column, schema).map(|_| ()),
        StoragePredicate::In { column, values } => {
            validate_column(column, schema)?;
            for value in values {
                validate_column_value(column, value, schema)?;
            }
            Ok(())
        }
        StoragePredicate::And(predicates) | StoragePredicate::Or(predicates) => {
            for child in predicates {
                validate_predicate(child, schema)?;
            }
            Ok(())
        }
        StoragePredicate::Not(predicate) => validate_predicate(predicate, schema),
    }
}

fn validate_column<'a>(column: &str, schema: &'a SchemaRef) -> Result<&'a DataType> {
    schema
        .field_with_name(column)
        .map(|field| field.data_type())
        .map_err(|_| storage_error(format!("predicate references unknown column '{column}'")))
}

fn validate_column_value(column: &str, value: &ScalarValue, schema: &SchemaRef) -> Result<()> {
    let data_type = validate_column(column, schema)?;
    if matches!(value, ScalarValue::Null) {
        return Err(storage_error(format!(
            "comparison predicate for column '{column}' cannot use NULL"
        )));
    }
    if !scalar_matches_data_type(value, data_type) {
        return Err(storage_error(format!(
            "predicate value type does not match column '{column}' ({data_type})"
        )));
    }
    Ok(())
}

/// Whether any row group of a file may hold rows satisfying `predicate`,
/// by the same footer statistics pruning every reader applies (the
/// literals coerced to the columns' types first). An error names a column
/// the schema does not have or a literal of the wrong type. `OPTIMIZE …
/// WHERE` selects the files to rewrite with it.
pub fn footer_may_match(
    metadata: &ParquetMetaData,
    schema: &SchemaRef,
    predicate: &StoragePredicate,
) -> Result<bool> {
    let coerced = predicate.coerced_for(schema);
    validate_predicate(&coerced, schema)?;
    Ok(!matching_row_groups(metadata, schema, &coerced).is_empty())
}

pub(crate) fn matching_row_groups(
    metadata: &ParquetMetaData,
    schema: &SchemaRef,
    predicate: &StoragePredicate,
) -> Vec<usize> {
    metadata
        .row_groups()
        .iter()
        .enumerate()
        .filter_map(|(index, group)| predicate_can_match(group, schema, predicate).then_some(index))
        .collect()
}

fn predicate_can_match(
    group: &RowGroupMetaData,
    schema: &SchemaRef,
    predicate: &StoragePredicate,
) -> bool {
    match predicate {
        StoragePredicate::Compare { column, op, value } => {
            schema.index_of(column).ok().is_none_or(|index| {
                compare_can_match_typed(group, index, schema.field(index).data_type(), *op, value)
            })
        }
        StoragePredicate::IsNull { column } => column_statistics(group, schema, column)
            .is_none_or(|stats| stats.null_count_opt() != Some(0)),
        StoragePredicate::IsNotNull { column } => column_statistics(group, schema, column)
            .is_none_or(|stats| stats.null_count_opt() != Some(group.num_rows() as u64)),
        StoragePredicate::In { column, values } => {
            schema.index_of(column).ok().is_none_or(|index| {
                values.iter().any(|value| {
                    compare_can_match_typed(
                        group,
                        index,
                        schema.field(index).data_type(),
                        CompareOp::Eq,
                        value,
                    )
                })
            })
        }
        StoragePredicate::And(predicates) => predicates
            .iter()
            .all(|child| predicate_can_match(group, schema, child)),
        StoragePredicate::Or(predicates) => predicates
            .iter()
            .any(|child| predicate_can_match(group, schema, child)),
        // A "may match" result cannot be safely inverted. Retaining the row
        // group preserves correctness until exact domain reasoning is added.
        StoragePredicate::Not(_) => true,
        // Statistics say nothing about a pattern match; the row filter does.
        StoragePredicate::Like { .. } => true,
    }
}

/// The columns (leaf indices) of `group` whose Bloom filter `predicate`
/// would consult: the columns it compares for equality (`=`, `IN`) that
/// carry a filter in this row group. Empty when the filters cannot change
/// the answer, so no reader fetches one for nothing.
pub(crate) fn bloom_probes(
    group: &RowGroupMetaData,
    schema: &SchemaRef,
    predicate: &StoragePredicate,
) -> Vec<usize> {
    fn collect(
        group: &RowGroupMetaData,
        schema: &SchemaRef,
        predicate: &StoragePredicate,
        out: &mut Vec<usize>,
    ) {
        let mut probe = |column: &str| {
            if let Ok(index) = schema.index_of(column)
                && index < group.num_columns()
                && group.column(index).bloom_filter_offset().is_some()
                && !out.contains(&index)
            {
                out.push(index);
            }
        };
        match predicate {
            StoragePredicate::Compare {
                column,
                op: CompareOp::Eq,
                ..
            }
            | StoragePredicate::In { column, .. } => probe(column),
            StoragePredicate::And(children) | StoragePredicate::Or(children) => {
                for child in children {
                    collect(group, schema, child, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    collect(group, schema, predicate, &mut out);
    out
}

/// Whether `group` may hold a row satisfying `predicate` given the Bloom
/// filters `filter` supplies for its columns: an equality whose value the
/// column's filter does not know is false, everything the filters cannot
/// decide is true. The statistics have already been asked; this only
/// removes row groups they kept.
pub(crate) fn bloom_can_match<'f>(
    group: &RowGroupMetaData,
    schema: &SchemaRef,
    predicate: &StoragePredicate,
    filter: &dyn Fn(usize) -> Option<&'f Sbbf>,
) -> bool {
    let contains = |column: &str, value: &ScalarValue| -> bool {
        let Ok(index) = schema.index_of(column) else {
            return true;
        };
        let Some(sbbf) = filter(index) else {
            return true;
        };
        let physical = group.column(index).column_type();
        bloom_may_contain(sbbf, physical, schema.field(index).data_type(), value)
    };
    match predicate {
        StoragePredicate::Compare {
            column,
            op: CompareOp::Eq,
            value,
        } => contains(column, value),
        StoragePredicate::In { column, values } => {
            values.iter().any(|value| contains(column, value))
        }
        StoragePredicate::And(children) => children
            .iter()
            .all(|child| bloom_can_match(group, schema, child, filter)),
        StoragePredicate::Or(children) => children
            .iter()
            .any(|child| bloom_can_match(group, schema, child, filter)),
        _ => true,
    }
}

/// Whether `filter` may contain `value`, hashed the way the writer hashed
/// the column's values: by the physical type's bytes. A value the physical
/// type cannot hold is absent; a type the filter is not consulted for
/// (INT96, fixed-length bytes, decimals) may be present.
fn bloom_may_contain(
    filter: &Sbbf,
    physical: PhysicalType,
    data_type: &DataType,
    value: &ScalarValue,
) -> bool {
    let data_type = match data_type {
        DataType::Dictionary(_, values) => values.as_ref(),
        other => other,
    };
    let unsigned = matches!(
        data_type,
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
    );
    match (physical, value) {
        (PhysicalType::BOOLEAN, ScalarValue::Bool(value)) => filter.check(value),
        (PhysicalType::INT32, ScalarValue::Int64(value)) => {
            let stored = if unsigned {
                u32::try_from(*value).ok().map(|value| value as i32)
            } else {
                i32::try_from(*value).ok()
            };
            stored.is_some_and(|stored| filter.check(&stored))
        }
        (PhysicalType::INT64, ScalarValue::Int64(value)) => filter.check(value),
        (PhysicalType::FLOAT, ScalarValue::Float64(value)) => {
            let narrowed = *value as f32;
            f64::from(narrowed) == *value && filter.check(&narrowed)
        }
        (PhysicalType::DOUBLE, ScalarValue::Float64(value)) => filter.check(value),
        (PhysicalType::BYTE_ARRAY, ScalarValue::Utf8(value)) => {
            filter.check(&ByteArray::from(value.as_str()))
        }
        _ => true,
    }
}

fn column_statistics<'a>(
    group: &'a RowGroupMetaData,
    schema: &SchemaRef,
    column: &str,
) -> Option<&'a Statistics> {
    schema
        .index_of(column)
        .ok()
        .and_then(|index| group.column(index).statistics())
}

#[cfg(test)]
fn compare_can_match(
    group: &RowGroupMetaData,
    column: usize,
    op: CompareOp,
    value: &ScalarValue,
) -> bool {
    compare_can_match_typed(group, column, &DataType::Null, op, value)
}

fn compare_can_match_typed(
    group: &RowGroupMetaData,
    column: usize,
    data_type: &DataType,
    op: CompareOp,
    value: &ScalarValue,
) -> bool {
    let Some(stats) = group.column(column).statistics() else {
        return true;
    };
    // Inexact bounds are still bounds. Parquet lets a writer truncate long
    // byte-array statistics, and the format requires a truncated minimum to
    // sit at or below the true minimum and a truncated maximum to be raised
    // above the true maximum, so range reasoning on them stays sound. Most
    // writers, pyarrow included, never set the exactness flags at all, and
    // requiring them here disabled pruning on every string column such files
    // carry. Only the deprecated min/max fields, whose byte ordering is
    // undefined, force the conservative path.
    if stats.is_min_max_deprecated() {
        return true;
    }
    match stats {
        Statistics::Boolean(stats) => bounds_can_match(
            stats.min_opt().copied().map(ScalarValue::Bool),
            stats.max_opt().copied().map(ScalarValue::Bool),
            op,
            value,
        ),
        Statistics::Int32(stats) => bounds_can_match(
            stats
                .min_opt()
                .map(|value| ScalarValue::Int64(i64::from(*value))),
            stats
                .max_opt()
                .map(|value| ScalarValue::Int64(i64::from(*value))),
            op,
            value,
        ),
        Statistics::Int64(stats) => bounds_can_match(
            stats.min_opt().copied().map(ScalarValue::Int64),
            stats.max_opt().copied().map(ScalarValue::Int64),
            op,
            value,
        ),
        Statistics::Float(stats) => bounds_can_match(
            stats
                .min_opt()
                .map(|value| ScalarValue::Float64(f64::from(*value))),
            stats
                .max_opt()
                .map(|value| ScalarValue::Float64(f64::from(*value))),
            op,
            value,
        ),
        Statistics::Double(stats) => bounds_can_match(
            stats.min_opt().copied().map(ScalarValue::Float64),
            stats.max_opt().copied().map(ScalarValue::Float64),
            op,
            value,
        ),
        Statistics::ByteArray(stats) => {
            let min = stats
                .min_opt()
                .and_then(|value| std::str::from_utf8(value.data()).ok())
                .map(|value| ScalarValue::Utf8(value.to_owned()));
            let max = stats
                .max_opt()
                .and_then(|value| std::str::from_utf8(value.data()).ok())
                .map(|value| ScalarValue::Utf8(value.to_owned()));
            bounds_can_match(min, max, op, value)
        }
        Statistics::Int96(_) => true,
        Statistics::FixedLenByteArray(stats) => {
            let DataType::Decimal128(precision, scale) = data_type else {
                // Decimal256 and other fixed-width byte arrays need a wider
                // exact scalar representation before their bounds are safe.
                return true;
            };
            let decode = |value: &parquet::data_type::FixedLenByteArray| {
                decode_decimal128_stat(value.data()).map(|value| ScalarValue::Decimal128 {
                    value,
                    precision: *precision,
                    scale: *scale,
                })
            };
            bounds_can_match(
                stats.min_opt().and_then(decode),
                stats.max_opt().and_then(decode),
                op,
                value,
            )
        }
    }
}

/// Parquet stores DECIMAL values backed by FIXED_LEN_BYTE_ARRAY as signed
/// big-endian two's-complement integers. Decimal128 values are at most sixteen
/// bytes; reject wider or malformed statistics so pruning remains fail-safe.
fn decode_decimal128_stat(bytes: &[u8]) -> Option<i128> {
    if bytes.is_empty() || bytes.len() > 16 {
        return None;
    }
    let negative = bytes[0] & 0x80 != 0;
    let fill = if negative { 0xff } else { 0 };
    let mut padded = [fill; 16];
    padded[16 - bytes.len()..].copy_from_slice(bytes);
    Some(i128::from_be_bytes(padded))
}

fn bounds_can_match(
    min: Option<ScalarValue>,
    max: Option<ScalarValue>,
    op: CompareOp,
    value: &ScalarValue,
) -> bool {
    let (Some(min), Some(max)) = (min, max) else {
        return true;
    };
    match op {
        CompareOp::Eq => within_bounds(&min, &max, value),
        CompareOp::Ne => {
            !(scalar_cmp(&min, value) == Some(Ordering::Equal)
                && scalar_cmp(&max, value) == Some(Ordering::Equal))
        }
        CompareOp::Lt => scalar_cmp(&min, value) == Some(Ordering::Less),
        CompareOp::Le => scalar_cmp(&min, value) != Some(Ordering::Greater),
        CompareOp::Gt => scalar_cmp(&max, value) == Some(Ordering::Greater),
        CompareOp::Ge => scalar_cmp(&max, value) != Some(Ordering::Less),
    }
}

fn within_bounds(min: &ScalarValue, max: &ScalarValue, value: &ScalarValue) -> bool {
    scalar_cmp(min, value) != Some(Ordering::Greater)
        && scalar_cmp(max, value) != Some(Ordering::Less)
}

fn scalar_matches_data_type(value: &ScalarValue, data_type: &DataType) -> bool {
    // A dictionary column is its value type for every comparison.
    let data_type = match data_type {
        DataType::Dictionary(_, values) => values.as_ref(),
        other => other,
    };
    match (value, data_type) {
        (ScalarValue::Bool(_), DataType::Boolean) => true,
        (
            ScalarValue::Int64(_),
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date32
            | DataType::Date64
            | DataType::Time32(_)
            | DataType::Time64(_)
            | DataType::Timestamp(_, _),
        ) => true,
        (ScalarValue::Float64(_), DataType::Float32 | DataType::Float64) => true,
        (
            ScalarValue::Decimal128 { scale, value, .. },
            DataType::Decimal128(precision, column_scale),
        ) => rescale_decimal128(*value, *scale, *column_scale)
            .is_some_and(|value| decimal_fits_precision(value, *precision)),
        (
            ScalarValue::Decimal256 {
                value,
                precision: _,
                scale,
            },
            DataType::Decimal256(column_precision, column_scale),
        ) => arrow::datatypes::i256::from_string(value)
            .and_then(|value| rescale_decimal256(value, *scale, *column_scale))
            .is_some_and(|value| decimal256_fits_precision(&value.to_string(), *column_precision)),
        (ScalarValue::Utf8(_), DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View) => true,
        _ => false,
    }
}

fn decimal_fits_precision(value: i128, precision: u8) -> bool {
    value.unsigned_abs().to_string().len() <= usize::from(precision)
}

fn decimal256_fits_precision(value: &str, precision: u8) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && digits.trim_start_matches('0').len() <= usize::from(precision)
}

fn scalar_cmp(left: &ScalarValue, right: &ScalarValue) -> Option<Ordering> {
    match (left, right) {
        (ScalarValue::Bool(left), ScalarValue::Bool(right)) => left.partial_cmp(right),
        (ScalarValue::Int64(left), ScalarValue::Int64(right)) => left.partial_cmp(right),
        (ScalarValue::Float64(left), ScalarValue::Float64(right)) => left.partial_cmp(right),
        (ScalarValue::Utf8(left), ScalarValue::Utf8(right)) => left.partial_cmp(right),
        (
            ScalarValue::Decimal128 {
                value: left,
                scale: left_scale,
                ..
            },
            ScalarValue::Decimal128 {
                value: right,
                scale: right_scale,
                ..
            },
        ) => compare_decimal128(*left, *left_scale, *right, *right_scale),
        _ => None,
    }
}

fn compare_decimal128(
    left: i128,
    left_scale: i8,
    right: i128,
    right_scale: i8,
) -> Option<Ordering> {
    let delta = i32::from(left_scale) - i32::from(right_scale);
    if delta == 0 {
        return Some(left.cmp(&right));
    }
    if delta > 0 {
        right
            .checked_mul(10_i128.checked_pow(delta as u32)?)
            .map(|right| left.cmp(&right))
    } else {
        left.checked_mul(10_i128.checked_pow((-delta) as u32)?)
            .map(|left| left.cmp(&right))
    }
}

/// The data files under a local directory, through the same listing rule as
/// an object store: paths are relative to the directory, sorted.
pub(crate) fn local_directory_listing(
    directory: &Path,
) -> Result<crate::parquet_directory::DirectoryListing> {
    let store = Arc::new(
        object_store::local::LocalFileSystem::new_with_prefix(directory)
            .map_err(|error| storage_error(error.to_string()))?,
    );
    crate::delta_snapshot::blocking(async move {
        crate::parquet_directory::list_parquet_directory(
            store.as_ref(),
            &object_store::path::Path::default(),
        )
        .await
    })
}

fn storage_error(message: impl Into<String>) -> KaveonError {
    KaveonError::Storage(message.into())
}

/// An I/O error's reason without the platform's `(os error N)` suffix.
fn io_reason(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.find(" (os error") {
        Some(index) => text[..index].to_owned(),
        None => text,
    }
}

fn parquet_error(error: parquet::errors::ParquetError) -> KaveonError {
    storage_error(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{
        ArrayRef, Date64Array, Decimal128Array, Decimal256Array, Float32Array, Float64Array,
        Int32Array, StringArray, Time64MicrosecondArray, TimestampMicrosecondArray,
    };
    use arrow::datatypes::{Field, Schema, TimeUnit};
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    const ROW_GROUP_SIZE: usize = 3;
    static NEXT_FILE_ID: AtomicU64 = AtomicU64::new(0);

    struct TestFile(PathBuf);

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("label", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(vec![0, 1, 2, 3, 4, 5])) as ArrayRef,
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("b"),
                    None,
                    Some("d"),
                    Some("e"),
                    Some("f"),
                ])) as ArrayRef,
            ],
        )
        .expect("test batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(ROW_GROUP_SIZE)
            .build();
        let output = File::create(&file.0).expect("test file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("test writer must be valid");
        writer.write(&batch).expect("test batch must be writable");
        writer.close().expect("test writer must close");
        file
    }

    #[test]
    fn local_parquet_buffer_policy_is_bounded_and_case_insensitive() {
        assert_eq!(
            parse_local_parquet_buffer_policy(None).unwrap(),
            LocalParquetBufferPolicy::Fixed(DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY)
        );
        assert_eq!(
            parse_local_parquet_buffer_policy(Some(" aUtO ")).unwrap(),
            LocalParquetBufferPolicy::Adaptive
        );
        for capacity in [0, 8_192, 16_384, 24_576, 32_768, 65_536] {
            assert_eq!(
                parse_local_parquet_buffer_policy(Some(&capacity.to_string())).unwrap(),
                LocalParquetBufferPolicy::Fixed(capacity)
            );
        }
        assert!(parse_local_parquet_buffer_policy(Some("32769")).is_err());
    }

    #[test]
    fn adaptive_local_buffer_is_small_only_for_filtered_narrow_scans() {
        let projection = vec!["country".to_owned(), "actions".to_owned()];
        assert_eq!(
            adaptive_local_parquet_buffer_capacity(true, Some(&projection), 20),
            DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY
        );
        assert_eq!(
            adaptive_local_parquet_buffer_capacity(false, Some(&projection), 20),
            ADAPTIVE_WIDE_SCAN_BUFFER_CAPACITY
        );
        assert_eq!(
            adaptive_local_parquet_buffer_capacity(true, None, 20),
            ADAPTIVE_WIDE_SCAN_BUFFER_CAPACITY
        );
        assert_eq!(
            adaptive_local_parquet_buffer_capacity(true, Some(&projection), 4),
            ADAPTIVE_WIDE_SCAN_BUFFER_CAPACITY
        );
    }

    #[test]
    fn counting_file_uses_its_selected_buffer_capacity() {
        let fixture = fixture();
        for capacity in [0, 8_192, 32_768, 65_536] {
            let counting = CountingFile {
                file: Arc::new(File::open(&fixture.0).expect("fixture should open")),
                metrics: ScanMetrics::default(),
                buffer_capacity: capacity,
            };
            let reader = counting.get_read(0).expect("reader should open");
            assert_eq!(reader.reader.capacity(), capacity);
        }
    }

    fn date64_fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-date64-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "day",
            DataType::Date64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Date64Array::from(vec![
                1_704_067_200_000,
                1_706_745_600_000,
                1_709_251_200_000,
                1_711_929_600_000,
            ])) as ArrayRef],
        )
        .expect("Date64 batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let output = File::create(&file.0).expect("Date64 file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("Date64 writer must be valid");
        writer.write(&batch).expect("Date64 batch must be writable");
        writer.close().expect("Date64 writer must close");
        file
    }

    fn timestamp_fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-timestamp-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "at",
            DataType::Timestamp(TimeUnit::Microsecond, None),
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(TimestampMicrosecondArray::from(vec![
                1_704_067_200_000_000,
                1_706_745_600_000_000,
                1_709_251_200_000_000,
                1_711_929_600_000_000,
            ])) as ArrayRef],
        )
        .expect("Timestamp batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let output = File::create(&file.0).expect("Timestamp file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("Timestamp writer must be valid");
        writer
            .write(&batch)
            .expect("Timestamp batch must be writable");
        writer.close().expect("Timestamp writer must close");
        file
    }

    fn time64_fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-time64-runtime-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "at",
            DataType::Time64(TimeUnit::Microsecond),
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Time64MicrosecondArray::from(vec![
                3_600_000_000,
                43_200_000_000,
                64_800_000_000,
                82_800_000_000,
            ])) as ArrayRef],
        )
        .expect("Time64 batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let output = File::create(&file.0).expect("Time64 file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("Time64 writer must be valid");
        writer.write(&batch).expect("Time64 batch must be writable");
        writer.close().expect("Time64 writer must close");
        file
    }

    fn decimal_fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-decimal-runtime-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "amount",
            DataType::Decimal128(38, 2),
            false,
        )]));
        let amounts = Decimal128Array::from(vec![125_i128, 230, 400, 999])
            .with_precision_and_scale(38, 2)
            .expect("decimal fixture metadata must be valid");
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(amounts) as ArrayRef])
            .expect("decimal batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let output = File::create(&file.0).expect("Decimal file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("Decimal writer must be valid");
        writer
            .write(&batch)
            .expect("Decimal batch must be writable");
        writer.close().expect("Decimal writer must close");
        file
    }

    fn decimal256_fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-decimal256-runtime-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "amount",
            DataType::Decimal256(40, 2),
            false,
        )]));
        let amounts = Decimal256Array::from(vec![
            arrow::datatypes::i256::from_i128(125),
            arrow::datatypes::i256::from_i128(230),
            arrow::datatypes::i256::from_i128(400),
            arrow::datatypes::i256::from_i128(999),
        ])
        .with_precision_and_scale(40, 2)
        .expect("decimal256 fixture metadata must be valid");
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(amounts) as ArrayRef])
            .expect("decimal256 batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let output = File::create(&file.0).expect("Decimal256 file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("Decimal256 writer must be valid");
        writer
            .write(&batch)
            .expect("Decimal256 batch must be writable");
        writer.close().expect("Decimal256 writer must close");
        file
    }

    fn float32_fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-float32-runtime-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "score",
            DataType::Float32,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Float32Array::from(vec![
                1.5_f32, 2.25_f32, 3.5_f32, 4.75_f32,
            ])) as ArrayRef],
        )
        .expect("Float32 batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let output = File::create(&file.0).expect("Float32 file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("Float32 writer must be valid");
        writer
            .write(&batch)
            .expect("Float32 batch must be writable");
        writer.close().expect("Float32 writer must close");
        file
    }

    fn float64_fixture() -> TestFile {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-float64-runtime-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new(
            "score",
            DataType::Float64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Float64Array::from(vec![
                1.5_f64, 2.25_f64, 3.5_f64, 4.75_f64,
            ])) as ArrayRef],
        )
        .expect("Float64 batch must be valid");
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let output = File::create(&file.0).expect("Float64 file must be creatable");
        let mut writer = ArrowWriter::try_new(output, schema, Some(properties))
            .expect("Float64 writer must be valid");
        writer
            .write(&batch)
            .expect("Float64 batch must be writable");
        writer.close().expect("Float64 writer must close");
        file
    }

    fn compare(column: &str, op: CompareOp, value: ScalarValue) -> StoragePredicate {
        StoragePredicate::Compare {
            column: column.to_owned(),
            op,
            value,
        }
    }

    fn row_count(reader: &ParquetReader) -> usize {
        reader
            .read()
            .expect("reader must open")
            .map(|batch| batch.expect("batch must decode").num_rows())
            .sum()
    }

    #[test]
    fn reports_file_metadata() {
        let file = fixture();
        let metadata = ParquetReader::new(&file.0)
            .metadata()
            .expect("metadata must load");
        assert_eq!(metadata.row_count, 6);
        assert_eq!(metadata.row_group_count, 2);
        assert_eq!(metadata.schema.fields().len(), 2);
    }

    #[test]
    fn reversed_projection_agrees_for_empty_and_nonempty_partitions() {
        let file = fixture();
        let mut seen = Vec::new();
        let mut schema = None;
        for partition in 0..3 {
            let mut source = ParquetReader::new(&file.0)
                .with_columns(vec!["label".into(), "id".into()])
                .with_partition(ScanPartition::new(partition, 3).unwrap())
                .read()
                .unwrap();
            assert_eq!(source.schema().field(0).name(), "label");
            assert_eq!(source.schema().field(1).name(), "id");
            if let Some(schema) = &schema {
                assert_eq!(source.schema(), schema);
            } else {
                schema = Some(source.schema().clone());
            }
            while let Some(batch) = source.next_batch().unwrap() {
                assert_eq!(batch.schema(), schema.clone().unwrap());
                seen.extend(
                    batch
                        .column(1)
                        .as_any()
                        .downcast_ref::<Int32Array>()
                        .unwrap()
                        .values()
                        .iter()
                        .copied(),
                );
            }
        }
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn streams_batches_through_shared_contract() {
        let file = fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_batch_size(2)
            .read()
            .expect("reader must open");
        assert_eq!(source.schema().fields().len(), 2);
        let mut rows = 0;
        while let Some(batch) = source.next_batch().expect("batch must decode") {
            assert!(batch.num_rows() <= 2);
            rows += batch.num_rows();
        }
        assert_eq!(rows, 6);
    }

    #[test]
    fn projects_columns_and_rejects_invalid_projection() {
        let file = fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["label".to_owned()])
            .read()
            .expect("projection must read");
        assert_eq!(source.schema().fields().len(), 1);
        assert_eq!(source.schema().field(0).name(), "label");
        let batches = source
            .by_ref()
            .collect::<Result<Vec<_>>>()
            .expect("projection must decode");
        assert!(batches.iter().all(|batch| batch.num_columns() == 1));
        assert_eq!(batches[0].schema().field(0).name(), "label");

        for columns in [
            vec!["missing".to_owned()],
            vec!["id".to_owned(), "id".to_owned()],
            Vec::new(),
        ] {
            assert!(
                ParquetReader::new(&file.0)
                    .with_columns(columns)
                    .read()
                    .is_err()
            );
        }
    }

    #[test]
    fn pushes_runtime_filter_before_first_parquet_decode() {
        let file = fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["label".to_owned()])
            .read()
            .expect("parquet source must open");
        assert!(
            source
                .apply_runtime_filter("id", &[ScalarValue::Int64(0), ScalarValue::Int64(4)])
                .expect("runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("runtime-filtered parquet must decode");
        let labels = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
                    .flatten()
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["a", "e"]);
    }

    #[test]
    fn late_runtime_filter_intersects_remaining_parquet_batches() {
        let file = fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_batch_size(1)
            .with_columns(vec!["label".into(), "id".into()])
            .read()
            .unwrap();
        let metrics = source.metrics();
        assert_eq!(source.next().unwrap().unwrap().num_rows(), 1);
        assert!(
            source
                .apply_runtime_filter(
                    "id",
                    &[
                        ScalarValue::Int64(1),
                        ScalarValue::Int64(4),
                        ScalarValue::Int64(5),
                    ]
                )
                .unwrap()
        );
        assert!(
            source
                .apply_runtime_filter("label", &[ScalarValue::Utf8("e".into())])
                .unwrap()
        );
        let batches = source.collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0]
                .column(1)
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap()
                .values(),
            &[4]
        );
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.runtime_filters_applied, 2);
        assert_eq!(snapshot.runtime_filter_values, 4);
        assert_eq!(snapshot.row_filter_rows_examined, 5);
        assert_eq!(snapshot.row_filter_rows_admitted, 1);
        assert_eq!(snapshot.rows_emitted, 2);
    }

    #[test]
    fn late_runtime_filter_declines_hidden_or_incompatible_columns() {
        let file = fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_batch_size(1)
            .with_columns(vec!["label".into()])
            .read()
            .unwrap();
        assert!(source.next().unwrap().is_ok());
        assert!(
            !source
                .apply_runtime_filter("id", &[ScalarValue::Int64(4)])
                .unwrap()
        );
        assert!(
            !source
                .apply_runtime_filter("label", &[ScalarValue::Int64(4)])
                .unwrap()
        );
        assert_eq!(
            source
                .collect::<Result<Vec<_>>>()
                .unwrap()
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            5
        );
    }

    #[test]
    fn runtime_filter_accepts_date64_columns() {
        assert!(scalar_matches_data_type(
            &ScalarValue::Int64(1_704_067_200_000),
            &DataType::Date64,
        ));
    }

    #[test]
    fn runtime_filter_accepts_timestamp_columns() {
        assert!(scalar_matches_data_type(
            &ScalarValue::Int64(1_706_745_600_000_000),
            &DataType::Timestamp(TimeUnit::Microsecond, None),
        ));
    }

    #[test]
    fn runtime_filter_accepts_time64_columns() {
        assert!(scalar_matches_data_type(
            &ScalarValue::Int64(43_200_000_000),
            &DataType::Time64(TimeUnit::Microsecond),
        ));
    }

    #[test]
    fn applies_date64_runtime_filter_before_parquet_decode() {
        let file = date64_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["day".to_owned()])
            .read()
            .expect("Date64 source must open");
        assert!(
            source
                .apply_runtime_filter("day", &[ScalarValue::Int64(1_706_745_600_000)])
                .expect("Date64 runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("Date64 runtime-filtered parquet must decode");
        let values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow::array::Date64Array>()
                    .expect("Date64 output")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![1_706_745_600_000]);
    }

    #[test]
    fn applies_timestamp_runtime_filter_before_parquet_decode() {
        let file = timestamp_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["at".to_owned()])
            .read()
            .expect("Timestamp source must open");
        assert!(
            source
                .apply_runtime_filter("at", &[ScalarValue::Int64(1_706_745_600_000_000)])
                .expect("Timestamp runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("Timestamp runtime-filtered parquet must decode");
        let values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<TimestampMicrosecondArray>()
                    .expect("Timestamp output")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![1_706_745_600_000_000]);
    }

    #[test]
    fn applies_time64_runtime_filter_before_parquet_decode() {
        let file = time64_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["at".to_owned()])
            .read()
            .expect("Time64 source must open");
        assert!(
            source
                .apply_runtime_filter("at", &[ScalarValue::Int64(43_200_000_000)])
                .expect("Time64 runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("Time64 runtime-filtered parquet must decode");
        let values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Time64MicrosecondArray>()
                    .expect("Time64 output")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![43_200_000_000]);
    }

    #[test]
    fn applies_decimal_runtime_filter_with_wider_build_precision() {
        let file = decimal_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["amount".to_owned()])
            .read()
            .expect("Decimal source must open");
        // BuildKeyFilter uses precision 38 for decimal hash keys; the probe
        // column is DECIMAL(38,2). The storage predicate must retain the
        // literal without converting its exact unscaled value.
        assert!(
            source
                .apply_runtime_filter(
                    "amount",
                    &[
                        ScalarValue::Decimal128 {
                            value: 125,
                            precision: 38,
                            scale: 2,
                        },
                        ScalarValue::Decimal128 {
                            value: 400,
                            precision: 38,
                            scale: 2,
                        },
                    ],
                )
                .expect("Decimal runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("Decimal runtime-filtered parquet must decode");
        let values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Decimal128Array>()
                    .expect("Decimal output")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![125, 400]);
    }

    #[test]
    fn applies_decimal_runtime_filter_after_exact_scale_conversion() {
        let file = decimal_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["amount".to_owned()])
            .read()
            .expect("Decimal source must open");
        // The build side carries DECIMAL(38,3), while the parquet probe is
        // DECIMAL(38,2).  1.250 and 4.000 are exactly representable at the
        // probe scale and must survive validation and predicate compilation.
        assert!(
            source
                .apply_runtime_filter(
                    "amount",
                    &[
                        ScalarValue::Decimal128 {
                            value: 1_250,
                            precision: 38,
                            scale: 3,
                        },
                        ScalarValue::Decimal128 {
                            value: 4_000,
                            precision: 38,
                            scale: 3,
                        },
                    ],
                )
                .expect("scale-convertible Decimal runtime filter must be accepted")
        );
        let values = source
            .collect::<Result<Vec<_>>>()
            .expect("scale-converted Decimal runtime filter must decode")
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Decimal128Array>()
                    .expect("Decimal output")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![125, 400]);
    }

    #[test]
    fn decimal128_runtime_filter_prunes_fixed_length_statistics() {
        let file = decimal_fixture();
        let predicate = compare(
            "amount",
            CompareOp::Eq,
            ScalarValue::Decimal128 {
                value: 400,
                precision: 38,
                scale: 2,
            },
        );
        let source = ParquetReader::new(&file.0)
            .with_predicate(predicate)
            .read()
            .expect("Decimal source must open");
        let planned = source.metrics().snapshot();
        assert_eq!(planned.row_groups_considered, 2);
        assert_eq!(planned.row_groups_pruned(), 1);

        let values = source
            .collect::<Result<Vec<_>>>()
            .expect("decimal statistics filter must decode")
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Decimal128Array>()
                    .expect("Decimal output")
                    .iter()
                    .flatten()
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![400]);
    }

    #[test]
    fn applies_decimal256_runtime_filter_without_narrowing() {
        let file = decimal256_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["amount".to_owned()])
            .read()
            .expect("Decimal256 source must open");
        assert!(
            source
                .apply_runtime_filter(
                    "amount",
                    &[
                        ScalarValue::Decimal256 {
                            value: "125".to_owned(),
                            precision: 76,
                            scale: 2,
                        },
                        ScalarValue::Decimal256 {
                            value: "400".to_owned(),
                            precision: 76,
                            scale: 2,
                        },
                    ],
                )
                .expect("Decimal256 runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("Decimal256 runtime-filtered parquet must decode");
        let values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Decimal256Array>()
                    .expect("Decimal256 output")
                    .iter()
                    .flatten()
                    .map(|value| value.to_string())
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec!["125".to_owned(), "400".to_owned()]);
    }

    #[test]
    fn applies_decimal256_runtime_filter_after_exact_scale_conversion() {
        let file = decimal256_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["amount".to_owned()])
            .read()
            .expect("Decimal256 source must open");
        assert!(
            source
                .apply_runtime_filter(
                    "amount",
                    &[
                        ScalarValue::Decimal256 {
                            value: "1250".to_owned(),
                            precision: 76,
                            scale: 3,
                        },
                        ScalarValue::Decimal256 {
                            value: "4000".to_owned(),
                            precision: 76,
                            scale: 3,
                        },
                    ],
                )
                .expect("scale-convertible Decimal256 runtime filter must be accepted")
        );
        let values = source
            .collect::<Result<Vec<_>>>()
            .expect("scale-converted Decimal256 runtime filter must decode")
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Decimal256Array>()
                    .expect("Decimal256 output")
                    .iter()
                    .flatten()
                    .map(|value| value.to_string())
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec!["125".to_owned(), "400".to_owned()]);
    }

    #[test]
    fn applies_float32_runtime_filter_without_rounding() {
        let file = float32_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["score".to_owned()])
            .read()
            .expect("Float32 source must open");
        assert!(
            source
                .apply_runtime_filter("score", &[ScalarValue::Float64(2.25)])
                .expect("Float32 runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("Float32 runtime-filtered parquet must decode");
        let values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .expect("Float32 output")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![2.25_f32]);
    }

    #[test]
    fn applies_float64_runtime_filter_without_rounding() {
        let file = float64_fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_columns(vec!["score".to_owned()])
            .read()
            .expect("Float64 source must open");
        assert!(
            source
                .apply_runtime_filter("score", &[ScalarValue::Float64(2.25)])
                .expect("Float64 runtime filter must be accepted")
        );
        let batches = source
            .collect::<Result<Vec<_>>>()
            .expect("Float64 runtime-filtered parquet must decode");
        let values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("Float64 output")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![2.25_f64]);
    }

    #[test]
    fn validates_configuration_and_predicates() {
        let file = fixture();
        assert!(
            ParquetReader::new(&file.0)
                .with_batch_size(0)
                .read()
                .is_err()
        );
        assert!(
            ParquetReader::new(&file.0)
                .with_predicate(StoragePredicate::IsNull {
                    column: "missing".to_owned()
                })
                .read()
                .is_err()
        );
        assert!(
            ParquetReader::new(&file.0)
                .with_predicate(compare(
                    "id",
                    CompareOp::Eq,
                    ScalarValue::Utf8("1".to_owned())
                ))
                .read()
                .is_err()
        );
        assert!(
            ParquetReader::new(&file.0)
                .with_predicate(compare("id", CompareOp::Eq, ScalarValue::Null))
                .read()
                .is_err()
        );
    }

    #[test]
    fn reports_missing_and_corrupt_files() {
        let missing = std::env::temp_dir().join("kaveon-storage-file-does-not-exist.parquet");
        let Err(error) = ParquetReader::new(&missing).read() else {
            panic!("a missing file must not read");
        };
        assert!(matches!(error, KaveonError::Storage(_)));
        let text = error.to_string();
        assert!(
            text.contains(&format!("cannot open '{}'", missing.display())),
            "{text}"
        );
        assert!(!text.contains("os error"), "{text}");

        let corrupt = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-corrupt-{}.parquet",
            std::process::id()
        )));
        std::fs::write(&corrupt.0, b"not a parquet file").expect("corrupt fixture must write");
        assert!(matches!(
            ParquetReader::new(&corrupt.0).read(),
            Err(KaveonError::Storage(_))
        ));
    }

    #[test]
    fn prunes_on_byte_array_bounds_without_exactness_flags() {
        use parquet::basic::Type as PhysicalType;
        use parquet::file::metadata::{ColumnChunkMetaData, RowGroupMetaData};
        use parquet::file::statistics::ValueStatistics;
        use parquet::schema::types::{SchemaDescriptor, Type as SchemaType};

        // A row group whose event_date statistics were written the way
        // pyarrow writes them: min/max present, exactness flags absent.
        let column = SchemaType::primitive_type_builder("event_date", PhysicalType::BYTE_ARRAY)
            .build()
            .unwrap();
        let root = SchemaType::group_type_builder("schema")
            .with_fields(vec![Arc::new(column)])
            .build()
            .unwrap();
        let descriptor = Arc::new(SchemaDescriptor::new(Arc::new(root)));
        let statistics = Statistics::ByteArray(
            ValueStatistics::new(
                Some("2026-07-04".into()),
                Some("2026-07-04".into()),
                None,
                Some(0),
                false,
            )
            .with_min_is_exact(false)
            .with_max_is_exact(false),
        );
        let chunk = ColumnChunkMetaData::builder(descriptor.column(0))
            .set_statistics(statistics)
            .set_num_values(3_000_000)
            .build()
            .unwrap();
        let group = RowGroupMetaData::builder(descriptor)
            .set_num_rows(3_000_000)
            .set_column_metadata(vec![chunk])
            .build()
            .unwrap();

        let in_2025 = ScalarValue::Utf8("2025-01-01".into());
        let in_2027 = ScalarValue::Utf8("2027-01-01".into());
        let the_day = ScalarValue::Utf8("2026-07-04".into());
        // event_date < '2026-01-01' cannot match a group whose min is 2026-07-04
        assert!(!compare_can_match(
            &group,
            0,
            CompareOp::Lt,
            &ScalarValue::Utf8("2026-01-01".into())
        ));
        assert!(!compare_can_match(&group, 0, CompareOp::Eq, &in_2025));
        assert!(!compare_can_match(&group, 0, CompareOp::Ge, &in_2027));
        assert!(compare_can_match(&group, 0, CompareOp::Eq, &the_day));
        assert!(compare_can_match(&group, 0, CompareOp::Ge, &in_2025));
    }

    #[test]
    fn prunes_row_groups_and_filters_decoded_int64_rows() {
        let file = fixture();
        let matching = ParquetReader::new(&file.0).with_predicate(compare(
            "id",
            CompareOp::Eq,
            ScalarValue::Int64(4),
        ));
        // The fixture stores id as Int32: the literal is cast to the column's
        // width, so the decoded rows are filtered exactly, not only pruned by
        // row group.
        assert_eq!(row_count(&matching), 1);

        let absent = ParquetReader::new(&file.0).with_predicate(compare(
            "id",
            CompareOp::Eq,
            ScalarValue::Int64(99),
        ));
        assert_eq!(row_count(&absent), 0);
    }

    /// A writer with page statistics on and the offset index off leaves a
    /// column index and no offset index: parquet-rs cannot load such a
    /// page index, so a predicate scan reads the file without one.
    #[test]
    fn a_column_index_without_an_offset_index_reads_with_a_predicate() {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-column-index-only-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(arrow::array::Int64Array::from(
                (0..1_000).collect::<Vec<_>>(),
            ))],
        )
        .unwrap();
        let properties = parquet::file::properties::WriterProperties::builder()
            .set_statistics_enabled(parquet::file::properties::EnabledStatistics::Page)
            .set_offset_index_disabled(true)
            .set_max_row_group_size(250)
            .build();
        let mut writer =
            ArrowWriter::try_new(File::create(&file.0).unwrap(), schema, Some(properties)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let mut reader = ParquetReader::new(&file.0)
            .with_predicate(compare("id", CompareOp::Ge, ScalarValue::Int64(900)))
            .read()
            .unwrap();
        let metrics = reader.metrics();
        let rows = reader
            .by_ref()
            .map(|batch| batch.unwrap().num_rows())
            .sum::<usize>();
        assert_eq!(rows, 100);
        assert_eq!(metrics.snapshot().row_groups_selected, 1);
    }

    #[test]
    fn pushes_int64_comparison_into_decoder_without_exposing_filter_column() {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-int64-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, true),
            Field::new("label", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(vec![
                    Some(0),
                    Some(1),
                    None,
                    Some(3),
                    Some(4),
                    Some(5),
                ])),
                Arc::new(StringArray::from(vec!["a", "b", "c", "d", "e", "f"])),
            ],
        )
        .unwrap();
        let output = File::create(&file.0).unwrap();
        let mut writer = ArrowWriter::try_new(output, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let mut reader = ParquetReader::new(&file.0)
            .with_columns(vec!["label".to_owned()])
            .with_predicate(compare("id", CompareOp::Gt, ScalarValue::Int64(3)))
            .read()
            .unwrap();
        let metrics = reader.metrics();
        let batches = reader.by_ref().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 2);
        assert_eq!(batches[0].num_columns(), 1);
        assert_eq!(batches[0].schema().field(0).name(), "label");
        let metrics = metrics.snapshot();
        assert_eq!(metrics.rows_selected, 6);
        assert_eq!(metrics.rows_emitted, 2);
    }

    #[test]
    fn pushes_utf8_and_conjoined_comparisons_into_decoder() {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-utf8-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let schema = Arc::new(Schema::new(vec![
            Field::new("day", DataType::Utf8, false),
            Field::new("amount", DataType::Int64, false),
            Field::new("label", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![
                    "2026-07-01",
                    "2026-07-02",
                    "2026-07-03",
                    "2026-08-01",
                    "2026-08-02",
                    "2026-09-01",
                ])),
                Arc::new(arrow::array::Int64Array::from(vec![1, 2, 3, 4, 5, 6])),
                Arc::new(StringArray::from(vec!["a", "b", "c", "d", "e", "f"])),
            ],
        )
        .unwrap();
        let output = File::create(&file.0).unwrap();
        let mut writer = ArrowWriter::try_new(output, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        // day >= '2026-07-02' AND day < '2026-09-01' AND amount > 2: three
        // decoder predicates; only the surviving rows' labels are decoded.
        let predicate = StoragePredicate::And(vec![
            compare("day", CompareOp::Ge, ScalarValue::Utf8("2026-07-02".into())),
            compare("day", CompareOp::Lt, ScalarValue::Utf8("2026-09-01".into())),
            compare("amount", CompareOp::Gt, ScalarValue::Int64(2)),
        ]);
        let arrow_schema = Arc::new(Schema::new(vec![
            Field::new("day", DataType::Utf8, false),
            Field::new("amount", DataType::Int64, false),
            Field::new("label", DataType::Utf8, false),
        ]));
        let plan = RowFilterPlan::new(&predicate, &arrow_schema).unwrap();
        assert_eq!(plan.columns(), vec![0, 1]);

        let metrics = ScanMetrics::default();
        let mut reader = ParquetReader::new(&file.0)
            .with_columns(vec!["label".to_owned()])
            .with_predicate(predicate)
            .with_metrics(metrics.clone())
            .read()
            .unwrap();
        let batches = reader.by_ref().collect::<Result<Vec<_>>>().unwrap();
        let labels: Vec<String> = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
                    .map(|value| value.unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(labels, vec!["c", "d", "e"]);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.row_filter_rows_examined, 6);
        assert_eq!(snapshot.row_filter_rows_admitted, 3);

        // A dictionary-typed column (the Arrow schema stored in the file)
        // takes the same path: the kernel compares the dictionary once.
        let dictionary_file = TestFile(std::env::temp_dir().join(format!(
            "kaveon-storage-dict-filter-{}-{id}.parquet",
            std::process::id()
        )));
        let dictionary_type =
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
        let dictionary_schema = Arc::new(Schema::new(vec![
            Field::new("day", dictionary_type.clone(), false),
            Field::new("amount", DataType::Int64, false),
        ]));
        let days: arrow::array::DictionaryArray<arrow::datatypes::Int32Type> =
            vec!["2026-07-01", "2026-08-01", "2026-09-01", "2026-08-01"]
                .into_iter()
                .collect();
        let dictionary_batch = RecordBatch::try_new(
            Arc::clone(&dictionary_schema),
            vec![
                Arc::new(days),
                Arc::new(arrow::array::Int64Array::from(vec![1, 2, 3, 4])),
            ],
        )
        .unwrap();
        let output = File::create(&dictionary_file.0).unwrap();
        let mut writer = ArrowWriter::try_new(output, dictionary_schema, None).unwrap();
        writer.write(&dictionary_batch).unwrap();
        writer.close().unwrap();
        let mut reader = ParquetReader::new(&dictionary_file.0)
            .with_columns(vec!["amount".to_owned()])
            .with_predicate(compare(
                "day",
                CompareOp::Eq,
                ScalarValue::Utf8("2026-08-01".into()),
            ))
            .read()
            .unwrap();
        let amounts: Vec<i64> = reader
            .by_ref()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow::array::Int64Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .collect();
        assert_eq!(amounts, vec![2, 4]);

        // An OR whose sides are both evaluable is one stage; one with a
        // side the storage layer cannot evaluate is left to the executor.
        let disjunction = StoragePredicate::Or(vec![
            compare("amount", CompareOp::Eq, ScalarValue::Int64(1)),
            compare("amount", CompareOp::Eq, ScalarValue::Int64(6)),
        ]);
        assert_eq!(
            RowFilterPlan::new(&disjunction, &arrow_schema)
                .unwrap()
                .columns(),
            vec![1]
        );
        let half_opaque = StoragePredicate::Or(vec![
            compare("amount", CompareOp::Eq, ScalarValue::Int64(1)),
            StoragePredicate::IsNull {
                column: "elsewhere".into(),
            },
        ]);
        assert!(RowFilterPlan::new(&half_opaque, &arrow_schema).is_none());
        let labels_of = |predicate: StoragePredicate| -> Vec<String> {
            ParquetReader::new(&file.0)
                .with_columns(vec!["label".to_owned()])
                .with_predicate(predicate)
                .read()
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap()
                .iter()
                .flat_map(|batch| {
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .unwrap()
                        .iter()
                        .map(|value| value.unwrap().to_owned())
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        assert_eq!(labels_of(disjunction), vec!["a", "f"]);
        // LIKE, NOT LIKE and IN run inside the decoder too.
        assert_eq!(
            labels_of(StoragePredicate::Like {
                column: "day".into(),
                pattern: "2026-08%".into(),
                negated: false,
                case_insensitive: false,
            }),
            vec!["d", "e"]
        );
        assert_eq!(
            labels_of(StoragePredicate::Like {
                column: "day".into(),
                pattern: "%-0_".into(),
                negated: true,
                case_insensitive: false,
            }),
            Vec::<String>::new()
        );
        assert_eq!(
            labels_of(StoragePredicate::In {
                column: "amount".into(),
                values: vec![ScalarValue::Int64(2), ScalarValue::Int64(5)],
            }),
            vec!["b", "e"]
        );
    }

    #[test]
    fn batch_predicate_compares_dictionaries_through_their_values() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "region",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("amount", DataType::Int64, false),
        ]));
        let regions = arrow::array::DictionaryArray::<arrow::datatypes::Int32Type>::new(
            arrow::array::Int32Array::from(vec![Some(1), Some(0), None, Some(1), Some(2)]),
            Arc::new(StringArray::from(vec!["Asia", "Europe", "Africa"])),
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(regions),
                Arc::new(arrow::array::Int64Array::from(vec![1, 2, 3, 4, 5])),
            ],
        )
        .unwrap();
        let predicate = StoragePredicate::And(vec![
            compare("region", CompareOp::Eq, ScalarValue::Utf8("Europe".into())),
            compare("amount", CompareOp::Lt, ScalarValue::Int64(5)),
        ]);
        let filter = crate::scan_predicate::BatchPredicate::new(&schema, &predicate).unwrap();
        let kept = filter.apply(batch).unwrap();
        let amounts = kept
            .column(1)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .unwrap()
            .values()
            .to_vec();
        assert_eq!(amounts, vec![1, 4]); // the null key never matches
    }

    /// Every shape the storage layer evaluates comes back exact from the
    /// local reader: the row groups statistics keep, then the decoder's row
    /// filter within them (the fixture: ids 0..6, label null at id 2, row
    /// groups of three).
    #[test]
    fn supports_boolean_composition_and_null_counts() {
        let file = fixture();
        let range = StoragePredicate::And(vec![
            compare("id", CompareOp::Ge, ScalarValue::Int64(3)),
            compare("id", CompareOp::Lt, ScalarValue::Int64(6)),
        ]);
        assert_eq!(
            row_count(&ParquetReader::new(&file.0).with_predicate(range)),
            ROW_GROUP_SIZE
        );

        let nulls = StoragePredicate::IsNull {
            column: "label".to_owned(),
        };
        assert_eq!(
            row_count(&ParquetReader::new(&file.0).with_predicate(nulls)),
            1
        );

        let non_nulls = StoragePredicate::IsNotNull {
            column: "label".to_owned(),
        };
        assert_eq!(
            row_count(&ParquetReader::new(&file.0).with_predicate(non_nulls)),
            5
        );

        let disjunction = StoragePredicate::Or(vec![
            compare("id", CompareOp::Eq, ScalarValue::Int64(1)),
            compare("id", CompareOp::Eq, ScalarValue::Int64(4)),
        ]);
        assert_eq!(
            row_count(&ParquetReader::new(&file.0).with_predicate(disjunction)),
            2
        );
    }

    #[test]
    fn supports_in_and_not_equal_pruning() {
        let file = fixture();
        let values = StoragePredicate::In {
            column: "id".to_owned(),
            values: vec![ScalarValue::Int64(4), ScalarValue::Int64(99)],
        };
        assert_eq!(
            row_count(&ParquetReader::new(&file.0).with_predicate(values)),
            1
        );

        assert!(!bounds_can_match(
            Some(ScalarValue::Int64(4)),
            Some(ScalarValue::Int64(4)),
            CompareOp::Ne,
            &ScalarValue::Int64(4),
        ));
    }

    #[test]
    fn reports_measured_scan_metrics() {
        let file = fixture();
        let mut source = ParquetReader::new(&file.0)
            .with_batch_size(2)
            .with_columns(vec!["id".to_owned()])
            .with_predicate(compare("id", CompareOp::Eq, ScalarValue::Int64(4)))
            .read()
            .expect("reader must open");
        let metrics = source.metrics();

        let planned = metrics.snapshot();
        assert_eq!(planned.files_considered, 1);
        assert_eq!(planned.files_opened, 1);
        assert_eq!(planned.row_groups_considered, 2);
        assert_eq!(planned.row_groups_selected, 1);
        assert_eq!(planned.row_groups_pruned(), 1);
        assert_eq!(planned.rows_selected, ROW_GROUP_SIZE as u64);
        assert!(planned.compressed_bytes_selected > 0);
        assert_eq!(planned.rows_emitted, 0);

        while source
            .next()
            .transpose()
            .expect("batch must decode")
            .is_some()
        {}
        let completed = metrics.snapshot();
        // One row group selected, its rows filtered exactly to the match.
        assert_eq!(completed.rows_emitted, 1);
        assert_eq!(completed.batches_emitted, 1);
        assert!(completed.rows_per_second().is_finite());
        assert!(completed.compressed_bytes_per_second().is_finite());
    }

    struct TestDirectory(PathBuf);

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, schema: &SchemaRef, ids: Vec<i32>, row_group_size: usize) {
        let labels = ids
            .iter()
            .map(|id| Some(format!("l{id}")))
            .collect::<Vec<_>>();
        let mut columns: Vec<ArrayRef> = vec![Arc::new(Int32Array::from(ids))];
        if schema.fields().len() > 1 {
            columns.push(Arc::new(StringArray::from(labels)));
        }
        let batch = RecordBatch::try_new(Arc::clone(schema), columns).unwrap();
        let properties = WriterProperties::builder()
            .set_max_row_group_size(row_group_size)
            .build();
        let mut writer = ArrowWriter::try_new(
            File::create(path).unwrap(),
            Arc::clone(schema),
            Some(properties),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
    }

    /// A flat directory table: two small files, one large file, and the
    /// hidden and marker files a writer leaves behind.
    fn directory_fixture() -> (TestDirectory, SchemaRef) {
        let id = NEXT_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let directory = TestDirectory(std::env::temp_dir().join(format!(
            "kaveon-storage-directory-{}-{id}",
            std::process::id()
        )));
        std::fs::create_dir_all(directory.0.join("_delta_log")).unwrap();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("label", DataType::Utf8, true),
        ]));
        write_file(&directory.0.join("b.parquet"), &schema, vec![3, 4], 1);
        write_file(&directory.0.join("a.parquet"), &schema, vec![1, 2], 1);
        write_file(
            &directory.0.join("c.PARQUET"),
            &schema,
            (5..=104).collect(),
            10,
        );
        write_file(&directory.0.join(".hidden.parquet"), &schema, vec![99], 1);
        std::fs::write(directory.0.join("_SUCCESS"), b"").unwrap();
        std::fs::write(directory.0.join("_delta_log").join("0.json"), b"{}").unwrap();
        std::fs::write(directory.0.join("empty-marker"), b"").unwrap();
        (directory, schema)
    }

    /// A Hive layout on disk: `dt=<date>/region=<text>/` with a NULL date
    /// partition and a value Hive-escapes; a file per partition.
    fn partitioned_fixture() -> (TestDirectory, SchemaRef) {
        let id = uuid_like();
        let directory = TestDirectory(
            std::env::temp_dir().join(format!("kaveon-storage-hive-{}-{id}", std::process::id())),
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("label", DataType::Utf8, true),
        ]));
        for (relative, ids) in [
            ("dt=2026-09-01/region=eu", vec![1, 2]),
            ("dt=2026-09-01/region=us", vec![3]),
            ("dt=2026-09-02/region=eu", vec![4, 5, 6]),
            ("dt=__HIVE_DEFAULT_PARTITION__/region=eu", vec![7]),
            ("dt=2026-09-02/region=latin%20am", vec![8]),
        ] {
            let partition = directory.0.join(relative);
            std::fs::create_dir_all(&partition).unwrap();
            write_file(&partition.join("part-0.parquet"), &schema, ids, 1);
        }
        std::fs::write(directory.0.join("_SUCCESS"), b"").unwrap();
        (directory, schema)
    }

    fn uuid_like() -> String {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string()
    }

    /// Every row as `(id, dt, region)` text, sorted by `id`.
    fn partitioned_rows(
        iterator: ParquetBatchIterator,
    ) -> Vec<(i32, Option<String>, Option<String>)> {
        use arrow::array::{Array, AsArray};
        let schema = Arc::clone(iterator.schema());
        let mut rows = Vec::new();
        for batch in iterator {
            let batch = batch.unwrap();
            assert_eq!(batch.schema(), schema);
            let id = batch
                .column_by_name("id")
                .unwrap()
                .as_primitive::<arrow::datatypes::Int32Type>();
            let dt =
                arrow::compute::cast(batch.column_by_name("dt").unwrap(), &DataType::Utf8).unwrap();
            let dt = dt.as_string::<i32>();
            let region =
                arrow::compute::cast(batch.column_by_name("region").unwrap(), &DataType::Utf8)
                    .unwrap();
            let region = region.as_string::<i32>();
            for row in 0..batch.num_rows() {
                rows.push((
                    id.value(row),
                    dt.is_valid(row).then(|| dt.value(row).to_owned()),
                    region.is_valid(row).then(|| region.value(row).to_owned()),
                ));
            }
        }
        rows.sort();
        rows
    }

    fn ids(iterator: ParquetBatchIterator) -> Vec<i32> {
        let mut ids = Vec::new();
        for batch in iterator {
            let batch = batch.unwrap();
            let column = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap();
            ids.extend(column.values().iter().copied());
        }
        ids.sort_unstable();
        ids
    }

    #[test]
    fn late_runtime_filter_prunes_unopened_directory_row_groups() {
        let (directory, _) = directory_fixture();
        let mut source = ParquetReader::new(&directory.0)
            .with_batch_size(1)
            .read()
            .unwrap();
        let metrics = source.metrics();
        assert_eq!(source.next().unwrap().unwrap().num_rows(), 1);
        assert!(
            source
                .apply_runtime_filter("id", &[ScalarValue::Int64(2), ScalarValue::Int64(104)])
                .unwrap()
        );
        assert_eq!(ids(source), vec![2, 104]);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.runtime_filters_applied, 1);
        assert_eq!(snapshot.runtime_filter_values, 2);
        assert_eq!(snapshot.row_groups_considered, 14);
        assert_eq!(snapshot.row_groups_selected, 3);
        assert_eq!(snapshot.rows_emitted, 3);
    }

    #[test]
    fn late_runtime_filter_preserves_partitioned_directory_scan_results() {
        let (directory, _) = directory_fixture();
        let mut matches = Vec::new();
        for index in 0..2 {
            let mut source = ParquetReader::new(&directory.0)
                .with_batch_size(1)
                .with_partition(ScanPartition::new(index, 2).unwrap())
                .read()
                .unwrap();
            let first = source.next().unwrap().unwrap();
            let first = first
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap()
                .value(0);
            assert!(![2, 4, 104].contains(&first));
            assert!(
                source
                    .apply_runtime_filter(
                        "id",
                        &[
                            ScalarValue::Int64(2),
                            ScalarValue::Int64(4),
                            ScalarValue::Int64(104)
                        ]
                    )
                    .unwrap()
            );
            matches.extend(ids(source));
        }
        matches.sort_unstable();
        assert_eq!(matches, vec![2, 4, 104]);
    }

    #[test]
    fn a_directory_is_a_table_read_once_across_partitions() {
        let (directory, schema) = directory_fixture();
        let metadata = ParquetReader::new(&directory.0).metadata().unwrap();
        assert_eq!(metadata.row_count, 104);
        assert_eq!(metadata.row_group_count, 14);
        assert_eq!(metadata.schema, schema);

        let mut seen = Vec::new();
        let mut considered = 0;
        for index in 0..2 {
            let metrics = ScanMetrics::default();
            let iterator = ParquetReader::new(&directory.0)
                .with_columns(vec!["label".into(), "id".into()])
                .with_partition(ScanPartition::new(index, 2).unwrap())
                .with_metrics(metrics.clone())
                .read()
                .unwrap();
            assert_eq!(iterator.schema().field(0).name(), "label");
            for batch in iterator {
                let batch = batch.unwrap();
                assert_eq!(batch.schema().field(1).name(), "id");
                let column = batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .unwrap();
                seen.extend(column.values().iter().copied());
            }
            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.files_opened, snapshot.files_considered);
            considered += snapshot.files_considered;
        }
        seen.sort_unstable();
        assert_eq!(seen, (1..=104).collect::<Vec<_>>());
        // The large file is split by row group between the two partitions,
        // the two small files are read whole by one each.
        assert_eq!(considered, 4);

        let metrics = ScanMetrics::default();
        let pruned = ParquetReader::new(&directory.0)
            .with_predicate(compare("id", CompareOp::Ge, ScalarValue::Int64(100)))
            .with_metrics(metrics.clone())
            .read()
            .unwrap();
        assert_eq!(ids(pruned), [100, 101, 102, 103, 104]);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.files_considered, 3);
        assert_eq!(snapshot.row_groups_considered, 14);
        assert_eq!(snapshot.row_groups_selected, 1);
    }

    #[test]
    fn a_directory_file_with_another_schema_is_named() {
        let (directory, _) = directory_fixture();
        let narrow = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
        write_file(&directory.0.join("d.parquet"), &narrow, vec![7], 1);
        let failure = ParquetReader::new(&directory.0)
            .metadata()
            .expect_err("a second schema is an error")
            .to_string();
        assert!(failure.contains("d.parquet"), "{failure}");
        assert!(failure.contains("a.parquet"), "{failure}");
        let failure = ParquetReader::new(&directory.0)
            .read()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .expect_err("a second schema is an error when read")
            .to_string();
        assert!(failure.contains("d.parquet"), "{failure}");

        std::fs::write(directory.0.join("notes.txt"), b"x").unwrap();
        let failure = ParquetReader::new(&directory.0)
            .read()
            .err()
            .expect("a foreign file is an error")
            .to_string();
        assert!(failure.contains("notes.txt"), "{failure}");

        // A file beside the partition directories breaks the layout: it is
        // named together with the first partitioned file.
        let (directory, schema) = partitioned_fixture();
        write_file(&directory.0.join("stray.parquet"), &schema, vec![9], 1);
        let failure = ParquetReader::new(&directory.0)
            .metadata()
            .expect_err("a mixed layout is an error")
            .to_string();
        assert!(
            failure.contains("stray.parquet") && failure.contains("dt=2026-09-01/region=eu"),
            "{failure}"
        );
    }

    #[test]
    fn a_local_partitioned_directory_reads_its_keys_and_prunes_files() {
        let (directory, _) = partitioned_fixture();
        let metadata = ParquetReader::new(&directory.0).metadata().unwrap();
        assert_eq!(metadata.row_count, 8);
        assert_eq!(
            metadata
                .schema
                .fields()
                .iter()
                .map(|field| (field.name().as_str(), field.data_type().clone()))
                .collect::<Vec<_>>(),
            [
                ("id", DataType::Int32),
                ("label", DataType::Utf8),
                ("dt", DataType::Date32),
                (
                    "region",
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
                ),
            ]
        );
        let eu = || Some("eu".to_owned());
        let day1 = || Some("2026-09-01".to_owned());
        let day2 = || Some("2026-09-02".to_owned());
        let metrics = ScanMetrics::default();
        let all = ParquetReader::new(&directory.0)
            .with_metrics(metrics.clone())
            .read()
            .unwrap();
        assert_eq!(
            partitioned_rows(all),
            [
                (1, day1(), eu()),
                (2, day1(), eu()),
                (3, day1(), Some("us".into())),
                (4, day2(), eu()),
                (5, day2(), eu()),
                (6, day2(), eu()),
                (7, None, eu()),
                (8, day2(), Some("latin am".into())),
            ]
        );
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.files_considered, 5);
        assert_eq!(snapshot.files_opened, 5);
        assert_eq!(snapshot.files_pruned_by_partition, 0);

        // A projection in the caller's order, keys and file columns mixed.
        let projected = ParquetReader::new(&directory.0)
            .with_columns(vec!["region".into(), "id".into(), "dt".into()])
            .read()
            .unwrap();
        assert_eq!(
            projected
                .schema()
                .fields()
                .iter()
                .map(|field| field.name().as_str())
                .collect::<Vec<_>>(),
            ["region", "id", "dt"]
        );
        assert_eq!(partitioned_rows(projected).len(), 8);

        // Keys alone still count every row.
        let keys_only = ParquetReader::new(&directory.0)
            .with_columns(vec!["region".into()])
            .read()
            .unwrap();
        assert_eq!(keys_only.schema().fields().len(), 1);
        let rows: usize = keys_only.map(|batch| batch.unwrap().num_rows()).sum();
        assert_eq!(rows, 8);

        // Pruning on the keys before any file is opened; the residual
        // prunes row groups inside the kept files.
        let metrics = ScanMetrics::default();
        let pruned = ParquetReader::new(&directory.0)
            .with_predicate(StoragePredicate::And(vec![
                StoragePredicate::In {
                    column: "dt".into(),
                    values: vec![ScalarValue::Utf8("2026-09-02".into())],
                },
                compare("id", CompareOp::Ge, ScalarValue::Int64(6)),
            ]))
            .with_metrics(metrics.clone())
            .read()
            .unwrap();
        assert_eq!(ids(pruned), [6, 8]);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.files_pruned_by_partition, 3);
        assert_eq!(snapshot.files_considered, 2);
        assert_eq!(snapshot.files_opened, 2);
        assert_eq!(snapshot.row_groups_considered, 4);
        assert_eq!(snapshot.row_groups_selected, 2);

        // IS NULL keeps the NULL partition alone.
        let metrics = ScanMetrics::default();
        let nulls = ParquetReader::new(&directory.0)
            .with_predicate(StoragePredicate::IsNull {
                column: "dt".into(),
            })
            .with_metrics(metrics.clone())
            .read()
            .unwrap();
        assert_eq!(ids(nulls), [7]);
        assert_eq!(metrics.snapshot().files_pruned_by_partition, 4);

        // Two scan partitions share the kept files and sum the pruned.
        let mut seen = Vec::new();
        let mut pruned_total = 0;
        for index in 0..2 {
            let metrics = ScanMetrics::default();
            let part = ParquetReader::new(&directory.0)
                .with_predicate(compare(
                    "region",
                    CompareOp::Eq,
                    ScalarValue::Utf8("eu".into()),
                ))
                .with_partition(ScanPartition::new(index, 2).unwrap())
                .with_metrics(metrics.clone())
                .read()
                .unwrap();
            seen.extend(ids(part));
            pruned_total += metrics.snapshot().files_pruned_by_partition;
        }
        seen.sort_unstable();
        assert_eq!(seen, [1, 2, 4, 5, 6, 7]);
        assert_eq!(pruned_total, 2);

        // Everything pruned: no file opened, the schema still served.
        let metrics = ScanMetrics::default();
        let none = ParquetReader::new(&directory.0)
            .with_predicate(compare(
                "dt",
                CompareOp::Lt,
                ScalarValue::Utf8("2020-01-01".into()),
            ))
            .with_metrics(metrics.clone())
            .read()
            .unwrap();
        assert_eq!(none.schema().fields().len(), 4);
        assert!(ids(none).is_empty());
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.files_pruned_by_partition, 5);
        assert_eq!(snapshot.files_opened, 0);

        // The catalog's declared type is what the scan produces, and a
        // value that does not read as it names the file.
        let declared = ParquetReader::new(&directory.0)
            .with_catalog_schema(Arc::new(Schema::new(vec![Field::new(
                "dt",
                DataType::Utf8,
                true,
            )])))
            .with_columns(vec!["id".into(), "dt".into(), "region".into()])
            .with_predicate(compare(
                "dt",
                CompareOp::Gt,
                ScalarValue::Utf8("2026-09-01".into()),
            ))
            .read()
            .unwrap();
        assert_eq!(
            declared.schema().field(1).data_type(),
            &DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
        );
        assert_eq!(partitioned_rows(declared).len(), 4);
        let failure = ParquetReader::new(&directory.0)
            .with_catalog_schema(Arc::new(Schema::new(vec![Field::new(
                "region",
                DataType::Int64,
                true,
            )])))
            .read()
            .err()
            .expect("text under a bigint declaration is an error")
            .to_string();
        assert!(
            failure.contains("region") && failure.contains("bigint") && failure.contains("'eu'"),
            "{failure}"
        );
    }
}
