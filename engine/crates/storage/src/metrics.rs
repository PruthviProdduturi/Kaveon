use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const SCAN_CPU_TIMING_ENV: &str = "KAVEON_SCAN_CPU_TIMING";
static SCAN_CPU_TIMING_ENABLED: OnceLock<bool> = OnceLock::new();

fn scan_cpu_timing_enabled() -> bool {
    *SCAN_CPU_TIMING_ENABLED.get_or_init(|| {
        std::env::var(SCAN_CPU_TIMING_ENV).is_ok_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
    })
}

fn scan_cpu_timing_available() -> bool {
    scan_cpu_timing_enabled() && cfg!(target_os = "linux")
}

/// Read the current thread's CPU clock only when the opt-in scan diagnostic is
/// enabled. Linux is the production target for the 504M qualification; other
/// platforms compile cleanly and report these counters as unavailable.
pub(crate) fn thread_cpu_time_if_enabled() -> Option<u64> {
    if !scan_cpu_timing_enabled() {
        return None;
    }

    #[cfg(target_os = "linux")]
    {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid writable timespec and Linux's
        // CLOCK_THREAD_CPUTIME_ID call does not retain the pointer.
        let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
        if status != 0 {
            return None;
        }
        let seconds = u64::try_from(time.tv_sec).ok()?;
        let nanoseconds = u64::try_from(time.tv_nsec).ok()?;
        Some(
            seconds
                .saturating_mul(1_000_000_000)
                .saturating_add(nanoseconds),
        )
    }

    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub(crate) fn thread_cpu_elapsed_ns(started: Option<u64>) -> Option<u64> {
    let started = started?;
    thread_cpu_time_if_enabled().map(|finished| finished.saturating_sub(started))
}

/// Fixed logarithmic upper bounds for local Parquet read-call sizes. The
/// final bucket contains reads at or above 64 MiB. Keeping only counters per
/// bucket makes this safe for long-running scans with millions of reads.
pub const LOCAL_READ_SIZE_BUCKET_UPPER_BOUNDS: [u64; 17] = [
    1 << 10,
    1 << 12,
    1 << 14,
    1 << 16,
    1 << 18,
    1 << 20,
    1 << 22,
    1 << 24,
    1 << 26,
    1 << 28,
    1 << 30,
    1 << 32,
    1 << 34,
    1 << 36,
    1 << 38,
    1 << 40,
    u64::MAX,
];

/// Keep per-scan selected-range samples bounded. At the cap, aggregate range
/// counts/bytes remain complete, while union and gap summaries are marked
/// truncated and must not be treated as exact.
// 262,144 entries cover the workload's observed ~121k underlying reads with
// >2x headroom if range boundaries approach read-call count. Each retained
// range is three u64s (24 bytes), so diagnostic storage is capped at 6 MiB
// per scan and grows only as ranges are observed.
const MAX_LOCAL_PARQUET_RANGES: usize = 262_144;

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
    /// Bytes returned by Parquet range reads, including footer/index metadata
    /// as well as compressed column pages. For remote object reads this is
    /// the same byte count as `remote_bytes_read`; it is not a page-only
    /// measure and must not be compared to selected page bytes as an exact
    /// read-amplification ratio.
    pub compressed_bytes_read: u64,
    /// Bytes returned by object-store range requests. Full-object `get` calls
    /// are not included. ADLS and generic Parquet object readers both report
    /// the response bytes, not the requested range length.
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
    /// Number and cumulative elapsed time of Parquet batch-reader `next`
    /// calls on this scan. Calls may overlap across readers, so this is a sum
    /// of call durations rather than statement wall time.
    pub parquet_next_calls: u64,
    pub parquet_next_elapsed: Duration,
    /// Thread CPU time spent inside synchronous Parquet batch-reader calls.
    /// `None` means opt-in timing was disabled or this platform has no
    /// supported implementation.
    pub parquet_next_cpu_ns: Option<u64>,
    /// CPU spent evaluating the late row predicate on decoded batches.
    /// Present only when scan CPU timing is enabled and supported.
    pub late_filter_predicate_cpu_ns: Option<u64>,
    /// CPU spent materializing filtered record batches after late predicate
    /// evaluation. Present only when scan CPU timing is enabled and supported.
    pub late_filter_materialize_cpu_ns: Option<u64>,
    pub late_filter_batches: u64,
    /// CPU spent evaluating decoder-side row predicates (Parquet RowFilter).
    /// This is a sub-phase of `parquet_next_cpu_ns`, not additive to it.
    pub decoder_filter_predicate_cpu_ns: Option<u64>,
    pub decoder_filter_batches: u64,
    /// Local Parquet `Read::read` / `ChunkReader::get_bytes` calls observed
    /// while any Parquet `next` call for this scan is active. The scan-wide
    /// gate may include concurrent metadata reads; cumulative call time may
    /// overlap across reader threads and is not wall time.
    /// Successful reads issued by the underlying local file reader beneath
    /// Parquet's buffering layer.
    pub local_file_read_calls: u64,
    pub local_file_read_elapsed: Duration,
    /// Thread CPU time spent inside underlying local file `Read::read` calls.
    /// `None` means opt-in timing was disabled or this platform has no
    /// supported implementation.
    pub local_file_read_cpu_ns: Option<u64>,
    /// Direct ChunkReader::get_bytes reads, timed separately from buffered
    /// underlying-file reads.
    pub local_file_range_reads: u64,
    pub local_file_range_read_elapsed: Duration,
    /// Counts of local read calls by fixed logarithmic byte-size bucket.
    pub local_file_read_size_buckets: [u64; LOCAL_READ_SIZE_BUCKET_UPPER_BOUNDS.len()],
    /// Logical byte ranges delivered to Parquet by local `get_read` streams.
    /// These are read spans, not Parquet's compressed-column-chunk estimates.
    pub local_parquet_range_count: u64,
    pub local_parquet_range_delivered_bytes: u64,
    /// Union size of retained logical-range samples, grouped by file identity.
    /// Use `local_parquet_ranges_truncated` to determine whether this is exact.
    pub local_parquet_range_union_bytes: u64,
    /// Unrequested bytes between sorted, non-overlapping retained ranges in
    /// the same file. These gaps are candidates for bounded coalescing.
    /// Use `local_parquet_ranges_truncated` to determine whether exact.
    pub local_parquet_range_gap_count: u64,
    pub local_parquet_range_gap_bytes: u64,
    pub local_parquet_range_max_gap_bytes: u64,
    pub local_parquet_range_gaps_le_4k: u64,
    pub local_parquet_range_gaps_le_16k: u64,
    pub local_parquet_range_gaps_le_64k: u64,
    pub local_parquet_range_gaps_le_256k: u64,
    pub local_parquet_range_gaps_le_1m: u64,
    /// False means no ranges were collected (diagnostics disabled), not that
    /// a measured scan had no Parquet ranges.
    pub local_parquet_range_diagnostics_enabled: bool,
    pub local_parquet_ranges_truncated: bool,
    /// Decoder lanes that ran, and the spread between the lightest and the
    /// heaviest: a wide spread is skew, not a slow store.
    pub lanes: u64,
    pub lane_rows_min: u64,
    pub lane_rows_max: u64,
    pub lane_elapsed_min: Duration,
    pub lane_elapsed_max: Duration,
    /// Maximum number of concurrent calls to a reader's `next_batch` method
    /// observed for this scan. This measures overlapping read/decode calls,
    /// not merely configured worker threads.
    pub max_concurrent_reader_calls: u64,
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

    /// Residual time inside Parquet `next()` after subtracting cumulative
    /// local file-read call time. This is an approximation of decoder and
    /// other in-call work, not a direct CPU-time measurement.
    pub fn parquet_next_residual_elapsed(&self) -> Duration {
        self.parquet_next_elapsed
            .saturating_sub(self.local_file_read_elapsed)
            .saturating_sub(self.local_file_range_read_elapsed)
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
    parquet_next_active: AtomicU64,
    parquet_next_calls: AtomicU64,
    parquet_next_nanos: AtomicU64,
    parquet_next_cpu_nanos: AtomicU64,
    late_filter_predicate_cpu_nanos: AtomicU64,
    late_filter_materialize_cpu_nanos: AtomicU64,
    late_filter_batches: AtomicU64,
    decoder_filter_predicate_cpu_nanos: AtomicU64,
    decoder_filter_batches: AtomicU64,
    local_file_read_calls: AtomicU64,
    local_file_read_nanos: AtomicU64,
    local_file_read_cpu_nanos: AtomicU64,
    local_file_range_reads: AtomicU64,
    local_file_range_read_nanos: AtomicU64,
    local_file_read_size_buckets: [AtomicU64; LOCAL_READ_SIZE_BUCKET_UPPER_BOUNDS.len()],
    local_parquet_range_count: AtomicU64,
    local_parquet_range_delivered_bytes: AtomicU64,
    local_parquet_ranges: Mutex<Vec<LocalParquetRange>>,
    local_parquet_ranges_truncated: AtomicU64,
    local_parquet_range_diagnostics_enabled: AtomicU64,
    lanes: AtomicU64,
    lane_rows_min: AtomicU64,
    lane_rows_max: AtomicU64,
    lane_nanos_min: AtomicU64,
    lane_nanos_max: AtomicU64,
    active_reader_calls: AtomicU64,
    max_concurrent_reader_calls: AtomicU64,
}

#[derive(Clone, Copy, Debug)]
struct LocalParquetRange {
    file_id: u64,
    start: u64,
    end: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct LocalParquetRangeSummary {
    union_bytes: u64,
    gap_count: u64,
    gap_bytes: u64,
    max_gap_bytes: u64,
    gaps_le_4k: u64,
    gaps_le_16k: u64,
    gaps_le_64k: u64,
    gaps_le_256k: u64,
    gaps_le_1m: u64,
}

impl ScanMetrics {
    pub fn snapshot(&self) -> ScanMetricsSnapshot {
        let range_summary = self.local_parquet_range_summary();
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
            parquet_next_calls: self.load(&self.0.parquet_next_calls),
            parquet_next_elapsed: Duration::from_nanos(self.load(&self.0.parquet_next_nanos)),
            parquet_next_cpu_ns: scan_cpu_timing_available()
                .then(|| self.load(&self.0.parquet_next_cpu_nanos)),
            late_filter_predicate_cpu_ns: scan_cpu_timing_available()
                .then(|| self.load(&self.0.late_filter_predicate_cpu_nanos)),
            late_filter_materialize_cpu_ns: scan_cpu_timing_available()
                .then(|| self.load(&self.0.late_filter_materialize_cpu_nanos)),
            late_filter_batches: self.load(&self.0.late_filter_batches),
            decoder_filter_predicate_cpu_ns: scan_cpu_timing_available()
                .then(|| self.load(&self.0.decoder_filter_predicate_cpu_nanos)),
            decoder_filter_batches: self.load(&self.0.decoder_filter_batches),
            local_file_read_calls: self.load(&self.0.local_file_read_calls),
            local_file_read_elapsed: Duration::from_nanos(self.load(&self.0.local_file_read_nanos)),
            local_file_read_cpu_ns: scan_cpu_timing_available()
                .then(|| self.load(&self.0.local_file_read_cpu_nanos)),
            local_file_range_reads: self.load(&self.0.local_file_range_reads),
            local_file_range_read_elapsed: Duration::from_nanos(
                self.load(&self.0.local_file_range_read_nanos),
            ),
            local_file_read_size_buckets: std::array::from_fn(|index| {
                self.load(&self.0.local_file_read_size_buckets[index])
            }),
            local_parquet_range_count: self.load(&self.0.local_parquet_range_count),
            local_parquet_range_delivered_bytes: self
                .load(&self.0.local_parquet_range_delivered_bytes),
            local_parquet_range_union_bytes: range_summary.union_bytes,
            local_parquet_range_gap_count: range_summary.gap_count,
            local_parquet_range_gap_bytes: range_summary.gap_bytes,
            local_parquet_range_max_gap_bytes: range_summary.max_gap_bytes,
            local_parquet_range_gaps_le_4k: range_summary.gaps_le_4k,
            local_parquet_range_gaps_le_16k: range_summary.gaps_le_16k,
            local_parquet_range_gaps_le_64k: range_summary.gaps_le_64k,
            local_parquet_range_gaps_le_256k: range_summary.gaps_le_256k,
            local_parquet_range_gaps_le_1m: range_summary.gaps_le_1m,
            local_parquet_range_diagnostics_enabled: self
                .load(&self.0.local_parquet_range_diagnostics_enabled)
                > 0,
            local_parquet_ranges_truncated: self.load(&self.0.local_parquet_ranges_truncated) > 0,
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
            max_concurrent_reader_calls: self.load(&self.0.max_concurrent_reader_calls),
        }
    }

    /// Mark the start of an actual reader `next_batch` call. Keep the guard
    /// alive only for the call so the maximum measures real overlap, not
    /// workers that are idle or blocked on their bounded output channel.
    pub fn reader_call_started(&self) -> ScanReaderCallGuard {
        let active = self.0.active_reader_calls.fetch_add(1, Ordering::Relaxed) + 1;
        self.0
            .max_concurrent_reader_calls
            .fetch_max(active, Ordering::Relaxed);
        ScanReaderCallGuard(Arc::clone(&self.0))
    }

    pub(crate) fn parquet_next_call_started(&self) -> ParquetNextCallGuard {
        self.0.parquet_next_active.fetch_add(1, Ordering::Relaxed);
        ParquetNextCallGuard(Arc::clone(&self.0))
    }

    pub(crate) fn parquet_next_is_active(&self) -> bool {
        self.0.parquet_next_active.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn enable_local_parquet_range_diagnostics(&self) {
        self.0
            .local_parquet_range_diagnostics_enabled
            .store(1, Ordering::Relaxed);
    }

    pub(crate) fn local_parquet_range_diagnostics_enabled(&self) -> bool {
        self.0
            .local_parquet_range_diagnostics_enabled
            .load(Ordering::Relaxed)
            > 0
    }

    pub(crate) fn parquet_next_call_finished(&self, elapsed: Duration, cpu_ns: Option<u64>) {
        self.0.parquet_next_calls.fetch_add(1, Ordering::Relaxed);
        add_duration(&self.0.parquet_next_nanos, elapsed);
        if let Some(cpu_ns) = cpu_ns {
            self.0
                .parquet_next_cpu_nanos
                .fetch_add(cpu_ns, Ordering::Relaxed);
        }
    }

    pub(crate) fn late_filter_finished(
        &self,
        predicate_cpu_ns: Option<u64>,
        materialize_cpu_ns: Option<u64>,
    ) {
        self.0.late_filter_batches.fetch_add(1, Ordering::Relaxed);
        if let Some(cpu_ns) = predicate_cpu_ns {
            self.0
                .late_filter_predicate_cpu_nanos
                .fetch_add(cpu_ns, Ordering::Relaxed);
        }
        if let Some(cpu_ns) = materialize_cpu_ns {
            self.0
                .late_filter_materialize_cpu_nanos
                .fetch_add(cpu_ns, Ordering::Relaxed);
        }
    }

    pub(crate) fn decoder_filter_predicate_finished(&self, cpu_ns: Option<u64>) {
        self.0
            .decoder_filter_batches
            .fetch_add(1, Ordering::Relaxed);
        if let Some(cpu_ns) = cpu_ns {
            self.0
                .decoder_filter_predicate_cpu_nanos
                .fetch_add(cpu_ns, Ordering::Relaxed);
        }
    }

    /// Attribute local read-call time while a Parquet batch read is active
    /// somewhere in this scan. This scan-wide gate can include concurrent
    /// metadata reads; it is diagnostic, not an exclusive phase timer.
    pub(crate) fn local_file_read_finished(
        &self,
        elapsed: Duration,
        bytes: usize,
        cpu_ns: Option<u64>,
    ) {
        if self.0.parquet_next_active.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.0.local_file_read_calls.fetch_add(1, Ordering::Relaxed);
        add_duration(&self.0.local_file_read_nanos, elapsed);
        if let Some(cpu_ns) = cpu_ns {
            self.0
                .local_file_read_cpu_nanos
                .fetch_add(cpu_ns, Ordering::Relaxed);
        }
        let bucket = LOCAL_READ_SIZE_BUCKET_UPPER_BOUNDS
            .iter()
            .position(|upper| (bytes as u64) < *upper)
            .unwrap_or(LOCAL_READ_SIZE_BUCKET_UPPER_BOUNDS.len() - 1);
        self.0.local_file_read_size_buckets[bucket].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn local_file_range_finished(&self, elapsed: Duration) {
        if self.0.parquet_next_active.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.0
            .local_file_range_reads
            .fetch_add(1, Ordering::Relaxed);
        add_duration(&self.0.local_file_range_read_nanos, elapsed);
    }

    /// Record the logical byte span a Parquet `get_read` stream delivered to
    /// its caller. The path itself is deliberately not retained or exposed;
    /// the caller supplies a process-local hash solely to group ranges from
    /// the same file when calculating gaps.
    pub(crate) fn local_parquet_range_read(&self, file_id: u64, start: u64, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let Some(end) = start.checked_add(bytes) else {
            self.0
                .local_parquet_ranges_truncated
                .store(1, Ordering::Relaxed);
            return;
        };
        self.0
            .local_parquet_range_count
            .fetch_add(1, Ordering::Relaxed);
        self.0
            .local_parquet_range_delivered_bytes
            .fetch_add(bytes, Ordering::Relaxed);
        let mut ranges = self
            .0
            .local_parquet_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if ranges.len() >= MAX_LOCAL_PARQUET_RANGES {
            self.0
                .local_parquet_ranges_truncated
                .store(1, Ordering::Relaxed);
            return;
        }
        ranges.push(LocalParquetRange {
            file_id,
            start,
            end,
        });
    }

    fn local_parquet_range_summary(&self) -> LocalParquetRangeSummary {
        if !self.local_parquet_range_diagnostics_enabled() {
            return LocalParquetRangeSummary::default();
        }
        let mut ranges = self
            .0
            .local_parquet_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ranges.sort_unstable_by_key(|range| (range.file_id, range.start, range.end));
        let mut summary = LocalParquetRangeSummary::default();
        let mut current_file = None;
        let mut current_start: u64 = 0;
        let mut current_end: u64 = 0;
        for range in ranges.iter().copied() {
            if current_file != Some(range.file_id) {
                if current_file.is_some() {
                    summary.union_bytes = summary
                        .union_bytes
                        .saturating_add(current_end.saturating_sub(current_start));
                }
                current_file = Some(range.file_id);
                current_start = range.start;
                current_end = range.end;
            } else if range.start <= current_end {
                current_end = current_end.max(range.end);
            } else {
                summary.union_bytes = summary
                    .union_bytes
                    .saturating_add(current_end.saturating_sub(current_start));
                let gap = range.start.saturating_sub(current_end);
                summary.gap_count += 1;
                summary.gap_bytes = summary.gap_bytes.saturating_add(gap);
                summary.max_gap_bytes = summary.max_gap_bytes.max(gap);
                summary.gaps_le_4k += u64::from(gap <= 4 * 1024);
                summary.gaps_le_16k += u64::from(gap <= 16 * 1024);
                summary.gaps_le_64k += u64::from(gap <= 64 * 1024);
                summary.gaps_le_256k += u64::from(gap <= 256 * 1024);
                summary.gaps_le_1m += u64::from(gap <= 1024 * 1024);
                current_start = range.start;
                current_end = range.end;
            }
        }
        if current_file.is_some() {
            summary.union_bytes = summary
                .union_bytes
                .saturating_add(current_end.saturating_sub(current_start));
        }
        summary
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
    /// Add time spent resolving the metadata snapshot before opening data files.
    pub fn snapshot_time(&self, value: Duration) {
        add_duration(&self.0.snapshot_nanos, value);
    }
    pub(crate) fn footer_time(&self, value: Duration) {
        add_duration(&self.0.footer_nanos, value);
    }
    pub(crate) fn read_time(&self, value: Duration) {
        add_duration(&self.0.read_nanos, value);
    }
}

/// RAII scope for one active storage-reader call.
pub struct ScanReaderCallGuard(Arc<ScanMetricsInner>);

impl Drop for ScanReaderCallGuard {
    fn drop(&mut self) {
        self.0.active_reader_calls.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) struct ParquetNextCallGuard(Arc<ScanMetricsInner>);

impl Drop for ParquetNextCallGuard {
    fn drop(&mut self) {
        self.0.parquet_next_active.fetch_sub(1, Ordering::Relaxed);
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
    use std::sync::{Arc, Barrier};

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
    fn predicate_phase_cpu_metrics_are_shared_and_count_batches() {
        let metrics = ScanMetrics::default();
        let clone = metrics.clone();
        metrics.late_filter_finished(Some(11), Some(13));
        clone.late_filter_finished(Some(17), Some(19));
        clone.decoder_filter_predicate_finished(Some(23));

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.late_filter_batches, 2);
        assert_eq!(snapshot.decoder_filter_batches, 1);
        if snapshot.late_filter_predicate_cpu_ns.is_some() {
            assert_eq!(snapshot.late_filter_predicate_cpu_ns, Some(28));
            assert_eq!(snapshot.late_filter_materialize_cpu_ns, Some(32));
            assert_eq!(snapshot.decoder_filter_predicate_cpu_ns, Some(23));
        }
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
    fn reader_call_metric_counts_observed_overlap_not_worker_configuration() {
        let metrics = ScanMetrics::default();
        let barrier = Arc::new(Barrier::new(3));
        let handles = (0..2)
            .map(|_| {
                let metrics = metrics.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let _active_call = metrics.reader_call_started();
                    barrier.wait();
                    barrier.wait();
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        assert_eq!(metrics.snapshot().max_concurrent_reader_calls, 2);
        barrier.wait();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(metrics.snapshot().max_concurrent_reader_calls, 2);
    }

    #[test]
    fn local_file_read_time_is_a_subset_of_parquet_next_time() {
        use std::time::Duration;

        let metrics = ScanMetrics::default();
        metrics.local_file_read_finished(Duration::from_nanos(99), 0, None);
        {
            let _next = metrics.parquet_next_call_started();
            metrics.local_file_read_finished(Duration::from_nanos(3), 512, Some(2));
            metrics.local_file_read_finished(Duration::from_nanos(2), 65_536, Some(3));
            metrics.local_file_range_finished(Duration::from_nanos(7));
            metrics.parquet_next_call_finished(Duration::from_nanos(20), Some(11));
        }

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.local_file_read_calls, 2);
        assert_eq!(snapshot.local_file_read_elapsed, Duration::from_nanos(5));
        assert_eq!(snapshot.local_file_range_reads, 1);
        assert_eq!(
            snapshot.local_file_range_read_elapsed,
            Duration::from_nanos(7)
        );
        assert_eq!(snapshot.local_file_read_size_buckets[0], 1);
        assert_eq!(snapshot.local_file_read_size_buckets[1], 0);
        assert_eq!(snapshot.local_file_read_size_buckets[4], 1);
        assert_eq!(snapshot.parquet_next_calls, 1);
        assert_eq!(snapshot.parquet_next_elapsed, Duration::from_nanos(20));
        assert_eq!(
            metrics
                .0
                .parquet_next_cpu_nanos
                .load(std::sync::atomic::Ordering::Relaxed),
            11
        );
        assert_eq!(
            metrics
                .0
                .local_file_read_cpu_nanos
                .load(std::sync::atomic::Ordering::Relaxed),
            5
        );
        assert_eq!(
            snapshot
                .parquet_next_elapsed
                .saturating_sub(snapshot.local_file_read_elapsed)
                .saturating_sub(snapshot.local_file_range_read_elapsed),
            Duration::from_nanos(8)
        );
    }
}
