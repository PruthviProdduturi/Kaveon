use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

#[cfg(test)]
use ahash::AHashSet;
use arrow::array::{ArrayRef, Float32Array, Float64Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use kaveon_core::{
    AggregateFunction, AggregateMode, BatchOperator, BatchSource, CatalogManager, CompareOp,
    DataFormat, ExchangeId, ExecutableFragment, Expr, FragmentNode, FragmentNodeId,
    FragmentOperator, KaveonError, Partitioning, QueryMemoryPool, Result, ScalarValue, ScanFile,
    ScanListing, SplitDescriptor, StoragePredicate,
};
use kaveon_exec::aggregate::{
    AggExpr, AggFunc, AggregateState, FinalAggregateValue, GroupedAggregateState, HashAggregate,
    finalize_grouped_aggregate_states, grouped_aggregate_key_types,
};
#[cfg(test)]
use kaveon_exec::aggregate::{
    grouped_aggregate_states_to_batch, grouped_aggregate_states_to_typed_batch,
};
use kaveon_exec::distinct::DistinctOperator;
use kaveon_exec::exchange::{HashPartitionMetrics, HashPartitioner};
use kaveon_exec::filter::FilterOperator;
use kaveon_exec::incremental_aggregate::{IncrementalAggregateMerger, MergedGroups};
use kaveon_exec::join::JoinType;
use kaveon_exec::limit::LimitOperator;
use kaveon_exec::local_parallel::Sources;
use kaveon_exec::offset::OffsetOperator;
use kaveon_exec::project::ProjectOperator;
use kaveon_exec::scan::ScanOperator;
use kaveon_exec::setop::{SetOpMode, SetOpOperator};
use kaveon_exec::sort::SortExpr;
use kaveon_exec::union::UnionOperator;
use kaveon_exec::window::WindowOperator;
use kaveon_storage::{
    AdlsParquetReader, AssignedFile, AssignedFiles, DeltaTableReader, ObjectDeltaReader,
    ObjectDirectoryReader, ObjectParquetReader, ParquetReader, ScanMetrics, ScanPartition,
};

pub struct ExchangeBatches {
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
}

pub trait ExchangeInputProvider {
    fn read(&self, exchange_id: &ExchangeId) -> Result<ExchangeBatches>;

    /// Opens an exchange as a batch stream. Network-backed providers override
    /// this to decode disk-spooled producer payloads one at a time; the default
    /// preserves the in-memory test/embedded provider contract.
    fn open(&self, exchange_id: &ExchangeId) -> Result<Box<dyn BatchOperator>> {
        let input = self.read(exchange_id)?;
        Ok(Box::new(BatchInput::new(input.schema, input.batches)))
    }

    /// Opens an exchange as sources that can each be read on a thread of
    /// their own — one per producer payload — for an operator whose
    /// threads take every batch. None when the provider cannot hand its
    /// input across threads, and the operator reads `open` here.
    fn open_each(&self, exchange_id: &ExchangeId) -> Result<Option<Sources>> {
        let _ = exchange_id;
        Ok(None)
    }
}

pub struct FragmentExecution {
    pub result_schema: SchemaRef,
    pub result_batches: Vec<RecordBatch>,
    /// Reservations held for batches retained in `result_batches`. Keeping
    /// these beside the batches accounts their memory for the lifetime of the
    /// fragment result, including after the root operator has advanced.
    pub(crate) _result_memory: Vec<kaveon_core::MemoryReservation>,
    pub exchange_outputs: BTreeMap<ExchangeId, ExchangeOutputBatches>,
    pub scan_metrics: Vec<kaveon_storage::ScanMetrics>,
    pub scan_metrics_complete: bool,
    pub hash_partition_metrics: HashPartitionMetrics,
}

pub struct ExchangeOutputBatches {
    pub schema: SchemaRef,
    pub partitions: Vec<Vec<RecordBatch>>,
}

pub fn execute_fragment(
    fragment: &ExecutableFragment,
    catalog: &CatalogManager,
    exchanges: &dyn ExchangeInputProvider,
    scan_partition: ScanPartition,
) -> Result<FragmentExecution> {
    execute_fragment_with_memory(fragment, catalog, exchanges, scan_partition, None)
}

pub fn execute_fragment_with_memory(
    fragment: &ExecutableFragment,
    catalog: &CatalogManager,
    exchanges: &dyn ExchangeInputProvider,
    scan_partition: ScanPartition,
    memory: Option<&QueryMemoryPool>,
) -> Result<FragmentExecution> {
    // Exchange output collected in memory: the local and test path. The
    // worker task streams it instead (execute_fragment_streaming).
    let mut partitions: Vec<Vec<RecordBatch>> = Vec::new();
    let mut sink = |partition: usize, batch: &RecordBatch| {
        if partitions.len() <= partition {
            partitions.resize_with(partition + 1, Vec::new);
        }
        partitions[partition].push(batch.clone());
        Ok(())
    };
    let mut execution = execute_fragment_streaming(
        fragment,
        catalog,
        exchanges,
        scan_partition,
        memory,
        &mut sink,
    )?;
    for output in execution.exchange_outputs.values_mut() {
        let count = output.partitions.len();
        let mut collected = std::mem::take(&mut partitions);
        collected.resize_with(count, Vec::new);
        output.partitions = collected;
    }
    Ok(execution)
}

/// Where a streamed exchange output goes: one call per (output partition,
/// batch), in production order, from the executing thread.
pub type ExchangeSink<'a> = dyn FnMut(usize, &RecordBatch) -> Result<()> + 'a;

/// Where a root fragment's result goes when it is streamed: `open` once
/// with the schema before any batch — also for a result with no rows —
/// then `write` per batch in production order, from the executing thread.
pub trait RootSink {
    fn open(&mut self, schema: &SchemaRef) -> Result<()>;
    fn write(&mut self, batch: &RecordBatch) -> Result<()>;
}

/// Execute a fragment whose root is an exchange output, handing each
/// partitioned batch to `sink` as it is produced instead of holding the
/// task's whole output — a partial aggregate's output can be as large as
/// its input. The returned execution carries the output's schema and
/// partition count with empty partitions; a fragment whose root is not an
/// exchange output returns its result batches as before.
pub fn execute_fragment_streaming(
    fragment: &ExecutableFragment,
    catalog: &CatalogManager,
    exchanges: &dyn ExchangeInputProvider,
    scan_partition: ScanPartition,
    memory: Option<&QueryMemoryPool>,
    sink: &mut ExchangeSink<'_>,
) -> Result<FragmentExecution> {
    execute_fragment_streaming_root(
        fragment,
        catalog,
        exchanges,
        scan_partition,
        memory,
        sink,
        None,
    )
}

/// `execute_fragment_streaming`, with a root fragment's result handed to
/// `root` batch by batch as it is produced when one is given: the returned
/// execution then carries the result schema with no batches. A root sink
/// is never consulted for a fragment whose root is an exchange output.
pub fn execute_fragment_streaming_root(
    fragment: &ExecutableFragment,
    catalog: &CatalogManager,
    exchanges: &dyn ExchangeInputProvider,
    scan_partition: ScanPartition,
    memory: Option<&QueryMemoryPool>,
    sink: &mut ExchangeSink<'_>,
    root_sink: Option<&mut dyn RootSink>,
) -> Result<FragmentExecution> {
    fragment.validate()?;
    let nodes = fragment
        .nodes
        .iter()
        .map(|node| (node.id, node))
        .collect::<HashMap<_, _>>();
    let root = nodes[&fragment.root];
    let scan_count = fragment
        .nodes
        .iter()
        .filter(|node| matches!(node.operator, FragmentOperator::Scan(_)))
        .count();
    let mut scan_metrics = Vec::new();
    if let FragmentOperator::ExchangeOutput(output) = &root.operator {
        let mut operator = compile_node(
            root.inputs[0],
            &nodes,
            catalog,
            exchanges,
            scan_partition,
            memory,
            &mut scan_metrics,
        )?;
        let schema = Arc::clone(operator.schema());
        let (partition_count, hash_partition_metrics) =
            stream_partitions(&mut *operator, &schema, &output.partitioning, sink)?;
        let scan_metrics_complete = has_complete_scan_metrics(scan_count, scan_metrics.len());
        return Ok(FragmentExecution {
            result_schema: Arc::clone(&schema),
            result_batches: Vec::new(),
            _result_memory: Vec::new(),
            exchange_outputs: BTreeMap::from([(
                output.exchange_id.clone(),
                ExchangeOutputBatches {
                    schema,
                    partitions: vec![Vec::new(); partition_count],
                },
            )]),
            scan_metrics,
            scan_metrics_complete,
            hash_partition_metrics,
        });
    }
    let mut operator = compile_node(
        fragment.root,
        &nodes,
        catalog,
        exchanges,
        scan_partition,
        memory,
        &mut scan_metrics,
    )?;
    let result_schema = Arc::clone(operator.schema());
    let scan_metrics_complete = has_complete_scan_metrics(scan_count, scan_metrics.len());
    let (result_batches, result_memory) = match root_sink {
        Some(root_sink) => {
            root_sink.open(&result_schema)?;
            while let Some(batch) = operator.next_batch()? {
                root_sink.write(&batch)?;
            }
            (Vec::new(), Vec::new())
        }
        None => {
            let (mut batches, reservations) = collect(&mut *operator, memory)?;
            // Preserve the result schema even when this fragment's scan
            // partition produced no rows. Distributed callers need a typed
            // empty batch to combine empty worker partitions without losing
            // projected/window columns.
            if batches.is_empty() {
                batches.push(RecordBatch::new_empty(Arc::clone(&result_schema)));
            }
            (batches, reservations)
        }
    };
    Ok(FragmentExecution {
        result_schema,
        result_batches,
        _result_memory: result_memory,
        exchange_outputs: BTreeMap::new(),
        scan_metrics,
        scan_metrics_complete,
        hash_partition_metrics: HashPartitionMetrics::default(),
    })
}

/// How a task reads a directory table whose listing the fragment carries:
/// at the coordinator's assignment for this partition, or — a listing too
/// large to travel — at its own listing, held to the coordinator's digest.
enum DirectoryRead {
    Assigned(Arc<AssignedFiles>),
    Verified(Arc<kaveon_storage::DirectoryListing>),
}

/// A task-local source assembled from the coordinator's pinned split list.
/// Each split is a concrete Parquet object (and may carry one or more row
/// groups), so the worker never lists the table directory after planning.
struct AssignedParquetSource {
    schema: SchemaRef,
    serial_readers: Option<Vec<Box<dyn BatchSource + Send>>>,
    serial_next_reader: usize,
    receivers: Vec<mpsc::Receiver<Result<(usize, AssignedReadEvent)>>>,
    next_reader: usize,
    split_count: usize,
    held: Option<kaveon_core::MemoryReservation>,
    workers: Vec<JoinHandle<()>>,
    reader_call_metrics: Option<ScanMetrics>,
    cancellation_pool: Option<QueryMemoryPool>,
}

/// Read independent source partitions concurrently, but expose their batches
/// in partition order. Each worker has a one-batch channel, and a
/// query memory reservation is held until the consumer advances. This follows
/// the `BatchSource` consume-before-next contract: a caller retaining a batch
/// across the next pull must reserve that retained result separately. The
/// channel and reservation together bound read-ahead by `parallelism` decoded
/// batches.
pub(crate) fn bounded_ordered_sources(
    readers: Vec<Box<dyn BatchSource + Send>>,
    parallelism: usize,
    memory: &QueryMemoryPool,
    thread_name: &'static str,
    reader_call_metrics: Option<ScanMetrics>,
) -> Result<Box<dyn BatchSource>> {
    let Some(first) = readers.first() else {
        return Err(exec_err(
            "parallel local source requires at least one reader",
        ));
    };
    let schema = first.schema().clone();
    if readers.iter().any(|reader| reader.schema() != &schema) {
        return Err(exec_err(
            "parallel local source partitions have different schemas",
        ));
    }
    let split_count = readers.len();
    let parallelism = parallelism.max(1).min(split_count);
    if parallelism == 1 {
        return Ok(Box::new(AssignedParquetSource {
            schema,
            serial_readers: Some(readers),
            serial_next_reader: 0,
            receivers: Vec::new(),
            next_reader: 0,
            split_count,
            held: None,
            workers: Vec::new(),
            reader_call_metrics,
            cancellation_pool: Some(memory.clone()),
        }));
    }
    let cancellation_pool = memory.clone();
    let memory = memory.operator("local-source-read-ahead")?;
    let mut worker_readers = (0..parallelism).map(|_| Vec::new()).collect::<Vec<_>>();
    for (index, reader) in readers.into_iter().enumerate() {
        worker_readers[index % parallelism].push((index, reader));
    }
    let mut receivers = Vec::with_capacity(parallelism);
    let mut workers = Vec::with_capacity(parallelism);
    for assigned in worker_readers {
        let (sender, receiver) = mpsc::sync_channel::<Result<(usize, AssignedReadEvent)>>(1);
        let memory = memory.clone();
        let reader_call_metrics = reader_call_metrics.clone();
        let worker = thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                for (index, mut reader) in assigned {
                    loop {
                        if let Err(error) = memory.check_cancelled() {
                            let _ = sender.send(Err(error));
                            return;
                        }
                        let activity = reader_call_metrics
                            .as_ref()
                            .map(ScanMetrics::reader_call_started);
                        let next = reader.next_batch();
                        drop(activity);
                        // A source call can block while cancellation is raised.
                        // Recheck before reserving or publishing its completed
                        // batch so a canceled query cannot leak one more batch
                        // into the downstream operator.
                        if let Err(error) = memory.check_cancelled() {
                            let _ = sender.send(Err(error));
                            return;
                        }
                        match next {
                            Ok(Some(batch)) => {
                                let reservation =
                                    match memory.reserve(batch.get_array_memory_size() as u64) {
                                        Ok(reservation) => Some(reservation),
                                        Err(error) => {
                                            let _ = sender.send(Err(error));
                                            return;
                                        }
                                    };
                                if sender
                                    .send(Ok((index, AssignedReadEvent::Batch(batch, reservation))))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                let _ = sender.send(Err(error));
                                return;
                            }
                        }
                    }
                    if sender.send(Ok((index, AssignedReadEvent::End))).is_err() {
                        return;
                    }
                }
            });
        match worker {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                drop(receiver);
                drop(receivers);
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                return Err(error.into());
            }
        }
        receivers.push(receiver);
    }
    Ok(Box::new(AssignedParquetSource {
        schema,
        serial_readers: None,
        serial_next_reader: 0,
        receivers,
        next_reader: 0,
        split_count,
        held: None,
        workers,
        reader_call_metrics,
        cancellation_pool: Some(cancellation_pool),
    }))
}

/// Measure actual `next_batch` overlap for a serial reader path so scan
/// telemetry distinguishes observed concurrency 1 from an unmeasured scan
/// (`0`). This wrapper also covers object-store Delta scans; it measures calls
/// made by the source rather than inferring concurrency from settings.
pub(crate) fn observe_reader_calls(
    source: Box<dyn BatchSource>,
    metrics: ScanMetrics,
) -> Box<dyn BatchSource> {
    Box::new(ObservedReaderSource { source, metrics })
}

struct ObservedReaderSource {
    source: Box<dyn BatchSource>,
    metrics: ScanMetrics,
}

impl BatchSource for ObservedReaderSource {
    fn schema(&self) -> &SchemaRef {
        self.source.schema()
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        let _active_call = self.metrics.reader_call_started();
        self.source.next_batch()
    }
}

enum AssignedReadEvent {
    Batch(RecordBatch, Option<kaveon_core::MemoryReservation>),
    End,
}

fn next_batch_with_cancellation(
    reader: &mut dyn BatchSource,
    check_cancelled: impl FnOnce() -> Result<()>,
) -> Result<Option<RecordBatch>> {
    let next = reader.next_batch();
    check_cancelled()?;
    next
}

impl kaveon_core::BatchSource for AssignedParquetSource {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        if let Some(readers) = &mut self.serial_readers {
            loop {
                let Some(reader) = readers.get_mut(self.serial_next_reader) else {
                    return Ok(None);
                };
                let activity = self
                    .reader_call_metrics
                    .as_ref()
                    .map(ScanMetrics::reader_call_started);
                let next = next_batch_with_cancellation(reader.as_mut(), || {
                    match &self.cancellation_pool {
                        Some(pool) => pool.check_cancelled(),
                        None => Ok(()),
                    }
                });
                drop(activity);
                if let Some(batch) = next? {
                    return Ok(Some(batch));
                }
                self.serial_next_reader += 1;
            }
        }
        // The previous batch has left the source and has been handed to its
        // consumer. Release the source's read-ahead reservation now.
        self.held = None;
        loop {
            if let Some(pool) = &self.cancellation_pool {
                pool.check_cancelled()?;
            }
            if self.next_reader >= self.split_count {
                return Ok(None);
            }
            let receiver = &self.receivers[self.next_reader % self.receivers.len()];
            let event = receiver.recv().map_err(|_| {
                exec_err("assigned Parquet reader stopped before completing its split")
            })??;
            // A worker can finish and enqueue a batch just before cancellation.
            // Do not expose that already queued batch to the consumer.
            if let Some(pool) = &self.cancellation_pool {
                pool.check_cancelled()?;
            }
            match event {
                (index, AssignedReadEvent::Batch(batch, reservation))
                    if index == self.next_reader =>
                {
                    self.held = reservation;
                    return Ok(Some(batch));
                }
                (index, AssignedReadEvent::End) if index == self.next_reader => {
                    self.next_reader += 1;
                }
                (index, _) => {
                    return Err(exec_err(format!(
                        "assigned Parquet reader returned split {index} while split {} was expected",
                        self.next_reader
                    )));
                }
            }
        }
    }
}

impl Drop for AssignedParquetSource {
    fn drop(&mut self) {
        // Closing every bounded receiver unblocks workers that are backpressured
        // while sending batches for a later split, after which they join cleanly.
        self.receivers.clear();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn assigned_local_parquet_source(
    scan: &kaveon_core::ScanSpec,
    splits: &[SplitDescriptor],
    metrics: &ScanMetrics,
    parallelism: usize,
    memory: Option<&QueryMemoryPool>,
) -> Result<Option<Box<dyn kaveon_core::BatchSource>>> {
    if splits.is_empty()
        || splits
            .iter()
            .any(|split| !split.source_uri.starts_with("file://"))
    {
        return Ok(None);
    }
    let mut readers: Vec<Box<dyn BatchSource + Send>> = Vec::with_capacity(splits.len());
    let mut schema = None;
    for split in splits {
        let mut reader =
            ParquetReader::new(local_path(&split.source_uri)?).with_metrics(metrics.clone());
        if let Some(batch_size_rows) = scan.batch_size_rows {
            reader = reader.with_batch_size(batch_size_rows);
        }
        if !scan.projection.is_empty() {
            reader = reader.with_columns(scan.projection.clone());
        }
        if let Some(predicate) = &scan.predicate {
            reader = reader.with_predicate(predicate.clone());
        }
        if let Some(row_group) = split
            .properties
            .get("row_group_index")
            .map(|value| value.parse::<usize>())
            .transpose()
            .map_err(|error| exec_err(format!("invalid assigned row group: {error}")))?
        {
            reader = reader.with_row_groups(vec![row_group]);
        }
        let source = reader.read()?;
        if let Some(expected) = &schema {
            if expected != source.schema() {
                return Err(exec_err(format!(
                    "assigned split '{}' has a schema different from the first split",
                    split.source_uri
                )));
            }
        } else {
            schema = Some(source.schema().clone());
        }
        readers.push(Box::new(source));
    }
    let Some(schema) = schema else {
        return Ok(None);
    };
    let split_count = readers.len();
    let parallelism = parallelism.max(1).min(readers.len());
    let cancellation_pool = memory.cloned();
    if parallelism == 1 {
        return Ok(Some(Box::new(AssignedParquetSource {
            schema,
            serial_readers: Some(readers),
            serial_next_reader: 0,
            receivers: Vec::new(),
            next_reader: 0,
            split_count,
            held: None,
            workers: Vec::new(),
            reader_call_metrics: None,
            cancellation_pool,
        })));
    }
    let memory = memory
        .map(|pool| pool.operator("assigned-parquet-read-ahead"))
        .transpose()?;
    let mut worker_readers = (0..parallelism).map(|_| Vec::new()).collect::<Vec<_>>();
    for (index, reader) in readers.into_iter().enumerate() {
        worker_readers[index % parallelism].push((index, reader));
    }
    let mut receivers = Vec::with_capacity(parallelism);
    let mut workers = Vec::with_capacity(parallelism);
    for assigned in worker_readers {
        let (sender, receiver) = mpsc::sync_channel::<Result<(usize, AssignedReadEvent)>>(1);
        let memory = memory.clone();
        let worker = thread::Builder::new()
            .name("kaveon-parquet-split-reader".into())
            .spawn(move || {
                for (index, mut reader) in assigned {
                    loop {
                        if let Some(memory) = &memory
                            && let Err(error) = memory.check_cancelled()
                        {
                            let _ = sender.send(Err(error));
                            return;
                        }
                        let next =
                            next_batch_with_cancellation(reader.as_mut(), || match &memory {
                                Some(memory) => memory.check_cancelled(),
                                None => Ok(()),
                            });
                        match next {
                            Ok(Some(batch)) => {
                                let reservation = match &memory {
                                    Some(memory) => {
                                        match memory.reserve(batch.get_array_memory_size() as u64) {
                                            Ok(reservation) => Some(reservation),
                                            Err(error) => {
                                                let _ = sender.send(Err(error));
                                                return;
                                            }
                                        }
                                    }
                                    None => None,
                                };
                                if sender
                                    .send(Ok((index, AssignedReadEvent::Batch(batch, reservation))))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                let _ = sender.send(Err(error));
                                return;
                            }
                        }
                    }
                    if sender.send(Ok((index, AssignedReadEvent::End))).is_err() {
                        return;
                    }
                }
            });
        match worker {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                drop(receiver);
                drop(receivers);
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                return Err(error.into());
            }
        }
        receivers.push(receiver);
    }
    Ok(Some(Box::new(AssignedParquetSource {
        schema,
        serial_readers: None,
        serial_next_reader: 0,
        receivers,
        next_reader: 0,
        split_count,
        held: None,
        workers,
        reader_call_metrics: None,
        cancellation_pool,
    })))
}

/// The task's share of a count the coordinator made for the whole scan:
/// dealt round-robin over the partitions, so the tasks sum to it.
fn partition_share(total: u64, partition: ScanPartition) -> u64 {
    let count = partition.count as u64;
    total / count + u64::from(total % count > partition.index as u64)
}

fn directory_read(
    source_uri: &str,
    listing: &ScanListing,
    partition: ScanPartition,
) -> Result<DirectoryRead> {
    let Some(assignment) = &listing.assignment else {
        return kaveon_storage::verify_listing(source_uri, &listing.source)
            .map(DirectoryRead::Verified);
    };
    if assignment.partitions.len() != partition.count {
        return Err(exec_err(format!(
            "the fragment assigns the files of '{source_uri}' to {} scan partitions but the task \
             runs as partition {} of {}",
            assignment.partitions.len(),
            partition.index,
            partition.count
        )));
    }
    let assigned = |file: &ScanFile| AssignedFile {
        path: file.path.clone(),
        size: file.size,
        partition_values: file.partition_values.clone(),
        row_groups: file.row_groups.clone(),
    };
    Ok(DirectoryRead::Assigned(Arc::new(AssignedFiles {
        partition_columns: listing.partition_columns.clone(),
        first: assigned(&assignment.first),
        files: assignment.partitions[partition.index]
            .iter()
            .map(assigned)
            .collect(),
        files_pruned_by_partition: partition_share(listing.files_pruned_by_partition, partition),
        files_skipped: partition_share(listing.files_skipped, partition),
    })))
}

/// Only change the scan representation when its sole consumer folds the
/// keys into partial states. Projections and exchange output retain their
/// declared types. Leave computed aggregate arguments on their usual path.
fn direct_grouping_keys(
    scan: FragmentNodeId,
    nodes: &HashMap<FragmentNodeId, &FragmentNode>,
) -> Vec<String> {
    // A unary filter does not change the grouping key's physical encoding.
    // Follow a filter chain and at most one projection so a grouped scan
    // can keep compact Parquet dictionary keys instead of decoding them to
    // per-row UTF-8 strings. Branching or non-unary plans stay on the general
    // path, where dictionary representation is not promised to be useful.
    let mut input = scan;
    let mut projection = None;
    let (group_by, aggregates) = loop {
        let mut consumers = nodes.values().filter(|node| node.inputs.contains(&input));
        let Some(node) = consumers.next() else {
            return Vec::new();
        };
        if consumers.next().is_some() || node.inputs.as_slice() != [input] {
            return Vec::new();
        }
        match &node.operator {
            FragmentOperator::Filter { .. } if projection.is_none() => input = node.id,
            FragmentOperator::Project { expressions } if projection.is_none() => {
                projection = Some(expressions);
                input = node.id;
            }
            FragmentOperator::Aggregate {
                mode: AggregateMode::Partial,
                group_by,
                aggregates,
            } => break (group_by, aggregates),
            _ => return Vec::new(),
        }
    };
    let mut keys: Vec<String> = group_by
        .iter()
        .filter_map(|key| {
            let Expr::Column(name) = &key.expression else {
                return None;
            };
            aggregates
                .iter()
                .all(|agg| match &agg.argument {
                    None | Some(Expr::Star) => true,
                    Some(Expr::Column(column)) => {
                        column.rsplit('.').next() != name.rsplit('.').next()
                    }
                    _ => false,
                })
                .then(|| name.clone())
        })
        .collect();

    if let Some(expressions) = projection {
        // Computed aggregate arguments introduce a projection even when
        // the grouping key passes through unchanged. Keep the dictionary
        // only if this is the sole use of the source column. Other scalar
        // expressions may depend on the ordinary decoded representation.
        if aggregates
            .iter()
            .any(|agg| agg.array_agg_filter.is_some() || agg.array_agg_order_by.is_some())
        {
            return Vec::new();
        }
        let mut other_inputs = std::collections::HashSet::new();
        let mut direct = std::collections::HashMap::new();
        for named in expressions {
            let mut expr = &named.expression;
            while let Expr::Alias { expr: inner, .. } = expr {
                expr = inner;
            }
            if let Expr::Column(source) = expr
                && *source == named.name
                && keys.contains(source)
            {
                *direct.entry(source.as_str()).or_insert(0usize) += 1;
            } else {
                kaveon_optim::rules::collect_columns(expr, &mut other_inputs);
            }
        }
        keys.retain(|key| {
            direct.get(key.as_str()) == Some(&1)
                && !other_inputs
                    .iter()
                    .any(|column| column.rsplit('.').next() == key.rsplit('.').next())
        });
        return keys;
    }

    // A compact Parquet dictionary can also make a simple text equality
    // predicate cheaper to decode and evaluate. The reader verifies the
    // physical dictionary encoding for every row group before changing the
    // Arrow representation; if any group does not qualify, it keeps Utf8.
    let simple_aggregate_arguments = aggregates.iter().all(|aggregate| {
        matches!(
            &aggregate.argument,
            None | Some(Expr::Star) | Some(Expr::Column(_))
        )
    });
    if simple_aggregate_arguments
        && let Some(FragmentOperator::Scan(spec)) = nodes.get(&scan).map(|node| &node.operator)
    {
        let aggregate_columns: Vec<&str> = aggregates
            .iter()
            .filter_map(|aggregate| match &aggregate.argument {
                Some(Expr::Column(column)) => Some(column.rsplit('.').next().unwrap_or(column)),
                _ => None,
            })
            .collect();
        append_text_equality_candidates(&mut keys, spec.predicate.as_ref(), &aggregate_columns);
    }
    keys
}

fn append_text_equality_candidates(
    candidates: &mut Vec<String>,
    predicate: Option<&StoragePredicate>,
    aggregate_columns: &[&str],
) {
    let Some(predicate) = predicate else {
        return;
    };
    match predicate {
        StoragePredicate::And(children) => {
            for child in children {
                append_text_equality_candidates(candidates, Some(child), aggregate_columns);
            }
        }
        StoragePredicate::Compare {
            column,
            op: CompareOp::Eq,
            value: ScalarValue::Utf8(_),
        } if !candidates.iter().any(|candidate| candidate == column)
            && !aggregate_columns.iter().any(|aggregate_column| {
                *aggregate_column == column.rsplit('.').next().unwrap_or(column)
            }) =>
        {
            candidates.push(column.clone());
        }
        _ => {}
    }
}

fn parse_delta_parallel_readers(value: Option<&str>, variable: &str) -> Result<usize> {
    const MAX_READERS: usize = 4;
    let Some(value) = value else {
        return Ok(1);
    };
    let readers = value.trim().parse::<usize>().map_err(|_| {
        KaveonError::Execution(format!(
            "{variable} must be an integer from 1 to {MAX_READERS}"
        ))
    })?;
    if !(1..=MAX_READERS).contains(&readers) {
        return Err(KaveonError::Execution(format!(
            "{variable} must be from 1 to {MAX_READERS}"
        )));
    }
    Ok(readers)
}

fn configured_delta_parallel_readers(variable: &str) -> Result<usize> {
    match std::env::var(variable) {
        Ok(value) => parse_delta_parallel_readers(Some(&value), variable),
        Err(std::env::VarError::NotPresent) => parse_delta_parallel_readers(None, variable),
        Err(_) => Err(KaveonError::Execution(format!(
            "{variable} must contain Unicode"
        ))),
    }
}

fn local_delta_parallel_readers() -> Result<usize> {
    configured_delta_parallel_readers("KAVEON_LOCAL_DELTA_PARALLEL_READERS")
}

fn object_delta_parallel_readers() -> Result<usize> {
    configured_delta_parallel_readers("KAVEON_OBJECT_DELTA_PARALLEL_READERS")
}

fn sole_fragment_consumer<'a>(
    input: FragmentNodeId,
    nodes: &HashMap<FragmentNodeId, &'a FragmentNode>,
) -> Option<&'a FragmentNode> {
    let mut consumers = nodes.values().filter(|node| node.inputs.contains(&input));
    let consumer = consumers.next()?;
    consumers.next().is_none().then_some(consumer)
}

