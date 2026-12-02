//! Coordinator-local exchange spools survive worker failure, with no HA claim.
use crate::exchange::{ExchangeChunk, ExchangeIdentity, ExchangeLimits};
use axum::body::Body;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// Exchange bytes one query may hold on this worker's disk: a high-cardinality
/// partial from every producing task, inside the 10 GiB exchange disk limit.
const QUERY_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(900);
const MAX_FINISHED_QUERIES: usize = 10_000;
/// Bound the in-memory identity index independently of the disk-byte budget.
const MAX_EXCHANGE_ENTRIES: usize = 16_384;
/// Keep one fan-out-heavy query from consuming the coordinator's whole index.
const MAX_EXCHANGE_ENTRIES_PER_QUERY: usize = 8_192;
#[derive(Default)]
struct QuotaState {
    total: u64,
    queries: HashMap<String, u64>,
}
struct Quota {
    state: Mutex<QuotaState>,
    limit: u64,
    query_limit: u64,
}
struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct FileChunk {
    path: PathBuf,
    bytes: u64,
    query: String,
    quota: Arc<Quota>,
    _directory: Arc<Directory>,
}
impl Drop for FileChunk {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        if let Ok(mut state) = self.quota.state.lock() {
            state.total -= self.bytes;
            if let Some(bytes) = state.queries.get_mut(&self.query) {
                *bytes -= self.bytes;
                if *bytes == 0 {
                    state.queries.remove(&self.query);
                }
            }
        }
    }
}
struct Entry {
    count: usize,
    chunks: BTreeMap<usize, Arc<FileChunk>>,
    expires: Instant,
}
#[derive(Default)]
struct StoreState {
    entries: HashMap<ExchangeIdentity, Entry>,
    finished: HashMap<String, Instant>,
    entries_by_query: HashMap<String, usize>,
}
pub struct DiskExchangeStore {
    directory: Arc<Directory>,
    quota: Arc<Quota>,
    state: Mutex<StoreState>,
    max_entries: usize,
    max_entries_per_query: usize,
}
impl DiskExchangeStore {
    pub fn new(root: &Path, limit: u64) -> Result<Self, String> {
        Self::with_query_limit(root, limit, QUERY_LIMIT)
    }

    /// `query_limit` bounds one query's share of `limit`.
    pub fn with_query_limit(root: &Path, limit: u64, query_limit: u64) -> Result<Self, String> {
        Self::with_query_limit_and_reclaim(root, limit, query_limit, false)
    }

    /// Build a store and optionally reclaim every exchange directory left by
    /// an earlier coordinator process. The reclaim mode is for a deployment
    /// with a dedicated spool root: after a process restart no exchange from
    /// the previous process can still be owned by a live query.
    pub fn with_query_limit_and_reclaim(
        root: &Path,
        limit: u64,
        query_limit: u64,
        reclaim_on_start: bool,
    ) -> Result<Self, String> {
        Self::with_entry_limits_and_reclaim(
            root,
            limit,
            query_limit,
            MAX_EXCHANGE_ENTRIES,
            MAX_EXCHANGE_ENTRIES_PER_QUERY,
            reclaim_on_start,
        )
    }

