//! Immutable, owner-scoped result pages with process/query disk quotas and TTL.
//!
//! A paged statement's pages are served while the statement still runs: the
//! writer is registered in the store when it is created (`begin`), every page
//! it flushes is readable as soon as its file is on disk, and `publish` marks
//! the entry complete. A writer that is dropped without `publish`, or an
//! in-progress entry that is removed, leaves a tombstone for the TTL so that a
//! client already following the pages sees `410 Gone` rather than a `404` it
//! cannot tell from an expired result.
use crate::security::Identity;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

// Keep the first result page large enough to avoid an extra client round-trip
// for ordinary small query results. The same byte cap still bounds the page,
// so wide rows flush earlier; larger results continue streaming in bounded
// continuation pages while root tasks are running.
const FIRST_PAGE_ROWS: usize = 10_000;
const PAGE_ROWS: usize = 100_000;
const PAGE_BYTES: usize = 4 * 1024 * 1024;
/// The defaults of `KAVEON_RESULT_QUERY_DISK_LIMIT_BYTES` and
/// `KAVEON_RESULT_DISK_LIMIT_BYTES`.
pub const DEFAULT_QUERY_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_PROCESS_BYTES: u64 = 1024 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(900);
const RETAINED_RESULTS: usize = 100;
const RESULT_DIRECTORY_PREFIX: &str = "kaveon-result-";

const IN_PROGRESS: u8 = 0;
const COMPLETE: u8 = 1;
const ABORTED: u8 = 2;

pub struct ResultStore {
    results: Mutex<HashMap<String, Entry>>,
    used: Arc<AtomicU64>,
    /// One result's disk, and the process's across results.
    query_bytes: u64,
    process_bytes: u64,
}

impl Default for ResultStore {
    fn default() -> Self {
        Self::with_limits(DEFAULT_QUERY_BYTES, DEFAULT_PROCESS_BYTES)
    }
}
struct Entry {
    owner: String,
    expires: Instant,
    pages: Arc<Pages>,
}
/// The on-disk pages of one result, shared by the store's entry and the
/// writer that produces them. Readers observe `pages` with `Acquire` after
/// the writer stored it with `Release` behind the page file's write, so a
/// page count never names a file that is not fully on disk.
struct Pages {
    directory: PathBuf,
    used: Arc<AtomicU64>,
    query_bytes: u64,
    process_bytes: u64,
    bytes: AtomicU64,
    pages: AtomicUsize,
    rows: AtomicUsize,
    state: AtomicU8,
}
pub struct ResultWriter {
    shared: Arc<Pages>,
    /// Rows are serialized directly into this bounded page buffer. Keeping a
    /// single contiguous buffer avoids one allocation per result row and the
    /// second full-page copy that assembling a `Vec<Vec<u8>>` requires.
    page: Vec<u8>,
    page_rows: usize,
    published: bool,
    pub rows: usize,
}
/// One page lookup that did not fail.
#[derive(Debug, PartialEq)]
pub enum ResultPage {
    /// `200`: the page's rows, with `next_uri`, `row_count` and `complete`.
    Ready(Value),
    /// `202`: the writer is still running and this is the next page it has
    /// not flushed yet; the body carries `id`, `row_count` and `complete`.
    Pending(Value),
}
/// A result page already encoded as its HTTP JSON envelope. The stored data
/// array is validated and copied into the envelope without constructing a
/// `serde_json::Value` tree for every cell.
#[derive(Debug, PartialEq)]
pub enum ResultPageBody {
    Ready(Vec<u8>),
    Pending(Vec<u8>),
}
impl ResultStore {
    /// A store whose results may take `query_bytes` each and
    /// `process_bytes` together (`KAVEON_RESULT_QUERY_DISK_LIMIT_BYTES`,
    /// `KAVEON_RESULT_DISK_LIMIT_BYTES`).
    pub fn with_limits(query_bytes: u64, process_bytes: u64) -> Self {
        // Result pages are deliberately process-local.  A coordinator crash
        // cannot restore their ownership safely, but it can leave the page
        // directories behind in the shared temp directory.  Remove only
        // directories older than the result TTL: a live neighboring process
        // is never touched, while stale pages from a prior process are
        // eventually reclaimed on the next startup.
        cleanup_orphaned_result_directories();
        Self {
            results: Mutex::new(HashMap::new()),
            used: Arc::new(AtomicU64::new(0)),
            query_bytes,
            process_bytes,
        }
    }