/// Read-ahead is used only by a single exact partial aggregate or DISTINCT consumer,
/// optionally behind a unary filter chain. Worker lanes are split into
/// contiguous ranges and emitted in range order, preserving the serial file
/// and batch order. Approximate, ordered, and floating-point aggregates retain
/// the ordinary serial scan path.
fn delta_read_ahead_is_exact(
    scan: FragmentNodeId,
    nodes: &HashMap<FragmentNodeId, &FragmentNode>,
    schema: &Schema,
) -> bool {
    let mut input = scan;
    let aggregates = loop {
        let Some(node) = sole_fragment_consumer(input, nodes) else {
            return false;
        };
        if node.inputs.as_slice() != [input] {
            return false;
        }
        match &node.operator {
            // A pushed or residual filter does not reorder rows. Permit a
            // unary filter chain while keeping every intermediate node's
            // consumer unique; branching plans must retain the serial scan.
            FragmentOperator::Filter { .. } => input = node.id,
            // DISTINCT compares exact keys. The planner may project a
            // column before deduplication. Only allow direct column picks
            // with one consumer, never computed or volatile expressions.
            FragmentOperator::Distinct => return true,
            FragmentOperator::Project { expressions } => {
                return !expressions.is_empty()
                    && expressions
                        .iter()
                        .all(|e| matches!(e.expression, Expr::Column(_)))
                    && sole_fragment_consumer(node.id, nodes).is_some_and(|next| {
                        next.inputs.as_slice() == [node.id]
                            && matches!(next.operator, FragmentOperator::Distinct)
                    });
            }
            FragmentOperator::Aggregate {
                mode: AggregateMode::Partial,
                aggregates,
                ..
            } => break aggregates,
            _ => return false,
        }
    };
    if aggregates.is_empty() {
        return false;
    }
    aggregates.iter().all(|aggregate| {
        if aggregate.distinct {
            return false;
        }
        match aggregate.function {
            AggregateFunction::Count | AggregateFunction::Min | AggregateFunction::Max => true,
            AggregateFunction::Sum => {
                let Some(Expr::Column(column)) = &aggregate.argument else {
                    return false;
                };
                let column = column.rsplit('.').next().unwrap_or(column);
                schema.field_with_name(column).is_ok_and(|field| {
                    matches!(
                        field.data_type(),
                        DataType::Int8
                            | DataType::Int16
                            | DataType::Int32
                            | DataType::Int64
                            | DataType::UInt8
                            | DataType::UInt16
                            | DataType::UInt32
                            | DataType::UInt64
                    )
                })
            }
            _ => false,
        }
    })
}

fn compile_node(
    id: FragmentNodeId,
    nodes: &HashMap<FragmentNodeId, &FragmentNode>,
    catalog: &CatalogManager,
    exchanges: &dyn ExchangeInputProvider,
    scan_partition: ScanPartition,
    memory: Option<&QueryMemoryPool>,
    scan_metrics: &mut Vec<kaveon_storage::ScanMetrics>,
) -> Result<Box<dyn BatchOperator>> {
    let node = nodes[&id];
    match &node.operator {
        FragmentOperator::Scan(scan) => {
            if scan.listing.is_none()
                && !scan.assigned_splits.is_empty()
                && matches!(scan.format, DataFormat::Parquet | DataFormat::Delta)
            {
                let metrics = ScanMetrics::default();
                let parallelism = kaveon_exec::local_parallel::query_parallelism(memory)?;
                if let Some(source) = assigned_local_parquet_source(
                    scan,
                    &scan.assigned_splits,
                    &metrics,
                    parallelism,
                    memory,
                )? {
                    scan_metrics.push(metrics);
                    return Ok(Box::new(ScanOperator::new(source, None)?));
                }
            }
            let source: Box<dyn kaveon_core::BatchSource> = match scan.format {
                DataFormat::Parquet => {
                    // The catalog snapshot the task was validated against
                    // types the partition columns of a directory table the
                    // way the coordinator's planner did.
                    let catalog_schema = catalog
                        .resolve_table(&kaveon_core::TableReference::Full {
                            catalog: scan.table.catalog.clone(),
                            schema: scan.table.schema.clone(),
                            table: scan.table.table.clone(),
                        })
                        .ok()
                        .map(|resolved| Arc::clone(&resolved.table.arrow_schema));
                    // A directory table whose listing travelled with the
                    // plan is read at that listing: the task lists
                    // nothing (or, for a listing too large to travel,
                    // lists once and checks the digest).
                    if let Some(listing) = &scan.listing {
                        let read = directory_read(&scan.source_uri, listing, scan_partition)?;
                        let metrics = ScanMetrics::default();
                        if scan.source_uri.starts_with("s3://")
                            || scan.source_uri.starts_with("abfss://")
                        {
                            let mut reader = ObjectDirectoryReader::from_uri(&scan.source_uri)?
                                .with_metrics(metrics.clone());
                            if let Some(batch_size_rows) = scan.batch_size_rows {
                                reader = reader.with_batch_size(batch_size_rows);
                            }
                            reader = match read {
                                DirectoryRead::Assigned(assigned) => {
                                    reader.with_assigned_files(assigned)
                                }
                                DirectoryRead::Verified(listing) => {
                                    reader.with_listing(listing).with_partition(scan_partition)
                                }
                            };
                            if let Some(schema) = catalog_schema {
                                reader = reader.with_catalog_schema(schema);
                            }
                            if !scan.projection.is_empty() {
                                reader = reader.with_columns(scan.projection.clone());
                            }
                            if let Some(predicate) = &scan.predicate {
                                reader = reader.with_predicate(predicate.clone());
                            }
                            scan_metrics.push(metrics);
                            return Ok(Box::new(ScanOperator::new(
                                Box::new(reader.read_blocking()?),
                                None,
                            )?));
                        }
                        let path = local_path(&scan.source_uri)?;
                        let mut reader = ParquetReader::new(path).with_metrics(metrics.clone());
                        if let Some(batch_size_rows) = scan.batch_size_rows {
                            reader = reader.with_batch_size(batch_size_rows);
                        }
                        reader = match read {
                            DirectoryRead::Assigned(assigned) => {
                                reader.with_assigned_files(assigned)
                            }
                            DirectoryRead::Verified(listing) => {
                                reader.with_listing(listing).with_partition(scan_partition)
                            }
                        };
                        if let Some(schema) = catalog_schema {
                            reader = reader.with_catalog_schema(schema);
                        }
                        if !scan.projection.is_empty() {
                            reader = reader.with_columns(scan.projection.clone());
                        }
                        if let Some(predicate) = &scan.predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        scan_metrics.push(metrics);
                        return Ok(Box::new(ScanOperator::new(Box::new(reader.read()?), None)?));
                    }
                    if scan.source_uri.starts_with("s3://") {
                        let mut reader = ObjectParquetReader::from_uri(&scan.source_uri)?
                            .with_partition(scan_partition);
                        if let Some(batch_size_rows) = scan.batch_size_rows {
                            reader = reader.with_batch_size(batch_size_rows);
                        }
                        if let Some(schema) = catalog_schema {
                            reader = reader.with_catalog_schema(schema);
                        }
                        if !scan.projection.is_empty() {
                            reader = reader.with_columns(scan.projection.clone());
                        }
                        if let Some(predicate) = &scan.predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        let metrics = ScanMetrics::default();
                        reader = reader.with_metrics(metrics.clone());
                        scan_metrics.push(metrics);
                        return Ok(Box::new(ScanOperator::new(
                            Box::new(reader.read_blocking()?),
                            None,
                        )?));
                    }
                    if scan.source_uri.starts_with("abfss://") {
                        let mut reader = AdlsParquetReader::from_abfss_uri(&scan.source_uri)?
                            .with_partition(scan_partition);
                        if let Some(batch_size_rows) = scan.batch_size_rows {
                            reader = reader.with_batch_size(batch_size_rows);
                        }
                        if let Some(schema) = catalog_schema {
                            reader = reader.with_catalog_schema(schema);
                        }
                        if !scan.projection.is_empty() {
                            reader = reader.with_columns(scan.projection.clone());
                        }
                        if let Some(predicate) = &scan.predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        let metrics = ScanMetrics::default();
                        reader = reader.with_metrics(metrics.clone());
                        scan_metrics.push(metrics);
                        return Ok(Box::new(ScanOperator::new(
                            Box::new(reader.read_blocking()?),
                            None,
                        )?));
                    }
                    let path = local_path(&scan.source_uri)?;
                    let mut reader = ParquetReader::new(path).with_partition(scan_partition);
                    if let Some(batch_size_rows) = scan.batch_size_rows {
                        reader = reader.with_batch_size(batch_size_rows);
                    }
                    if let Some(schema) = catalog_schema {
                        reader = reader.with_catalog_schema(schema);
                    }
                    if !scan.projection.is_empty() {
                        reader = reader.with_columns(scan.projection.clone());
                    }
                    if let Some(predicate) = &scan.predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    let metrics = ScanMetrics::default();
                    reader = reader.with_metrics(metrics.clone());
                    scan_metrics.push(metrics);
                    Box::new(reader.read()?)
                }
                DataFormat::Delta => {
                    if scan.source_uri.starts_with("abfss://")
                        || scan.source_uri.starts_with("s3://")
                    {
                        let metrics = ScanMetrics::default();
                        let mut reader = ObjectDeltaReader::from_uri(&scan.source_uri)?
                            .with_partition(scan_partition)
                            .with_metrics(metrics.clone());
                        if let Some(batch_size_rows) = scan.batch_size_rows {
                            reader = reader.with_batch_size(batch_size_rows);
                        }
                        if let Some(predicate) = &scan.predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        if let Some(version) = scan.delta_version {
                            reader = reader.with_version(version);
                        }
                        if !scan.projection.is_empty() {
                            reader = reader.with_columns(scan.projection.clone());
                        }
                        let keys = direct_grouping_keys(id, nodes);
                        let requested_readers = if memory.is_some() {
                            object_delta_parallel_readers()?
                        } else {
                            1
                        };
                        let snapshot = if requested_readers > 1 {
                            Some(Arc::new(reader.snapshot()?))
                        } else {
                            None
                        };
                        let parallel_readers = snapshot.as_ref().and_then(|snapshot| {
                            let schema = snapshot.schema.as_ref()?;
                            if !delta_read_ahead_is_exact(id, nodes, schema) {
                                return None;
                            }
                            let admitted = scan.predicate.as_ref().map_or_else(
                                || vec![true; snapshot.files.len()],
                                |predicate| snapshot.files_may_match(predicate),
                            );
                            let admitted_count = admitted.iter().filter(|keep| **keep).count();
                            if admitted_count == 0 {
                                return None;
                            }
                            let split_row_groups = admitted_count < scan_partition.count;
                            let assigned_file_count = if split_row_groups {
                                snapshot.files.len()
                            } else {
                                snapshot
                                    .files
                                    .iter()
                                    .enumerate()
                                    .filter(|(ordinal, _)| scan_partition.contains(*ordinal))
                                    .count()
                            };
                            let reader_count = requested_readers.min(assigned_file_count);
                            (reader_count > 1).then_some((
                                snapshot,
                                reader_count,
                                assigned_file_count,
                            ))
                        });
                        let source: Box<dyn BatchSource> =
                            if let Some((snapshot, reader_count, assigned_file_count)) =
                                parallel_readers
                            {
                                let mut readers: Vec<Box<dyn BatchSource + Send>> =
                                    Vec::with_capacity(reader_count);
                                let base_files_per_reader = assigned_file_count / reader_count;
                                let extra_files = assigned_file_count % reader_count;
                                for lane in 0..reader_count {
                                    let start =
                                        lane * base_files_per_reader + lane.min(extra_files);
                                    let end = start
                                        + base_files_per_reader
                                        + usize::from(lane < extra_files);
                                    readers.push(Box::new(
                                        reader
                                            .clone()
                                            .with_snapshot(Arc::clone(snapshot))
                                            .with_partition_file_range(start, end)
                                            .read_for_grouping(&keys)?,
                                    ));
                                }
                                crate::fragment_exec::bounded_ordered_sources(
                                    readers,
                                    reader_count,
                                    memory.expect(
                                        "parallel object Delta readers require query memory",
                                    ),
                                    "worker-object-delta-file-read",
                                    Some(metrics.clone()),
                                )?
                            } else {
                                let reader = match snapshot.as_ref() {
                                    Some(snapshot) => reader.with_snapshot(Arc::clone(snapshot)),
                                    None => reader,
                                };
                                crate::fragment_exec::observe_reader_calls(
                                    Box::new(reader.read_for_grouping(&keys)?),
                                    metrics.clone(),
                                )
                            };
                        scan_metrics.push(metrics);
                        return Ok(Box::new(ScanOperator::new(source, None)?));
                    }
                    let metrics = ScanMetrics::default();
                    let path = local_path(&scan.source_uri)?;
                    let mut reader = DeltaTableReader::new(&path)
                        .with_partition(scan_partition)
                        .with_metrics(metrics.clone());
                    if let Some(batch_size_rows) = scan.batch_size_rows {
                        reader = reader.with_batch_size(batch_size_rows);
                    }
                    if let Some(predicate) = &scan.predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    if let Some(version) = scan.delta_version {
                        reader = reader.with_version(version);
                    }
                    if !scan.projection.is_empty() {
                        reader = reader.with_columns(scan.projection.clone());
                    }
                    let keys = direct_grouping_keys(id, nodes);
                    let requested_readers = if memory.is_some() {
                        local_delta_parallel_readers()?
                    } else {
                        1
                    };
                    let snapshot = if requested_readers > 1 {
                        Some(Arc::new(reader.snapshot()?))
                    } else {
                        None
                    };
                    let parallel_readers = snapshot.as_ref().and_then(|snapshot| {
                        let schema = snapshot.schema.as_ref()?;
                        if !delta_read_ahead_is_exact(id, nodes, schema) {
                            return None;
                        }
                        let assigned_file_count = snapshot
                            .files
                            .iter()
                            .enumerate()
                            .filter(|(ordinal, _)| scan_partition.contains(*ordinal))
                            .count();
                        let reader_count = requested_readers.min(assigned_file_count);
                        (reader_count > 1).then_some((snapshot, reader_count, assigned_file_count))
                    });
                    let source: Box<dyn BatchSource> =
                        if let Some((snapshot, reader_count, assigned_file_count)) =
                            parallel_readers
                        {
                            let mut readers: Vec<Box<dyn BatchSource + Send>> =
                                Vec::with_capacity(reader_count);
                            let base_files_per_reader = assigned_file_count / reader_count;
                            let extra_files = assigned_file_count % reader_count;
                            for lane in 0..reader_count {
                                let start = lane * base_files_per_reader + lane.min(extra_files);
                                let end =
                                    start + base_files_per_reader + usize::from(lane < extra_files);
                                let mut lane_reader = DeltaTableReader::new(&path)
                                    .with_snapshot(Arc::clone(snapshot))
                                    .with_partition(scan_partition)
                                    .with_partition_file_range(start, end)
                                    .with_metrics(metrics.clone());
                                if let Some(batch_size_rows) = scan.batch_size_rows {
                                    lane_reader = lane_reader.with_batch_size(batch_size_rows);
                                }
                                if let Some(predicate) = &scan.predicate {
                                    lane_reader = lane_reader.with_predicate(predicate.clone());
                                }
                                if !scan.projection.is_empty() {
                                    lane_reader = lane_reader.with_columns(scan.projection.clone());
                                }
                                readers.push(Box::new(lane_reader.read_for_grouping(&keys)?));
                            }
                            crate::fragment_exec::bounded_ordered_sources(
                                readers,
                                reader_count,
                                memory.expect("parallel Delta readers require query memory"),
                                "worker-delta-file-read",
                                Some(metrics.clone()),
                            )?
                        } else {
                            let reader = match snapshot.as_ref() {
                                Some(snapshot) => reader.with_snapshot(Arc::clone(snapshot)),
                                None => reader,
                            };
                            crate::fragment_exec::observe_reader_calls(
                                Box::new(reader.read_for_grouping(&keys)?),
                                metrics.clone(),
                            )
                        };
                    scan_metrics.push(metrics);
                    source
                }
                DataFormat::Iceberg => {
                    let mut reader = kaveon_storage::IcebergReader::new(&scan.source_uri)
                        .with_partition(scan_partition);
                    if let Some(batch_size_rows) = scan.batch_size_rows {
                        reader = reader.with_batch_size(batch_size_rows);
                    }
                    if let Some(id) = scan.iceberg_snapshot_id {
                        reader = reader.with_snapshot_id(id);
                    }
                    if let Some(predicate) = &scan.predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    if !scan.projection.is_empty() {
                        reader = reader.with_columns(scan.projection.clone());
                    }
                    Box::new(reader.read_blocking()?)
                }
            };
            Ok(Box::new(ScanOperator::new(source, None)?))
        }
        FragmentOperator::Unnest {
            expressions,
            columns,
            with_ordinality,
            ordinality_column,
            ordinality_start,
        } => Ok(Box::new(kaveon_exec::unnest::UnnestOperator::new(
            expressions,
            columns.clone(),
            *with_ordinality,
            ordinality_column.clone(),
            *ordinality_start,
        )?)),
        FragmentOperator::LateralUnnest {
            expressions,
            columns,
            with_ordinality,
            ordinality_column,
            ordinality_start,
            preserve_empty,
        } => Ok(Box::new(
            kaveon_exec::lateral_unnest::LateralUnnestOperator::new(
                compile_input(
                    node,
                    0,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?,
                expressions.clone(),
                columns.clone(),
                *with_ordinality,
                ordinality_column.clone(),
                *ordinality_start,
                *preserve_empty,
            )?,
        )),
        FragmentOperator::ExchangeInput(input) => exchanges.open(&input.exchange_id),
        FragmentOperator::Filter { predicate } => {
            let mut operator = FilterOperator::new(
                compile_input(
                    node,
                    0,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?,
                predicate.clone(),
            );
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("fragment-filter")?);
            }
            Ok(Box::new(operator))
        }
        FragmentOperator::Project { expressions } => {
            let mut operator = ProjectOperator::new(
                compile_input(
                    node,
                    0,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?,
                expressions
                    .iter()
                    .map(|named| Expr::Alias {
                        expr: Box::new(named.expression.clone()),
                        name: named.name.clone(),
                    })
                    .collect(),
            )?;
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("fragment-project")?);
            }
            Ok(Box::new(operator))
        }
        FragmentOperator::Aggregate {
            mode,
            group_by,
            aggregates,
        } => {
            let input = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            // An aggregate over rows resolves its columns against its
            // input as the node-local planner does (`t.country` over the
            // scan of `events t` is the field `country`); a final merge
            // names its decoded keys by the spec.
            let resolve_against = match mode {
                AggregateMode::Single | AggregateMode::Partial => Some(input.schema().as_ref()),
                AggregateMode::Final => None,
            };
            let (group_by, aggregates) = aggregate_bindings(group_by, aggregates, resolve_against)?;
            match mode {
                AggregateMode::Single => kaveon_exec::partitioned::hash_aggregate(
                    input,
                    group_by,
                    aggregates,
                    memory
                        .map(|memory| memory.operator("fragment-hash-aggregate"))
                        .transpose()?,
                ),
                AggregateMode::Partial => {
                    let output_types = kaveon_exec::aggregate::aggregate_output_types(
                        &aggregates,
                        input.schema(),
                    )?;
                    // Keys cross the exchange as their logical values: a
                    // dictionary-encoded string column is exchanged as Utf8.
                    // A key resolves as every column reference does: by
                    // exact name, else by its bare name (`t.country` over
                    // the scan of `events t`).
                    let group_types = group_by
                        .iter()
                        .map(|name| {
                            let schema = input.schema();
                            let index = kaveon_exec::expr_eval::resolve_column_index(schema, name)?;
                            Ok(kaveon_exec::aggregate::exchanged_group_key_type(
                                schema.field(index).data_type(),
                            ))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    // Several aggregator threads per task: rows hash to the
                    // thread that owns their group, so the task's memory is
                    // one aggregator's and its CPU is all of them. Each
                    // thread's aggregate is the spill-capable one when a
                    // spill root is configured, so parallelism and the disk
                    // bound compose instead of excluding each other.
                    let parallelism = kaveon_exec::local_parallel::query_parallelism(memory)?;
                    if parallelism > 1
                        && let Some(memory) = memory
                    {
                        return Ok(Box::new(
                            kaveon_exec::local_parallel::ParallelPartials::new(
                                input,
                                group_by,
                                aggregates,
                                memory.clone(),
                                parallelism,
                            )?,
                        ));
                    }
                    if let Some(memory) = memory
                        && let Some((spill, count)) =
                            kaveon_exec::partitioned::spill_from_environment(memory)?
                    {
                        return Ok(Box::new(
                            kaveon_exec::partitioned::PartitionedHashAggregate::new_partial(
                                input,
                                group_by,
                                aggregates,
                                memory.operator("fragment-partial-hash-aggregate")?,
                                spill,
                                count,
                            )?,
                        ));
                    }
                    match memory {
                        // One thread, no spill root: flush in rounds on the
                        // query budget rather than hold every group at once.
                        Some(memory) => Ok(Box::new(
                            kaveon_exec::partitioned::FlushingPartialAggregate::new(
                                input,
                                group_by,
                                aggregates,
                                memory.operator("fragment-partial-hash-aggregate")?,
                            )?,
                        )),
                        None => {
                            let aggregate = HashAggregate::new(input, group_by, aggregates)?;
                            let (batch, state_memory) =
                                aggregate.into_partial_batch(&group_types, &output_types)?;
                            drop(state_memory);
                            Ok(Box::new(BatchInput::with_memory(
                                batch.schema(),
                                vec![batch],
                                memory,
                            )?))
                        }
                    }
                }
                AggregateMode::Final => compile_final_aggregate_parallel(
                    final_sources(node, nodes, exchanges, input)?,
                    group_by,
                    aggregates,
                    memory,
                    None,
                ),
            }
        }
        FragmentOperator::Sort { keys } => kaveon_exec::partitioned::sort_operator(
            compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?,
            sort_expressions(keys),
            memory
                .map(|memory| memory.operator("fragment-sort"))
                .transpose()?,
        ),
        FragmentOperator::TopN { keys, limit } => {
            // A TopN straight over a final aggregate (through at most a
            // projection) runs inside every merge thread: each thread keeps
            // its own top rows and the merged groups never exist as a
            // whole — `ORDER BY c DESC LIMIT 10` over eighteen million
            // URLs holds ten rows a thread, not the eighteen million.
            if let Some((final_node, project)) = final_under_top_n(node, nodes) {
                let FragmentOperator::Aggregate {
                    group_by,
                    aggregates,
                    ..
                } = &final_node.operator
                else {
                    unreachable!("final_under_top_n returns an aggregate");
                };
                let (group_by, aggregates) = aggregate_bindings(group_by, aggregates, None)?;
                let input = compile_input(
                    final_node,
                    0,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?;
                let sort = sort_expressions(keys);
                let limit = *limit;
                let tail: FinalTail = Arc::new(move |operator, memory| {
                    let operator = match &project {
                        Some(expressions) => {
                            let mut project = ProjectOperator::new(operator, expressions.clone())?;
                            if let Some(memory) = memory {
                                project = project.with_memory(memory.operator("fragment-project")?);
                            }
                            Box::new(project) as Box<dyn BatchOperator>
                        }
                        None => operator,
                    };
                    kaveon_exec::partitioned::top_n_operator(
                        operator,
                        sort.clone(),
                        limit,
                        memory
                            .map(|memory| memory.operator("fragment-topn"))
                            .transpose()?,
                    )
                });
                let merged = compile_final_aggregate_parallel(
                    final_sources(final_node, nodes, exchanges, input)?,
                    group_by,
                    aggregates,
                    memory,
                    Some(Arc::clone(&tail)),
                )?;
                // The threads' top rows union to at most threads × limit
                // rows; this TopN settles them (and is a no-op over a
                // serial merge that already applied it).
                return kaveon_exec::partitioned::top_n_operator(
                    merged,
                    sort_expressions(keys),
                    limit,
                    memory
                        .map(|memory| memory.operator("fragment-topn"))
                        .transpose()?,
                );
            }
            kaveon_exec::partitioned::top_n_operator(
                compile_input(
                    node,
                    0,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?,
                sort_expressions(keys),
                *limit,
                memory
                    .map(|memory| memory.operator("fragment-topn"))
                    .transpose()?,
            )
        }
        FragmentOperator::Limit { limit } => Ok(Box::new(LimitOperator::new(
            compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?,
            *limit,
        ))),
        FragmentOperator::Offset { offset } => Ok(Box::new(OffsetOperator::new(
            compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?,
            *offset,
        ))),
        FragmentOperator::Distinct => {
            let input = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            Ok(distinct_operator(input, memory)?)
        }
        FragmentOperator::Union => {
            let mut operators: Vec<Box<dyn BatchOperator>> = Vec::new();
            for &input_id in &node.inputs {
                operators.push(compile_node(
                    input_id,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?);
            }
            if operators.is_empty() {
                return Err(exec_err("Union requires at least one input"));
            }
            Ok(Box::new(UnionOperator::new(operators)))
        }
        FragmentOperator::HashJoin(join) => {
            // Residual predicates are evaluated over equality-key candidates
            // by the hash join. Semi/anti joins already use their dedicated
            // residual path; regular joins now preserve outer null-extension
            // by marking a right row matched only after the residual is TRUE.
            let semi = matches!(
                join.join_type,
                kaveon_core::JoinType::Semi | kaveon_core::JoinType::Anti
            );
            if semi {
                let (Some(left_key), Some(right_key)) =
                    (join.left_keys.first(), join.right_keys.first())
                else {
                    return Err(exec_err("semi join requires one key per side"));
                };
                let left = compile_input(
                    node,
                    0,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?;
                let right = compile_input(
                    node,
                    1,
                    nodes,
                    catalog,
                    exchanges,
                    scan_partition,
                    memory,
                    scan_metrics,
                )?;
                // Spill-safe under the query's spill: the build side
                // partitions to disk when the budget refuses it. A
                // broadcast build is the same rows on every task, so each
                // task spills its own.
                return kaveon_exec::partitioned::semi_join_with_null_aware(
                    left,
                    right,
                    left_key.clone(),
                    right_key.clone(),
                    join.join_type == kaveon_core::JoinType::Anti,
                    join.null_aware,
                    join.residual.clone(),
                    memory
                        .map(|memory| memory.operator("fragment-semi-join"))
                        .transpose()?,
                );
            }
            let left_keys = join
                .left_keys
                .iter()
                .map(expression_column)
                .collect::<Result<Vec<_>>>()?;
            let right_keys = join
                .right_keys
                .iter()
                .map(expression_column)
                .collect::<Result<Vec<_>>>()?;
            let left = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let right = compile_input(
                node,
                1,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let keys = left_keys.into_iter().zip(right_keys).collect();
            kaveon_exec::partitioned::hash_join_with_residual_and_assert_single_match(
                left,
                right,
                join_type(join.join_type)?,
                keys,
                join.left_qualifier.as_deref(),
                join.right_qualifier.as_deref(),
                join.residual.clone(),
                memory
                    .map(|memory| memory.operator("fragment-hash-join"))
                    .transpose()?,
                join.assert_single_match,
            )
        }
        FragmentOperator::Window { window_exprs } => {
            let input = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let mut operator = WindowOperator::new(input, window_exprs.clone())?;
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("fragment-window")?);
            }
            Ok(Box::new(operator))
        }
        FragmentOperator::Intersect => {
            let left = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let right = compile_input(
                node,
                1,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let mut operator = SetOpOperator::new(left, right, SetOpMode::Intersect);
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("fragment-set-operation")?);
            }
            Ok(Box::new(operator))
        }
        FragmentOperator::Except => {
            let left = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let right = compile_input(
                node,
                1,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let mut operator = SetOpOperator::new(left, right, SetOpMode::Except);
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("fragment-set-operation")?);
            }
            Ok(Box::new(operator))
        }
        FragmentOperator::IntersectAll => {
            let left = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let right = compile_input(
                node,
                1,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let mut operator = SetOpOperator::new(left, right, SetOpMode::IntersectAll);
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("fragment-set-operation")?);
            }
            Ok(Box::new(operator))
        }
        FragmentOperator::ExceptAll => {
            let left = compile_input(
                node,
                0,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let right = compile_input(
                node,
                1,
                nodes,
                catalog,
                exchanges,
                scan_partition,
                memory,
                scan_metrics,
            )?;
            let mut operator = SetOpOperator::new(left, right, SetOpMode::ExceptAll);
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("fragment-set-operation")?);
            }
            Ok(Box::new(operator))
        }
        FragmentOperator::ExchangeOutput(_) => Err(exec_err(
            "ExchangeOutput is supported only as the fragment root",
        )),
    }
}

