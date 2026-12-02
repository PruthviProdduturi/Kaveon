use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanMetricsSnapshot {
    /// Files the scan set out to read after partition pruning; a pruned
    /// file is not among them.
    pub files_considered: u64,
    pub files_opened: u64,
    /// Files of a partitioned directory the predicate ruled out by their
    /// path values, before any file was opened.
    pub files_pruned_by_partition: u64,
    /// Files the predicate ruled out from their recorded bounds (the
    /// table's statistics or the Delta log) before any footer was read.
    pub files_skipped: u64,
    pub object_metadata_cache_hits: u64,
    pub object_store_cache_hits: u64,
    pub decoded_batch_cache_hits: u64,
    pub decoded_batch_cache_misses: u64,
    pub decoded_batch_cache_evictions: u64,
    pub decoded_batch_cache_singleflight_waits: u64,
    pub row_groups_considered: u64,
    pub row_groups_selected: u64,
    /// Row groups the footer statistics admitted that a Bloom filter then
    /// ruled out for an equality (`=`, `IN`) predicate; counted among the
    /// pruned, not the selected.
    pub row_groups_pruned_by_bloom: u64,
    /// Bloom filters read from the file to decide that, and their bytes.
    pub bloom_filters_read: u64,
    pub bloom_filter_bytes_read: u64,
    pub rows_selected: u64,
    pub rows_emitted: u64,
    pub compressed_bytes_selected: u64,
    /// Compressed bytes the decoder asked the object reader for (the ADLS
    /// reader records it; gaps bridged when neighbouring page ranges are
    /// fetched as one request are not counted), against
    /// `compressed_bytes_selected` for what the selected row groups hold.
    /// The difference is what a row filter over the offset index left
    /// unread.
    pub compressed_bytes_read: u64,
    /// Bytes fetched from an object store over range/object requests.
    pub remote_bytes_read: u64,
    pub local_bytes_read: u64,
    /// Rows a decoder-side row filter examined (rows of the row groups it
    /// ran on) and admitted to the rest of the projection.
    pub row_filter_rows_examined: u64,
    pub row_filter_rows_admitted: u64,
    /// Exact build-side runtime filters accepted for future rows, and the
    /// number of values carried by those filters.
    pub runtime_filters_applied: u64,
    pub runtime_filter_values: u64,
    pub batches_emitted: u64,
    pub snapshot_elapsed: Duration,
    pub footer_elapsed: Duration,
    pub read_elapsed: Duration,
    /// Decoder lanes that ran, and the spread between the lightest and the
    /// heaviest: a wide spread is skew, not a slow store.
    pub lanes: u64,
    pub lane_rows_min: u64,
    pub lane_rows_max: u64,
    pub lane_elapsed_min: Duration,
    pub lane_elapsed_max: Duration,
    /// Local Delta reader threads created for this scan.
    pub parallel_reader_threads: u64,
    /// Highest number of reader `next_batch` calls active at the same time.
    pub max_parallel_reader_calls: u64,
}

impl ScanMetricsSnapshot {
    pub fn row_groups_pruned(&self) -> u64 {
        self.row_groups_considered
            .saturating_sub(self.row_groups_selected)
    }

    pub fn rows_per_second(&self) -> f64 {
        rate(self.rows_emitted, self.read_elapsed)
    }

    pub fn compressed_bytes_per_second(&self) -> f64 {
        rate(self.compressed_bytes_selected, self.read_elapsed)
    }
}