    /// Removes a result. A complete result is forgotten outright; an
    /// in-progress one becomes a tombstone (`410 Gone` for the TTL) and its
    /// disk is released now, so a still-running writer fails on its next
    /// page rather than writing into a directory nobody will read.
    pub fn remove(&self, id: &str) {
        if let Ok(mut entries) = self.results.lock()
            && let Some(entry) = entries.get(id)
        {
            match entry.pages.state.load(Ordering::Acquire) {
                IN_PROGRESS => entry.pages.abort(),
                COMPLETE => {
                    entries.remove(id);
                }
                _ => {}
            }
        }
    }
    /// The rows a live result holds so far (all of them once complete).
    pub fn row_count(&self, id: &str) -> Option<usize> {
        self.results.lock().ok().and_then(|entries| {
            entries
                .get(id)
                .filter(|entry| entry.pages.state.load(Ordering::Acquire) != ABORTED)
                .map(|entry| entry.pages.rows.load(Ordering::Acquire))
        })
    }
    /// Whether a live (in-progress or complete) result is registered.
    pub fn contains(&self, id: &str) -> bool {
        self.results.lock().is_ok_and(|entries| {
            entries
                .get(id)
                .is_some_and(|entry| entry.pages.state.load(Ordering::Acquire) != ABORTED)
        })
    }
    /// Registers an in-progress result for `owner` and returns its writer.
    /// Pages the writer flushes are readable through `page` immediately.
    pub fn begin(&self, id: &str, owner: &str) -> std::io::Result<ResultWriter> {
        self.cleanup();
        let mut results = self
            .results
            .lock()
            .map_err(|_| std::io::Error::other("result store unavailable"))?;
        // Completed pages are bounded cache entries. Evict the oldest
        // completed result before refusing a new statement; in-progress
        // results are never evicted because their producer still owns the
        // execution lifecycle. Query history remains authoritative for an
        // evicted result, while its result pages correctly become 404.
        while results
            .values()
            .filter(|entry| entry.pages.state.load(Ordering::Acquire) != ABORTED)
            .count()
            >= RETAINED_RESULTS
        {
            let oldest_complete = results
                .iter()
                .filter(|(_, entry)| entry.pages.state.load(Ordering::Acquire) == COMPLETE)
                .min_by_key(|(_, entry)| entry.expires)
                .map(|(id, _)| id.clone());
            let Some(oldest_complete) = oldest_complete else {
                break;
            };
            results.remove(&oldest_complete);
        }
        let live = results
            .values()
            .filter(|entry| entry.pages.state.load(Ordering::Acquire) != ABORTED)
            .count();
        if live >= RETAINED_RESULTS {
            return Err(std::io::Error::other(
                "result retention limit reached; retry after expiration",
            ));
        }
        let directory =
            std::env::temp_dir().join(format!("kaveon-result-{}", uuid::Uuid::new_v4()));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let mut builder = builder;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        let shared = Arc::new(Pages {
            directory,
            used: self.used.clone(),
            query_bytes: self.query_bytes,
            process_bytes: self.process_bytes,
            bytes: AtomicU64::new(0),
            pages: AtomicUsize::new(0),
            rows: AtomicUsize::new(0),
            state: AtomicU8::new(IN_PROGRESS),
        });
        results.insert(
            id.into(),
            Entry {
                owner: owner.into(),
                expires: Instant::now() + TTL,
                pages: Arc::clone(&shared),
            },
        );
        Ok(ResultWriter {
            shared,
            page: Vec::with_capacity(64 * 1024),
            page_rows: 0,
            published: false,
            rows: 0,
        })
    }
    /// Flushes the writer's tail page and marks the result complete. Fails
    /// when the result was removed while it was being written.
    pub fn publish(&self, id: &str, mut writer: ResultWriter) -> std::io::Result<()> {
        let mut results = self
            .results
            .lock()
            .map_err(|_| std::io::Error::other("result store unavailable"))?;
        // The tail page lands under the lock `page` holds: a reader never
        // sees the final page count beside an in-progress state, which would
        // hand out a `next_uri` that answers 404 once the state catches up.
        writer.flush()?;
        let entry = results
            .get_mut(id)
            .filter(|entry| Arc::ptr_eq(&entry.pages, &writer.shared))
            .ok_or_else(|| std::io::Error::other("result was removed before it completed"))?;
        if entry
            .pages
            .state
            .compare_exchange(IN_PROGRESS, COMPLETE, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(std::io::Error::other(
                "result was removed before it completed",
            ));
        }
        entry.expires = Instant::now() + TTL;
        writer.published = true;
        Ok(())
    }
    pub fn page(
        &self,
        id: &str,
        index: usize,
        identity: &Identity,
    ) -> Result<ResultPage, StatusCode> {
        self.cleanup();
        let entries = self
            .results
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let entry = entries
            .get(id)
            .filter(|entry| identity.can_view(Some(&entry.owner)))
            .ok_or(StatusCode::NOT_FOUND)?;
        let pages = &entry.pages;
        // Under the lock the state and the count agree: `publish` flushes the
        // tail page and marks the entry complete while holding it.
        let state = pages.state.load(Ordering::Acquire);
        if state == ABORTED {
            return Err(StatusCode::GONE);
        }
        let complete = state == COMPLETE;
        let flushed = pages.pages.load(Ordering::Acquire);
        let rows = pages.rows.load(Ordering::Acquire);
        if index >= flushed {
            if !complete && index == flushed {
                return Ok(ResultPage::Pending(
                    serde_json::json!({"id": id, "row_count": rows, "complete": false}),
                ));
            }
            return Err(StatusCode::NOT_FOUND);
        }
        let data: Value = serde_json::from_reader(
            fs::File::open(pages.directory.join(format!("{index}.json")))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let next = (index + 1 < flushed || !complete)
            .then(|| format!("/v1/query/{id}/results/{}", index + 1));
        Ok(ResultPage::Ready(serde_json::json!({
            "id": id,
            "data": data,
            "next_uri": next,
            "row_count": rows,
            "complete": complete,
        })))
    }
    /// Read a page as an HTTP-ready JSON envelope without materializing every
    /// row as a `Value`. The page is generated by `ResultWriter`, but validate
    /// it before forwarding so a truncated or damaged file fails closed just
    /// as it does through `page`.
    pub fn page_body(
        &self,
        id: &str,
        index: usize,
        identity: &Identity,
    ) -> Result<ResultPageBody, StatusCode> {
        self.cleanup();
        let entries = self
            .results
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let entry = entries
            .get(id)
            .filter(|entry| identity.can_view(Some(&entry.owner)))
            .ok_or(StatusCode::NOT_FOUND)?;
        let pages = &entry.pages;
        let state = pages.state.load(Ordering::Acquire);
        if state == ABORTED {
            return Err(StatusCode::GONE);
        }
        let complete = state == COMPLETE;
        let flushed = pages.pages.load(Ordering::Acquire);
        let rows = pages.rows.load(Ordering::Acquire);
        if index >= flushed {
            if !complete && index == flushed {
                let pending = serde_json::to_vec(&serde_json::json!({
                    "id": id,
                    "row_count": rows,
                    "complete": false,
                }))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                return Ok(ResultPageBody::Pending(pending));
            }
            return Err(StatusCode::NOT_FOUND);
        }

        let page_path = pages.directory.join(format!("{index}.json"));
        let page_len = fs::metadata(&page_path)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .len();
        let next = (index + 1 < flushed || !complete)
            .then(|| format!("/v1/query/{id}/results/{}", index + 1));
        let mut body = Vec::with_capacity(
            usize::try_from(page_len)
                .unwrap_or(usize::MAX)
                .saturating_add(id.len() + next.as_ref().map_or(4, String::len) + 96),
        );
        body.extend_from_slice(b"{\"id\":");
        serde_json::to_writer(&mut body, id).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        body.extend_from_slice(b",\"data\":");

        let data_start = body.len();
        fs::File::open(page_path)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .read_to_end(&mut body)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut deserializer = serde_json::Deserializer::from_slice(&body[data_start..]);
        serde::de::IgnoredAny::deserialize(&mut deserializer)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        deserializer
            .end()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        // The page is validated in place and already follows the envelope
        // prefix, avoiding a parsed value tree and a second page copy.
        body.extend_from_slice(b",\"next_uri\":");
        serde_json::to_writer(&mut body, &next).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        write!(&mut body, ",\"row_count\":{rows},\"complete\":{complete}}}")
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(ResultPageBody::Ready(body))
    }
    pub fn cleanup(&self) {
        if let Ok(mut entries) = self.results.lock() {
            entries.retain(|_, entry| {
                // A result still being produced has not started its window:
                // `begin` set the expiry at creation and `publish` resets it
                // when the state flips to `COMPLETE`, so retaining an
                // in-progress result costs nothing in how long a finished one
                // is kept. Evicting one instead reaped live work: a statement
                // that took longer than the window to produce its result lost
                // it at the very end, with `publish` failing on an entry that
                // was no longer there -- a cube grouping over 504M rows ran
                // 1,063,742 ms and died that way, 164 s past a 900 s window,
                // while the one that finished 5 s past it survived only
                // because no cleanup had run in between.
                //
                // A producer that dies does not leak: the writer's `Drop`
                // marks the pages `ABORTED`, which falls to the rule below.
                if entry.pages.state.load(Ordering::Acquire) == IN_PROGRESS {
                    return true;
                }
                entry.expires > Instant::now()
            });
        }
    }
}

fn cleanup_orphaned_result_directories() {
    let temp = std::env::temp_dir();
    let cutoff = std::time::SystemTime::now()
        .checked_sub(TTL)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let Ok(entries) = fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_result_dir = entry
            .file_name()
            .to_string_lossy()
            .starts_with(RESULT_DIRECTORY_PREFIX)
            && path.is_dir();
        if !is_result_dir {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified <= cutoff);
        if stale {
            let _ = fs::remove_dir_all(path);
        }
    }
}
impl Pages {
    /// Marks the result gone and releases its disk; a later `publish` fails.
    fn abort(&self) {
        self.state.store(ABORTED, Ordering::Release);
        self.release();
    }
    /// Removes the page files and returns their bytes to the process quota.
    /// Idempotent, and repeated on the writer's drop after a removal so a
    /// page the writer was still putting down does not outlive its result.
    fn release(&self) {
        let _ = fs::remove_dir_all(&self.directory);
        let bytes = self.bytes.swap(0, Ordering::AcqRel);
        self.used.fetch_sub(bytes, Ordering::AcqRel);
    }
}
impl Drop for Pages {
    fn drop(&mut self) {
        self.release();
    }
}
impl ResultWriter {
    pub fn push(&mut self, row: Vec<Value>) -> std::io::Result<()> {
        let row_limit = if self.shared.pages.load(Ordering::Acquire) == 0 {
            FIRST_PAGE_ROWS
        } else {
            PAGE_ROWS
        };
        if self.page_rows >= row_limit {
            self.flush()?;
        }

        if self.page.is_empty() {
            self.page.push(b'[');
        }
        let row_start = self.page.len();
        if self.page_rows > 0 {
            self.page.push(b',');
        }
        let encoded_start = self.page.len();
        serde_json::to_writer(&mut self.page, &row)?;
        let row_bytes = self.page.len() - encoded_start;
        if row_bytes + 2 > PAGE_BYTES {
            self.page.truncate(row_start);
            return Err(std::io::Error::other(
                "single result row exceeds 4 MiB page limit",
            ));
        }
        if self.page.len() + 1 > PAGE_BYTES {
            // This row belongs on the next page. Restore the existing page,
            // flush it, then encode the row once into an empty page.
            self.page.truncate(row_start);
            self.flush()?;
            self.page.push(b'[');
            serde_json::to_writer(&mut self.page, &row)?;
        }
        self.page_rows += 1;
        self.rows += 1;
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let shared = &self.shared;
        let flushed = shared.pages.load(Ordering::Acquire);
        if self.page_rows == 0 && flushed > 0 {
            return Ok(());
        }
        if shared.state.load(Ordering::Acquire) == ABORTED {
            return Err(std::io::Error::other(
                "result was removed before it completed",
            ));
        }
        if self.page_rows == 0 {
            // An empty result still has one readable JSON page.
            self.page.extend_from_slice(b"[]");
        } else {
            self.page.push(b']');
        }
        let bytes = self.page.len() as u64;
        if shared.bytes.load(Ordering::Acquire) + bytes > shared.query_bytes {
            return Err(std::io::Error::other(format!(
                "query result disk quota exceeded ({}); raise KAVEON_RESULT_QUERY_DISK_LIMIT_BYTES on the coordinator, or narrow the result",
                mebibytes(shared.query_bytes)
            )));
        }
        kaveon_core::try_update_u64(
            &shared.used,
            Ordering::AcqRel,
            Ordering::Acquire,
            |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= shared.process_bytes)
            },
        )
            .map_err(|_| {
                std::io::Error::other(format!(
                    "process result disk quota exceeded ({}); raise KAVEON_RESULT_DISK_LIMIT_BYTES on the coordinator, or wait for results to expire",
                    mebibytes(shared.process_bytes)
                ))
            })?;
        shared.bytes.fetch_add(bytes, Ordering::AcqRel);
        fs::write(shared.directory.join(format!("{flushed}.json")), &self.page)?;
        // Rows before pages: a reader that sees the new count sees at least
        // the rows it holds.
        shared.rows.fetch_add(self.page_rows, Ordering::AcqRel);
        shared.pages.store(flushed + 1, Ordering::Release);
        self.page.clear();
        self.page_rows = 0;
        Ok(())
    }
}
impl Drop for ResultWriter {
    fn drop(&mut self) {
        if !self.published {
            self.shared.abort();
        }
    }
}