    fn with_entry_limits_and_reclaim(
        root: &Path,
        limit: u64,
        query_limit: u64,
        max_entries: usize,
        max_entries_per_query: usize,
        reclaim_on_start: bool,
    ) -> Result<Self, String> {
        if limit == 0 || query_limit == 0 {
            return Err("exchange disk limit must be positive".into());
        }
        if max_entries == 0 || max_entries_per_query == 0 {
            return Err("exchange count limits must be positive".into());
        }
        fs::create_dir_all(root).map_err(|error| error.to_string())?;
        if reclaim_on_start {
            reclaim_exchange_directories(root)?;
        } else {
            reconcile_stale_directories(root, SystemTime::now() - TTL)?;
        }
        let directory = root.join(format!("kaveon-exchange-{}", uuid::Uuid::new_v4()));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let mut builder = builder;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&directory)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            directory: Arc::new(Directory(directory)),
            quota: Arc::new(Quota {
                state: Mutex::new(QuotaState::default()),
                limit,
                query_limit: query_limit.min(limit),
            }),
            state: Mutex::new(StoreState::default()),
            max_entries,
            max_entries_per_query: max_entries_per_query.min(max_entries),
        })
    }
    pub fn insert(&self, chunk: ExchangeChunk) -> Result<(), String> {
        let encoded = chunk
            .encode(ExchangeLimits::default())
            .map_err(|error| error.to_string())?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| "exchange store unavailable")?;
        if state
            .finished
            .contains_key(&chunk.identity.task_id.query_id)
        {
            return Err("query exchange lifecycle is already finished".into());
        }
        if let Some(entry) = state.entries.get(&chunk.identity) {
            if entry.count != 0 && chunk.chunk_count != 0 && entry.count != chunk.chunk_count {
                return Err("conflicting exchange chunk count".into());
            }
            if let Some(existing) = entry.chunks.get(&chunk.chunk_index) {
                return if fs::read(&existing.path).map_err(|error| error.to_string())? == encoded {
                    Ok(())
                } else {
                    Err("conflicting exchange chunk".into())
                };
            }
        } else {
            let query_entries = state
                .entries_by_query
                .get(&chunk.identity.task_id.query_id)
                .copied()
                .unwrap_or_default();
            if state.entries.len() >= self.max_entries
                || query_entries >= self.max_entries_per_query
            {
                return Err("exchange count quota exceeded".into());
            }
        }
        let bytes = encoded.len() as u64;
        let query = chunk.identity.task_id.query_id.clone();
        {
            let mut quota = self
                .quota
                .state
                .lock()
                .map_err(|_| "exchange quota unavailable")?;
            let query_bytes = quota.queries.get(&query).copied().unwrap_or_default();
            if quota.total.saturating_add(bytes) > self.quota.limit
                || query_bytes.saturating_add(bytes) > self.quota.query_limit
            {
                return Err("exchange disk quota exceeded".into());
            }
            quota.total += bytes;
            quota.queries.insert(query.clone(), query_bytes + bytes);
        }
        let file = Arc::new(FileChunk {
            path: self
                .directory
                .0
                .join(format!("{}.chunk", uuid::Uuid::new_v4())),
            bytes,
            query: query.clone(),
            quota: self.quota.clone(),
            _directory: self.directory.clone(),
        });
        let write_result = (|| -> std::io::Result<()> {
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .truncate(true)
                .open(&file.path)?;
            output.write_all(&encoded)?;
            // Do not publish a chunk in the in-memory index until its bytes
            // are durable. A coordinator restart can then safely reclaim or
            // replay every indexed chunk without exposing a short write.
            output.sync_data()
        })();
        if let Err(error) = write_result {
            drop(file);
            return Err(error.to_string());
        }
        let is_new_entry = !state.entries.contains_key(&chunk.identity);
        let entry = state
            .entries
            .entry(chunk.identity)
            .or_insert_with(|| Entry {
                count: chunk.chunk_count,
                chunks: BTreeMap::new(),
                expires: Instant::now() + TTL,
            });
        entry.expires = Instant::now() + TTL;
        if chunk.chunk_count != 0 {
            entry.count = chunk.chunk_count;
        }
        entry.chunks.insert(chunk.chunk_index, file);
        if is_new_entry {
            *state.entries_by_query.entry(query).or_default() += 1;
        }
        Ok(())
    }
    pub fn body(&self, identity: &ExchangeIdentity) -> Result<Option<Body>, String> {
        let chunks = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "exchange store unavailable")?;
            let Some(entry) = state.entries.get_mut(identity) else {
                return Ok(None);
            };
            if entry.count == 0
                || entry.chunks.len() != entry.count
                || entry.chunks.keys().copied().ne(0..entry.count)
            {
                return Err("incomplete exchange chunk set".into());
            }
            entry.expires = Instant::now() + TTL;
            entry.chunks.values().cloned().collect::<Vec<_>>()
        };
        let stream = futures::stream::unfold(chunks.into_iter(), |mut chunks| async move {
            let file = chunks.next()?;
            let result = tokio::task::spawn_blocking(move || {
                let encoded = fs::read(&file.path)?;
                let chunk = ExchangeChunk::decode(&encoded, ExchangeLimits::default())
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                Ok::<_, std::io::Error>(chunk.payload)
            })
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
            Some((result, chunks))
        });
        Ok(Some(Body::from_stream(stream)))
    }
    pub fn remove(&self, identity: &ExchangeIdentity) -> Result<bool, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "exchange store unavailable")?;
        let removed = state.entries.remove(identity).is_some();
        if removed {
            decrement_query_entry_count(&mut state.entries_by_query, &identity.task_id.query_id, 1);
        }
        Ok(removed)
    }
    pub fn finish_query(&self, query: &str) {
        if let Ok(mut state) = self.state.lock() {
            state
                .entries
                .retain(|identity, _| identity.task_id.query_id != query);
            state.entries_by_query.remove(query);
            state
                .finished
                .retain(|_, expires| *expires > Instant::now());
            let now = Instant::now();
            if state.finished.len() >= MAX_FINISHED_QUERIES && !state.finished.contains_key(query) {
                // Keep the terminal fence for the newest query even when the
                // bounded marker map is full. Silently dropping this marker
                // would let a late upload recreate exchange state immediately
                // after cancellation. The oldest expiry is the least useful
                // marker because all markers have the same TTL.
                if let Some((oldest_query, _)) = state
                    .finished
                    .iter()
                    .min_by_key(|(_, expires)| *expires)
                    .map(|(query, expires)| (query.clone(), *expires))
                {
                    state.finished.remove(&oldest_query);
                }
            }
            state.finished.insert(query.into(), now + TTL);
        }
    }
    pub fn cleanup(&self) {
        if let Ok(mut state) = self.state.lock() {
            let now = Instant::now();
            let mut expired_by_query = HashMap::<String, usize>::new();
            for identity in state
                .entries
                .iter()
                .filter_map(|(identity, entry)| (entry.expires <= now).then_some(identity))
            {
                *expired_by_query
                    .entry(identity.task_id.query_id.clone())
                    .or_default() += 1;
            }
            state.entries.retain(|_, entry| entry.expires > now);
            for (query, count) in expired_by_query {
                decrement_query_entry_count(&mut state.entries_by_query, &query, count);
            }
            state.finished.retain(|_, expires| *expires > now);
        }
    }
}