fn rate(value: u64, elapsed: Duration) -> f64 {
    let seconds = elapsed.as_secs_f64();
    if seconds == 0.0 {
        0.0
    } else {
        value as f64 / seconds
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScanMetrics(Arc<ScanMetricsInner>);

#[derive(Debug, Default)]
struct ScanMetricsInner {
    files_considered: AtomicU64,
    files_opened: AtomicU64,
    files_pruned_by_partition: AtomicU64,
    files_skipped: AtomicU64,
    object_metadata_cache_hits: AtomicU64,
    object_store_cache_hits: AtomicU64,
    decoded_batch_cache_hits: AtomicU64,
    decoded_batch_cache_misses: AtomicU64,
    decoded_batch_cache_evictions: AtomicU64,
    decoded_batch_cache_singleflight_waits: AtomicU64,
    row_groups_considered: AtomicU64,
    row_groups_selected: AtomicU64,
    row_groups_pruned_by_bloom: AtomicU64,
    bloom_filters_read: AtomicU64,
    bloom_filter_bytes_read: AtomicU64,
    rows_selected: AtomicU64,
    rows_emitted: AtomicU64,
    compressed_bytes_selected: AtomicU64,
    compressed_bytes_read: AtomicU64,
    remote_bytes_read: AtomicU64,
    local_bytes_read: AtomicU64,
    row_filter_rows_examined: AtomicU64,
    row_filter_rows_admitted: AtomicU64,
    runtime_filters_applied: AtomicU64,
    runtime_filter_values: AtomicU64,
    batches_emitted: AtomicU64,
    snapshot_nanos: AtomicU64,
    footer_nanos: AtomicU64,
    read_nanos: AtomicU64,
    lanes: AtomicU64,
    lane_rows_min: AtomicU64,
    lane_rows_max: AtomicU64,
    lane_nanos_min: AtomicU64,
    lane_nanos_max: AtomicU64,
    parallel_reader_threads: AtomicU64,
    active_parallel_reader_calls: AtomicU64,
    max_parallel_reader_calls: AtomicU64,
}

impl ScanMetrics {
    pub fn snapshot(&self) -> ScanMetricsSnapshot {
        ScanMetricsSnapshot {
            files_considered: self.load(&self.0.files_considered),
            files_opened: self.load(&self.0.files_opened),
            files_pruned_by_partition: self.load(&self.0.files_pruned_by_partition),
            files_skipped: self.load(&self.0.files_skipped),
            object_metadata_cache_hits: self.load(&self.0.object_metadata_cache_hits),
            object_store_cache_hits: self.load(&self.0.object_store_cache_hits),
            decoded_batch_cache_hits: self.load(&self.0.decoded_batch_cache_hits),
            decoded_batch_cache_misses: self.load(&self.0.decoded_batch_cache_misses),
            decoded_batch_cache_evictions: self.load(&self.0.decoded_batch_cache_evictions),
            decoded_batch_cache_singleflight_waits: self
                .load(&self.0.decoded_batch_cache_singleflight_waits),
            row_groups_considered: self.load(&self.0.row_groups_considered),
            row_groups_selected: self.load(&self.0.row_groups_selected),
            row_groups_pruned_by_bloom: self.load(&self.0.row_groups_pruned_by_bloom),
            bloom_filters_read: self.load(&self.0.bloom_filters_read),
            bloom_filter_bytes_read: self.load(&self.0.bloom_filter_bytes_read),
            rows_selected: self.load(&self.0.rows_selected),
            rows_emitted: self.load(&self.0.rows_emitted),
            compressed_bytes_selected: self.load(&self.0.compressed_bytes_selected),
            compressed_bytes_read: self.load(&self.0.compressed_bytes_read),
            remote_bytes_read: self.load(&self.0.remote_bytes_read),
            local_bytes_read: self.load(&self.0.local_bytes_read),
            row_filter_rows_examined: self.load(&self.0.row_filter_rows_examined),
            row_filter_rows_admitted: self.load(&self.0.row_filter_rows_admitted),
            runtime_filters_applied: self.load(&self.0.runtime_filters_applied),
            runtime_filter_values: self.load(&self.0.runtime_filter_values),
            batches_emitted: self.load(&self.0.batches_emitted),
            snapshot_elapsed: Duration::from_nanos(self.load(&self.0.snapshot_nanos)),
            footer_elapsed: Duration::from_nanos(self.load(&self.0.footer_nanos)),
            read_elapsed: Duration::from_nanos(self.load(&self.0.read_nanos)),
            lanes: self.load(&self.0.lanes),
            lane_rows_min: if self.load(&self.0.lanes) == 0 {
                0
            } else {
                self.load(&self.0.lane_rows_min)
            },
            lane_rows_max: self.load(&self.0.lane_rows_max),
            lane_elapsed_min: Duration::from_nanos(if self.load(&self.0.lanes) == 0 {
                0
            } else {
                self.load(&self.0.lane_nanos_min)
            }),
            lane_elapsed_max: Duration::from_nanos(self.load(&self.0.lane_nanos_max)),
            parallel_reader_threads: self.load(&self.0.parallel_reader_threads),
            max_parallel_reader_calls: self.load(&self.0.max_parallel_reader_calls),
        }
    }

    pub(crate) fn parallel_reader_threads(&self, count: usize) {
        self.0
            .parallel_reader_threads
            .fetch_max(count as u64, Ordering::Relaxed);
    }

    /// Track the active read call itself, not the configured thread count.
    /// This distinguishes effective overlap from a requested reader cap.
    pub(crate) fn parallel_reader_call(&self) -> ParallelReaderCall {
        let active = self
            .0
            .active_parallel_reader_calls
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        self.0
            .max_parallel_reader_calls
            .fetch_max(active, Ordering::Relaxed);
        ParallelReaderCall(self.clone())
    }

    /// One decoder lane finished: it decoded `rows` in `elapsed`.
    pub(crate) fn lane_finished(&self, rows: u64, elapsed: Duration) {
        let nanos = elapsed.as_nanos().try_into().unwrap_or(u64::MAX);
        if self.0.lanes.fetch_add(1, Ordering::Relaxed) == 0 {
            // The first lane seeds the minima; later lanes only lower them.
            self.0.lane_rows_min.store(rows, Ordering::Relaxed);
            self.0.lane_nanos_min.store(nanos, Ordering::Relaxed);
        } else {
            self.0.lane_rows_min.fetch_min(rows, Ordering::Relaxed);
            self.0.lane_nanos_min.fetch_min(nanos, Ordering::Relaxed);
        }
        self.0.lane_rows_max.fetch_max(rows, Ordering::Relaxed);
        self.0.lane_nanos_max.fetch_max(nanos, Ordering::Relaxed);
    }

    fn load(&self, value: &AtomicU64) -> u64 {
        value.load(Ordering::Relaxed)
    }
    pub(crate) fn files_considered(&self, value: u64) {
        self.0.files_considered.fetch_add(value, Ordering::Relaxed);
    }
    pub(crate) fn file_opened(&self) {
        self.0.files_opened.fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn files_pruned_by_partition(&self, value: u64) {
        self.0
            .files_pruned_by_partition
            .fetch_add(value, Ordering::Relaxed);
    }
    /// Record files ruled out by their recorded bounds: they count as
    /// considered and skipped, never opened.
    pub fn files_skipped(&self, value: u64) {
        self.0.files_considered.fetch_add(value, Ordering::Relaxed);
        self.0.files_skipped.fetch_add(value, Ordering::Relaxed);
    }
    pub(crate) fn object_metadata_cache_hit(&self) {
        self.0
            .object_metadata_cache_hits
            .fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn object_store_cache_hit(&self) {
        self.0
            .object_store_cache_hits
            .fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn decoded_batch_cache_hit(&self) {
        self.0
            .decoded_batch_cache_hits
            .fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn decoded_batch_cache_miss(&self) {
        self.0
            .decoded_batch_cache_misses
            .fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn decoded_batch_cache_evictions(&self, value: u64) {
        self.0
            .decoded_batch_cache_evictions
            .fetch_add(value, Ordering::Relaxed);
    }
    pub(crate) fn decoded_batch_cache_singleflight_wait(&self) {
        self.0
            .decoded_batch_cache_singleflight_waits
            .fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn row_groups(&self, considered: u64, selected: u64) {
        self.0
            .row_groups_considered
            .fetch_add(considered, Ordering::Relaxed);
        self.0
            .row_groups_selected
            .fetch_add(selected, Ordering::Relaxed);
    }
    /// `filters` Bloom filters of `bytes` were read and ruled out `pruned`
    /// row groups.
    pub(crate) fn bloom_filters(&self, filters: u64, bytes: u64, pruned: u64) {
        self.0
            .bloom_filters_read
            .fetch_add(filters, Ordering::Relaxed);
        self.0
            .bloom_filter_bytes_read
            .fetch_add(bytes, Ordering::Relaxed);
        self.0
            .row_groups_pruned_by_bloom
            .fetch_add(pruned, Ordering::Relaxed);
    }
    pub(crate) fn selected(&self, rows: u64, bytes: u64) {
        self.0.rows_selected.fetch_add(rows, Ordering::Relaxed);
        self.0
            .compressed_bytes_selected
            .fetch_add(bytes, Ordering::Relaxed);
    }
    pub(crate) fn bytes_read(&self, bytes: usize) {
        self.0
            .compressed_bytes_read
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub(crate) fn remote_bytes_read(&self, bytes: usize) {
        self.0
            .remote_bytes_read
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.bytes_read(bytes);
    }
    pub(crate) fn local_bytes_read(&self, bytes: usize) {
        self.0
            .local_bytes_read
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.bytes_read(bytes);
    }
    pub(crate) fn row_filter_examined(&self, rows: usize) {
        self.0
            .row_filter_rows_examined
            .fetch_add(rows as u64, Ordering::Relaxed);
    }
    pub(crate) fn row_filter_admitted(&self, rows: usize) {
        self.0
            .row_filter_rows_admitted
            .fetch_add(rows as u64, Ordering::Relaxed);
    }
    /// Record an exact build-side runtime filter accepted before reading.
    pub(crate) fn runtime_filter_applied(&self, values: usize) {
        self.0
            .runtime_filters_applied
            .fetch_add(1, Ordering::Relaxed);
        self.0
            .runtime_filter_values
            .fetch_add(values as u64, Ordering::Relaxed);
    }
    pub(crate) fn emitted(&self, rows: usize) {
        self.0
            .rows_emitted
            .fetch_add(rows as u64, Ordering::Relaxed);
        self.0.batches_emitted.fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn snapshot_time(&self, value: Duration) {
        add_duration(&self.0.snapshot_nanos, value);
    }
    pub(crate) fn footer_time(&self, value: Duration) {
        add_duration(&self.0.footer_nanos, value);
    }
    pub(crate) fn read_time(&self, value: Duration) {
        add_duration(&self.0.read_nanos, value);
    }
}

pub(crate) struct ParallelReaderCall(ScanMetrics);

impl Drop for ParallelReaderCall {
    fn drop(&mut self) {
        self.0
            .0
            .active_parallel_reader_calls
            .fetch_sub(1, Ordering::Relaxed);
    }
}

fn add_duration(target: &AtomicU64, value: Duration) {
    target.fetch_add(
        value.as_nanos().min(u128::from(u64::MAX)) as u64,
        Ordering::Relaxed,
    );
}

#[cfg(test)]
mod tests {
    use super::ScanMetrics;

    #[test]
    fn runtime_filter_metrics_are_shared_and_count_values() {
        let metrics = ScanMetrics::default();
        let clone = metrics.clone();
        metrics.runtime_filter_applied(3);
        clone.runtime_filter_applied(2);

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.runtime_filters_applied, 2);
        assert_eq!(snapshot.runtime_filter_values, 5);
    }

    #[test]
    fn remote_bytes_are_a_subset_of_read_bytes() {
        let metrics = ScanMetrics::default();
        metrics.remote_bytes_read(128);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.remote_bytes_read, 128);
        assert_eq!(snapshot.compressed_bytes_read, 128);
    }

    #[test]
    fn parallel_reader_metrics_record_configured_threads_and_observed_overlap() {
        let metrics = ScanMetrics::default();
        metrics.parallel_reader_threads(4);
        {
            let _first = metrics.parallel_reader_call();
            let _second = metrics.parallel_reader_call();
            assert_eq!(metrics.snapshot().max_parallel_reader_calls, 2);
        }
        assert_eq!(metrics.snapshot().parallel_reader_threads, 4);
        assert_eq!(metrics.snapshot().max_parallel_reader_calls, 2);
    }
}