fn has_complete_scan_metrics(scan_count: usize, metric_handle_count: usize) -> bool {
    scan_count == metric_handle_count
}

/// DISTINCT over every input column: on several threads when the node
/// runs more than one and a query budget accounts for them, each thread
/// holding the rows whose values hash to it; serial otherwise.
pub(crate) fn distinct_operator(
    input: Box<dyn BatchOperator>,
    memory: Option<&QueryMemoryPool>,
) -> Result<Box<dyn BatchOperator>> {
    let parallelism = kaveon_exec::local_parallel::query_parallelism(memory)?;
    if parallelism > 1
        && let Some(memory) = memory
        && !input.schema().fields().is_empty()
    {
        let columns = input
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>();
        return kaveon_exec::local_parallel::ParallelPartials::distinct(
            input,
            columns,
            memory.clone(),
            parallelism,
        );
    }
    let mut operator = DistinctOperator::new(input);
    if let Some(memory) = memory {
        operator = operator.with_memory(memory.operator("fragment-distinct")?);
    }
    Ok(Box::new(operator))
}

/// The serial final aggregate: the hybrid merge for a grouped aggregate
/// under a budget (spilling through the query's spill when it has one),
/// the in-memory merge otherwise. Hash partitioning cannot divide a
/// global aggregate — every partial has the same empty key — so its
/// partials stream into one merger.
pub(crate) fn compile_final_aggregate(
    input: Box<dyn BatchOperator>,
    group_by: Vec<String>,
    aggregates: Vec<AggExpr>,
    memory: Option<&QueryMemoryPool>,
) -> Result<Box<dyn BatchOperator>> {
    if !group_by.is_empty()
        && let Some(memory) = memory
    {
        let spill = kaveon_exec::partitioned::spill_from_environment(memory)?;
        return hybrid_final_aggregate(
            input, group_by, aggregates, memory, spill, None, None, None, true,
        );
    }
    compile_final_aggregate_in_memory(input, group_by, aggregates, memory)
}

/// The grouped final aggregate a TopN node sits on, through at most one
/// projection: the final's node and the projection's expressions.
fn final_under_top_n<'a>(
    top_n: &FragmentNode,
    nodes: &HashMap<FragmentNodeId, &'a FragmentNode>,
) -> Option<(&'a FragmentNode, Option<Vec<Expr>>)> {
    let below = nodes.get(top_n.inputs.first()?)?;
    let (candidate, project) = match &below.operator {
        FragmentOperator::Project { expressions } => (
            nodes.get(below.inputs.first()?)?,
            Some(
                expressions
                    .iter()
                    .map(|named| Expr::Alias {
                        expr: Box::new(named.expression.clone()),
                        name: named.name.clone(),
                    })
                    .collect::<Vec<_>>(),
            ),
        ),
        _ => (below, None),
    };
    match &candidate.operator {
        FragmentOperator::Aggregate {
            mode: AggregateMode::Final,
            group_by,
            ..
        } if !group_by.is_empty() => Some((candidate, project)),
        _ => None,
    }
}