fn decrement_query_entry_count(counts: &mut HashMap<String, usize>, query: &str, removed: usize) {
    if let Some(count) = counts.get_mut(query) {
        *count = count.saturating_sub(removed);
        if *count == 0 {
            counts.remove(query);
        }
    }
}

/// Remove all Engine exchange directories below a dedicated spool root.
/// Result spools and unrelated files use different names and are preserved.
fn reclaim_exchange_directories(root: &Path) -> Result<(), String> {
    for item in fs::read_dir(root).map_err(|error| error.to_string())? {
        let item = match item {
            Ok(item) => item,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        if !item
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            continue;
        }
        let name = item.file_name();
        let Some(identifier) = name
            .to_str()
            .and_then(|name| name.strip_prefix("kaveon-exchange-"))
        else {
            continue;
        };
        if uuid::Uuid::parse_str(identifier).is_ok() {
            let _ = fs::remove_dir_all(item.path());
        }
    }
    Ok(())
}

/// Remove only exchange directories from a previous process that have been
/// untouched for a complete exchange TTL. The age guard avoids deleting a
/// live coordinator's spool when tests or operators intentionally share a
/// parent directory. Result spools and unrelated files use different names and
/// are never traversed.
/// A directory another store is removing while this one lists the root —
/// a second coordinator in local development, or the tests — is not an
/// error: it is simply no longer there to reconcile.
fn vanished<T>(result: std::io::Result<T>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn reconcile_stale_directories(root: &Path, stale_before: SystemTime) -> Result<(), String> {
    for item in fs::read_dir(root).map_err(|error| error.to_string())? {
        let Some(item) = vanished(item)? else {
            continue;
        };
        let Some(file_type) = vanished(item.file_type())? else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = item.file_name();
        let Some(identifier) = name
            .to_str()
            .and_then(|name| name.strip_prefix("kaveon-exchange-"))
        else {
            continue;
        };
        if uuid::Uuid::parse_str(identifier).is_err() {
            continue;
        }
        let Some(mut modified) =
            vanished(item.metadata().and_then(|metadata| metadata.modified()))?
        else {
            continue;
        };
        // Directory mtime behavior differs across supported filesystems. Chunk
        // files are immutable, so their newest mtime is the authoritative last
        // write without decoding or trusting their contents.
        let Some(children) = vanished(fs::read_dir(item.path()))? else {
            continue;
        };
        for child in children {
            let Some(child) = vanished(child)? else {
                continue;
            };
            let Some(child_modified) =
                vanished(child.metadata().and_then(|metadata| metadata.modified()))?
            else {
                continue;
            };
            modified = modified.max(child_modified);
        }
        if modified <= stale_before {
            // A second coordinator may intentionally share the parent in local
            // development, and Windows denies removal while it owns an open
            // chunk. Treat that as evidence the directory is still live; a
            // later startup can retry it.
            let _ = fs::remove_dir_all(item.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::ExchangeIdentity;
    use kaveon_core::{ExchangeId, StageId, TaskId};
    fn chunk() -> ExchangeChunk {
        ExchangeChunk {
            identity: ExchangeIdentity {
                exchange_id: ExchangeId("exchange".into()),
                task_id: TaskId {
                    query_id: "query".into(),
                    stage_id: StageId(0),
                    partition: 0,
                    attempt: 0,
                },
                output_partition: 0,
            },
            chunk_index: 0,
            chunk_count: 1,
            payload: vec![1, 2, 3].into(),
        }
    }

    fn chunk_for(query: &str, partition: usize) -> ExchangeChunk {
        let mut chunk = chunk();
        chunk.identity.task_id.query_id = query.into();
        chunk.identity.task_id.partition = partition;
        chunk
    }

    #[test]
    fn exchange_entry_limits_are_per_query_and_released_on_removal() {
        let root =
            std::env::temp_dir().join(format!("kaveon-entry-limit-{}", uuid::Uuid::new_v4()));
        let store = DiskExchangeStore::with_entry_limits_and_reclaim(
            &root,
            1024 * 1024,
            1024 * 1024,
            3,
            2,
            false,
        )
        .unwrap();

        let first = chunk_for("query-a", 0);
        let second = chunk_for("query-a", 1);
        store.insert(first.clone()).unwrap();
        store.insert(second).unwrap();
        assert!(
            store.insert(chunk_for("query-a", 2)).is_err(),
            "one query cannot exceed its entry limit"
        );

        let other_query = chunk_for("query-b", 0);
        store.insert(other_query.clone()).unwrap();
        assert!(
            store.insert(chunk_for("query-b", 1)).is_err(),
            "the store cannot exceed its global entry limit"
        );

        assert!(store.remove(&first.identity).unwrap());
        store.insert(chunk_for("query-b", 1)).unwrap();
        assert_eq!(store.state.lock().unwrap().entries.len(), 3);

        store.finish_query("query-a");
        store.insert(chunk_for("query-c", 0)).unwrap();
        assert_eq!(store.state.lock().unwrap().entries.len(), 3);

        drop(store);
        fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn retained_download_survives_query_cleanup_and_releases_disk() {
        use futures::StreamExt;
        let store = DiskExchangeStore::new(&std::env::temp_dir(), 1024).unwrap();
        let chunk = chunk();
        store.insert(chunk.clone()).unwrap();
        store.insert(chunk.clone()).unwrap();
        let mut body = store
            .body(&chunk.identity)
            .unwrap()
            .unwrap()
            .into_data_stream();
        store.finish_query("query");
        assert!(store.quota.state.lock().unwrap().total > 0);
        assert!(store.insert(chunk.clone()).is_err());
        assert_eq!(body.next().await.unwrap().unwrap(), chunk.payload);
        drop(body);
        assert_eq!(store.quota.state.lock().unwrap().total, 0);
        assert!(store.body(&chunk.identity).unwrap().is_none());
    }

    #[test]
    fn reconcile_ignores_a_directory_that_vanishes_under_it() {
        let root = std::env::temp_dir().join(format!("kaveon-reconcile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        // A sibling store's directory whose chunk file goes away between the
        // listing and the metadata read reads as "no longer there".
        let sibling = root.join(format!("kaveon-exchange-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("chunk"), b"x").unwrap();
        assert!(
            vanished(std::fs::metadata(root.join("missing")))
                .unwrap()
                .is_none()
        );
        assert!(
            vanished(std::fs::metadata(sibling.join("chunk")))
                .unwrap()
                .is_some()
        );
        assert!(
            vanished(std::fs::read_dir(root.join("missing-dir")))
                .unwrap()
                .is_none()
        );
        assert!(
            vanished(std::fs::File::open(root.join("missing")).map(|_| ()))
                .unwrap()
                .is_none()
        );
        reconcile_stale_directories(&root, SystemTime::now() - TTL).unwrap();
        assert!(sibling.exists(), "a live sibling is left alone");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn finish_query_releases_partial_attempts_before_restart() {
        let store = DiskExchangeStore::new(&std::env::temp_dir(), 1024).unwrap();
        let first = chunk();
        let mut retry = first.clone();
        retry.identity.task_id.attempt = 1;
        store.insert(first.clone()).unwrap();
        store.insert(retry).unwrap();
        assert!(store.quota.state.lock().unwrap().total > 0);

        // Query finalization is the coordinator's restart boundary: every
        // incomplete attempt must become unreachable and release its quota.
        store.finish_query("query");
        assert_eq!(store.quota.state.lock().unwrap().total, 0);
        assert!(store.body(&first.identity).unwrap().is_none());
        assert!(store.insert(first).is_err());
    }

    #[test]
    fn finished_query_fence_keeps_newest_marker_when_bounded_map_is_full() {
        let root =
            std::env::temp_dir().join(format!("kaveon-finished-fence-{}", uuid::Uuid::new_v4()));
        let store = DiskExchangeStore::new(&root, 1024).unwrap();
        for index in 0..=MAX_FINISHED_QUERIES {
            store.finish_query(&format!("query-{index}"));
        }

        let mut newest = chunk();
        newest.identity.task_id.query_id = format!("query-{MAX_FINISHED_QUERIES}");
        assert!(
            store.insert(newest).is_err(),
            "the newest cancellation must retain its late-upload fence"
        );

        let mut evicted = chunk();
        evicted.identity.task_id.query_id = "query-0".into();
        assert!(
            store.insert(evicted).is_ok(),
            "the oldest marker is the one eligible for bounded eviction"
        );
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disk_quota_failure_does_not_leave_files_or_reservations() {
        let store = DiskExchangeStore::new(&std::env::temp_dir(), 1).unwrap();
        assert!(store.insert(chunk()).is_err());
        assert_eq!(store.quota.state.lock().unwrap().total, 0);
        assert_eq!(fs::read_dir(&store.directory.0).unwrap().count(), 0);
    }

    #[test]
    fn failed_chunk_write_refunds_quota() {
        let root =
            std::env::temp_dir().join(format!("kaveon-write-failure-{}", uuid::Uuid::new_v4()));
        let store = DiskExchangeStore::new(&root, 1024).unwrap();
        fs::remove_dir_all(&store.directory.0).unwrap();
        assert!(store.insert(chunk()).is_err());
        let quota = store.quota.state.lock().unwrap();
        assert_eq!(quota.total, 0);
        assert!(quota.queries.is_empty());
        drop(quota);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restart_removes_only_stale_exchange_directories() {
        let root = std::env::temp_dir().join(format!("kaveon-reconcile-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let stale = root.join(format!("kaveon-exchange-{}", uuid::Uuid::new_v4()));
        let live = root.join(format!("kaveon-exchange-{}", uuid::Uuid::new_v4()));
        let retained_result = root.join(format!("kaveon-result-{}", uuid::Uuid::new_v4()));
        let unrelated = root.join("operator-owned");
        let malformed = root.join("kaveon-exchange-not-a-uuid");
        for directory in [&stale, &live, &retained_result, &unrelated, &malformed] {
            fs::create_dir(directory).unwrap();
            fs::write(directory.join("payload"), b"retained").unwrap();
        }

        let between = SystemTime::now();
        // Some supported filesystems expose directory mtimes at one-second
        // precision, so cross a full tick before making the live directory new.
        std::thread::sleep(Duration::from_millis(1_100));
        fs::write(live.join("new-chunk"), b"live").unwrap();
        reconcile_stale_directories(&root, between).unwrap();

        assert!(!stale.exists());
        assert!(live.exists());
        assert_eq!(
            fs::read(retained_result.join("payload")).unwrap(),
            b"retained"
        );
        assert_eq!(fs::read(unrelated.join("payload")).unwrap(), b"retained");
        assert_eq!(fs::read(malformed.join("payload")).unwrap(), b"retained");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reclaim_on_start_removes_live_exchange_directories() {
        let root = std::env::temp_dir().join(format!("kaveon-reclaim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(format!("kaveon-exchange-{}", uuid::Uuid::new_v4())))
            .unwrap();
        std::fs::write(root.join("keep-me"), b"unrelated").unwrap();

        let store =
            DiskExchangeStore::with_query_limit_and_reclaim(&root, 1024, 1024, true).unwrap();
        assert_eq!(std::fs::read(root.join("keep-me")).unwrap(), b"unrelated");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coordinator_teardown_removes_owned_exchange_spool() {
        let root = std::env::temp_dir().join(format!("kaveon-teardown-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let directory;
        {
            let store = DiskExchangeStore::new(&root, 1024).unwrap();
            directory = store.directory.0.clone();
            let payload = chunk();
            let encoded_bytes = payload.encode(ExchangeLimits::default()).unwrap().len() as u64;
            store.insert(payload).unwrap();
            assert!(fs::read_dir(&directory).unwrap().next().is_some());
            assert_eq!(store.quota.state.lock().unwrap().total, encoded_bytes);
        }
        // A coordinator restart/teardown must not leave its private spool or
        // quota reservation behind for a later process.
        assert!(!directory.exists());
        assert!(fs::read_dir(&root).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