/// `256 MiB`, `1.5 GiB`: the quota as people set it.
fn mebibytes(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= GIB && bytes.is_multiple_of(GIB / 2) {
        let whole = bytes / GIB;
        let half = (bytes % GIB) / (GIB / 2);
        if half == 0 {
            format!("{whole} GiB")
        } else {
            format!("{whole}.5 GiB")
        }
    } else {
        format!("{} MiB", bytes / MIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_over_its_query_quota_fails_the_writer_and_names_the_setting() {
        let store = ResultStore::with_limits(64, 1024);
        let mut writer = store.begin("small", "owner").unwrap();
        // The first page is bigger than 64 bytes: the flush that carries
        // it fails, on push or on publish.
        let mut failure = None;
        for index in 0..PAGE_ROWS {
            if let Err(error) = writer.push(vec![Value::from(index)]) {
                failure = Some(error);
                break;
            }
        }
        let error = match failure {
            Some(error) => error,
            None => store.publish("small", writer).unwrap_err(),
        }
        .to_string();
        assert!(
            error.contains("query result disk quota exceeded (0 MiB)")
                && error.contains("KAVEON_RESULT_QUERY_DISK_LIMIT_BYTES"),
            "{error}"
        );
        assert_eq!(mebibytes(256 * 1024 * 1024), "256 MiB");
        assert_eq!(mebibytes(1024 * 1024 * 1024), "1 GiB");
        assert_eq!(mebibytes(3 * 512 * 1024 * 1024), "1.5 GiB");
        assert_eq!(mebibytes(1000 * 1024 * 1024), "1000 MiB");
    }

    #[test]
    fn begin_evicts_oldest_completed_result_but_never_an_active_one() {
        let store = ResultStore::default();
        let owner = analyst("owner");

        for index in 0..(RETAINED_RESULTS - 1) {
            let id = format!("complete-{index}");
            let writer = store.begin(&id, "owner").unwrap();
            store.publish(&id, writer).unwrap();
        }
        let active = "active";
        let active_writer = store.begin(active, "owner").unwrap();
        assert!(store.contains(active));

        let replacement = "replacement";
        let replacement_writer = store.begin(replacement, "owner").unwrap();
        store.publish(replacement, replacement_writer).unwrap();

        // The oldest completed page was evicted to make room. The active
        // producer remains registered and can still publish successfully.
        assert_eq!(
            store.page("complete-0", 0, &owner).unwrap_err(),
            StatusCode::NOT_FOUND
        );
        assert!(store.contains(active));
        store.publish(active, active_writer).unwrap();
        assert!(store.contains(active));
        assert!(store.contains(replacement));

        // Query-history ownership is outside ResultStore; the eviction only
        // removes page files, so the store's retained-page bound is restored.
        let live = store
            .results
            .lock()
            .unwrap()
            .values()
            .filter(|entry| entry.pages.state.load(Ordering::Acquire) != ABORTED)
            .count();
        assert_eq!(live, RETAINED_RESULTS);
    }

    #[test]
    fn begin_still_refuses_when_all_retained_results_are_active() {
        let store = ResultStore::default();
        let mut writers = Vec::with_capacity(RETAINED_RESULTS);
        for index in 0..RETAINED_RESULTS {
            let id = format!("active-{index}");
            writers.push((id.clone(), store.begin(&id, "owner").unwrap()));
        }
        let error = match store.begin("overflow", "owner") {
            Ok(_) => panic!("active result retention unexpectedly admitted another writer"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("retention limit"));
        drop(writers);
    }

    #[test]
    fn concurrent_eviction_preserves_active_output_and_cancellation_releases_pages() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let store = Arc::new(ResultStore::default());
        for index in 0..(RETAINED_RESULTS - 1) {
            let id = format!("complete-{index}");
            let writer = store.begin(&id, "owner").unwrap();
            store.publish(&id, writer).unwrap();
        }

        // Keep one producer active while the store is at capacity. Its
        // partially written output must survive completed-result eviction.
        let mut active = store.begin("active", "owner").unwrap();
        active.push(vec![Value::from("before")]).unwrap();

        // Cancellation removes the in-progress result's files and releases
        // its bytes, but does not disturb the still-active producer.
        let mut canceled = store.begin("canceled", "owner").unwrap();
        for index in 0..=FIRST_PAGE_ROWS {
            canceled.push(vec![Value::from(index)]).unwrap();
        }
        let canceled_path = canceled.shared.directory.clone();
        let used_before_cancel = store.used.load(Ordering::Acquire);
        let canceled_bytes = canceled.shared.bytes.load(Ordering::Acquire);
        assert!(used_before_cancel > 0);
        store.remove("canceled");
        assert!(!canceled_path.exists());
        assert_eq!(
            store.used.load(Ordering::Acquire),
            used_before_cancel - canceled_bytes
        );
        assert!(store.contains("active"));

        // Several producers arrive at the same retention boundary. The
        // store serializes admission, evicts only completed entries, and
        // leaves the active producer untouched.
        let arrivals = 8;
        let barrier = Arc::new(Barrier::new(arrivals));
        let mut handles = Vec::with_capacity(arrivals);
        for index in 0..arrivals {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let id = format!("racing-{index}");
                let Ok(mut writer) = store.begin(&id, "owner") else {
                    return false;
                };
                writer.push(vec![Value::from(index)]).unwrap();
                store.publish(&id, writer).unwrap();
                true
            }));
        }
        let admitted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|admitted| *admitted)
            .count();
        assert!(admitted > 0, "the retention race admitted no replacement");

        active.push(vec![Value::from("after")]).unwrap();
        store.publish("active", active).unwrap();
        let page = ready(store.page("active", 0, &analyst("owner")));
        assert_eq!(page["data"], serde_json::json!([["before"], ["after"]]));
        assert_eq!(page["complete"], Value::Bool(true));
    }
    use crate::security::Role;

    fn analyst(principal: &str) -> Identity {
        Identity {
            principal: principal.into(),
            catalog_claims: Vec::new(),
            display_identity: None,
            role: Role::Analyst,
        }
    }
    fn ready(page: Result<ResultPage, StatusCode>) -> Value {
        match page {
            Ok(ResultPage::Ready(value)) => value,
            other => panic!("expected a ready page, got {other:?}"),
        }
    }

    fn ready_body(page: Result<ResultPageBody, StatusCode>) -> Value {
        match page {
            Ok(ResultPageBody::Ready(body)) => serde_json::from_slice(&body).unwrap(),
            other => panic!("expected a ready raw page, got {other:?}"),
        }
    }

    #[test]
    fn pages_replay_and_isolate_owners() {
        let store = ResultStore::default();
        let mut writer = store.begin("query", "alice").unwrap();
        for i in 0..(FIRST_PAGE_ROWS + 2) {
            writer.push(vec![Value::from(i)]).unwrap();
        }
        store.publish("query", writer).unwrap();
        let alice = analyst("alice");
        let bob = analyst("bob");
        assert_eq!(
            store.page("query", 0, &bob).unwrap_err(),
            StatusCode::NOT_FOUND
        );
        let first = ready(store.page("query", 0, &alice));
        assert_eq!(first["data"].as_array().unwrap().len(), FIRST_PAGE_ROWS);
        assert_eq!(first, ready(store.page("query", 0, &alice)));
        assert_eq!(
            ready(store.page("query", 1, &alice))["data"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(store.page("query", 2, &alice).is_err());
    }

    #[test]
    fn raw_http_pages_match_value_pages_and_preserve_owner_checks() {
        let store = ResultStore::default();
        let mut writer = store.begin("raw", "alice").unwrap();
        for i in 0..(FIRST_PAGE_ROWS + 2) {
            writer.push(vec![Value::from(i)]).unwrap();
        }
        store.publish("raw", writer).unwrap();
        let alice = analyst("alice");
        let bob = analyst("bob");

        for index in 0..2 {
            assert_eq!(
                ready_body(store.page_body("raw", index, &alice)),
                ready(store.page("raw", index, &alice)),
            );
        }
        assert_eq!(
            store.page_body("raw", 0, &bob).unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn raw_http_pages_reject_corrupt_page_files() {
        let store = ResultStore::default();
        let mut writer = store.begin("corrupt", "alice").unwrap();
        writer.push(vec![Value::from(1)]).unwrap();
        store.publish("corrupt", writer).unwrap();
        let entry = store
            .results
            .lock()
            .unwrap()
            .get("corrupt")
            .unwrap()
            .pages
            .clone();
        fs::write(entry.directory.join("0.json"), b"not-json").unwrap();

        assert_eq!(
            store
                .page_body("corrupt", 0, &analyst("alice"))
                .unwrap_err(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn result_pages_remain_bounded_by_bytes_when_the_row_limit_is_high() {
        let store = ResultStore::default();
        let alice = analyst("alice");
        let mut writer = store.begin("wide", "alice").unwrap();
        let value = Value::String("x".repeat(1024 * 1024));
        for _ in 0..4 {
            writer.push(vec![value.clone()]).unwrap();
        }

        let first = ready(store.page("wide", 0, &alice));
        assert_eq!(first["data"].as_array().unwrap().len(), 3);
        assert!(
            writer
                .shared
                .directory
                .join("0.json")
                .metadata()
                .unwrap()
                .len()
                <= PAGE_BYTES as u64
        );
        assert_eq!(first["next_uri"], "/v1/query/wide/results/1");
        assert!(matches!(
            store.page("wide", 1, &alice),
            Ok(ResultPage::Pending(_))
        ));

        store.publish("wide", writer).unwrap();
        let last = ready(store.page("wide", 1, &alice));
        assert_eq!(last["data"].as_array().unwrap().len(), 1);
        assert_eq!(last["next_uri"], Value::Null);
    }

    #[test]
    fn pages_are_served_while_the_writer_runs() {
        let store = ResultStore::default();
        let alice = analyst("alice");
        let bob = analyst("bob");
        let mut writer = store.begin("query", "alice").unwrap();
        assert!(store.contains("query"));
        assert_eq!(
            store.page("query", 0, &alice),
            Ok(ResultPage::Pending(
                serde_json::json!({"id": "query", "row_count": 0, "complete": false})
            ))
        );
        for i in 0..(FIRST_PAGE_ROWS + 500) {
            writer.push(vec![Value::from(i)]).unwrap();
        }
        let first = ready(store.page("query", 0, &alice));
        assert_eq!(first["data"].as_array().unwrap().len(), FIRST_PAGE_ROWS);
        assert_eq!(first["complete"], Value::Bool(false));
        assert_eq!(first["row_count"], Value::from(FIRST_PAGE_ROWS));
        assert_eq!(first["next_uri"], "/v1/query/query/results/1");
        assert_eq!(
            store.page("query", 1, &alice),
            Ok(ResultPage::Pending(
                serde_json::json!({"id": "query", "row_count": FIRST_PAGE_ROWS, "complete": false})
            ))
        );
        assert_eq!(
            store.page("query", 2, &alice).unwrap_err(),
            StatusCode::NOT_FOUND
        );
        // Owner isolation holds before the result is complete.
        assert_eq!(
            store.page("query", 0, &bob).unwrap_err(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            store.page("query", 1, &bob).unwrap_err(),
            StatusCode::NOT_FOUND
        );

        store.publish("query", writer).unwrap();
        let first = ready(store.page("query", 0, &alice));
        assert_eq!(first["complete"], Value::Bool(true));
        assert_eq!(first["row_count"], Value::from(FIRST_PAGE_ROWS + 500));
        assert_eq!(first["next_uri"], "/v1/query/query/results/1");
        let last = ready(store.page("query", 1, &alice));
        assert_eq!(last["data"].as_array().unwrap().len(), 500);
        assert_eq!(last["complete"], Value::Bool(true));
        assert_eq!(last["row_count"], Value::from(FIRST_PAGE_ROWS + 500));
        assert_eq!(last["next_uri"], Value::Null);
        assert_eq!(
            store.page("query", 2, &alice).unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn an_abandoned_writer_leaves_a_tombstone_and_frees_disk() {
        let store = ResultStore::default();
        let alice = analyst("alice");
        let mut writer = store.begin("query", "alice").unwrap();
        for i in 0..(PAGE_ROWS + 1) {
            writer.push(vec![Value::from(i)]).unwrap();
        }
        let path = writer.shared.directory.clone();
        assert!(path.join("0.json").exists());
        assert!(store.used.load(Ordering::Acquire) > 0);
        drop(writer);
        assert!(!path.exists());
        assert_eq!(store.used.load(Ordering::Acquire), 0);
        assert!(!store.contains("query"));
        assert_eq!(
            store.page("query", 0, &alice).unwrap_err(),
            StatusCode::GONE
        );
        assert_eq!(
            store.page("query", 1, &alice).unwrap_err(),
            StatusCode::GONE
        );
        assert_eq!(
            store.page("query", 0, &analyst("bob")).unwrap_err(),
            StatusCode::NOT_FOUND
        );
        // The tombstone does not count against retention and expires with
        // the TTL like any entry.
        store
            .results
            .lock()
            .unwrap()
            .get_mut("query")
            .unwrap()
            .expires = Instant::now();
        store.cleanup();
        assert_eq!(
            store.page("query", 0, &alice).unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn removing_an_in_progress_result_frees_disk_and_fails_the_writer() {
        let store = ResultStore::default();
        let alice = analyst("alice");
        let mut writer = store.begin("query", "alice").unwrap();
        for i in 0..(PAGE_ROWS + 1) {
            writer.push(vec![Value::from(i)]).unwrap();
        }
        let path = writer.shared.directory.clone();
        store.remove("query");
        assert!(!path.exists());
        assert_eq!(store.used.load(Ordering::Acquire), 0);
        assert!(!store.contains("query"));
        assert_eq!(
            store.page("query", 0, &alice).unwrap_err(),
            StatusCode::GONE
        );
        assert!(store.publish("query", writer).is_err());
        assert_eq!(
            store.page("query", 0, &alice).unwrap_err(),
            StatusCode::GONE
        );
        assert_eq!(store.used.load(Ordering::Acquire), 0);

        // A complete result is forgotten outright.
        let writer = store.begin("done", "alice").unwrap();
        store.publish("done", writer).unwrap();
        assert!(store.contains("done"));
        store.remove("done");
        assert!(!store.contains("done"));
        assert_eq!(
            store.page("done", 0, &alice).unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn expiration_hides_pages_and_releases_disk() {
        let store = ResultStore::default();
        let alice = analyst("alice");
        let mut writer = store.begin("query", "alice").unwrap();
        writer.push(vec![Value::from(1)]).unwrap();
        store.publish("query", writer).unwrap();
        assert!(store.used.load(Ordering::Acquire) > 0);
        let page = ready(store.page("query", 0, &alice));
        assert_eq!(page["data"], serde_json::json!([[1]]));
        assert_eq!(page["next_uri"], Value::Null);
        assert_eq!(page["complete"], Value::Bool(true));
        store
            .results
            .lock()
            .unwrap()
            .get_mut("query")
            .unwrap()
            .expires = Instant::now();
        store.cleanup();
        assert_eq!(store.used.load(Ordering::Acquire), 0);
        assert_eq!(
            store.page("query", 0, &alice).unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn a_result_still_being_produced_outlives_its_creation_window() {
        let store = ResultStore::default();
        let alice = analyst("alice");
        let mut writer = store.begin("query", "alice").unwrap();
        writer.push(vec![Value::from(1)]).unwrap();
        // The window as `begin` set it has passed while the writer is still
        // producing -- a statement that takes longer than the retention window.
        store
            .results
            .lock()
            .unwrap()
            .get_mut("query")
            .unwrap()
            .expires = Instant::now();
        store.cleanup();
        // The work survives and still publishes.
        store.publish("query", writer).unwrap();
        let page = ready(store.page("query", 0, &alice));
        assert_eq!(page["data"], serde_json::json!([[1]]));
        assert_eq!(page["complete"], Value::Bool(true));
        // And the window a reader gets starts from completion, not creation.
        let expires = store.results.lock().unwrap().get("query").unwrap().expires;
        assert!(expires > Instant::now());
    }

    #[test]
    fn an_abandoned_in_progress_result_is_still_reaped() {
        // Retaining live work must not retain dead work: the writer's drop
        // marks the pages aborted, so an expired tombstone still goes.
        let store = ResultStore::default();
        let mut writer = store.begin("query", "alice").unwrap();
        writer.push(vec![Value::from(1)]).unwrap();
        drop(writer);
        store
            .results
            .lock()
            .unwrap()
            .get_mut("query")
            .unwrap()
            .expires = Instant::now();
        store.cleanup();
        assert!(!store.results.lock().unwrap().contains_key("query"));
        assert_eq!(store.used.load(Ordering::Acquire), 0);
    }

    #[test]
    fn startup_cleanup_does_not_remove_fresh_result_directories() {
        let path = std::env::temp_dir().join(format!(
            "{RESULT_DIRECTORY_PREFIX}fresh-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir(&path).unwrap();
        cleanup_orphaned_result_directories();
        assert!(
            path.exists(),
            "a live result directory must not be reclaimed"
        );
        fs::remove_dir_all(path).unwrap();
    }
}