/// The group columns and aggregate expressions of an aggregate node.
/// The group columns and aggregate expressions of a spec. With `input`,
/// every column name resolves against it — exactly, else by its bare
/// name — to the field the operator reads.
fn aggregate_bindings(
    group_by: &[kaveon_core::NamedExpr],
    aggregates: &[kaveon_core::AggregateSpec],
    input: Option<&arrow::datatypes::Schema>,
) -> Result<(Vec<String>, Vec<AggExpr>)> {
    let resolve = |name: String| -> Result<String> {
        match input {
            Some(schema) if name != "*" => {
                let index = kaveon_exec::expr_eval::resolve_column_index(schema, &name)?;
                Ok(schema.field(index).name().clone())
            }
            _ => Ok(name),
        }
    };
    let group_by = group_by
        .iter()
        .map(|named| expression_column(&named.expression).and_then(&resolve))
        .collect::<Result<_>>()?;
    let aggregates = aggregates
        .iter()
        .map(|aggregate| {
            let (function, function_distinct) = match aggregate.function {
                AggregateFunction::Count => (AggFunc::Count, false),
                AggregateFunction::CountDistinct => (AggFunc::Count, true),
                AggregateFunction::Sum => (AggFunc::Sum, false),
                AggregateFunction::Min => (AggFunc::Min, false),
                AggregateFunction::Max => (AggFunc::Max, false),
                AggregateFunction::BitwiseAnd => (AggFunc::BitwiseAnd, false),
                AggregateFunction::BitwiseOr => (AggFunc::BitwiseOr, false),
                AggregateFunction::BitwiseXor => (AggFunc::BitwiseXor, false),
                AggregateFunction::Histogram => (AggFunc::Histogram, false),
                AggregateFunction::MapAgg => (AggFunc::MapAgg, false),
                AggregateFunction::MapUnion => (AggFunc::MapUnion, false),
                AggregateFunction::MultimapAgg => (AggFunc::MultimapAgg, false),
                AggregateFunction::MinBy => (AggFunc::MinBy, false),
                AggregateFunction::MaxBy => (AggFunc::MaxBy, false),
                AggregateFunction::Corr => (AggFunc::Corr, false),
                AggregateFunction::CovarPop => (AggFunc::CovarPop, false),
                AggregateFunction::CovarSamp => (AggFunc::CovarSamp, false),
                AggregateFunction::GeometricMean => (AggFunc::GeometricMean, false),
                AggregateFunction::Skewness => (AggFunc::Skewness, false),
                AggregateFunction::Kurtosis => (AggFunc::Kurtosis, false),
                AggregateFunction::RegrSlope => (AggFunc::RegrSlope, false),
                AggregateFunction::RegrIntercept => (AggFunc::RegrIntercept, false),
                AggregateFunction::BoolAnd => (AggFunc::BoolAnd, false),
                AggregateFunction::BoolOr => (AggFunc::BoolOr, false),
                AggregateFunction::Avg => (AggFunc::Avg, false),
                AggregateFunction::StddevPop => (AggFunc::StddevPop, aggregate.distinct),
                AggregateFunction::StddevSamp => (AggFunc::StddevSamp, aggregate.distinct),
                AggregateFunction::VariancePop => (AggFunc::VariancePop, aggregate.distinct),
                AggregateFunction::VarianceSamp => (AggFunc::VarianceSamp, aggregate.distinct),
                AggregateFunction::StringAgg => (AggFunc::StringAgg, false),
                AggregateFunction::ArrayAgg => (AggFunc::ArrayAgg, false),
                AggregateFunction::ApproxDistinct
                | AggregateFunction::ApproxDistinctPrecision(_) => (AggFunc::ApproxDistinct, false),
                AggregateFunction::ApproxPercentile => (AggFunc::ApproxPercentile, false),
                AggregateFunction::ApproxMostFrequent(_) => (AggFunc::ApproxMostFrequent, false),
                AggregateFunction::ApproxDistinctState => (AggFunc::ApproxDistinctState, false),
                AggregateFunction::ApproxSet => (AggFunc::ApproxSet, false),
                AggregateFunction::MergeHll => (AggFunc::MergeHll, false),
                AggregateFunction::ColumnStatistics => (AggFunc::ColumnStatistics, false),
            };
            let (argument, delimiter) =
                if matches!(aggregate.function, AggregateFunction::StringAgg) {
                    let Some(Expr::Function { name, args }) = aggregate.argument.as_ref() else {
                        return Err(KaveonError::Execution(
                            "STRING_AGG fragment argument is malformed".into(),
                        ));
                    };
                    if !name.eq_ignore_ascii_case("STRING_AGG") || args.len() != 2 {
                        return Err(KaveonError::Execution(
                            "STRING_AGG fragment argument is malformed".into(),
                        ));
                    }
                    let delimiter = match &args[1] {
                        Expr::Literal(ScalarValue::Utf8(value)) => value.clone(),
                        _ => {
                            return Err(KaveonError::Execution(
                                "STRING_AGG separator must be a text literal".into(),
                            ));
                        }
                    };
                    if delimiter.len() > 64 * 1024 {
                        return Err(KaveonError::Execution(
                            "STRING_AGG separator exceeds the 64 KiB limit".into(),
                        ));
                    }
                    (Some(&args[0]), Some(delimiter))
                } else {
                    (aggregate.argument.as_ref(), None)
                };
            let column = argument
                .map(expression_column)
                .transpose()?
                .map(&resolve)
                .transpose()?
                .unwrap_or_else(|| "*".into());
            let mut expression = AggExpr::new(function, column).with_alias(&aggregate.output);
            expression.percentiles = aggregate.percentiles.clone();
            if let AggregateFunction::ApproxMostFrequent(config) = aggregate.function {
                expression.approx_most_frequent = Some(config);
            }
            if let AggregateFunction::ApproxDistinctPrecision(p) = aggregate.function {
                if let Some(precision) = p {
                    kaveon_core::HllSketch::sql_distinct(precision)?;
                }
                expression.sql_hll = true;
                expression.hll_precision = p;
            }
            expression.delimiter = delimiter;
            expression.string_agg_order_desc = aggregate.string_agg_order_desc;
            expression.array_agg_order_by = aggregate
                .array_agg_order_by
                .as_ref()
                .map(|sorts| {
                    sorts
                        .iter()
                        .map(|sort| {
                            expression_column(&sort.expression)
                                .and_then(&resolve)
                                .map(|name| (name, sort.ascending, sort.nulls_first))
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?;
            if let Some(filter) = &aggregate.array_agg_filter {
                if !matches!(aggregate.function, AggregateFunction::ArrayAgg) {
                    return Err(KaveonError::Execution(
                        "ARRAY_AGG FILTER is attached to another fragment aggregate".into(),
                    ));
                }
                // Final aggregate inputs are serialized partial states. The
                // worker applied FILTER before producing those states, so
                // only Single/Partial modes (which pass an input schema)
                // resolve and apply the predicate.
                if let Some(schema) = input {
                    let name = expression_column(filter)?;
                    let column = resolve(name)?;
                    let index = schema.index_of(&column).map_err(|_| {
                        KaveonError::Execution(format!(
                            "ARRAY_AGG FILTER column '{column}' not in input"
                        ))
                    })?;
                    if schema.field(index).data_type() != &arrow::datatypes::DataType::Boolean {
                        return Err(KaveonError::Execution(format!(
                            "ARRAY_AGG FILTER column '{column}' must be BOOLEAN"
                        )));
                    }
                    expression.array_agg_filter = Some(column);
                }
            }
            Ok(if aggregate.distinct || function_distinct {
                expression.distinct()
            } else {
                expression
            })
        })
        .collect::<Result<_>>()?;
    Ok((group_by, aggregates))
}

/// What runs over a final aggregate's output inside each merge thread —
/// and over the serial merge once.
type FinalTail = Arc<
    dyn Fn(Box<dyn BatchOperator>, Option<&QueryMemoryPool>) -> Result<Box<dyn BatchOperator>>
        + Send
        + Sync,
>;

/// A final aggregate's input as sources for its merge threads: the
/// exchange's payloads, one per producer, when the input is an exchange
/// the provider can hand across threads; the compiled input otherwise.
fn final_sources(
    final_node: &FragmentNode,
    nodes: &HashMap<FragmentNodeId, &FragmentNode>,
    exchanges: &dyn ExchangeInputProvider,
    input: Box<dyn BatchOperator>,
) -> Result<Sources> {
    if let Some(id) = final_node.inputs.first()
        && let Some(below) = nodes.get(id)
        && let FragmentOperator::ExchangeInput(exchange) = &below.operator
        && let Some(sources) = exchanges.open_each(&exchange.exchange_id)?
    {
        if sources.schema() != input.schema() {
            return Err(exec_err(
                "exchange sources do not match the exchange schema",
            ));
        }
        return Ok(sources);
    }
    Ok(Sources::Here(input))
}

/// The grouped final aggregate on several threads when the node has
/// them: every thread sees every batch and keeps the rows whose encoded
/// key hashes to it, the sources read on threads of their own when the
/// exchange can hand them over — no batch is decoded, hashed or copied
/// on the calling thread. Each thread emits its finalised rows as soon
/// as its own merge is done; the hybrid merge inside every thread holds
/// what the budget admits and spills the rest through the query's
/// spill, so no refusal starts the stage over. The tail runs inside
/// each thread, over groups that are complete there. A global aggregate
/// has one group and one thread.
pub(crate) fn compile_final_aggregate_parallel(
    sources: Sources,
    group_by: Vec<String>,
    aggregates: Vec<AggExpr>,
    memory: Option<&QueryMemoryPool>,
    tail: Option<FinalTail>,
) -> Result<Box<dyn BatchOperator>> {
    compile_final_aggregate_parallel_with_direct_exchange(
        sources, group_by, aggregates, memory, tail, None,
    )
}

fn compile_final_aggregate_parallel_with_direct_exchange(
    sources: Sources,
    group_by: Vec<String>,
    aggregates: Vec<AggExpr>,
    memory: Option<&QueryMemoryPool>,
    tail: Option<FinalTail>,
    direct_exchange_override: Option<bool>,
) -> Result<Box<dyn BatchOperator>> {
    let apply_tail = |operator: Box<dyn BatchOperator>,
                      memory: Option<&QueryMemoryPool>|
     -> Result<Box<dyn BatchOperator>> {
        match &tail {
            Some(tail) => tail(operator, memory),
            None => Ok(operator),
        }
    };
    let Some(pool) = memory else {
        return apply_tail(
            compile_final_aggregate_in_memory(
                sources.into_operator()?,
                group_by,
                aggregates,
                None,
            )?,
            None,
        );
    };
    if group_by.is_empty() {
        return apply_tail(
            compile_final_aggregate(sources.into_operator()?, group_by, aggregates, memory)?,
            memory,
        );
    }
    let parallelism = kaveon_exec::local_parallel::query_parallelism(memory)?;
    // One thread over a source on the calling thread: the merge reads it
    // straight. Sources on threads of their own go through the pump even
    // for one merge thread, so a source's refusal is answered by a spill
    // rather than the task's failure.
    if parallelism <= 1 && matches!(sources, Sources::Here(_)) {
        let spill = kaveon_exec::partitioned::spill_from_environment(pool)?;
        return apply_tail(
            hybrid_final_aggregate(
                sources.into_operator()?,
                group_by,
                aggregates,
                pool,
                spill,
                None,
                None,
                None,
                true,
            )?,
            memory,
        );
    }
    let parallelism = parallelism.max(1);
    let final_schema = final_schema(sources.schema(), &group_by, &aggregates)?;
    // The per-thread output schema is the tail's, found on an empty
    // operator of the final's schema.
    let schema =
        Arc::clone(apply_tail(Box::new(BatchInput::new(final_schema, Vec::new())), None)?.schema());
    let thread_tail = tail.clone();
    // Text keys are expensive to broadcast because every merge worker must
    // decode and hash the same wide encoded key batch. Partitioning the
    // source-thread batches once avoids that duplicate work. Integer keys
    // stay on broadcast: their compact merge is faster than repartitioning.
    let key_types = grouped_aggregate_key_types(sources.schema())?;
    let source_threaded = matches!(&sources, Sources::Threads { .. });
    let has_text_key = has_text_group_key(&key_types);
    // Unsigned identifiers (for example ClickBench's WatchID) are usually
    // near-unique. Repartitioning those mixed keys retains too many state
    // rows per worker under the normal query budget, so keep the established
    // broadcast/selection path for them.
    let has_unsigned_key = key_types.iter().any(|data_type| {
        matches!(
            data_type,
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
        )
    });
    let partitioned = source_threaded && has_text_key && !has_unsigned_key;
    // Grouped partials expose one canonical Binary `group_keys` frame. Route
    // that frame directly when possible: the final merge's equality parser
    // consumes the same bytes, so Arrow row conversion and the later
    // ThreadSelector hash are both avoided. Keep the established text path
    // as the fallback for non grouped-state callers.
    // The direct encoded route is the safe default for canonical grouped
    // states. Keep an explicit opt-out for staged rollback and comparison;
    // `off` restores the Arrow fallback and malformed values fail closed.
    let direct_grouped_exchange = match direct_exchange_override {
        Some(enabled) => enabled,
        None => match std::env::var("KAVEON_DIRECT_GROUPED_EXCHANGE") {
            Ok(value) => parse_direct_grouped_exchange(Some(&value))?,
            Err(std::env::VarError::NotPresent) => parse_direct_grouped_exchange(None)?,
            Err(_) => {
                return Err(exec_err(
                    "KAVEON_DIRECT_GROUPED_EXCHANGE must contain valid Unicode",
                ));
            }
        },
    };
    let encoded_partitioned = source_threaded
        && direct_grouped_exchange
        && sources
            .schema()
            .field_with_name("group_keys")
            .is_ok_and(|field| matches!(field.data_type(), DataType::Binary));
    // `broadcast_partitioned` already routes each grouped-state row to the
    // final worker that owns its key. Applying the final merge's independent
    // ThreadSelector after that routing would hash the encoded key a second
    // time and silently discard rows that do not happen to map to the same
    // worker. Keep selection for the broadcast path only; the partitioned
    // path is already disjoint by construction.
    let final_selection = (!partitioned && !encoded_partitioned).then_some(());
    // No thread emits before every thread has finished merging: a
    // thread's output would otherwise compete for the budget with its
    // siblings' growing tables.
    let rendezvous = kaveon_exec::local_parallel::Rendezvous::new(parallelism);
    let operator: kaveon_exec::local_parallel::ThreadOperator =
        Arc::new(move |source, pool, context| {
            let merged = hybrid_final_aggregate(
                source,
                group_by.clone(),
                aggregates.clone(),
                pool,
                context.spill.clone(),
                Some(rendezvous.ticket()),
                final_selection.map(|_| (context.index, context.workers)),
                context
                    .pressure
                    .as_ref()
                    .map(|pressure| pressure.responder(context.index)),
                true,
            )?;
            match &thread_tail {
                Some(tail) => tail(merged, Some(pool)),
                None => Ok(merged),
            }
        });
    let partials = if encoded_partitioned {
        kaveon_exec::local_parallel::ParallelPartials::broadcast_partitioned_encoded(
            sources,
            schema,
            "group_keys".to_string(),
            operator,
            pool.clone(),
            parallelism,
        )?
    } else if partitioned {
        kaveon_exec::local_parallel::ParallelPartials::broadcast_partitioned(
            sources,
            schema,
            vec!["group_keys".to_string()],
            operator,
            pool.clone(),
            parallelism,
        )?
    } else {
        kaveon_exec::local_parallel::ParallelPartials::broadcast(
            sources,
            schema,
            operator,
            pool.clone(),
            parallelism,
        )?
    };
    Ok(Box::new(partials))
}

/// The finalised schema of a grouped-state input.
fn has_text_group_key(key_types: &[DataType]) -> bool {
    key_types.iter().any(|data_type| {
        matches!(
            data_type,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    })
}

fn final_schema(
    input: &SchemaRef,
    group_by: &[String],
    aggregates: &[AggExpr],
) -> Result<SchemaRef> {
    let group_types = grouped_aggregate_key_types(input)?;
    if group_types.len() != group_by.len() {
        return Err(exec_err("final aggregate group types do not match plan"));
    }
    let output_types = final_output_types(input, aggregates)?;
    Ok(finalized_aggregate_batch(group_by, &group_types, aggregates, &output_types, &[])?.schema())
}

/// The hybrid merge over a grouped-state input, each unit of complete
/// groups it yields finalised as one batch.
#[allow(clippy::too_many_arguments)]
fn hybrid_final_aggregate(
    input: Box<dyn BatchOperator>,
    group_by: Vec<String>,
    aggregates: Vec<AggExpr>,
    memory: &QueryMemoryPool,
    spill: Option<(kaveon_exec::spill::SpillManager, usize)>,
    rendezvous: Option<kaveon_exec::local_parallel::RendezvousTicket>,
    selection: Option<(usize, usize)>,
    pressure: Option<kaveon_exec::local_parallel::PressureTicket>,
    proactive_spill: bool,
) -> Result<Box<dyn BatchOperator>> {
    let group_types = grouped_aggregate_key_types(input.schema())?;
    if group_types.len() != group_by.len() {
        return Err(exec_err("final aggregate group types do not match plan"));
    }
    let output_types = final_output_types(input.schema(), &aggregates)?;
    let schema =
        finalized_aggregate_batch(&group_by, &group_types, &aggregates, &output_types, &[])?
            .schema();
    let account = memory.operator("fragment-final-aggregate")?;
    let mut merge = kaveon_exec::final_merge::HybridFinalMerge::new(input, account.clone(), spill)?;
    if let Some(ticket) = rendezvous {
        merge = merge.with_rendezvous(ticket);
    }
    if let Some((index, workers)) = selection {
        merge = merge.with_selection(index, workers);
        if std::env::var("KAVEON_ZERO_COPY_SELECTED_MERGE").as_deref() == Ok("1") {
            merge = merge.with_zero_copy_selection();
        }
    }
    if let Some(ticket) = pressure {
        merge = merge.with_pressure(ticket);
    }
    merge = merge.with_proactive_spill(proactive_spill);
    Ok(Box::new(HybridFinalOutput {
        merge,
        schema,
        group_by,
        group_types,
        aggregates,
        output_types,
        memory: account,
        current: None,
        held: None,
        emitted: false,
    }))
}

/// Rows per batch a final unit is emitted in.
const FINAL_OUTPUT_ROWS: usize = 4_096;

/// The hybrid merge's units of complete groups as finalised batches, each
/// unit in batches of `FINAL_OUTPUT_ROWS` rows built from the unit's
/// groups while they stay whole: the operator over this (a TopN, the
/// exchange writer) sees bounded batches, and the unit's memory is
/// released as its last batch is out. An empty merge is one empty batch.
struct HybridFinalOutput {
    merge: kaveon_exec::final_merge::HybridFinalMerge,
    schema: SchemaRef,
    group_by: Vec<String>,
    group_types: Vec<DataType>,
    aggregates: Vec<AggExpr>,
    output_types: Vec<DataType>,
    memory: kaveon_core::OperatorMemoryAccount,
    /// The unit being emitted, with what it holds and how far it is out.
    current: Option<FinalUnit>,
    /// The batch last emitted, held until the next call as any operator's
    /// output is.
    held: Option<kaveon_core::MemoryReservation>,
    emitted: bool,
}

struct FinalUnit {
    groups: FinalGroups,
    _reservations: Vec<kaveon_core::MemoryReservation>,
    offset: usize,
}

impl Drop for HybridFinalOutput {
    fn drop(&mut self) {
        self.merge.cancel();
    }
}

enum FinalGroups {
    Columnar(Box<kaveon_exec::columnar_aggregate::ColumnarGroups>),
    Rows(Vec<kaveon_exec::aggregate::FinalizedAggregateGroup>),
}

impl FinalGroups {
    fn len(&self) -> usize {
        match self {
            Self::Columnar(groups) => groups.len(),
            Self::Rows(groups) => groups.len(),
        }
    }
}

impl HybridFinalOutput {
    fn batch(&self, unit: &FinalUnit, end: usize) -> Result<RecordBatch> {
        match &unit.groups {
            FinalGroups::Columnar(groups) => {
                let (keys, outputs) = groups.final_arrays(unit.offset..end, &self.output_types)?;
                columnar_final_batch(
                    &self.group_by,
                    &self.group_types,
                    &self.aggregates,
                    &self.output_types,
                    keys,
                    outputs,
                )
            }
            FinalGroups::Rows(groups) => finalized_aggregate_batch(
                &self.group_by,
                &self.group_types,
                &self.aggregates,
                &self.output_types,
                &groups[unit.offset..end],
            ),
        }
    }
}

impl BatchOperator for HybridFinalOutput {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        self.held = None;
        loop {
            if let Some(unit) = &self.current
                && unit.offset < unit.groups.len()
            {
                let end = (unit.offset + FINAL_OUTPUT_ROWS).min(unit.groups.len());
                let batch = self.batch(unit, end)?;
                if batch.schema() != self.schema {
                    return Err(exec_err("final aggregate output schema changed"));
                }
                self.held = Some(self.memory.reserve(batch.get_array_memory_size() as u64)?);
                self.current.as_mut().expect("checked above").offset = end;
                self.emitted = true;
                return Ok(Some(batch));
            }
            // The unit is out; its groups go before the next comes in.
            self.current = None;
            let Some((merged, reservations)) = self.merge.next_groups()? else {
                if self.emitted {
                    self.merge.cancel();
                    return Ok(None);
                }
                self.emitted = true;
                self.merge.cancel();
                return Ok(Some(RecordBatch::new_empty(Arc::clone(&self.schema))));
            };
            let groups = match merged {
                MergedGroups::Columnar(groups) => FinalGroups::Columnar(groups),
                MergedGroups::Rows(merged) => {
                    FinalGroups::Rows(finalize_grouped_aggregate_states(&merged)?)
                }
            };
            if groups.len() == 0 {
                continue;
            }
            self.current = Some(FinalUnit {
                groups,
                _reservations: reservations,
                offset: 0,
            });
        }
    }
}

fn compile_final_aggregate_in_memory(
    mut input: Box<dyn BatchOperator>,
    group_by: Vec<String>,
    aggregates: Vec<AggExpr>,
    memory: Option<&QueryMemoryPool>,
) -> Result<Box<dyn BatchOperator>> {
    let group_types = grouped_aggregate_key_types(input.schema())?;
    let output_types = final_output_types(input.schema(), &aggregates)?;
    if group_types.len() != group_by.len() {
        return Err(exec_err("final aggregate group types do not match plan"));
    }
    let account = memory
        .map(|memory| memory.operator("fragment-final-aggregate"))
        .transpose()?;
    kaveon_exec::expr_eval::with_expression_memory(account.as_ref(), || {
        let mut merger = IncrementalAggregateMerger::new(account.clone());
        while let Some(batch) = input.next_batch()? {
            if grouped_aggregate_key_types(&batch.schema())? != group_types {
                return Err(exec_err("final aggregate input key schema changed"));
            }
            if final_output_types(&batch.schema(), &aggregates)? != output_types {
                return Err(exec_err("final aggregate input output schema changed"));
            }
            merger.push_batch(&batch)?;
        }
        let (merged, reservations) = merger.finish_groups()?;
        let mut merged = match merged {
            MergedGroups::Rows(merged) => merged,
            MergedGroups::Columnar(groups) => {
                // Consuming the table: each column is dropped as its array
                // is built.
                let (keys, outputs) = groups.into_final_arrays(&output_types)?;
                let batch = columnar_final_batch(
                    &group_by,
                    &group_types,
                    &aggregates,
                    &output_types,
                    keys,
                    outputs,
                )?;
                drop(reservations);
                return Ok(Box::new(BatchInput::with_memory(
                    batch.schema(),
                    vec![batch],
                    memory,
                )?) as Box<dyn BatchOperator>);
            }
        };
        if merged.is_empty() && group_by.is_empty() {
            merged.push(GroupedAggregateState {
                group_keys: Vec::new(),
                states: aggregates
                    .iter()
                    .zip(&output_types)
                    .map(|(agg, ty)| AggregateState::new_typed(agg, ty))
                    .collect(),
            });
        }
        let finalized = finalize_grouped_aggregate_states(&merged)?;
        let batch = finalized_aggregate_batch(
            &group_by,
            &group_types,
            &aggregates,
            &output_types,
            &finalized,
        )?;
        drop(merged);
        drop(finalized);
        drop(reservations);
        Ok(Box::new(BatchInput::with_memory(
            batch.schema(),
            vec![batch],
            memory,
        )?) as Box<dyn BatchOperator>)
    })
}

fn final_output_types(schema: &SchemaRef, aggregates: &[AggExpr]) -> Result<Vec<DataType>> {
    let mut types = kaveon_exec::aggregate::grouped_aggregate_output_types(schema)?;
    if types.is_empty() {
        return Ok(aggregates
            .iter()
            .map(|a| {
                if matches!(a.func, AggFunc::Count | AggFunc::ApproxDistinct) {
                    DataType::Int64
                } else {
                    DataType::Float64
                }
            })
            .collect());
    }
    if types.len() != aggregates.len() {
        return Err(exec_err("final aggregate output type count mismatch"));
    }
    // Workers from an earlier release may send unsigned COUNT partials.
    for (data_type, aggregate) in types.iter_mut().zip(aggregates) {
        if matches!(aggregate.func, AggFunc::Count | AggFunc::ApproxDistinct)
            && *data_type == DataType::UInt64
        {
            *data_type = DataType::Int64;
        }
    }
    Ok(types)
}

/// The final batch from a columnar table's finalised arrays: key columns
/// as the exchange typed them, aggregate columns from the accumulators.
fn columnar_final_batch(
    group_by: &[String],
    group_types: &[DataType],
    aggregates: &[AggExpr],
    output_types: &[DataType],
    keys: Vec<ArrayRef>,
    outputs: Vec<ArrayRef>,
) -> Result<RecordBatch> {
    let mut fields = Vec::with_capacity(group_by.len() + aggregates.len());
    let mut columns = Vec::with_capacity(group_by.len() + aggregates.len());
    if keys.len() != group_by.len() || group_types.len() != group_by.len() {
        return Err(exec_err("missing final aggregate key type"));
    }
    if output_types.len() != aggregates.len() || outputs.len() != aggregates.len() {
        return Err(exec_err(
            "final aggregate state layout does not match its plan",
        ));
    }
    for ((name, data_type), column) in group_by.iter().zip(group_types).zip(keys) {
        if column.data_type() != data_type {
            return Err(exec_err("final aggregate key type does not match plan"));
        }
        fields.push(Field::new(name, data_type.clone(), true));
        columns.push(column);
    }
    for ((aggregate, data_type), column) in aggregates.iter().zip(output_types).zip(outputs) {
        fields.push(Field::new(
            aggregate_output_name(aggregate),
            data_type.clone(),
            true,
        ));
        columns.push(column);
    }
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

fn finalized_aggregate_batch(
    group_by: &[String],
    group_types: &[DataType],
    aggregates: &[AggExpr],
    output_types: &[DataType],
    groups: &[kaveon_exec::aggregate::FinalizedAggregateGroup],
) -> Result<RecordBatch> {
    let mut fields = Vec::with_capacity(group_by.len() + aggregates.len());
    let mut columns = Vec::with_capacity(group_by.len() + aggregates.len());
    for (index, name) in group_by.iter().enumerate() {
        let data_type = group_types
            .get(index)
            .ok_or_else(|| exec_err("missing final aggregate key type"))?;
        fields.push(Field::new(name, data_type.clone(), true));
        columns.push(group_column(groups, index, data_type)?);
    }
    for (index, aggregate) in aggregates.iter().enumerate() {
        if aggregate.func == AggFunc::ApproxPercentile {
            let values = groups
                .iter()
                .map(|g| match g.values.get(index) {
                    Some(FinalAggregateValue::Numeric(v)) => Ok(v.map(|value| vec![Some(value)])),
                    Some(FinalAggregateValue::NumericList(v)) => Ok(v.clone()),
                    _ => Err(exec_err(
                        "final percentile state layout does not match its plan",
                    )),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(kaveon_exec::aggregate::percentile_column(
                values,
                &output_types[index],
            )?);
        } else if kaveon_exec::number::is_number(&output_types[index]) {
            let values = groups
                .iter()
                .map(|g| match g.values.get(index) {
                    Some(FinalAggregateValue::Number(value)) => Ok(value.clone()),
                    _ => Err(exec_err("invalid final NUMBER aggregate")),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(kaveon_exec::number::column(values)?);
        } else if kaveon_exec::aggregate::interval_type(&output_types[index]) {
            let totals = groups
                .iter()
                .map(|g| match g.values.get(index) {
                    Some(FinalAggregateValue::Interval(t)) => Ok(*t),
                    _ => Err(exec_err("invalid final interval aggregate")),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(kaveon_exec::aggregate::interval_column(
                totals.into_iter(),
                &output_types[index],
                aggregate.func,
            )?);
        } else if matches!(
            output_types[index],
            DataType::Int32 | DataType::Int64 | DataType::Date32
        ) {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Count(value))
                        if matches!(aggregate.func, AggFunc::Count | AggFunc::ApproxDistinct) =>
                    {
                        Ok(Some(i128::from(*value)))
                    }
                    Some(FinalAggregateValue::Integer(value)) => Ok(*value),
                    _ => Err(exec_err("integer final state type mismatch")),
                })
                .collect::<Result<Vec<_>>>()?;
            let column: ArrayRef =
                if matches!(output_types[index], DataType::Int32 | DataType::Date32) {
                    let days = arrow::array::Int32Array::from(
                        values
                            .into_iter()
                            .map(|v| {
                                v.map(|n| {
                                    i32::try_from(n)
                                        .map_err(|_| exec_err("integer aggregate overflow"))
                                })
                                .transpose()
                            })
                            .collect::<Result<Vec<_>>>()?,
                    );
                    if output_types[index] == DataType::Date32 {
                        arrow::compute::cast(&days, &DataType::Date32)?
                    } else {
                        Arc::new(days)
                    }
                } else {
                    Arc::new(arrow::array::Int64Array::from(
                        values
                            .into_iter()
                            .map(|v| {
                                v.map(|n| {
                                    i64::try_from(n).map_err(|_| {
                                        if aggregate.func == AggFunc::ApproxDistinct {
                                            exec_err("APPROX_DISTINCT exceeds BIGINT")
                                        } else {
                                            exec_err("integer SUM overflow")
                                        }
                                    })
                                })
                                .transpose()
                            })
                            .collect::<Result<Vec<_>>>()?,
                    ))
                };
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(column);
        } else if let DataType::Decimal128(precision, scale) = output_types[index] {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Decimal(value, actual)) if *actual == scale => {
                        Ok(*value)
                    }
                    _ => Err(exec_err("decimal final state type/scale mismatch")),
                })
                .collect::<Result<Vec<_>>>()?;
            let array = arrow::array::Decimal128Array::from(values)
                .with_precision_and_scale(precision, scale)?;
            array.validate_decimal_precision(precision)?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                DataType::Decimal128(precision, scale),
                true,
            ));
            columns.push(Arc::new(array) as ArrayRef);
        } else if matches!(output_types[index], DataType::Utf8 | DataType::LargeUtf8) {
            // MIN/MAX over text: the finalized value is the text itself.
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Utf8(value)) => Ok(value.clone()),
                    _ => Err(exec_err("text final state type mismatch")),
                })
                .collect::<Result<Vec<_>>>()?;
            let column: ArrayRef = if output_types[index] == DataType::LargeUtf8 {
                Arc::new(arrow::array::LargeStringArray::from(values))
            } else {
                Arc::new(arrow::array::StringArray::from(values))
            };
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(column);
        } else if output_types[index] == DataType::UInt64
            && !matches!(aggregate.func, AggFunc::Count | AggFunc::ApproxDistinct)
        {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Integer(value)) => value
                        .map(|n| {
                            u64::try_from(n).map_err(|_| exec_err("UInt64 aggregate overflow"))
                        })
                        .transpose(),
                    _ => Err(exec_err("UInt64 final state mismatch")),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                DataType::UInt64,
                true,
            ));
            columns.push(Arc::new(UInt64Array::from(values)));
        } else if output_types[index] == DataType::Null {
            if !groups
                .iter()
                .all(|group| matches!(group.values.get(index), Some(FinalAggregateValue::Null)))
            {
                return Err(exec_err("null final state type mismatch"));
            }
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                DataType::Null,
                true,
            ));
            columns.push(arrow::array::new_null_array(&DataType::Null, groups.len()));
        } else if output_types[index] == DataType::Boolean {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Boolean(value)) => Ok(*value),
                    _ => Err(exec_err("boolean final state type mismatch")),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                DataType::Boolean,
                true,
            ));
            columns.push(Arc::new(arrow::array::BooleanArray::from(values)) as ArrayRef);
        } else if matches!(
            aggregate.func,
            AggFunc::MapAgg
                | AggFunc::MapUnion
                | AggFunc::MultimapAgg
                | AggFunc::ApproxMostFrequent
        ) {
            let values = groups
                .iter()
                .map(|g| match g.values.get(index) {
                    Some(FinalAggregateValue::MapAgg(pairs)) => Ok(pairs.clone()),
                    _ => Err(exec_err("invalid final map aggregate state")),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(kaveon_exec::aggregate::map_agg_column(
                values,
                &output_types[index],
            )?);
        } else if matches!(aggregate.func, AggFunc::Histogram) {
            let values = groups
                .iter()
                .map(|g| match g.values.get(index) {
                    Some(FinalAggregateValue::Histogram(pairs)) => Ok(pairs.clone()),
                    _ => Err(exec_err("invalid final histogram state")),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(kaveon_exec::aggregate::histogram_column(
                values,
                &output_types[index],
            )?);
        } else if let DataType::List(field) = &output_types[index] {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::ArrayList(value)) => Ok(value.clone()),
                    _ => Err(exec_err(
                        "final ARRAY_AGG state layout does not match its plan",
                    )),
                })
                .collect::<Result<Vec<_>>>()?;
            let column = kaveon_exec::aggregate::array_agg_list_column(values, field.data_type())?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                output_types[index].clone(),
                true,
            ));
            columns.push(column);
        } else if matches!(aggregate.func, AggFunc::Count | AggFunc::ApproxDistinct) {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Count(value)) => Ok(*value),
                    _ => Err(exec_err(
                        "final aggregate state layout does not match its plan",
                    )),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                DataType::UInt64,
                true,
            ));
            columns.push(Arc::new(UInt64Array::from(values)) as ArrayRef);
        } else if output_types[index] == DataType::Float32 {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Numeric(value)) => Ok(*value),
                    _ => Err(exec_err(
                        "final aggregate state layout does not match its plan",
                    )),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                DataType::Float32,
                true,
            ));
            columns.push(Arc::new(Float32Array::from(
                values
                    .into_iter()
                    .map(|value| value.map(|v| v as f32))
                    .collect::<Vec<_>>(),
            )) as ArrayRef);
        } else {
            let values = groups
                .iter()
                .map(|group| match group.values.get(index) {
                    Some(FinalAggregateValue::Numeric(value)) => Ok(*value),
                    _ => Err(exec_err(
                        "final aggregate state layout does not match its plan",
                    )),
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push(Field::new(
                aggregate_output_name(aggregate),
                DataType::Float64,
                true,
            ));
            columns.push(Arc::new(Float64Array::from(values)) as ArrayRef);
        }
    }
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

fn aggregate_output_name(aggregate: &AggExpr) -> String {
    aggregate.output_name()
}

fn group_column(
    groups: &[kaveon_exec::aggregate::FinalizedAggregateGroup],
    index: usize,
    data_type: &DataType,
) -> Result<ArrayRef> {
    let keys = groups
        .iter()
        .map(|group| {
            group
                .group_keys
                .get(index)
                .cloned()
                .ok_or_else(|| exec_err("missing final group key"))
        })
        .collect::<Result<Vec<_>>>()?;
    kaveon_exec::aggregate::aggregate_key_column(&keys, data_type)
}

#[allow(clippy::too_many_arguments)] // Shared fragment compilation context includes measured scan handles.
fn compile_input(
    node: &FragmentNode,
    index: usize,
    nodes: &HashMap<FragmentNodeId, &FragmentNode>,
    catalog: &CatalogManager,
    exchanges: &dyn ExchangeInputProvider,
    scan_partition: ScanPartition,
    memory: Option<&QueryMemoryPool>,
    scan_metrics: &mut Vec<kaveon_storage::ScanMetrics>,
) -> Result<Box<dyn BatchOperator>> {
    compile_node(
        node.inputs[index],
        nodes,
        catalog,
        exchanges,
        scan_partition,
        memory,
        scan_metrics,
    )
}

fn expression_column(expression: &Expr) -> Result<String> {
    match expression {
        Expr::Column(column) => Ok(column.clone()),
        Expr::Star => Ok("*".into()),
        _ => Err(exec_err("fragment key must be a column reference")),
    }
}

fn sort_expressions(keys: &[kaveon_core::SortSpec]) -> Vec<SortExpr> {
    keys.iter()
        .map(|key| {
            SortExpr::new(key.expression.clone(), key.ascending).with_nulls_first(key.nulls_first)
        })
        .collect()
}

fn join_type(join_type: kaveon_core::JoinType) -> Result<JoinType> {
    match join_type {
        kaveon_core::JoinType::Inner => Ok(JoinType::Inner),
        kaveon_core::JoinType::Left => Ok(JoinType::Left),
        kaveon_core::JoinType::Right => Ok(JoinType::Right),
        kaveon_core::JoinType::Full => Ok(JoinType::Full),
        kaveon_core::JoinType::Cross => Ok(JoinType::Cross),
        kaveon_core::JoinType::Semi => Ok(JoinType::Semi),
        kaveon_core::JoinType::Anti => Ok(JoinType::Anti),
    }
}

fn local_path(uri: &str) -> Result<PathBuf> {
    let path = uri.strip_prefix("file://").unwrap_or(uri);
    // `file:///C:/...` is the canonical URI emitted by the coordinator on
    // Windows; the leading slash is not part of the drive-qualified path.
    let path = if path.as_bytes().get(1) == Some(&b':') {
        path.strip_prefix('/').unwrap_or(path)
    } else if path.starts_with('/') && path.as_bytes().get(2) == Some(&b':') {
        &path[1..]
    } else {
        path
    };
    if path.is_empty() {
        return Err(exec_err("fragment scan source path cannot be empty"));
    }
    Ok(PathBuf::from(path))
}

fn collect(
    operator: &mut dyn BatchOperator,
    memory: Option<&QueryMemoryPool>,
) -> Result<(Vec<RecordBatch>, Vec<kaveon_core::MemoryReservation>)> {
    let account = memory
        .map(|pool| pool.operator("fragment-result-retention"))
        .transpose()?;
    let mut batches = Vec::new();
    let mut reservations = Vec::new();
    let mut pending: Option<RecordBatch> = None;
    loop {
        let next = operator.next_batch()?;
        if let Some(batch) = pending.take() {
            let bytes = batch.get_array_memory_size() as u64;
            if bytes > 0
                && let Some(account) = &account
            {
                reservations.push(account.reserve(bytes)?);
            }
            batches.push(batch);
        }
        let Some(batch) = next else {
            break;
        };
        pending = Some(batch);
    }
    if let Some(batch) = pending {
        let bytes = batch.get_array_memory_size() as u64;
        if bytes > 0
            && let Some(account) = &account
        {
            reservations.push(account.reserve(bytes)?);
        }
        batches.push(batch);
    }
    Ok((batches, reservations))
}

/// Drive `operator` to its end, routing every batch to its output
/// partition through `sink`. Returns the partition count and the hash
/// partitioning cost.
fn stream_partitions(
    operator: &mut dyn BatchOperator,
    schema: &SchemaRef,
    partitioning: &Partitioning,
    sink: &mut ExchangeSink<'_>,
) -> Result<(usize, HashPartitionMetrics)> {
    let mut metrics = HashPartitionMetrics::default();
    match partitioning {
        Partitioning::Single | Partitioning::Broadcast => {
            while let Some(batch) = operator.next_batch()? {
                sink(0, &batch)?;
            }
            Ok((1, metrics))
        }
        Partitioning::RoundRobin { partition_count } => {
            let mut index = 0usize;
            while let Some(batch) = operator.next_batch()? {
                sink(index % partition_count, &batch)?;
                index += 1;
            }
            Ok((*partition_count, metrics))
        }
        Partitioning::Hash {
            columns,
            partition_count,
        } => {
            let partitioner = HashPartitioner::try_new(schema, columns, *partition_count)?;
            while let Some(batch) = operator.next_batch()? {
                let (partitioned, batch_metrics) = partitioner.partition_profiled(&batch)?;
                metrics.hash_us = metrics.hash_us.saturating_add(batch_metrics.hash_us);
                metrics.copy_us = metrics.copy_us.saturating_add(batch_metrics.copy_us);
                metrics.copy_allocations = metrics
                    .copy_allocations
                    .saturating_add(batch_metrics.copy_allocations);
                metrics.copied_bytes = metrics
                    .copied_bytes
                    .saturating_add(batch_metrics.copied_bytes);
                for (partition, batch) in partitioned.into_iter().enumerate() {
                    if batch.num_rows() > 0 {
                        sink(partition, &batch)?;
                    }
                }
            }
            Ok((*partition_count, metrics))
        }
    }
}

struct BatchInput {
    schema: SchemaRef,
    batches: VecDeque<RecordBatch>,
    _memory: Vec<kaveon_core::MemoryReservation>,
}

impl BatchInput {
    fn new(schema: SchemaRef, batches: Vec<RecordBatch>) -> Self {
        Self {
            schema,
            batches: batches.into(),
            _memory: Vec::new(),
        }
    }

    fn with_memory(
        schema: SchemaRef,
        batches: Vec<RecordBatch>,
        memory: Option<&QueryMemoryPool>,
    ) -> Result<Self> {
        let mut input = Self::new(schema, batches);
        if let Some(memory) = memory {
            let account = memory.operator("fragment-retained-batches")?;
            for batch in &input.batches {
                input
                    ._memory
                    .push(account.reserve(batch.get_array_memory_size() as u64)?);
            }
        }
        Ok(input)
    }
}

impl BatchOperator for BatchInput {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        Ok(self.batches.pop_front())
    }
}

fn exec_err(message: impl Into<String>) -> KaveonError {
    KaveonError::Execution(message.into())
}

fn parse_direct_grouped_exchange(value: Option<&str>) -> Result<bool> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        // Container manifests commonly render an unset optional variable as
        // an empty string. Keep the documented default in that case.
        return Ok(true);
    };
    if ["off", "0", "false", "no", "disabled"]
        .iter()
        .any(|disabled| value.eq_ignore_ascii_case(disabled))
    {
        return Ok(false);
    }
    if ["on", "1", "true", "yes", "enabled"]
        .iter()
        .any(|enabled| value.eq_ignore_ascii_case(enabled))
    {
        return Ok(true);
    }
    Err(exec_err("KAVEON_DIRECT_GROUPED_EXCHANGE must be on or off"))
}

#[cfg(test)]
mod tests {
    use kaveon_exec::aggregate::AggregateValue;
    use std::fs::{self, File};
    use std::sync::Arc;

    use arrow::array::{
        Array, AsArray, DictionaryArray, Int32Array, Int64Array, StringArray, UInt64Array,
    };
    use arrow::datatypes::{DataType, Field, Int32Type, Schema};
    use kaveon_core::{
        AggregateSpec, BinaryOp, EXECUTABLE_FRAGMENT_VERSION, ExchangeInput, ExchangeOutput,
        FragmentNode, JoinSpec, ScalarValue, ScanSpec, ScanTable, SortSpec, StageId,
    };
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;

    use super::*;

    #[test]
    fn direct_grouped_exchange_defaults_on_for_unset_and_empty_values() {
        for value in [None, Some(""), Some("  ")] {
            assert!(parse_direct_grouped_exchange(value).unwrap());
        }
    }

    #[test]
    fn direct_grouped_exchange_accepts_explicit_case_insensitive_switches() {
        for value in [
            "on", "ON", "true", "True", "1", "yes", "YES", "enabled", "Enabled",
        ] {
            assert!(
                parse_direct_grouped_exchange(Some(value)).unwrap(),
                "{value}"
            );
        }
        for value in [
            "off", "OFF", "false", "False", "0", "no", "NO", "disabled", "Disabled",
        ] {
            assert!(
                !parse_direct_grouped_exchange(Some(value)).unwrap(),
                "{value}"
            );
        }
        assert!(parse_direct_grouped_exchange(Some("sometimes")).is_err());
    }

    #[test]
    fn delta_parallel_reader_limits_are_bounded_and_default_to_serial() {
        assert_eq!(
            parse_delta_parallel_readers(None, "KAVEON_LOCAL_DELTA_PARALLEL_READERS").unwrap(),
            1
        );
        assert_eq!(
            parse_delta_parallel_readers(Some("4"), "KAVEON_LOCAL_DELTA_PARALLEL_READERS").unwrap(),
            4
        );
        for value in ["", "0", "5", "four"] {
            assert!(
                parse_delta_parallel_readers(Some(value), "KAVEON_LOCAL_DELTA_PARALLEL_READERS")
                    .is_err()
            );
        }
    }

    #[test]
    fn serial_reader_wrapper_reports_observed_single_reader_call() {
        struct OneBatchSource {
            schema: SchemaRef,
            batch: Option<RecordBatch>,
        }

        impl BatchSource for OneBatchSource {
            fn schema(&self) -> &SchemaRef {
                &self.schema
            }

            fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
                Ok(self.batch.take())
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1_i64]))],
        )
        .unwrap();
        let metrics = ScanMetrics::default();
        let source = Box::new(OneBatchSource {
            schema,
            batch: Some(batch),
        });
        let mut source = observe_reader_calls(source, metrics.clone());

        assert!(source.next_batch().unwrap().is_some());
        assert_eq!(metrics.snapshot().max_concurrent_reader_calls, 1);
        assert!(source.next_batch().unwrap().is_none());
        assert_eq!(metrics.snapshot().max_concurrent_reader_calls, 1);
    }

    #[test]
    fn dictionary_candidates_include_only_text_equality_conjuncts() {
        let mut candidates = vec!["country".to_owned()];
        append_text_equality_candidates(
            &mut candidates,
            Some(&StoragePredicate::And(vec![
                StoragePredicate::Compare {
                    column: "region".to_owned(),
                    op: CompareOp::Eq,
                    value: ScalarValue::Utf8("Europe".to_owned()),
                },
                StoragePredicate::Compare {
                    column: "country".to_owned(),
                    op: CompareOp::Eq,
                    value: ScalarValue::Utf8("France".to_owned()),
                },
                StoragePredicate::Compare {
                    column: "actions".to_owned(),
                    op: CompareOp::Gt,
                    value: ScalarValue::Int64(0),
                },
                StoragePredicate::In {
                    column: "surface".to_owned(),
                    values: vec![ScalarValue::Utf8("chat".to_owned())],
                },
            ])),
            &["country"],
        );
        assert_eq!(candidates, ["country", "region"]);

        let mut aggregate_input = vec!["country".to_owned()];
        append_text_equality_candidates(
            &mut aggregate_input,
            Some(&StoragePredicate::Compare {
                column: "region".to_owned(),
                op: CompareOp::Eq,
                value: ScalarValue::Utf8("Europe".to_owned()),
            }),
            &["region"],
        );
        assert_eq!(aggregate_input, ["country"]);
    }

    #[test]
    fn filtered_partial_aggregate_keeps_dictionary_grouping_candidates() {
        let scan = node(
            1,
            vec![],
            FragmentOperator::Scan(ScanSpec {
                source_uri: "file:///events".into(),
                format: DataFormat::Delta,
                delta_version: Some(1),
                iceberg_snapshot_id: None,
                table: ScanTable {
                    catalog: "lake".into(),
                    schema: "public".into(),
                    table: "events".into(),
                },
                projection: vec!["country".into(), "region".into(), "queries_run".into()],
                predicate: Some(StoragePredicate::Compare {
                    column: "region".into(),
                    op: CompareOp::Eq,
                    value: ScalarValue::Utf8("Europe".into()),
                }),
                listing: None,
                assigned_splits: vec![],
                batch_size_rows: None,
            }),
        );
        let filter = node(
            2,
            vec![1],
            FragmentOperator::Filter {
                predicate: Expr::BinaryOp {
                    left: Box::new(Expr::Column("region".into())),
                    op: BinaryOp::Eq,
                    right: Box::new(Expr::Literal(ScalarValue::Utf8("Europe".into()))),
                },
            },
        );
        let aggregate = node(
            3,
            vec![2],
            FragmentOperator::Aggregate {
                mode: AggregateMode::Partial,
                group_by: vec![kaveon_core::NamedExpr {
                    name: "country".into(),
                    expression: Expr::Column("country".into()),
                }],
                aggregates: vec![AggregateSpec {
                    function: AggregateFunction::Sum,
                    argument: Some(Expr::Column("queries_run".into())),
                    output: "queries_run_sum".into(),
                    distinct: false,
                    percentiles: None,
                    string_agg_order_desc: None,
                    array_agg_order_by: None,
                    array_agg_filter: None,
                }],
            },
        );
        let owned = [scan.clone(), filter.clone(), aggregate.clone()]
            .into_iter()
            .map(|node| (node.id, node))
            .collect::<HashMap<_, _>>();
        let borrowed = owned
            .iter()
            .map(|(id, node)| (*id, node))
            .collect::<HashMap<_, _>>();

        assert_eq!(
            direct_grouping_keys(FragmentNodeId(1), &borrowed),
            ["country", "region"]
        );

        // The planner materializes expressions such as SUM(price * qty)
        // in a projection between the scan and the partial aggregate.
        for (argument, expected) in [("amount", vec!["country"]), ("t.country", vec![])] {
            let projected = node(
                5,
                vec![2],
                FragmentOperator::Project {
                    expressions: vec![
                        kaveon_core::NamedExpr {
                            name: "country".into(),
                            expression: Expr::Alias {
                                expr: Box::new(Expr::Column("country".into())),
                                name: "country".into(),
                            },
                        },
                        kaveon_core::NamedExpr {
                            name: "queries_run".into(),
                            expression: Expr::Function {
                                name: "ABS".into(),
                                args: vec![Expr::Column(argument.into())],
                            },
                        },
                    ],
                },
            );
            let mut partial = aggregate.clone();
            partial.inputs = vec![projected.id];
            let nodes = [&scan, &filter, &projected, &partial]
                .into_iter()
                .map(|n| (n.id, n))
                .collect();
            assert_eq!(direct_grouping_keys(scan.id, &nodes), expected);
        }
        let competing = node(4, vec![1], FragmentOperator::Limit { limit: 10 });
        let branched = [
            owned[&FragmentNodeId(1)].clone(),
            owned[&FragmentNodeId(2)].clone(),
            owned[&FragmentNodeId(3)].clone(),
            competing,
        ]
        .into_iter()
        .map(|node| (node.id, node))
        .collect::<HashMap<_, _>>();
        let branched_borrowed = branched
            .iter()
            .map(|(id, node)| (*id, node))
            .collect::<HashMap<_, _>>();
        assert!(direct_grouping_keys(FragmentNodeId(1), &branched_borrowed).is_empty());
    }

    struct Inputs {
        values: HashMap<ExchangeId, RecordBatch>,
    }

    struct BatchInputs {
        values: HashMap<ExchangeId, Vec<RecordBatch>>,
    }

    impl ExchangeInputProvider for BatchInputs {
        fn read(&self, exchange_id: &ExchangeId) -> Result<ExchangeBatches> {
            let batches = self
                .values
                .get(exchange_id)
                .ok_or_else(|| exec_err("missing test exchange"))?
                .clone();
            let schema = batches
                .first()
                .map(RecordBatch::schema)
                .ok_or_else(|| exec_err("test exchange requires a schema batch"))?;
            Ok(ExchangeBatches { schema, batches })
        }
    }

    impl ExchangeInputProvider for Inputs {
        fn read(&self, exchange_id: &ExchangeId) -> Result<ExchangeBatches> {
            let batch = self
                .values
                .get(exchange_id)
                .ok_or_else(|| exec_err("missing test exchange"))?;
            Ok(ExchangeBatches {
                schema: batch.schema(),
                batches: vec![batch.clone()],
            })
        }
    }

    fn input_batch() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Int64, false),
            Field::new("value", DataType::Int64, false),
        ]));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 1, 3])),
                Arc::new(Int64Array::from(vec![10, 40, 30, 20])),
            ],
        )
        .unwrap()
    }

    fn inputs() -> Inputs {
        Inputs {
            values: HashMap::from([(ExchangeId("input".into()), input_batch())]),
        }
    }

    #[test]
    fn array_agg_filter_binds_for_partial_and_is_absent_from_final_merge() {
        let schema = Schema::new(vec![
            Field::new("v", DataType::Int64, true),
            Field::new("keep", DataType::Boolean, true),
        ]);
        let aggregate = AggregateSpec {
            function: AggregateFunction::ArrayAgg,
            argument: Some(Expr::Column("v".into())),
            output: "array_agg_v".into(),
            percentiles: None,
            distinct: false,
            string_agg_order_desc: None,
            array_agg_order_by: None,
            array_agg_filter: Some(Expr::Column("keep".into())),
        };

        let (_, partial) = aggregate_bindings(&[], std::slice::from_ref(&aggregate), Some(&schema))
            .expect("partial input binds the BOOLEAN filter column");
        assert_eq!(partial[0].array_agg_filter.as_deref(), Some("keep"));

        let (_, final_merge) = aggregate_bindings(&[], &[aggregate], None)
            .expect("final merge does not bind a raw-row predicate");
        assert_eq!(final_merge[0].array_agg_filter, None);
    }

    fn first_partition() -> ScanPartition {
        ScanPartition::new(0, 1).unwrap()
    }

    fn node(id: u32, inputs: Vec<u32>, operator: FragmentOperator) -> FragmentNode {
        FragmentNode {
            id: FragmentNodeId(id),
            inputs: inputs.into_iter().map(FragmentNodeId).collect(),
            operator,
        }
    }

    #[test]
    fn exact_scalar_integer_sum_allows_ordered_delta_read_ahead() {
        let schema = Schema::new(vec![Field::new("actions", DataType::Int64, true)]);
        let scan = node(
            1,
            vec![],
            FragmentOperator::Scan(kaveon_core::ScanSpec {
                source_uri: "file:///events".into(),
                format: DataFormat::Delta,
                delta_version: Some(1),
                iceberg_snapshot_id: None,
                table: kaveon_core::ScanTable {
                    catalog: "lake".into(),
                    schema: "public".into(),
                    table: "events".into(),
                },
                projection: vec!["actions".into()],
                predicate: None,
                listing: None,
                assigned_splits: vec![],
                batch_size_rows: None,
            }),
        );
        let sum = AggregateSpec {
            function: AggregateFunction::Sum,
            argument: Some(Expr::Column("actions".into())),
            output: "sum_actions".into(),
            distinct: false,
            percentiles: None,
            string_agg_order_desc: None,
            array_agg_order_by: None,
            array_agg_filter: None,
        };
        let aggregate = node(
            2,
            vec![1],
            FragmentOperator::Aggregate {
                mode: AggregateMode::Partial,
                group_by: vec![],
                aggregates: vec![sum.clone()],
            },
        );
        let nodes = [scan.clone(), aggregate.clone()]
            .into_iter()
            .map(|node| (node.id, node))
            .collect::<HashMap<_, _>>();
        let borrowed = nodes
            .iter()
            .map(|(id, node)| (*id, node))
            .collect::<HashMap<_, _>>();

        assert!(delta_read_ahead_is_exact(
            FragmentNodeId(1),
            &borrowed,
            &schema
        ));

        let filter = node(
            2,
            vec![1],
            FragmentOperator::Filter {
                predicate: Expr::BinaryOp {
                    left: Box::new(Expr::Column("region".into())),
                    op: BinaryOp::Eq,
                    right: Box::new(Expr::Literal(ScalarValue::Utf8("Europe".into()))),
                },
            },
        );
        let filtered_aggregate = node(
            3,
            vec![2],
            FragmentOperator::Aggregate {
                mode: AggregateMode::Partial,
                group_by: vec![],
                aggregates: vec![sum],
            },
        );
        let filtered_nodes = [scan.clone(), filter.clone(), filtered_aggregate.clone()]
            .into_iter()
            .map(|node| (node.id, node))
            .collect::<HashMap<_, _>>();
        let filtered_borrowed = filtered_nodes
            .iter()
            .map(|(id, node)| (*id, node))
            .collect::<HashMap<_, _>>();
        assert!(delta_read_ahead_is_exact(
            FragmentNodeId(1),
            &filtered_borrowed,
            &schema
        ));

        let competing_consumer = node(4, vec![1], FragmentOperator::Limit { limit: 1 });
        let projected = node(
            5,
            vec![1],
            FragmentOperator::Project {
                expressions: vec![kaveon_core::NamedExpr {
                    name: "x".into(),
                    expression: Expr::Column("actions".into()),
                }],
            },
        );
        let distinct = node(6, vec![5], FragmentOperator::Distinct);
        let eligible = |nodes: &[&FragmentNode]| {
            let graph = nodes.iter().map(|&n| (n.id, n)).collect();
            delta_read_ahead_is_exact(FragmentNodeId(1), &graph, &schema)
        };
        assert!(eligible(&[&scan, &projected, &distinct]));
        assert!(eligible(&[
            &scan,
            &node(6, vec![1], FragmentOperator::Distinct)
        ]));
        assert!(!eligible(&[
            &scan,
            &projected,
            &distinct,
            &competing_consumer
        ]));
        assert!(!eligible(&[
            &scan,
            &projected,
            &distinct,
            &node(7, vec![5], FragmentOperator::Limit { limit: 1 })
        ]));
        let mut computed = projected.clone();
        if let FragmentOperator::Project { expressions } = &mut computed.operator {
            expressions[0].expression = Expr::Literal(ScalarValue::Utf8("x".into()));
        }
        assert!(!eligible(&[&scan, &computed, &distinct]));
        let branching_nodes = [scan, filter, filtered_aggregate, competing_consumer]
            .into_iter()
            .map(|node| (node.id, node))
            .collect::<HashMap<_, _>>();
        let branching_borrowed = branching_nodes
            .iter()
            .map(|(id, node)| (*id, node))
            .collect::<HashMap<_, _>>();
        assert!(!delta_read_ahead_is_exact(
            FragmentNodeId(1),
            &branching_borrowed,
            &schema
        ));

        let floating_schema = Schema::new(vec![Field::new("actions", DataType::Float64, true)]);
        assert!(!delta_read_ahead_is_exact(
            FragmentNodeId(1),
            &borrowed,
            &floating_schema
        ));
    }

    #[test]
    fn executes_exchange_filter_top_n_and_hash_output() {
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(1),
            root: FragmentNodeId(4),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("input".into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Filter {
                        predicate: Expr::BinaryOp {
                            left: Box::new(Expr::Column("value".into())),
                            op: BinaryOp::Gt,
                            right: Box::new(Expr::Literal(ScalarValue::Int64(15))),
                        },
                    },
                ),
                node(
                    3,
                    vec![2],
                    FragmentOperator::TopN {
                        keys: vec![SortSpec {
                            expression: Expr::Column("value".into()),
                            ascending: false,
                            nulls_first: false,
                        }],
                        limit: 2,
                    },
                ),
                node(
                    4,
                    vec![3],
                    FragmentOperator::ExchangeOutput(ExchangeOutput {
                        exchange_id: ExchangeId("output".into()),
                        partitioning: Partitioning::Hash {
                            columns: vec!["key".into()],
                            partition_count: 2,
                        },
                    }),
                ),
            ],
        };

        let execution = execute_fragment(
            &fragment,
            &CatalogManager::new("test", "default"),
            &inputs(),
            first_partition(),
        )
        .unwrap();
        let output = &execution.exchange_outputs[&ExchangeId("output".into())];
        assert_eq!(output.schema, input_batch().schema());
        assert_eq!(output.partitions.len(), 2);
        assert_eq!(
            output
                .partitions
                .iter()
                .flatten()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            2
        );
    }

    #[test]
    fn preserves_schema_for_empty_root_result() {
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(4),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("input".into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Filter {
                        predicate: Expr::BinaryOp {
                            left: Box::new(Expr::Column("value".into())),
                            op: BinaryOp::Gt,
                            right: Box::new(Expr::Literal(ScalarValue::Int64(100))),
                        },
                    },
                ),
            ],
        };

        let execution = execute_fragment(
            &fragment,
            &CatalogManager::new("test", "default"),
            &inputs(),
            first_partition(),
        )
        .unwrap();
        assert_eq!(execution.result_schema, input_batch().schema());
        assert_eq!(execution.result_batches.len(), 1);
        assert_eq!(execution.result_batches[0].num_rows(), 0);
        assert_eq!(execution.result_batches[0].schema(), input_batch().schema());
    }

    #[test]
    fn preserves_schema_for_empty_exchange_partitions() {
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(5),
            root: FragmentNodeId(3),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("input".into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Filter {
                        predicate: Expr::BinaryOp {
                            left: Box::new(Expr::Column("value".into())),
                            op: BinaryOp::Gt,
                            right: Box::new(Expr::Literal(ScalarValue::Int64(100))),
                        },
                    },
                ),
                node(
                    3,
                    vec![2],
                    FragmentOperator::ExchangeOutput(ExchangeOutput {
                        exchange_id: ExchangeId("empty".into()),
                        partitioning: Partitioning::Hash {
                            columns: vec!["key".into()],
                            partition_count: 2,
                        },
                    }),
                ),
            ],
        };

        let execution = execute_fragment(
            &fragment,
            &CatalogManager::new("test", "default"),
            &inputs(),
            first_partition(),
        )
        .unwrap();
        let output = &execution.exchange_outputs[&ExchangeId("empty".into())];
        assert_eq!(output.schema, input_batch().schema());
        assert_eq!(output.partitions.len(), 2);
        assert!(output.partitions.iter().all(Vec::is_empty));
    }

    #[test]
    fn executes_single_grouped_aggregate() {
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(2),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("input".into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Aggregate {
                        mode: AggregateMode::Single,
                        group_by: vec![kaveon_core::NamedExpr {
                            name: "key".into(),
                            expression: Expr::Column("key".into()),
                        }],
                        aggregates: vec![AggregateSpec {
                            function: AggregateFunction::CountDistinct,
                            argument: Some(Expr::Column("value".into())),
                            output: "unique_values".into(),
                            percentiles: None,
                            distinct: false,
                            string_agg_order_desc: None,
                            array_agg_order_by: None,
                            array_agg_filter: None,
                        }],
                    },
                ),
            ],
        };

        let execution = execute_fragment(
            &fragment,
            &CatalogManager::new("test", "default"),
            &inputs(),
            first_partition(),
        )
        .unwrap();
        assert_eq!(execution.result_batches[0].num_rows(), 3);
        let counts = execution.result_batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(counts.values().iter().sum::<i64>(), 4);
    }

    #[test]
    fn partial_and_final_aggregates_preserve_weighted_and_exact_state() {
        use arrow::array::StringArray;

        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, true),
            Field::new("value", DataType::Int64, true),
        ]));
        let first = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![
                    Some("west"),
                    Some("west"),
                    Some("west"),
                    Some("east"),
                    None,
                ])),
                Arc::new(Int64Array::from(vec![
                    Some(10),
                    Some(20),
                    None,
                    Some(5),
                    Some(7),
                ])),
            ],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec![
                    Some("west"),
                    Some("west"),
                    Some("east"),
                    None,
                ])),
                Arc::new(Int64Array::from(vec![Some(100), Some(20), Some(15), None])),
            ],
        )
        .unwrap();
        let aggregates = vec![
            AggregateSpec {
                function: AggregateFunction::Count,
                argument: Some(Expr::Column("value".into())),
                output: "count_value".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            AggregateSpec {
                function: AggregateFunction::Sum,
                argument: Some(Expr::Column("value".into())),
                output: "sum_value".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            AggregateSpec {
                function: AggregateFunction::Min,
                argument: Some(Expr::Column("value".into())),
                output: "min_value".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            AggregateSpec {
                function: AggregateFunction::Max,
                argument: Some(Expr::Column("value".into())),
                output: "max_value".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            AggregateSpec {
                function: AggregateFunction::Avg,
                argument: Some(Expr::Column("value".into())),
                output: "avg_value".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            AggregateSpec {
                function: AggregateFunction::CountDistinct,
                argument: Some(Expr::Column("value".into())),
                output: "distinct_value".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
        ];
        let fragment = |mode, exchange: &str| ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(20),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId(exchange.into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Aggregate {
                        mode,
                        group_by: vec![kaveon_core::NamedExpr {
                            name: "key".into(),
                            expression: Expr::Column("key".into()),
                        }],
                        aggregates: aggregates.clone(),
                    },
                ),
            ],
        };
        let partial = |batch| {
            execute_fragment(
                &fragment(AggregateMode::Partial, "raw"),
                &CatalogManager::new("test", "default"),
                &BatchInputs {
                    values: HashMap::from([(ExchangeId("raw".into()), vec![batch])]),
                },
                first_partition(),
            )
            .unwrap()
            .result_batches
            .remove(0)
        };
        let partials = vec![partial(first), partial(second)];
        let result = execute_fragment(
            &fragment(AggregateMode::Final, "states"),
            &CatalogManager::new("test", "default"),
            &BatchInputs {
                values: HashMap::from([(ExchangeId("states".into()), partials)]),
            },
            first_partition(),
        )
        .unwrap()
        .result_batches
        .remove(0);
        let key = result
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let west = (0..result.num_rows())
            .find(|row| !key.is_null(*row) && key.value(*row) == "west")
            .unwrap();
        assert_eq!(
            result
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(west),
            4
        );
        assert_eq!(
            result
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(west),
            150
        );
        assert_eq!(
            result
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(west),
            10
        );
        assert_eq!(
            result
                .column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(west),
            100
        );
        assert_eq!(
            result
                .column(5)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap()
                .value(west),
            37.5
        );
        assert_eq!(
            result
                .column(6)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(west),
            3
        );
        assert!((0..result.num_rows()).any(|row| key.is_null(row)));
    }

    #[test]
    fn distributed_boolean_bitwise_and_regression_aggregates_merge_partials() {
        use arrow::array::StringArray;
        let pair = |x: f32| {
            let values = |v: f32| {
                Arc::new(arrow::array::Float32Array::from(vec![Some(v), None])) as ArrayRef
            };
            Arc::new(arrow::array::StructArray::from(vec![
                (
                    Arc::new(Field::new("y", DataType::Float32, true)),
                    values(2.0 * x + 3.0),
                ),
                (
                    Arc::new(Field::new("x", DataType::Float32, true)),
                    values(x),
                ),
            ])) as ArrayRef
        };

        let entry = |key: i64| {
            Arc::new(arrow::array::StructArray::from(vec![
                (
                    Arc::new(Field::new("k", DataType::Int64, true)),
                    Arc::new(arrow::array::Int64Array::from(vec![Some(key), None])) as ArrayRef,
                ),
                (
                    Arc::new(Field::new("v", DataType::Utf8, true)),
                    Arc::new(StringArray::from(vec![
                        if key == 1 { Some("one") } else { None },
                        Some("ignored"),
                    ])) as ArrayRef,
                ),
            ])) as ArrayRef
        };
        let number = |s: &str| kaveon_exec::number::column(vec![Some(s.into()), None]).unwrap();
        let maps = |key: i64| {
            let mut map = arrow::array::MapBuilder::new(
                None,
                arrow::array::Int64Builder::new(),
                arrow::array::StringBuilder::new(),
            );
            map.keys().append_value(0);
            map.values().append_value("shared");
            map.keys().append_value(key);
            if key == 1 {
                map.values().append_value("one");
            } else {
                map.values().append_null();
            }
            map.append(true).unwrap();
            map.append(false).unwrap();
            Arc::new(map.finish()) as ArrayRef
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new("source_map", maps(1).data_type().clone(), true),
            Field::new("key", DataType::Utf8, false),
            Field::new("active", DataType::Boolean, true),
            Field::new("flags", DataType::Int64, true),
            Field::new("pair", pair(0.0).data_type().clone(), false),
            Field::new("entry", entry(1).data_type().clone(), false),
            Field::new(
                "months",
                DataType::Interval(arrow::datatypes::IntervalUnit::YearMonth),
                true,
            ),
            Field::new(
                "elapsed",
                DataType::Duration(arrow::datatypes::TimeUnit::Microsecond),
                true,
            ),
            Field::new("amount", number("1").data_type().clone(), true),
        ]));
        let first = RecordBatch::try_new(
            schema.clone(),
            vec![
                maps(1),
                Arc::new(StringArray::from(vec![Some("west"), Some("east")])) as ArrayRef,
                Arc::new(arrow::array::BooleanArray::from(vec![Some(true), None])) as ArrayRef,
                Arc::new(arrow::array::Int64Array::from(vec![
                    Some(i64::MIN | 13),
                    None,
                ])),
                pair(1.0),
                entry(1),
                Arc::new(arrow::array::IntervalYearMonthArray::from(vec![
                    Some(-1),
                    None,
                ])),
                Arc::new(arrow::array::DurationMicrosecondArray::from(vec![
                    Some(1000),
                    None,
                ])),
                number("1e50"),
            ],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            schema,
            vec![
                maps(2),
                Arc::new(StringArray::from(vec![Some("west"), Some("east")])) as ArrayRef,
                Arc::new(arrow::array::BooleanArray::from(vec![Some(false), None])) as ArrayRef,
                Arc::new(arrow::array::Int64Array::from(vec![
                    Some(i64::MIN | 6),
                    None,
                ])),
                pair(3.0),
                entry(2),
                Arc::new(arrow::array::IntervalYearMonthArray::from(vec![
                    Some(-2),
                    None,
                ])),
                Arc::new(arrow::array::DurationMicrosecondArray::from(vec![
                    Some(2000),
                    None,
                ])),
                number("1"),
            ],
        )
        .unwrap();
        let mut aggregates = vec![
            AggregateSpec {
                function: AggregateFunction::BoolAnd,
                argument: Some(Expr::Column("active".into())),
                output: "all_active".into(),
                distinct: false,
                percentiles: None,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            AggregateSpec {
                function: AggregateFunction::BoolOr,
                argument: Some(Expr::Column("active".into())),
                output: "any_active".into(),
                distinct: false,
                percentiles: None,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
        ];
        for (function, output) in [
            (AggregateFunction::BitwiseAnd, "flags_and"),
            (AggregateFunction::BitwiseOr, "flags_or"),
            (AggregateFunction::BitwiseXor, "flags_xor"),
        ] {
            aggregates.push(AggregateSpec {
                function,
                output: output.into(),
                argument: Some(Expr::Column("flags".into())),
                ..aggregates[0].clone()
            });
        }
        for (function, output) in [
            (AggregateFunction::RegrSlope, "slope"),
            (AggregateFunction::RegrIntercept, "intercept"),
            (AggregateFunction::MinBy, "lo"),
            (AggregateFunction::MaxBy, "hi"),
        ] {
            aggregates.push(AggregateSpec {
                function,
                output: output.into(),
                argument: Some(Expr::Column("pair".into())),
                ..aggregates[0].clone()
            });
        }
        aggregates.push(AggregateSpec {
            function: AggregateFunction::Histogram,
            output: "frequencies".into(),
            argument: Some(Expr::Column("flags".into())),
            ..aggregates[0].clone()
        });
        for (function, output) in [
            (AggregateFunction::Corr, "r"),
            (AggregateFunction::CovarPop, "p"),
            (AggregateFunction::CovarSamp, "s"),
        ] {
            aggregates.push(AggregateSpec {
                function,
                output: output.into(),
                argument: Some(Expr::Column("pair".into())),
                ..aggregates[0].clone()
            });
        }
        aggregates.push(AggregateSpec {
            function: AggregateFunction::MapAgg,
            output: "entries".into(),
            argument: Some(Expr::Column("entry".into())),
            ..aggregates[0].clone()
        });
        for (function, name) in [
            (AggregateFunction::Avg, "months"),
            (AggregateFunction::Sum, "elapsed"),
            (AggregateFunction::Sum, "amount"),
        ] {
            aggregates.push(AggregateSpec {
                function,
                output: format!("result_{name}"),
                argument: Some(Expr::Column(name.into())),
                ..aggregates[0].clone()
            });
        }
        aggregates.push(AggregateSpec {
            function: AggregateFunction::MultimapAgg,
            output: "grouped_entries".into(),
            argument: Some(Expr::Column("entry".into())),
            ..aggregates[0].clone()
        });
        aggregates.push(AggregateSpec {
            function: AggregateFunction::MapUnion,
            output: "union_entries".into(),
            argument: Some(Expr::Column("source_map".into())),
            ..aggregates[0].clone()
        });
        let fragment = |mode, exchange: &str| ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(21),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId(exchange.into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Aggregate {
                        mode,
                        group_by: vec![kaveon_core::NamedExpr {
                            name: "key".into(),
                            expression: Expr::Column("key".into()),
                        }],
                        aggregates: aggregates.clone(),
                    },
                ),
            ],
        };
        let partial = |batch| {
            execute_fragment(
                &fragment(AggregateMode::Partial, "raw-bool"),
                &CatalogManager::new("test", "default"),
                &BatchInputs {
                    values: HashMap::from([(ExchangeId("raw-bool".into()), vec![batch])]),
                },
                first_partition(),
            )
            .unwrap()
            .result_batches
            .remove(0)
        };
        let partials = vec![partial(first), partial(second)];
        let result = execute_fragment(
            &fragment(AggregateMode::Final, "bool-states"),
            &CatalogManager::new("test", "default"),
            &BatchInputs {
                values: HashMap::from([(ExchangeId("bool-states".into()), partials)]),
            },
            first_partition(),
        )
        .unwrap()
        .result_batches
        .remove(0);
        let keys = result.column(0).as_string::<i32>();
        let west = (0..result.num_rows())
            .find(|row| keys.value(*row) == "west")
            .unwrap();
        let east = (0..result.num_rows())
            .find(|row| keys.value(*row) == "east")
            .unwrap();
        let all = result.column(1).as_boolean();
        let any = result.column(2).as_boolean();
        assert!(!all.value(west));
        assert!(any.value(west));
        assert!(all.is_null(east));
        assert!(any.is_null(east));
        for (index, expected) in [i64::MIN | 4, i64::MIN | 15, 11].into_iter().enumerate() {
            let flags = result
                .column(index + 3)
                .as_primitive::<arrow::datatypes::Int64Type>();
            assert!(flags.is_null(east));
            assert_eq!(flags.value(west), expected);
        }
        for (index, expected) in [2.0_f32, 3.0, 5.0, 9.0].into_iter().enumerate() {
            let value = result
                .column(index + 6)
                .as_primitive::<arrow::datatypes::Float32Type>();
            assert_eq!(value.value(west), expected);
            assert!(value.is_null(east));
        }
        for (index, expected) in [1_f32, 2., 4.].into_iter().enumerate() {
            let values = result
                .column(index + 11)
                .as_primitive::<arrow::datatypes::Float32Type>();
            assert_eq!(values.value(west), expected);
            assert!(values.is_null(east));
        }
        let months = result
            .column(15)
            .as_primitive::<arrow::datatypes::IntervalYearMonthType>();
        let elapsed = result
            .column(16)
            .as_primitive::<arrow::datatypes::DurationMicrosecondType>();
        assert_eq!(months.value(west), -1);
        assert_eq!(elapsed.value(west), 3000);
        assert!(months.is_null(east) && elapsed.is_null(east));
        assert_eq!(
            kaveon_exec::number::strings(result.column(17)).value(west),
            format!("1{}1e0", "0".repeat(49))
        );
        assert!(result.column(17).is_null(east));
        let grouped = result
            .column(18)
            .as_any()
            .downcast_ref::<arrow::array::MapArray>()
            .unwrap();
        assert!(grouped.is_null(east));
        let entries = grouped.value(west);
        let lists = entries.column(1).as_list::<i32>();
        assert_eq!(lists.value_offsets(), &[0, 1, 2]);
        let items = lists.values().as_string::<i32>();
        assert_eq!(items.value(0), "one");
        assert!(items.is_null(1));
        let union = result
            .column(19)
            .as_any()
            .downcast_ref::<arrow::array::MapArray>()
            .unwrap();
        assert!(union.is_null(east));
        let merged = union.value(west);
        assert_eq!(
            merged
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .values()
                .as_ref(),
            &[0, 1, 2]
        );
        let text = merged.column(1).as_string::<i32>();
        assert_eq!(text.value(0), "shared");
        assert_eq!(text.value(1), "one");
        assert!(text.is_null(2));
        let map = result
            .column(14)
            .as_any()
            .downcast_ref::<arrow::array::MapArray>()
            .unwrap();
        assert!(map.is_null(east));
        let west_map = map.value(west);
        assert_eq!(
            west_map
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .values()
                .as_ref(),
            &[1, 2]
        );
        let values = west_map.column(1).as_string::<i32>();
        assert_eq!(values.value(0), "one");
        assert!(values.is_null(1));
        let histogram = result
            .column(10)
            .as_any()
            .downcast_ref::<arrow::array::MapArray>()
            .unwrap();
        assert!(histogram.is_null(east));
        let entries = histogram.value(west);
        assert_eq!(
            entries
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .values()
                .as_ref(),
            &[i64::MIN | 6, i64::MIN | 13]
        );
        assert_eq!(
            entries
                .column(1)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .values()
                .as_ref(),
            &[1, 1]
        );
    }

    #[test]
    fn partial_and_final_string_agg_merge_literal_separator_states() {
        use arrow::array::StringArray;

        let schema = Arc::new(Schema::new(vec![Field::new("name", DataType::Utf8, true)]));
        let first = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(StringArray::from(vec![Some("alpha"), None]))],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(vec![
                Some("beta"),
                Some("gamma"),
            ]))],
        )
        .unwrap();
        let aggregate = AggregateSpec {
            function: AggregateFunction::StringAgg,
            argument: Some(Expr::Function {
                name: "STRING_AGG".into(),
                args: vec![
                    Expr::Column("name".into()),
                    Expr::Literal(ScalarValue::Utf8(",".into())),
                ],
            }),
            string_agg_order_desc: None,
            array_agg_order_by: None,
            array_agg_filter: None,
            output: "joined".into(),
            percentiles: None,
            distinct: false,
        };
        let fragment = |mode, exchange: &str| ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(22),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId(exchange.into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Aggregate {
                        mode,
                        group_by: vec![],
                        aggregates: vec![aggregate.clone()],
                    },
                ),
            ],
        };
        let partials = [first, second]
            .into_iter()
            .map(|batch| {
                execute_fragment(
                    &fragment(AggregateMode::Partial, "raw"),
                    &CatalogManager::new("test", "default"),
                    &BatchInputs {
                        values: HashMap::from([(ExchangeId("raw".into()), vec![batch])]),
                    },
                    first_partition(),
                )
                .unwrap()
                .result_batches
                .remove(0)
            })
            .collect::<Vec<_>>();
        let result = execute_fragment(
            &fragment(AggregateMode::Final, "states"),
            &CatalogManager::new("test", "default"),
            &BatchInputs {
                values: HashMap::from([(ExchangeId("states".into()), partials)]),
            },
            first_partition(),
        )
        .unwrap()
        .result_batches
        .remove(0);
        let values = result
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(values.value(0), "alpha,beta,gamma");
    }

    #[test]
    fn final_empty_global_aggregate_uses_sql_identity_values() {
        let empty_state = grouped_aggregate_states_to_batch(&[]).unwrap();
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(21),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("states".into()),
                    }),
                ),
                node(
                    2,
                    vec![1],
                    FragmentOperator::Aggregate {
                        mode: AggregateMode::Final,
                        group_by: vec![],
                        aggregates: vec![
                            AggregateSpec {
                                function: AggregateFunction::Count,
                                argument: None,
                                output: "rows".into(),
                                percentiles: None,
                                distinct: false,
                                string_agg_order_desc: None,
                                array_agg_order_by: None,
                                array_agg_filter: None,
                            },
                            AggregateSpec {
                                function: AggregateFunction::Sum,
                                argument: Some(Expr::Column("value".into())),
                                output: "total".into(),
                                percentiles: None,
                                distinct: false,
                                string_agg_order_desc: None,
                                array_agg_order_by: None,
                                array_agg_filter: None,
                            },
                        ],
                    },
                ),
            ],
        };
        let result = execute_fragment(
            &fragment,
            &CatalogManager::new("test", "default"),
            &BatchInputs {
                values: HashMap::from([(ExchangeId("states".into()), vec![empty_state])]),
            },
            first_partition(),
        )
        .unwrap()
        .result_batches
        .remove(0);
        assert_eq!(
            result
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            0
        );
        assert!(result.column(1).is_null(0));
    }

    #[test]
    fn hybrid_final_aggregate_keeps_typed_null_keys_through_a_spill_and_bounds_merge_memory() {
        // 120 000 keys (one of them NULL) arriving twice, under a budget
        // that holds a fraction of them: the merge spills its table on
        // every refusal and merges each sub-partition back, so every key
        // — the NULL included, typed as the exchange typed it — counts
        // two, and the peak stays under the budget.
        let mut batches = Vec::new();
        for _ in 0..2 {
            for start in (0..120_000).step_by(4_000) {
                let groups = (start..start + 4_000)
                    .map(|key| GroupedAggregateState {
                        group_keys: vec![if key == 0 {
                            AggregateValue::Null
                        } else {
                            AggregateValue::Int64(key)
                        }],
                        states: vec![AggregateState::Count(1)],
                    })
                    .collect::<Vec<_>>();
                batches.push(
                    grouped_aggregate_states_to_typed_batch(&groups, &[DataType::Int64]).unwrap(),
                );
            }
        }
        let schema = batches[0].schema();
        let budget = 2 * 1024 * 1024;
        let pool = QueryMemoryPool::new("final-spill", budget).unwrap();
        let expressions = vec![AggExpr::new(AggFunc::Count, "*").with_alias("count")];
        let spill = kaveon_exec::spill::SpillManager::new(
            std::env::temp_dir().join("kaveon-final-spill-tests"),
            64 * 1024 * 1024,
        )
        .unwrap();
        let mut operator = hybrid_final_aggregate(
            Box::new(BatchInput::new(schema, batches)),
            vec!["key".into()],
            expressions,
            &pool,
            Some((spill.clone(), 16)),
            None,
            None,
            None,
            true,
        )
        .unwrap();
        let mut rows = 0;
        let mut nulls = 0;
        let mut units = 0;
        while let Some(batch) = operator.next_batch().unwrap() {
            units += 1;
            assert_eq!(batch.schema().field(0).data_type(), &DataType::Int64);
            rows += batch.num_rows();
            nulls += batch.column(0).null_count();
            let counts = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            assert!(counts.values().iter().all(|count| *count == 2));
        }
        assert_eq!((rows, nulls), (120_000, 1));
        assert!(units > 1, "the budget made the merge spill");
        drop(operator);
        assert_eq!(pool.snapshot().current_bytes, 0);
        assert!(pool.snapshot().peak_bytes <= budget);
        let snapshot = spill.snapshot();
        assert!(snapshot.runs_written > 0);
        assert_eq!(snapshot.compactions, 0);
        assert_eq!(snapshot.current_bytes, 0);
    }

    #[test]
    fn parallel_final_with_a_top_n_tail_matches_the_serial_merge_and_spills_on_refusal() {
        // 400 000 keys in partial rows arriving twice: the final merges on
        // several threads with the TopN inside each, and the union settles
        // to the same top rows as a serial merge and sort. Under a budget
        // the merge cannot hold, each thread spills its table and merges
        // its sub-partitions back; the TopN inside the thread sees every
        // group once, complete.
        let mut batches = Vec::new();
        for round in 0..2i64 {
            for start in (0..400_000).step_by(8_192) {
                let groups = (start..(start + 8_192).min(400_000))
                    .map(|key| GroupedAggregateState {
                        group_keys: vec![AggregateValue::Int64(key)],
                        states: vec![AggregateState::Count((key % 7 + round) as u64 + 1)],
                    })
                    .collect::<Vec<_>>();
                batches.push(
                    grouped_aggregate_states_to_typed_batch(&groups, &[DataType::Int64]).unwrap(),
                );
            }
        }
        let schema = batches[0].schema();
        let expressions = vec![AggExpr::new(AggFunc::Count, "*").with_alias("count")];
        let sort = vec![SortExpr::new(Expr::Column("count".into()), false)];
        let expected = {
            let merged = compile_final_aggregate_in_memory(
                Box::new(BatchInput::new(schema.clone(), batches.clone())),
                vec!["key".into()],
                expressions.clone(),
                None,
            )
            .unwrap();
            let mut top =
                kaveon_exec::partitioned::top_n_operator(merged, sort.clone(), 3, None).unwrap();
            top.next_batch().unwrap().unwrap()
        };
        let counts = |batch: &RecordBatch| {
            batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .to_vec()
        };
        assert_eq!(counts(&expected), vec![15, 15, 15]);
        let tail: FinalTail = Arc::new({
            let sort = sort.clone();
            move |operator, memory| {
                kaveon_exec::partitioned::top_n_operator(
                    operator,
                    sort.clone(),
                    3,
                    memory.map(|m| m.operator("topn")).transpose()?,
                )
            }
        });
        // The rows from one source on the calling thread, and from three
        // sources read on threads of their own (the exchange's payloads).
        let here = |batches: &Vec<RecordBatch>| {
            Sources::Here(Box::new(BatchInput::new(schema.clone(), batches.clone())))
        };
        let threads = |batches: &Vec<RecordBatch>| Sources::Threads {
            schema: schema.clone(),
            openers: batches
                .chunks(batches.len().div_ceil(3))
                .map(|chunk| {
                    let schema = schema.clone();
                    let chunk = chunk.to_vec();
                    Box::new(move || {
                        Ok(Box::new(kaveon_exec::local_parallel::Unreserved(Box::new(
                            BatchInput::new(schema, chunk),
                        )))
                            as Box<dyn kaveon_exec::local_parallel::ThreadSource>)
                    }) as kaveon_exec::local_parallel::SourceOpener
                })
                .collect(),
        };
        type SourcesOf<'a> = &'a dyn Fn(&Vec<RecordBatch>) -> Sources;
        let cases: [(&str, u64, SourcesOf<'_>); 4] = [
            ("roomy", 128 * 1024 * 1024, &here),
            ("tight", 12 * 1024 * 1024, &here),
            ("roomy", 128 * 1024 * 1024, &threads),
            ("tight", 12 * 1024 * 1024, &threads),
        ];
        for (name, budget, sources) in cases {
            let pool = QueryMemoryPool::new(name, budget).unwrap();
            let spill_root = std::env::temp_dir().join(format!("kaveon-final-tail-{name}"));
            let spill =
                kaveon_exec::spill::SpillManager::new(&spill_root, 1024 * 1024 * 1024).unwrap();
            // The tight budget cannot hold the merge in memory, so the
            // spill root stands in for the environment's.
            pool.shared_resource("kaveon.exec.hash-spill.v1", || Ok((spill.clone(), 16usize)))
                .unwrap();
            let merged = compile_final_aggregate_parallel(
                sources(&batches),
                vec!["key".into()],
                expressions.clone(),
                Some(&pool),
                Some(Arc::clone(&tail)),
            )
            .unwrap();
            let mut top = kaveon_exec::partitioned::top_n_operator(
                merged,
                sort.clone(),
                3,
                Some(pool.operator("outer").unwrap()),
            )
            .unwrap();
            let batch = top.next_batch().unwrap().unwrap();
            assert_eq!(counts(&batch), vec![15, 15, 15], "{name}");
            assert!(top.next_batch().unwrap().is_none());
            drop(top);
            assert_eq!(pool.snapshot().current_bytes, 0, "{name}");
            let snapshot = spill.snapshot();
            assert_eq!(snapshot.current_bytes, 0, "{name}");
            if name == "tight" {
                assert!(snapshot.runs_written > 0, "the tight budget spilled");
                assert_eq!(snapshot.compactions, 0, "{name}");
            } else {
                assert_eq!(snapshot.runs_written, 0, "the roomy budget held it");
            }
        }
    }

    #[test]
    fn final_aggregate_repeated_scalar_key_merges_without_retaining_input() {
        let batch = grouped_aggregate_states_to_typed_batch(
            &[GroupedAggregateState {
                group_keys: vec![AggregateValue::Int64(1)],
                states: vec![AggregateState::Count(1)],
            }],
            &[DataType::Int64],
        )
        .unwrap();
        let pool = QueryMemoryPool::new("final-skew", 1024 * 1024).unwrap();
        let spill = kaveon_exec::spill::SpillManager::new(
            std::env::temp_dir().join("kaveon-final-spill-tests"),
            64 * 1024 * 1024,
        )
        .unwrap();
        let mut operator = hybrid_final_aggregate(
            Box::new(BatchInput::new(batch.schema(), vec![batch; 100])),
            vec!["key".into()],
            vec![AggExpr::new(AggFunc::Count, "*")],
            &pool,
            Some((spill.clone(), 16)),
            None,
            None,
            None,
            true,
        )
        .unwrap();
        let output = operator.next_batch().unwrap().unwrap();
        assert_eq!(
            output
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            100
        );
        assert!(operator.next_batch().unwrap().is_none());
        assert_eq!(pool.snapshot().current_bytes, 0);
        assert_eq!(spill.snapshot().current_bytes, 0);
    }

    #[test]
    fn parallel_final_partitioned_text_keys_are_not_selected_twice() {
        // Text grouped-state inputs use the source-thread partitioned path.
        // Each source row is already routed to its owning final worker; a
        // second ThreadSelector would drop most rows when its hash differs.
        let make_batch = |round: u64| {
            let groups = ["Mobile", "Desktop", "Web"]
                .into_iter()
                .map(|key| GroupedAggregateState {
                    group_keys: vec![AggregateValue::Utf8(key.into())],
                    states: vec![AggregateState::Count(round + 1)],
                })
                .collect::<Vec<_>>();
            grouped_aggregate_states_to_typed_batch(&groups, &[DataType::Utf8]).unwrap()
        };
        let batches = (0..8).map(make_batch).collect::<Vec<_>>();
        let schema = batches[0].schema();
        let sources = Sources::Threads {
            schema: schema.clone(),
            openers: batches
                .chunks(2)
                .map(|chunk| {
                    let schema = schema.clone();
                    let chunk = chunk.to_vec();
                    Box::new(move || {
                        Ok(Box::new(kaveon_exec::local_parallel::Unreserved(Box::new(
                            BatchInput::new(schema, chunk),
                        )))
                            as Box<dyn kaveon_exec::local_parallel::ThreadSource>)
                    }) as kaveon_exec::local_parallel::SourceOpener
                })
                .collect(),
        };
        let pool = QueryMemoryPool::new("partitioned-text-final", 128 * 1024 * 1024).unwrap();
        let mut output = compile_final_aggregate_parallel(
            sources,
            vec!["key".into()],
            vec![AggExpr::new(AggFunc::Count, "*")],
            Some(&pool),
            None,
        )
        .unwrap();
        let mut rows = HashMap::new();
        while let Some(batch) = output.next_batch().unwrap() {
            let keys = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let counts = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            for row in 0..batch.num_rows() {
                rows.insert(keys.value(row).to_owned(), counts.value(row));
            }
        }
        assert_eq!(
            rows,
            HashMap::from([
                ("Mobile".to_owned(), 36),
                ("Desktop".to_owned(), 36),
                ("Web".to_owned(), 36),
            ])
        );
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn dictionary_partial_groups_merge_exactly_with_direct_exchange_on_and_off() {
        // Each partial batch has its own dictionary order. Include duplicate
        // logical keys within and across batches, plus a NULL key, so the
        // exchange cannot accidentally treat dictionary indices as values.
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "key",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("amount", DataType::Int64, true),
        ]));
        let input_batch = |keys: &[Option<i32>], dictionary: &[&str], amounts: &[i64]| {
            let key = DictionaryArray::<Int32Type>::try_new(
                Int32Array::from(keys.to_vec()),
                Arc::new(StringArray::from(dictionary.to_vec())),
            )
            .unwrap();
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(key), Arc::new(Int64Array::from(amounts.to_vec()))],
            )
            .unwrap()
        };
        let raw_batches = vec![
            input_batch(
                &[Some(0), Some(0), Some(1), None, Some(1)],
                &["Mobile", "Web"],
                &[1, 3, 4, 5, 8],
            ),
            input_batch(
                &[Some(0), Some(1), Some(1), None, Some(0)],
                &["Web", "Mobile"],
                &[10, 20, 30, 40, 50],
            ),
        ];
        let aggregates = vec![
            AggExpr::new(AggFunc::Count, "*"),
            AggExpr::new(AggFunc::Sum, "amount"),
        ];
        let partials = raw_batches
            .into_iter()
            .map(|batch| {
                let aggregate = HashAggregate::new(
                    Box::new(BatchInput::new(batch.schema(), vec![batch])),
                    vec!["key".into()],
                    aggregates.clone(),
                )
                .unwrap();
                let key_types = aggregate.exchanged_key_types().unwrap();
                let output_types = aggregate.output_types().unwrap();
                aggregate
                    .into_partial_batch(&key_types, &output_types)
                    .unwrap()
                    .0
            })
            .collect::<Vec<_>>();
        let expected = HashMap::from([
            (Some("Mobile".to_owned()), (4, 54)),
            (Some("Web".to_owned()), (4, 72)),
            (None, (2, 45)),
        ]);

        for direct_exchange in [true, false] {
            let schema = partials[0].schema();
            let sources = Sources::Threads {
                schema: schema.clone(),
                openers: partials
                    .iter()
                    .cloned()
                    .map(|batch| {
                        let schema = schema.clone();
                        Box::new(move || {
                            Ok(Box::new(kaveon_exec::local_parallel::Unreserved(Box::new(
                                BatchInput::new(schema, vec![batch]),
                            )))
                                as Box<dyn kaveon_exec::local_parallel::ThreadSource>)
                        }) as kaveon_exec::local_parallel::SourceOpener
                    })
                    .collect(),
            };
            let pool = QueryMemoryPool::new(
                format!("dictionary-direct-exchange-{direct_exchange}"),
                16 * 1024 * 1024,
            )
            .unwrap();
            let mut output = compile_final_aggregate_parallel_with_direct_exchange(
                sources,
                vec!["key".into()],
                aggregates.clone(),
                Some(&pool),
                None,
                Some(direct_exchange),
            )
            .unwrap();
            let mut actual = HashMap::new();
            while let Some(batch) = output.next_batch().unwrap() {
                let keys = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap();
                let counts = batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap();
                let sums = batch
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap();
                for row in 0..batch.num_rows() {
                    let key = (!keys.is_null(row)).then(|| keys.value(row).to_owned());
                    assert!(
                        actual
                            .insert(key, (counts.value(row), sums.value(row)))
                            .is_none(),
                        "duplicate final group with direct exchange {direct_exchange}"
                    );
                }
            }
            assert_eq!(actual, expected, "direct exchange {direct_exchange}");
            assert_eq!(pool.snapshot().current_bytes, 0);
        }
    }

    #[test]
    fn utf8_view_group_keys_use_the_text_partitioning_path() {
        assert!(has_text_group_key(&[DataType::Utf8View]));
        assert!(has_text_group_key(&[DataType::LargeUtf8]));
        assert!(!has_text_group_key(&[DataType::Int64]));
    }

    #[test]
    fn global_final_aggregate_streams_without_hash_partition_spill() {
        let batches = (0..4)
            .map(|value| {
                grouped_aggregate_states_to_typed_batch(
                    &[GroupedAggregateState {
                        group_keys: vec![],
                        states: vec![AggregateState::CountDistinct(AHashSet::from([
                            AggregateValue::Int64(value),
                        ]))],
                    }],
                    &[],
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let schema = batches[0].schema();
        let pool = QueryMemoryPool::new("global-final", 1024 * 1024).unwrap();
        let mut output = compile_final_aggregate(
            Box::new(BatchInput::new(schema, batches)),
            vec![],
            vec![AggExpr::new(AggFunc::Count, "value").distinct()],
            Some(&pool),
        )
        .unwrap();

        let batch = output.next_batch().unwrap().unwrap();
        assert_eq!(
            batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            4
        );
        assert!(output.next_batch().unwrap().is_none());
        drop(output);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn final_grouped_aggregate_preserves_empty_and_all_null_key_types() {
        for data_type in [
            DataType::Int32,
            DataType::Int64,
            DataType::Boolean,
            DataType::Float64,
            DataType::LargeUtf8,
            DataType::UInt64,
            DataType::Decimal128(38, 7),
            DataType::Date32,
            DataType::Date64,
            DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, Some("UTC".into())),
        ] {
            for null_group in [false, true] {
                let groups = if null_group {
                    vec![GroupedAggregateState {
                        group_keys: vec![AggregateValue::Null],
                        states: vec![AggregateState::Count(2)],
                    }]
                } else {
                    vec![]
                };
                let batch = grouped_aggregate_states_to_typed_batch(
                    &groups,
                    std::slice::from_ref(&data_type),
                )
                .unwrap();
                let input = Box::new(BatchInput::new(batch.schema(), vec![batch]));
                let mut output = compile_final_aggregate(
                    input,
                    vec!["key".into()],
                    vec![AggExpr::new(AggFunc::Count, "*")],
                    None,
                )
                .unwrap();
                assert_eq!(output.schema().field(0).data_type(), &data_type);
                let batch = output.next_batch().unwrap().unwrap();
                assert_eq!(batch.num_rows(), usize::from(null_group));
                if null_group {
                    assert_eq!(batch.column(0).null_count(), 1);
                }
            }
        }
    }

    #[test]
    fn final_grouped_aggregate_rejects_mixed_key_schemas() {
        let first = grouped_aggregate_states_to_typed_batch(&[], &[DataType::Int64]).unwrap();
        let second = grouped_aggregate_states_to_typed_batch(&[], &[DataType::Utf8]).unwrap();
        let input = Box::new(BatchInput::new(first.schema(), vec![first, second]));
        assert!(
            compile_final_aggregate(
                input,
                vec!["key".into()],
                vec![AggExpr::new(AggFunc::Count, "*")],
                None
            )
            .is_err()
        );
    }

    #[test]
    fn local_parallel_lazy_final_matches_serial_results() {
        use kaveon_exec::local_parallel::{LazyFinalAggregate, ParallelPartials};
        let batch = RecordBatch::try_from_iter(vec![(
            "v",
            Arc::new(UInt64Array::from(vec![1; 100000])) as ArrayRef,
        )])
        .unwrap();
        let expressions = vec![
            AggExpr::new(AggFunc::Sum, "v").with_alias("total"),
            AggExpr::new(AggFunc::Count, "v")
                .distinct()
                .with_alias("distinct_count"),
        ];
        let probe = HashAggregate::new(
            Box::new(BatchInput::new(batch.schema(), vec![])),
            vec![],
            expressions.clone(),
        )
        .unwrap();
        let pool = QueryMemoryPool::new("local-parallel-final", 4 * 1024 * 1024).unwrap();
        let partials = ParallelPartials::new(
            Box::new(BatchInput::new(batch.schema(), vec![batch])),
            vec![],
            expressions.clone(),
            pool.clone(),
            4,
        )
        .unwrap();
        let merge_pool = pool.clone();
        let mut operator = LazyFinalAggregate::new(
            probe.schema().clone(),
            Box::new(partials),
            Box::new(move |input| {
                compile_final_aggregate(input, vec![], expressions, Some(&merge_pool))
            }),
        );
        assert_eq!(pool.snapshot().current_bytes, 0);
        let result = operator.next_batch().unwrap().unwrap();
        assert_eq!(result.schema(), *operator.schema());
        assert_eq!(
            result
                .column(0)
                .as_any()
                .downcast_ref::<UInt64Array>()
                .unwrap()
                .value(0),
            100000
        );
        assert_eq!(
            result
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            1
        );
        assert!(operator.next_batch().unwrap().is_none());
        drop(operator);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn exact_unsigned_and_decimal_final_results_keep_types_and_overflow_checks() {
        use kaveon_exec::aggregate::{
            aggregate_output_types, grouped_aggregate_states_to_schema_batch,
        };
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(UInt64Array::from(vec![
                Some(u64::MAX - 2),
                Some(1),
                Some(1),
                None,
            ])),
            Arc::new(
                arrow::array::Decimal128Array::from(vec![
                    Some(100000000000000000001i128),
                    Some(-100000000000000000000i128),
                    Some(2),
                    Some(2),
                    None,
                ])
                .with_precision_and_scale(30, 7)
                .unwrap(),
            ),
        ];
        for array in arrays {
            let input = RecordBatch::try_from_iter(vec![("v", array)]).unwrap();
            let expressions = vec![
                AggExpr::new(AggFunc::Sum, "v").with_alias("total"),
                AggExpr::new(AggFunc::Min, "v").with_alias("low"),
                AggExpr::new(AggFunc::Max, "v").with_alias("high"),
                AggExpr::new(AggFunc::Sum, "v")
                    .distinct()
                    .with_alias("unique_total"),
            ];
            let types = aggregate_output_types(&expressions, &input.schema()).unwrap();
            let mut partials = Vec::new();
            for row in 0..input.num_rows() {
                let groups = HashAggregate::new(
                    Box::new(BatchInput::new(input.schema(), vec![input.slice(row, 1)])),
                    vec![],
                    expressions.clone(),
                )
                .unwrap()
                .into_grouped_states()
                .unwrap();
                partials
                    .push(grouped_aggregate_states_to_schema_batch(&groups, &[], &types).unwrap());
            }
            let mut final_operator = compile_final_aggregate_in_memory(
                Box::new(BatchInput::new(partials[0].schema(), partials)),
                vec![],
                expressions.clone(),
                None,
            )
            .unwrap();
            let result = final_operator.next_batch().unwrap().unwrap();
            assert_eq!(
                result
                    .schema()
                    .fields()
                    .iter()
                    .map(|f| f.data_type().clone())
                    .collect::<Vec<_>>(),
                types
            );
            if types[0] == DataType::UInt64 {
                assert_eq!(
                    result
                        .column(0)
                        .as_any()
                        .downcast_ref::<UInt64Array>()
                        .unwrap()
                        .value(0),
                    u64::MAX
                );
                assert_eq!(
                    result
                        .column(3)
                        .as_any()
                        .downcast_ref::<UInt64Array>()
                        .unwrap()
                        .value(0),
                    u64::MAX - 1
                );
            } else {
                assert_eq!(
                    result
                        .column(0)
                        .as_any()
                        .downcast_ref::<arrow::array::Decimal128Array>()
                        .unwrap()
                        .value(0),
                    5
                );
                assert_eq!(
                    result
                        .column(3)
                        .as_any()
                        .downcast_ref::<arrow::array::Decimal128Array>()
                        .unwrap()
                        .value(0),
                    3
                );
            }
            let empty = grouped_aggregate_states_to_schema_batch(&[], &[], &types).unwrap();
            let mut empty_final = compile_final_aggregate_in_memory(
                Box::new(BatchInput::new(empty.schema(), vec![empty])),
                vec![],
                expressions,
                None,
            )
            .unwrap();
            let result = empty_final.next_batch().unwrap().unwrap();
            assert!(result.columns().iter().all(|a| a.is_null(0)));
        }
    }

    #[test]
    fn distributed_real_aggregates_preserve_trino_real_result_type() {
        use kaveon_exec::aggregate::{
            aggregate_output_types, grouped_aggregate_states_to_schema_batch,
        };

        let input = RecordBatch::try_from_iter(vec![(
            "v",
            Arc::new(arrow::array::Float32Array::from(vec![
                Some(1.25_f32),
                None,
                Some(2.5_f32),
            ])) as ArrayRef,
        )])
        .unwrap();
        let expressions = vec![
            AggExpr::new(AggFunc::Sum, "v").with_alias("s"),
            AggExpr::new(AggFunc::Avg, "v").with_alias("a"),
            AggExpr::new(AggFunc::Min, "v").with_alias("lo"),
            AggExpr::new(AggFunc::Max, "v").with_alias("hi"),
        ];
        let types = aggregate_output_types(&expressions, &input.schema()).unwrap();
        assert_eq!(types, vec![DataType::Float32; 4]);

        let mut partials = Vec::new();
        for row in 0..input.num_rows() {
            let groups = HashAggregate::new(
                Box::new(BatchInput::new(input.schema(), vec![input.slice(row, 1)])),
                vec![],
                expressions.clone(),
            )
            .unwrap()
            .into_grouped_states()
            .unwrap();
            partials.push(grouped_aggregate_states_to_schema_batch(&groups, &[], &types).unwrap());
        }
        let mut final_operator = compile_final_aggregate_in_memory(
            Box::new(BatchInput::new(partials[0].schema(), partials)),
            vec![],
            expressions,
            None,
        )
        .unwrap();
        let result = final_operator.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type().clone())
                .collect::<Vec<_>>(),
            types
        );
        assert_eq!(
            result
                .columns()
                .iter()
                .map(|column| column
                    .as_any()
                    .downcast_ref::<arrow::array::Float32Array>()
                    .unwrap()
                    .value(0))
                .collect::<Vec<_>>(),
            vec![3.75_f32, 1.875_f32, 1.25_f32, 2.5_f32]
        );
    }

    #[test]
    fn distributed_statistical_aggregates_merge_stable_moments_as_double() {
        use kaveon_exec::aggregate::{
            aggregate_output_types, grouped_aggregate_states_to_schema_batch,
        };

        let input = RecordBatch::try_from_iter(vec![(
            "v",
            Arc::new(arrow::array::Float64Array::from(vec![
                Some(1_000_000_000_000.0),
                Some(1_000_000_000_001.0),
                Some(1_000_000_000_002.0),
            ])) as ArrayRef,
        )])
        .unwrap();
        let specs = vec![
            kaveon_core::AggregateSpec {
                function: AggregateFunction::StddevPop,
                argument: Some(Expr::Column("v".into())),
                output: "stddev_pop".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            kaveon_core::AggregateSpec {
                function: AggregateFunction::StddevSamp,
                argument: Some(Expr::Column("v".into())),
                output: "stddev_samp".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            kaveon_core::AggregateSpec {
                function: AggregateFunction::VariancePop,
                argument: Some(Expr::Column("v".into())),
                output: "var_pop".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
            kaveon_core::AggregateSpec {
                function: AggregateFunction::VarianceSamp,
                argument: Some(Expr::Column("v".into())),
                output: "var_samp".into(),
                percentiles: None,
                distinct: false,
                string_agg_order_desc: None,
                array_agg_order_by: None,
                array_agg_filter: None,
            },
        ];
        let (_, expressions) = aggregate_bindings(&[], &specs, Some(&input.schema())).unwrap();
        let types = aggregate_output_types(&expressions, &input.schema()).unwrap();
        assert_eq!(types, vec![DataType::Float64; 4]);

        let mut partials = Vec::new();
        for row in 0..input.num_rows() {
            let groups = HashAggregate::new(
                Box::new(BatchInput::new(input.schema(), vec![input.slice(row, 1)])),
                vec![],
                expressions.clone(),
            )
            .unwrap()
            .into_grouped_states()
            .unwrap();
            partials.push(grouped_aggregate_states_to_schema_batch(&groups, &[], &types).unwrap());
        }
        let mut final_operator = compile_final_aggregate_in_memory(
            Box::new(BatchInput::new(partials[0].schema(), partials)),
            vec![],
            expressions,
            None,
        )
        .unwrap();
        let result = final_operator.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type())
                .collect::<Vec<_>>(),
            vec![&DataType::Float64; 4]
        );
        let values = result
            .columns()
            .iter()
            .map(|column| {
                column
                    .as_primitive::<arrow::datatypes::Float64Type>()
                    .value(0)
            })
            .collect::<Vec<_>>();
        assert!((values[0] - (2.0_f64 / 3.0).sqrt()).abs() < 1e-12);
        assert!((values[1] - 1.0).abs() < 1e-12);
        assert!((values[2] - 2.0 / 3.0).abs() < 1e-12);
        assert!((values[3] - 1.0).abs() < 1e-12);
    }

    #[test]
    fn distributed_statistical_distinct_deduplicates_across_three_partials() {
        use kaveon_exec::aggregate::{
            aggregate_output_types, grouped_aggregate_states_to_schema_batch,
        };

        let input = RecordBatch::try_from_iter(vec![(
            "v",
            Arc::new(arrow::array::Float64Array::from(vec![
                Some(1.0),
                Some(1.0),
                Some(2.0),
                Some(3.0),
                None,
            ])) as ArrayRef,
        )])
        .unwrap();
        let specs = [
            (AggregateFunction::StddevSamp, "stddev_samp"),
            (AggregateFunction::VariancePop, "var_pop"),
        ]
        .into_iter()
        .map(|(function, output)| kaveon_core::AggregateSpec {
            function,
            argument: Some(Expr::Column("v".into())),
            output: output.into(),
            percentiles: None,
            distinct: true,
            string_agg_order_desc: None,
            array_agg_order_by: None,
            array_agg_filter: None,
        })
        .collect::<Vec<_>>();
        let (_, expressions) = aggregate_bindings(&[], &specs, Some(&input.schema())).unwrap();
        let types = aggregate_output_types(&expressions, &input.schema()).unwrap();

        let partitions = [vec![0, 1], vec![2, 3], vec![4]];
        let partials = partitions
            .into_iter()
            .map(|rows| {
                let batches = rows.into_iter().map(|row| input.slice(row, 1)).collect();
                let groups = HashAggregate::new(
                    Box::new(BatchInput::new(input.schema(), batches)),
                    vec![],
                    expressions.clone(),
                )
                .unwrap()
                .into_grouped_states()
                .unwrap();
                grouped_aggregate_states_to_schema_batch(&groups, &[], &types).unwrap()
            })
            .collect::<Vec<_>>();
        let schema = partials[0].schema();
        let mut final_operator = compile_final_aggregate_in_memory(
            Box::new(BatchInput::new(schema, partials)),
            vec![],
            expressions,
            None,
        )
        .unwrap();
        let result = final_operator.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type())
                .collect::<Vec<_>>(),
            vec![&DataType::Float64; 2]
        );
        let sample_stddev = result
            .column(0)
            .as_primitive::<arrow::datatypes::Float64Type>()
            .value(0);
        let population_variance = result
            .column(1)
            .as_primitive::<arrow::datatypes::Float64Type>()
            .value(0);
        assert!((sample_stddev - 1.0).abs() < 1e-12);
        assert!((population_variance - 2.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn distributed_approx_distinct_materializes_as_bigint() {
        use kaveon_exec::aggregate::{
            aggregate_output_types, grouped_aggregate_states_to_schema_batch,
        };

        let input = RecordBatch::try_from_iter(vec![(
            "v",
            Arc::new(StringArray::from(vec!["a", "b", "a", "c"])) as ArrayRef,
        )])
        .unwrap();
        let expressions = vec![AggExpr::new(AggFunc::ApproxDistinct, "v").with_alias("n")];
        let types = aggregate_output_types(&expressions, &input.schema()).unwrap();
        assert_eq!(types, vec![DataType::Int64]);

        let mut partials = Vec::new();
        for row in 0..input.num_rows() {
            let groups = HashAggregate::new(
                Box::new(BatchInput::new(input.schema(), vec![input.slice(row, 1)])),
                vec![],
                expressions.clone(),
            )
            .unwrap()
            .into_grouped_states()
            .unwrap();
            partials.push(grouped_aggregate_states_to_schema_batch(&groups, &[], &types).unwrap());
        }

        let mut final_operator = compile_final_aggregate_in_memory(
            Box::new(BatchInput::new(partials[0].schema(), partials)),
            vec![],
            expressions,
            None,
        )
        .unwrap();
        let result = final_operator.next_batch().unwrap().unwrap();
        assert_eq!(result.schema().field(0).data_type(), &DataType::Int64);
        assert_eq!(
            result
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(0),
            3
        );
    }

    #[test]
    fn decimal_final_aggregate_preserves_typed_empty_and_large_values() {
        for value in [None, Some(100000000000000000001i128)] {
            let groups = value
                .map(|sum| {
                    vec![GroupedAggregateState {
                        group_keys: vec![],
                        states: vec![AggregateState::DecimalSum {
                            sum,
                            count: 1,
                            scale: 4,
                        }],
                    }]
                })
                .unwrap_or_default();
            let batch = kaveon_exec::aggregate::grouped_aggregate_states_to_schema_batch(
                &groups,
                &[],
                &[DataType::Decimal128(38, 4)],
            )
            .unwrap();
            let input = Box::new(BatchInput::new(batch.schema(), vec![batch]));
            let mut output =
                compile_final_aggregate(input, vec![], vec![AggExpr::new(AggFunc::Sum, "v")], None)
                    .unwrap();
            assert_eq!(
                output.schema().field(0).data_type(),
                &DataType::Decimal128(38, 4)
            );
            let batch = output.next_batch().unwrap().unwrap();
            let col = batch
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::Decimal128Array>()
                .unwrap();
            assert_eq!(col.iter().collect::<Vec<_>>(), vec![value]);
        }
    }

    #[test]
    fn executes_semi_join_modes_and_regular_residuals() {
        let result = join_type(kaveon_core::JoinType::Semi);
        assert_eq!(result.unwrap(), JoinType::Semi);
        // An inner join carries no residual.
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(1),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    0,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("input".into()),
                    }),
                ),
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("input".into()),
                    }),
                ),
                node(
                    2,
                    vec![0, 1],
                    FragmentOperator::HashJoin(JoinSpec {
                        left_qualifier: None,
                        right_qualifier: None,
                        join_type: kaveon_core::JoinType::Inner,
                        left_keys: vec![Expr::Column("key".into())],
                        right_keys: vec![Expr::Column("key".into())],
                        residual: Some(Expr::Literal(ScalarValue::Bool(true))),
                        broadcast: false,
                        null_aware: false,
                        assert_single_match: false,
                    }),
                ),
            ],
        };
        let execution = execute_fragment(
            &fragment,
            &CatalogManager::new("test", "default"),
            &inputs(),
            first_partition(),
        )
        .expect("regular equality joins may evaluate a residual predicate");
        assert_eq!(
            execution
                .result_batches
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            6
        );
    }

    /// A semi join fragment whose residual compares a probe column with a
    /// build column: the probe keeps a row when a build row sharing its
    /// key satisfies the residual, and the anti join keeps the rest.
    #[test]
    fn semi_join_fragments_evaluate_a_residual_over_matching_pairs() {
        let build_schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Int64, false),
            Field::new("__kaveon_corr_0", DataType::Int64, false),
        ]));
        let build = RecordBatch::try_new(
            build_schema,
            vec![
                Arc::new(Int64Array::from(vec![1, 1, 2, 3])),
                Arc::new(Int64Array::from(vec![10, 30, 40, 20])),
            ],
        )
        .unwrap();
        let fragment = |anti: bool| ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(1),
            root: FragmentNodeId(2),
            nodes: vec![
                node(
                    0,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("input".into()),
                    }),
                ),
                node(
                    1,
                    vec![],
                    FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: ExchangeId("build".into()),
                    }),
                ),
                node(
                    2,
                    vec![0, 1],
                    FragmentOperator::HashJoin(JoinSpec {
                        left_qualifier: None,
                        right_qualifier: None,
                        join_type: if anti {
                            kaveon_core::JoinType::Anti
                        } else {
                            kaveon_core::JoinType::Semi
                        },
                        left_keys: vec![Expr::Column("key".into())],
                        right_keys: vec![Expr::Column("key".into())],
                        residual: Some(Expr::BinaryOp {
                            left: Box::new(Expr::Column("__kaveon_corr_0".into())),
                            op: BinaryOp::Ne,
                            right: Box::new(Expr::Column("value".into())),
                        }),
                        broadcast: true,
                        null_aware: false,
                        assert_single_match: false,
                    }),
                ),
            ],
        };
        let inputs = Inputs {
            values: HashMap::from([
                (ExchangeId("input".into()), input_batch()),
                (ExchangeId("build".into()), build),
            ]),
        };
        let values = |anti: bool| {
            let execution = execute_fragment(
                &fragment(anti),
                &CatalogManager::new("test", "default"),
                &inputs,
                first_partition(),
            )
            .unwrap();
            execution
                .result_batches
                .iter()
                .flat_map(|batch| {
                    batch
                        .column(1)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .to_vec()
                })
                .collect::<Vec<_>>()
        };
        // Probe rows (key, value): (1, 10) (2, 40) (1, 30) (3, 20). Key 1
        // holds 10 and 30 on the build side, so each of its probe rows has
        // a differing pair; keys 2 and 3 each pair only with their own
        // value.
        assert_eq!(values(false), vec![10, 30]);
        assert_eq!(values(true), vec![40, 20]);
    }

    #[test]
    fn applies_execution_partition_to_parquet_scan() {
        let directory =
            std::env::temp_dir().join(format!("kaveon-fragment-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("items.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![10, 20, 30, 40]))],
        )
        .unwrap();
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let mut writer = ArrowWriter::try_new(
            File::create(&path).unwrap(),
            Arc::clone(&schema),
            Some(properties),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let catalog = CatalogManager::new("missing", "missing");
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(3),
            root: FragmentNodeId(1),
            nodes: vec![node(
                1,
                vec![],
                FragmentOperator::Scan(ScanSpec {
                    source_uri: path.to_string_lossy().into_owned(),
                    format: DataFormat::Parquet,
                    delta_version: None,
                    iceberg_snapshot_id: None,
                    table: ScanTable {
                        catalog: "test".into(),
                        schema: "default".into(),
                        table: "items".into(),
                    },
                    projection: vec![],
                    predicate: None,
                    listing: None,
                    assigned_splits: Vec::new(),
                    batch_size_rows: Some(1),
                }),
            )],
        };

        let first = execute_fragment(
            &fragment,
            &catalog,
            &inputs(),
            ScanPartition::new(0, 2).unwrap(),
        )
        .unwrap();
        let second = execute_fragment(
            &fragment,
            &catalog,
            &inputs(),
            ScanPartition::new(1, 2).unwrap(),
        )
        .unwrap();
        let first_rows = first
            .result_batches
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>();
        let second_rows = second
            .result_batches
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>();
        assert_eq!((first_rows, second_rows), (2, 2));
        assert_eq!(first.scan_metrics.len(), 1);
        assert_eq!(first.scan_metrics[0].snapshot().rows_emitted, 2);
        assert_eq!(first.scan_metrics[0].snapshot().batches_emitted, 2);
        assert_eq!(second.scan_metrics[0].snapshot().rows_emitted, 2);
        assert_eq!(second.scan_metrics[0].snapshot().batches_emitted, 2);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn worker_consumes_coordinator_splits_without_relisting_post_plan_files() {
        let directory =
            std::env::temp_dir().join(format!("kaveon-assigned-splits-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let table = directory.join("items");
        fs::create_dir_all(&table).unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let write_file = |path: &std::path::Path, values: Vec<i64>| {
            let properties = WriterProperties::builder()
                .set_max_row_group_size(1)
                .build();
            let mut writer = ArrowWriter::try_new(
                File::create(path).unwrap(),
                Arc::clone(&schema),
                Some(properties),
            )
            .unwrap();
            writer
                .write(
                    &RecordBatch::try_new(
                        Arc::clone(&schema),
                        vec![Arc::new(Int64Array::from(values))],
                    )
                    .unwrap(),
                )
                .unwrap();
            writer.close().unwrap();
        };
        let planned = table.join("part-00000.parquet");
        write_file(&planned, vec![10, 20]);
        let post_plan = table.join("part-00001.parquet");
        write_file(&post_plan, vec![30, 40]);

        let uri = |path: &std::path::Path| {
            format!(
                "file:///{}",
                path.to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches('/')
            )
        };
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(4),
            root: FragmentNodeId(1),
            nodes: vec![node(
                1,
                vec![],
                FragmentOperator::Scan(ScanSpec {
                    source_uri: table.to_string_lossy().into_owned(),
                    format: DataFormat::Parquet,
                    delta_version: None,
                    iceberg_snapshot_id: None,
                    table: ScanTable {
                        catalog: "test".into(),
                        schema: "default".into(),
                        table: "items".into(),
                    },
                    projection: vec!["value".into()],
                    predicate: None,
                    listing: None,
                    assigned_splits: vec![SplitDescriptor {
                        id: kaveon_core::SplitId("planned-row-group-1".into()),
                        source_uri: uri(&planned),
                        properties: BTreeMap::from([
                            ("format".into(), "parquet".into()),
                            ("row_group_index".into(), "1".into()),
                            ("scan_node_id".into(), "1".into()),
                        ]),
                    }],
                    batch_size_rows: None,
                }),
            )],
        };
        let execution = execute_fragment(
            &fragment,
            &CatalogManager::new("missing", "missing"),
            &inputs(),
            ScanPartition::new(0, 1).unwrap(),
        )
        .unwrap();
        let values = execution.result_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .values()
            .to_vec();
        assert_eq!(values, [20]);
        let snapshot = execution.scan_metrics[0].snapshot();
        assert_eq!(snapshot.files_opened, 1);
        assert_eq!(snapshot.row_groups_selected, 1);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn assigned_local_readers_are_bounded_and_emit_splits_in_order() {
        let directory =
            std::env::temp_dir().join(format!("kaveon-parallel-assigned-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let write_file = |name: &str, values: Vec<i64>| {
            let path = directory.join(name);
            let mut writer =
                ArrowWriter::try_new(File::create(&path).unwrap(), Arc::clone(&schema), None)
                    .unwrap();
            writer
                .write(
                    &RecordBatch::try_new(
                        Arc::clone(&schema),
                        vec![Arc::new(Int64Array::from(values))],
                    )
                    .unwrap(),
                )
                .unwrap();
            writer.close().unwrap();
            path
        };
        let paths = [
            write_file("part-0.parquet", vec![10, 11]),
            write_file("part-1.parquet", vec![20, 21]),
            write_file("part-2.parquet", vec![30]),
        ];
        let uri = |path: &std::path::Path| {
            format!(
                "file:///{}",
                path.to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches('/')
            )
        };
        let scan = ScanSpec {
            source_uri: directory.to_string_lossy().into_owned(),
            format: DataFormat::Parquet,
            delta_version: None,
            iceberg_snapshot_id: None,
            table: ScanTable {
                catalog: "test".into(),
                schema: "default".into(),
                table: "items".into(),
            },
            projection: vec!["value".into()],
            predicate: None,
            listing: None,
            assigned_splits: paths
                .iter()
                .enumerate()
                .map(|(index, path)| SplitDescriptor {
                    id: kaveon_core::SplitId(format!("split-{index}")),
                    source_uri: uri(path),
                    properties: BTreeMap::new(),
                })
                .collect(),
            batch_size_rows: None,
        };
        let memory = QueryMemoryPool::new("assigned-read-ahead", 1024 * 1024).unwrap();
        let metrics = ScanMetrics::default();
        let mut source =
            assigned_local_parquet_source(&scan, &scan.assigned_splits, &metrics, 2, Some(&memory))
                .unwrap()
                .unwrap();

        let first = source.next_batch().unwrap().unwrap();
        assert!(memory.snapshot().current_bytes > 0);
        let mut values = first
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .values()
            .to_vec();
        // A pull releases the previous source reservation, so consume/drop
        // the current batch before asking for another one. Collectors that
        // keep batches beyond this point must account for that retained memory
        // independently, as documented by `BatchSource`.
        drop(first);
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
        assert_eq!(values, [10, 11, 20, 21, 30]);
        drop(source);
        assert_eq!(memory.snapshot().current_bytes, 0);

        // Read-ahead participates in the query budget. A batch larger than
        // the remaining budget must fail through the normal source error path.
        let constrained = QueryMemoryPool::new("assigned-read-ahead-limit", 1).unwrap();
        let mut source = assigned_local_parquet_source(
            &scan,
            &scan.assigned_splits,
            &metrics,
            2,
            Some(&constrained),
        )
        .unwrap()
        .unwrap();
        assert!(matches!(
            source.next_batch(),
            Err(kaveon_core::KaveonError::MemoryLimit(_))
        ));
        drop(source);
        assert_eq!(constrained.snapshot().current_bytes, 0);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn assigned_local_reader_failure_joins_workers_and_drops_sources() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ControlledSource {
            schema: SchemaRef,
            batches: VecDeque<RecordBatch>,
            fail: bool,
            dropped: Arc<AtomicUsize>,
        }

        impl BatchSource for ControlledSource {
            fn schema(&self) -> &SchemaRef {
                &self.schema
            }

            fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
                if self.fail {
                    return Err(exec_err("synthetic local reader failure"));
                }
                Ok(self.batches.pop_front())
            }
        }

        impl Drop for ControlledSource {
            fn drop(&mut self) {
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1_i64]))],
        )
        .unwrap();
        let dropped = Arc::new(AtomicUsize::new(0));
        let readers: Vec<Box<dyn BatchSource + Send>> = vec![
            Box::new(ControlledSource {
                schema: Arc::clone(&schema),
                batches: VecDeque::new(),
                fail: true,
                dropped: Arc::clone(&dropped),
            }),
            Box::new(ControlledSource {
                schema,
                batches: VecDeque::from([batch]),
                fail: false,
                dropped: Arc::clone(&dropped),
            }),
        ];
        let memory = QueryMemoryPool::new("assigned-reader-failure", 1024).unwrap();
        let mut source =
            bounded_ordered_sources(readers, 2, &memory, "test-local-reader", None).unwrap();

        assert!(source.next_batch().is_err());
        drop(source);

        // The second worker can be blocked sending its End marker behind its
        // one buffered batch when the first reader fails. Dropping the source
        // must close channels before joining, so neither worker nor reader is
        // leaked on an error path.
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
        assert_eq!(memory.snapshot().current_bytes, 0);
    }

    #[test]
    fn bounded_local_sources_report_observed_reader_overlap() {
        use std::sync::Barrier;

        struct BarrierSource {
            schema: SchemaRef,
            batch: Option<RecordBatch>,
            first_readers_together: Arc<Barrier>,
        }

        impl BatchSource for BarrierSource {
            fn schema(&self) -> &SchemaRef {
                &self.schema
            }

            fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
                if let Some(batch) = self.batch.take() {
                    self.first_readers_together.wait();
                    Ok(Some(batch))
                } else {
                    Ok(None)
                }
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let barrier = Arc::new(Barrier::new(2));
        let readers: Vec<Box<dyn BatchSource + Send>> = (0..2)
            .map(|value| {
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(vec![value]))],
                )
                .unwrap();
                Box::new(BarrierSource {
                    schema: Arc::clone(&schema),
                    batch: Some(batch),
                    first_readers_together: Arc::clone(&barrier),
                }) as Box<dyn BatchSource + Send>
            })
            .collect();
        let metrics = ScanMetrics::default();
        let memory = QueryMemoryPool::new("observed-local-reader-overlap", 1024).unwrap();
        let mut source = bounded_ordered_sources(
            readers,
            2,
            &memory,
            "test-observed-reader",
            Some(metrics.clone()),
        )
        .unwrap();

        assert!(source.next_batch().unwrap().is_some());
        assert_eq!(metrics.snapshot().max_concurrent_reader_calls, 2);
        assert!(source.next_batch().unwrap().is_some());
        assert!(source.next_batch().unwrap().is_none());
        drop(source);
        assert_eq!(memory.snapshot().current_bytes, 0);
    }

    #[test]
    fn bounded_local_source_discards_batch_when_cancelled_during_read() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct BlockingSource {
            schema: SchemaRef,
            batch: Option<RecordBatch>,
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        impl BatchSource for BlockingSource {
            fn schema(&self) -> &SchemaRef {
                &self.schema
            }

            fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
                let Some(batch) = self.batch.take() else {
                    return Ok(None);
                };
                self.started.send(()).unwrap();
                self.release.recv().unwrap();
                Ok(Some(batch))
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![42_i64]))],
        )
        .unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let memory = QueryMemoryPool::new("cancel-during-local-read", 1024).unwrap();
        let cancellation_probe = Arc::clone(&cancelled);
        memory
            .set_cancellation_probe(move || cancellation_probe.load(Ordering::Acquire))
            .unwrap();
        let reader_schema = Arc::clone(&schema);
        let reader: Vec<Box<dyn BatchSource + Send>> = vec![
            Box::new(BlockingSource {
                schema: reader_schema,
                batch: Some(batch),
                started: started_tx,
                release: release_rx,
            }),
            Box::new(BlockingSource {
                schema,
                batch: None,
                started: mpsc::channel().0,
                release: mpsc::channel().1,
            }),
        ];
        let mut source =
            bounded_ordered_sources(reader, 2, &memory, "test-cancel-during-local-read", None)
                .unwrap();

        let cancellation = Arc::clone(&cancelled);
        let controller = thread::spawn(move || {
            started_rx.recv().unwrap();
            cancellation.store(true, Ordering::Release);
            release_tx.send(()).unwrap();
        });
        assert!(
            matches!(source.next_batch(), Err(KaveonError::Execution(message)) if message == "query canceled")
        );
        controller.join().unwrap();
        assert_eq!(memory.snapshot().current_bytes, 0);
    }

    #[test]
    fn serial_assigned_source_discards_batch_when_cancelled_during_read() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct BlockingSource {
            schema: SchemaRef,
            batch: Option<RecordBatch>,
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        impl BatchSource for BlockingSource {
            fn schema(&self) -> &SchemaRef {
                &self.schema
            }

            fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
                let Some(batch) = self.batch.take() else {
                    return Ok(None);
                };
                self.started.send(()).unwrap();
                self.release.recv().unwrap();
                Ok(Some(batch))
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![7_i64]))],
        )
        .unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let memory = QueryMemoryPool::new("cancel-during-serial-read", 1024).unwrap();
        let cancellation_probe = Arc::clone(&cancelled);
        memory
            .set_cancellation_probe(move || cancellation_probe.load(Ordering::Acquire))
            .unwrap();
        let reader: Vec<Box<dyn BatchSource + Send>> = vec![Box::new(BlockingSource {
            schema,
            batch: Some(batch),
            started: started_tx,
            release: release_rx,
        })];
        let mut source =
            bounded_ordered_sources(reader, 1, &memory, "test-cancel-during-serial-read", None)
                .unwrap();
        let cancellation = Arc::clone(&cancelled);
        let controller = thread::spawn(move || {
            started_rx.recv().unwrap();
            cancellation.store(true, Ordering::Release);
            release_tx.send(()).unwrap();
        });

        assert!(
            matches!(source.next_batch(), Err(KaveonError::Execution(message)) if message == "query canceled")
        );
        controller.join().unwrap();
        assert_eq!(memory.snapshot().current_bytes, 0);
    }

    #[test]
    fn assigned_local_read_helper_discards_cancelled_batch_before_reservation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct BlockingSource {
            schema: SchemaRef,
            batch: Option<RecordBatch>,
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        impl BatchSource for BlockingSource {
            fn schema(&self) -> &SchemaRef {
                &self.schema
            }

            fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
                let Some(batch) = self.batch.take() else {
                    return Ok(None);
                };
                self.started.send(()).unwrap();
                self.release.recv().unwrap();
                Ok(Some(batch))
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![99_i64]))],
        )
        .unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let pool = QueryMemoryPool::new("cancel-assigned-read-before-reserve", 1024).unwrap();
        let cancellation_probe = Arc::clone(&cancelled);
        pool.set_cancellation_probe(move || cancellation_probe.load(Ordering::Acquire))
            .unwrap();
        let account = pool.operator("assigned-read-test").unwrap();
        let mut reader = BlockingSource {
            schema,
            batch: Some(batch),
            started: started_tx,
            release: release_rx,
        };

        let cancellation = Arc::clone(&cancelled);
        let controller = thread::spawn(move || {
            started_rx.recv().unwrap();
            cancellation.store(true, Ordering::Release);
            release_tx.send(()).unwrap();
        });
        let next = next_batch_with_cancellation(&mut reader, || account.check_cancelled());
        controller.join().unwrap();

        assert!(
            matches!(next, Err(KaveonError::Execution(message)) if message == "query canceled")
        );
        // The assigned-local worker reserves only after this helper succeeds.
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn assigned_source_discards_queued_batch_after_cancellation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![7_i64]))],
        )
        .unwrap();
        let pool = QueryMemoryPool::new("cancel-queued-assigned-batch", 1024).unwrap();
        let reservation = pool
            .operator("queued-assigned-batch")
            .unwrap()
            .reserve(batch.get_array_memory_size() as u64)
            .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation_probe = Arc::clone(&cancelled);
        pool.set_cancellation_probe(move || cancellation_probe.load(Ordering::Acquire))
            .unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        assert!(
            sender
                .send(Ok((0, AssignedReadEvent::Batch(batch, Some(reservation)),)))
                .is_ok()
        );
        drop(sender);
        let mut source = AssignedParquetSource {
            schema,
            serial_readers: None,
            serial_next_reader: 0,
            receivers: vec![receiver],
            next_reader: 0,
            split_count: 1,
            held: None,
            workers: Vec::new(),
            reader_call_metrics: None,
            cancellation_pool: Some(pool.clone()),
        };

        cancelled.store(true, Ordering::Release);
        assert!(
            matches!(source.next_batch(), Err(KaveonError::Execution(message)) if message == "query canceled")
        );
        drop(source);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn collected_result_batches_keep_memory_reserved_after_operator_advances() {
        struct ReservedInput {
            schema: SchemaRef,
            batches: VecDeque<RecordBatch>,
            memory: kaveon_core::OperatorMemoryAccount,
            held: Option<kaveon_core::MemoryReservation>,
        }

        impl BatchOperator for ReservedInput {
            fn schema(&self) -> &SchemaRef {
                &self.schema
            }

            fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
                self.held = None;
                let Some(batch) = self.batches.pop_front() else {
                    return Ok(None);
                };
                self.held = Some(self.memory.reserve(batch.get_array_memory_size() as u64)?);
                Ok(Some(batch))
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batches = [vec![1_i64, 2], vec![3_i64, 4]]
            .into_iter()
            .map(|values| {
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(values))],
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let expected_bytes = batches
            .iter()
            .map(|batch| batch.get_array_memory_size() as u64)
            .sum::<u64>();
        let pool = QueryMemoryPool::new("collected-result-retention", expected_bytes).unwrap();
        let mut operator = ReservedInput {
            schema: Arc::clone(&schema),
            batches: batches.into(),
            memory: pool.operator("source-current-batch").unwrap(),
            held: None,
        };

        let (results, reservations) = collect(&mut operator, Some(&pool)).unwrap();
        drop(operator);
        assert_eq!(results.len(), 2);
        assert_eq!(
            pool.snapshot().current_bytes,
            expected_bytes,
            "retained result batches must remain charged after the source advances"
        );
        assert_eq!(
            reservations.iter().map(|guard| guard.bytes()).sum::<u64>(),
            expected_bytes
        );
        drop(results);
        assert_eq!(pool.snapshot().current_bytes, expected_bytes);
        drop(reservations);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    /// A fragment whose source is a directory of Parquet files: every task
    /// lists it under the same rule and takes its own files, the rows come
    /// out once across the tasks, and the file counters count files.
    #[test]
    fn a_directory_source_is_read_once_across_the_tasks() {
        let directory =
            std::env::temp_dir().join(format!("kaveon-fragment-{}", uuid::Uuid::new_v4()));
        let table = directory.join("items");
        fs::create_dir_all(table.join("_delta_log")).unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let mut expected = Vec::new();
        for (name, values, row_group_size) in [
            ("part-1.parquet", (0..8).collect::<Vec<i64>>(), 8),
            ("part-0.parquet", (8..16).collect(), 8),
            ("part-2.parquet", (16..48).collect(), 4),
        ] {
            expected.extend(values.iter().copied());
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(values))],
            )
            .unwrap();
            let properties = WriterProperties::builder()
                .set_max_row_group_size(row_group_size)
                .build();
            let mut writer = ArrowWriter::try_new(
                File::create(table.join(name)).unwrap(),
                Arc::clone(&schema),
                Some(properties),
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }
        fs::write(table.join("_SUCCESS"), b"").unwrap();
        fs::write(table.join("_delta_log").join("stale.json"), b"{}").unwrap();
        expected.sort_unstable();

        let catalog = CatalogManager::new("missing", "missing");
        let fragment = ExecutableFragment {
            version: EXECUTABLE_FRAGMENT_VERSION,
            stage_id: StageId(3),
            root: FragmentNodeId(1),
            nodes: vec![node(
                1,
                vec![],
                FragmentOperator::Scan(ScanSpec {
                    source_uri: table.to_string_lossy().into_owned(),
                    format: DataFormat::Parquet,
                    delta_version: None,
                    iceberg_snapshot_id: None,
                    table: ScanTable {
                        catalog: "test".into(),
                        schema: "default".into(),
                        table: "items".into(),
                    },
                    projection: vec!["value".into()],
                    predicate: None,
                    listing: None,
                    assigned_splits: Vec::new(),
                    batch_size_rows: None,
                }),
            )],
        };
        let mut seen = Vec::new();
        let mut files_opened = 0;
        for index in 0..3 {
            let execution = execute_fragment(
                &fragment,
                &catalog,
                &inputs(),
                ScanPartition::new(index, 3).unwrap(),
            )
            .unwrap();
            for batch in &execution.result_batches {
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
            assert_eq!(execution.scan_metrics.len(), 1);
            let snapshot = execution.scan_metrics[0].snapshot();
            assert_eq!(snapshot.files_opened, snapshot.files_considered);
            files_opened += snapshot.files_opened;
        }
        seen.sort_unstable();
        assert_eq!(seen, expected);
        // The large file is split by row group across the three tasks and the
        // two small ones are read whole by one task each.
        assert_eq!(files_opened, 5);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn scan_metric_coverage_rejects_unsupported_readers_but_accepts_exchange_only_fragments() {
        // Delta and Iceberg fragments currently have scan operators without injectable handles.
        assert!(!has_complete_scan_metrics(1, 0));
        // An exchange-only stage has no storage reader and is complete at zero counters.
        assert!(has_complete_scan_metrics(0, 0));
        // Local Parquet retains one reader handle for each scan operator.
        assert!(has_complete_scan_metrics(1, 1));
    }
}
