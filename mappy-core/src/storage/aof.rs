//! Append-Only File (AOF) storage backend
//!
//! Provides durability through append-only logging with periodic sync.
use super::{Storage, StorageConfig, StorageStats};
use crate::{MapletError, MapletResult};
use async_lock::RwLock;
use async_trait::async_trait;
use dashmap::DashMap;
use serde_json;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::time::Instant;

/// One cached AOF value with its last-access stamp.
struct CachedValue {
    value: Vec<u8>,
    /// Monotonic access stamp; the lowest stamp is evicted first.
    stamp: AtomicU64,
}

impl CachedValue {
    const fn new(value: Vec<u8>, stamp: u64) -> Self {
        Self {
            value,
            stamp: AtomicU64::new(stamp),
        }
    }
}

/// AOF storage backend
pub struct AOFStorage {
    /// In-memory cache
    cache: Arc<DashMap<String, CachedValue>>,
    /// AOF file path
    aof_path: std::path::PathBuf,
    /// Configuration
    config: StorageConfig,
    /// Statistics
    stats: Arc<RwLock<StorageStats>>,
    /// Start time for latency calculation
    #[allow(dead_code)]
    start_time: Instant,
    /// Background sync task handle
    sync_handle: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + Sync>>>,
    /// Last-access clock for LRU eviction
    access_clock: AtomicU64,
    /// Bytes held by `cache` (key plus value lengths)
    cached_bytes: AtomicU64,
    /// Serializes cache mutations with eviction so the byte count stays exact
    cache_write: Mutex<()>,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum AOFEntry {
    Set { key: String, value: Vec<u8> },
    Delete { key: String },
}

/// Feed each intact entry on one AOF line to `apply`, in order, and stop at
/// the first malformed record.
///
/// Replay and compaction both go through here so they agree on what counts
/// as a valid entry: a concurrent appender can leave two complete JSON
/// objects on one line, and a truncated record only discards what follows it.
fn apply_entries(
    line: &str,
    mut apply: impl FnMut(AOFEntry),
) -> (usize, Option<serde_json::Error>) {
    let mut entries = serde_json::Deserializer::from_str(line).into_iter::<AOFEntry>();
    let mut applied = 0usize;
    loop {
        match entries.next() {
            Some(Ok(entry)) => {
                apply(entry);
                applied += 1;
            }
            Some(Err(error)) => return (applied, Some(error)),
            None => return (applied, None),
        }
    }
}

/// Feed every intact entry on one AOF line to the matching callback.
fn visit_aof_entries(
    line: &str,
    mut on_set: impl FnMut(String, Vec<u8>),
    mut on_delete: impl FnMut(&str),
) -> (usize, Option<serde_json::Error>) {
    apply_entries(line, |entry| match entry {
        AOFEntry::Set { key, value } => on_set(key, value),
        AOFEntry::Delete { key } => on_delete(&key),
    })
}

fn warn_skipped_entries(applied: usize, error: Option<serde_json::Error>) {
    if let Some(error) = error {
        tracing::warn!(error = %error, "skipping malformed AOF entry");
    }
    if applied == 0 {
        tracing::warn!("skipping unparseable AOF line");
    }
}

/// Replay every intact entry on one AOF line.
///
/// A concurrent appender can leave two complete JSON objects on one line when
/// it writes before the first writer's newline lands. The stream deserializer
/// replays both. A genuinely broken line is skipped with a warning: one bad
/// record must not make the whole log unavailable.
pub(crate) fn apply_aof_line(cache: &DashMap<String, Vec<u8>>, line: &str) {
    let (applied, error) = visit_aof_entries(
        line,
        |key, value| {
            cache.insert(key, value);
        },
        |key| {
            cache.remove(key);
        },
    );
    warn_skipped_entries(applied, error);
}

impl AOFStorage {
    /// Create a new AOF storage
    ///
    /// # Errors
    /// Returns an error if the data directory cannot be created or if loading from AOF fails.
    pub fn new(config: StorageConfig) -> MapletResult<Self> {
        // Ensure data directory exists
        std::fs::create_dir_all(&config.data_dir)
            .map_err(|e| MapletError::Internal(format!("Failed to create data directory: {e}")))?;

        let aof_path = Path::new(&config.data_dir).join("mappy.aof");

        let mut storage = Self {
            cache: Arc::new(DashMap::new()),
            aof_path,
            config,
            stats: Arc::new(RwLock::new(StorageStats::default())),
            start_time: Instant::now(),
            sync_handle: None,
            access_clock: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(0),
            cache_write: Mutex::new(()),
        };

        // Load existing data from AOF file
        storage.load_from_aof()?;
        storage.shrink_cache_if_sparse();

        // Start background sync task
        storage.start_sync_task();

        Ok(storage)
    }

    /// Load data from AOF file
    fn load_from_aof(&self) -> MapletResult<()> {
        if !self.aof_path.exists() {
            return Ok(());
        }

        let file = std::fs::File::open(&self.aof_path)
            .map_err(|e| MapletError::Internal(format!("Failed to open AOF file: {e}")))?;

        let reader = BufReader::new(file);

        for line in reader.lines() {
            let line =
                line.map_err(|e| MapletError::Internal(format!("Failed to read AOF line: {e}")))?;
            if line.trim().is_empty() {
                continue;
            }

            self.apply_line(&line);
        }

        Ok(())
    }

    /// Replay one AOF line into the cache, enforcing the memory budget per entry.
    fn apply_line(&self, line: &str) {
        let (applied, error) = visit_aof_entries(
            line,
            |key, value| self.cache_insert(&key, value),
            |key| {
                self.cache_remove(key);
            },
        );
        warn_skipped_entries(applied, error);
    }

    /// Append entry to AOF file
    fn append_to_aof(&self, entry: &AOFEntry) -> MapletResult<()> {
        let mut line = serde_json::to_string(&entry)
            .map_err(|e| MapletError::Internal(format!("Failed to serialize AOF entry: {e}")))?;
        line.push('\n');

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.aof_path)
            .map_err(|e| {
                MapletError::Internal(format!("Failed to open AOF file for append: {e}"))
            })?;

        // One buffer, one logical append: `writeln!` can issue the JSON and the
        // newline as separate writes, which lets another process's entry land
        // between them and leave two objects on one line.
        file.write_all(line.as_bytes())
            .map_err(|e| MapletError::Internal(format!("Failed to write to AOF file: {e}")))?;

        Ok(())
    }

    /// Start background sync task
    fn start_sync_task(&mut self) {
        let aof_path = self.aof_path.clone();
        let sync_interval = Duration::from_secs(self.config.sync_interval);

        // Tokio takes precedence when both features are enabled (workspace
        // feature unification can enable both simultaneously).
        #[cfg(all(feature = "smol", not(feature = "tokio")))]
        let handle: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + Sync>> =
            Box::pin(smol::spawn(async move {
                loop {
                    smol::Timer::after(sync_interval).await;
                    if aof_path.exists()
                        && let Err(e) = std::fs::File::open(&aof_path).and_then(|f| f.sync_all())
                    {
                        eprintln!("Failed to sync AOF file: {e}");
                    }
                }
            }));

        #[cfg(feature = "tokio")]
        let handle: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + Sync>> =
            Box::pin(async move {
                let _ = tokio::spawn(async move {
                    let mut interval = tokio::time::interval(sync_interval);
                    loop {
                        interval.tick().await;
                        if aof_path.exists()
                            && let Err(e) =
                                std::fs::File::open(&aof_path).and_then(|f| f.sync_all())
                        {
                            eprintln!("Failed to sync AOF file: {e}");
                        }
                    }
                })
                .await;
            });

        // Neither runtime feature enabled: no executor to spawn the sync task onto.
        // The handle is still produced so the assignment below stays unconditional;
        // the future never runs.
        #[cfg(not(any(feature = "smol", feature = "tokio")))]
        let handle: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + Sync>> =
            Box::pin(async {});

        self.sync_handle = Some(handle);
    }

    /// Update statistics
    async fn update_stats<F>(&self, f: F)
    where
        F: FnOnce(&mut StorageStats),
    {
        let mut stats = self.stats.write().await;
        f(&mut stats);
    }

    /// Calculate memory usage
    fn calculate_memory_usage(&self) -> u64 {
        self.cached_bytes.load(Ordering::Relaxed)
    }

    fn next_stamp(&self) -> u64 {
        self.access_clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Bytes one cache entry really holds, not just its payload.
    ///
    /// A bounded cache that charges only `key.len() + value.len()` undercounts
    /// every entry by its container overhead: the `String` and the map's copy
    /// of the key, the `Vec` header, the `CachedValue` with its stamp, and the
    /// hash table's bucket plus load-factor slack. With small embedding
    /// vectors the payload is a fraction of the footprint, so a "256 MB"
    /// budget admits hundreds of MB and the excess gets swapped out while the
    /// process is idle. Charging a flat allowance per entry keeps the budget
    /// an upper bound on the resident set instead of on payload alone.
    const fn entry_cost(key: &str, value: &[u8]) -> u64 {
        // Container and table overhead per entry: both key copies, the Vec
        // header, the CachedValue with its stamp, and the bucket slack.
        const ENTRY_OVERHEAD: u64 = 128;
        (key.len() + value.len()) as u64 + ENTRY_OVERHEAD
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, ()> {
        self.cache_write
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Insert a value, update the byte count and evict down to the budget.
    fn cache_insert(&self, key: &str, value: Vec<u8>) {
        let _guard = self.lock_cache();
        let stamp = self.next_stamp();
        let cost = Self::entry_cost(key, &value);
        if let Some(old) = self
            .cache
            .insert(key.to_owned(), CachedValue::new(value, stamp))
        {
            self.cached_bytes
                .fetch_sub(Self::entry_cost(key, &old.value), Ordering::Relaxed);
        }
        self.cached_bytes.fetch_add(cost, Ordering::Relaxed);
        self.evict_to_limit(Some(key));
    }

    /// Remove a key and its bytes from the cache.
    fn cache_remove(&self, key: &str) -> bool {
        let _guard = self.lock_cache();
        let Some((stored_key, stored)) = self.cache.remove(key) else {
            return false;
        };
        self.cached_bytes.fetch_sub(
            Self::entry_cost(&stored_key, &stored.value),
            Ordering::Relaxed,
        );
        true
    }

    /// Read a cached value and mark it most recently used.
    fn cache_get(&self, key: &str) -> Option<Vec<u8>> {
        let entry = self.cache.get(key)?;
        if self.config.max_memory.is_some() {
            entry
                .value()
                .stamp
                .store(self.next_stamp(), Ordering::Relaxed);
        }
        Some(entry.value().value.clone())
    }

    /// Evict least-recently-used entries until the cache fits `max_memory`.
    ///
    /// Eviction runs in batches down to 90% of the budget, so one O(n) scan is
    /// amortized over many inserts instead of running on every key.
    fn evict_to_limit(&self, protect: Option<&str>) {
        let Some(max_memory) = self.config.max_memory else {
            return;
        };
        let target = max_memory - max_memory / 10;
        loop {
            if self.cached_bytes.load(Ordering::Relaxed) <= max_memory {
                return;
            }
            let mut candidates: Vec<(u64, String)> = self
                .cache
                .iter()
                .filter(|entry| Some(entry.key().as_str()) != protect)
                .map(|entry| {
                    (
                        entry.value().stamp.load(Ordering::Relaxed),
                        entry.key().clone(),
                    )
                })
                .collect();
            if candidates.is_empty() {
                return;
            }
            candidates.sort_unstable();
            let mut evicted = 0_usize;
            for (_, key) in candidates {
                if self.cached_bytes.load(Ordering::Relaxed) <= target {
                    break;
                }
                if let Some((stored_key, stored)) = self.cache.remove(&key) {
                    self.cached_bytes.fetch_sub(
                        Self::entry_cost(&stored_key, &stored.value),
                        Ordering::Relaxed,
                    );
                    evicted += 1;
                }
            }
            if evicted == 0 {
                return;
            }
        }
    }

    /// Give back the hash table capacity eviction left behind.
    ///
    /// Removing entries never shrinks a sharded map's buckets, so after a
    /// large replay is trimmed to the budget the table still holds room for
    /// every key it ever saw. That slack is invisible to `cached_bytes` and
    /// stays resident (or in swap) long after the values are gone.
    fn shrink_cache_if_sparse(&self) {
        let _guard = self.lock_cache();
        let capacity = self.cache.capacity();
        if capacity > 1024 && capacity > self.cache.len().saturating_mul(4) {
            self.cache.shrink_to_fit();
        }
    }

    /// Calculate disk usage
    fn calculate_disk_usage(&self) -> u64 {
        if self.aof_path.exists() {
            std::fs::metadata(&self.aof_path).map_or(0, |m| m.len())
        } else {
            0
        }
    }
}

/// Controls how offline compaction treats the original AOF.
#[derive(Debug, Clone, Default)]
pub struct CompactOptions {
    /// Hard-link destination for the pre-compaction file. Defaults to
    /// `<stem>.aof.pre-compact` next to the AOF.
    pub backup_path: Option<PathBuf>,
    /// Replace an existing backup instead of refusing to run.
    pub overwrite_backup: bool,
    /// Skip the backup entirely. Only useful when disk is critically short.
    pub skip_backup: bool,
}

/// What an offline compaction actually kept.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AofCompactionReport {
    /// Bytes in the original AOF before compaction.
    pub input_bytes: u64,
    /// Bytes in the compacted AOF.
    pub output_bytes: u64,
    /// Non-empty JSON records read in the first pass.
    pub records_read: u64,
    /// Records copied into the compacted AOF.
    pub records_written: u64,
    /// Distinct live keys retained.
    pub keys_retained: u64,
    /// Delete records encountered and dropped.
    pub tombstones_dropped: u64,
}

struct LiveOffsets {
    by_key: HashMap<String, u64>,
    records_read: u64,
    tombstones_dropped: u64,
}

#[allow(clippy::cast_possible_truncation)] // AOF line lengths fit u64 on every supported target
fn scan_live_offsets(path: &Path) -> MapletResult<LiveOffsets> {
    let file = File::open(path)
        .map_err(|e| MapletError::Internal(format!("Failed to open AOF for scanning: {e}")))?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut offset = 0_u64;
    let mut by_key = HashMap::new();
    let mut records_read = 0_u64;
    let mut tombstones_dropped = 0_u64;

    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|e| {
            MapletError::Internal(format!("Failed to read AOF line at byte {offset}: {e}"))
        })?;
        if read == 0 {
            break;
        }
        if line.trim().is_empty() {
            offset += read as u64;
            continue;
        }

        let (applied, error) = apply_entries(&line, |entry| match entry {
            AOFEntry::Set { key, .. } => {
                by_key.insert(key, offset);
            }
            AOFEntry::Delete { key } => {
                by_key.remove(&key);
                tombstones_dropped += 1;
            }
        });
        records_read += applied as u64;
        if let Some(error) = error {
            tracing::warn!(
                byte_offset = offset,
                error = %error,
                "stopping at malformed AOF entry; later lines still load"
            );
        }
        offset += read as u64;
    }

    Ok(LiveOffsets {
        by_key,
        records_read,
        tombstones_dropped,
    })
}

/// Rewrite one kept line as just the records that still belong to the final
/// state, one `Set` per surviving key, and hand back the bytes and their
/// record count.
///
/// A line can hold several concatenated records and a record for a key that a
/// later line overwrites or deletes. Copying the raw line would resurrect
/// those keys, so a kept line is filtered down to the entries whose key still
/// points at this line in `surviving`.
fn compacted_line(
    line: &str,
    offset: u64,
    surviving: &HashMap<String, u64>,
) -> MapletResult<(Vec<u8>, u64)> {
    let mut kept: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    apply_entries(line, |entry| {
        if let AOFEntry::Set { key, value } = entry
            && surviving.get(&key) == Some(&offset)
        {
            kept.insert(key, value);
        }
    });

    let mut output = Vec::new();
    let mut records = 0_u64;
    for (key, value) in kept {
        let record = serde_json::to_string(&AOFEntry::Set { key, value })
            .map_err(|e| MapletError::Internal(format!("Failed to serialize AOF entry: {e}")))?;
        output.extend_from_slice(record.as_bytes());
        output.push(b'\n');
        records += 1;
    }
    Ok((output, records))
}

/// Report what a compaction would keep without changing the file.
///
/// # Errors
/// Returns an error when the file cannot be read. Malformed lines are skipped.
pub fn analyze_aof(path: &Path) -> MapletResult<AofCompactionReport> {
    let input_bytes = std::fs::metadata(path)
        .map_err(|e| MapletError::Internal(format!("Failed to stat AOF: {e}")))?
        .len();
    let scan = scan_live_offsets(path)?;
    let keys_retained = scan.by_key.len() as u64;
    let mut offsets = scan.by_key.values().copied().collect::<Vec<_>>();
    offsets.sort_unstable();

    let file = File::open(path)
        .map_err(|e| MapletError::Internal(format!("Failed to reopen AOF for analysis: {e}")))?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut byte_offset = 0_u64;
    let mut output_bytes = 0_u64;
    let mut records_written = 0_u64;
    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|e| {
            MapletError::Internal(format!(
                "Failed to reread AOF line at byte {byte_offset}: {e}"
            ))
        })?;
        if read == 0 {
            break;
        }
        if offsets.binary_search(&byte_offset).is_ok() {
            let (records, written) = compacted_line(&line, byte_offset, &scan.by_key)?;
            output_bytes += records.len() as u64;
            records_written += written;
        }
        byte_offset += read as u64;
    }

    Ok(AofCompactionReport {
        input_bytes,
        output_bytes,
        records_read: scan.records_read,
        records_written,
        keys_retained,
        tombstones_dropped: scan.tombstones_dropped,
    })
}

#[allow(clippy::cast_possible_truncation)] // AOF line lengths fit u64 on every supported target
fn copy_live_entries(
    path: &Path,
    temp_path: &Path,
    surviving: &HashMap<String, u64>,
    offsets: &[u64],
) -> MapletResult<(u64, u64)> {
    let input = File::open(path)
        .map_err(|e| MapletError::Internal(format!("Failed to reopen AOF for copying: {e}")))?;
    let output = File::create(temp_path)
        .map_err(|e| MapletError::Internal(format!("Failed to create compacted AOF: {e}")))?;
    let mut reader = BufReader::new(input);
    let mut writer = BufWriter::new(output);
    let mut line = String::new();
    let mut offset = 0_u64;
    let mut records_written = 0_u64;

    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|e| {
            MapletError::Internal(format!("Failed to reread AOF line at byte {offset}: {e}"))
        })?;
        if read == 0 {
            break;
        }
        if offsets.binary_search(&offset).is_ok() {
            let (records, written) = compacted_line(&line, offset, surviving)?;
            writer.write_all(&records).map_err(|e| {
                MapletError::Internal(format!("Failed to write compacted AOF entry: {e}"))
            })?;
            records_written += written;
        }
        offset += read as u64;
    }

    writer
        .flush()
        .map_err(|e| MapletError::Internal(format!("Failed to flush compacted AOF: {e}")))?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|e| MapletError::Internal(format!("Failed to sync compacted AOF: {e}")))?;

    Ok((records_written, offset))
}

fn sync_parent_dir(path: &Path) -> MapletResult<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| {
            MapletError::Internal(format!(
                "Failed to sync AOF directory {}: {e}",
                parent.display()
            ))
        })
}

/// Compact an AOF in place with bounded memory.
///
/// The first pass keeps only the byte offset of the last `Set` for each key.
/// The second pass rewrites each surviving line as just the records that are
/// still part of the final state, into a temp file in the same directory,
/// syncs it, hard-links a backup of the original, and atomically renames the
/// temp file over the AOF. A concurrent append is detected by comparing the
/// byte count of the second pass with the original size; in that case the
/// original is left untouched.
///
/// This is offline-only. Stop every writer before calling it.
///
/// # Errors
/// Returns an error if the AOF changes while being copied or the
/// backup/rename cannot be completed. Malformed lines are skipped, exactly as
/// replay skips them.
pub fn compact_aof(
    path: impl AsRef<Path>,
    options: CompactOptions,
) -> MapletResult<AofCompactionReport> {
    let path = path.as_ref();
    let metadata = std::fs::metadata(path)
        .map_err(|e| MapletError::Internal(format!("Failed to stat AOF: {e}")))?;
    let input_bytes = metadata.len();

    let live = scan_live_offsets(path)?;
    let mut offsets: Vec<u64> = live.by_key.values().copied().collect();
    offsets.sort_unstable();

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| MapletError::Internal("AOF path has no UTF-8 file name".to_string()))?;
    let nonce = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp_path = parent.join(format!(".{file_name}.compact-{nonce}-{nanos}.tmp"));

    let (records_written, rescanned_bytes) =
        match copy_live_entries(path, &temp_path, &live.by_key, &offsets) {
            Ok(result) => result,
            Err(e) => {
                let _ = std::fs::remove_file(&temp_path);
                return Err(e);
            }
        };
    if rescanned_bytes != input_bytes {
        let _ = std::fs::remove_file(&temp_path);
        return Err(MapletError::Internal(format!(
            "AOF changed during compaction: {input_bytes} bytes before, {rescanned_bytes} bytes after"
        )));
    }

    let output_bytes = std::fs::metadata(&temp_path)
        .map_err(|e| MapletError::Internal(format!("Failed to stat compacted AOF: {e}")))?
        .len();

    let backup_path = options
        .backup_path
        .unwrap_or_else(|| path.with_extension("aof.pre-compact"));
    if !options.skip_backup {
        if backup_path == path {
            let _ = std::fs::remove_file(&temp_path);
            return Err(MapletError::Internal(
                "AOF backup path must differ from the AOF itself".to_string(),
            ));
        }
        if backup_path.exists() {
            if !options.overwrite_backup {
                let _ = std::fs::remove_file(&temp_path);
                return Err(MapletError::Internal(format!(
                    "Backup already exists: {}",
                    backup_path.display()
                )));
            }
            std::fs::remove_file(&backup_path).map_err(|e| {
                let _ = std::fs::remove_file(&temp_path);
                MapletError::Internal(format!("Failed to remove old backup: {e}"))
            })?;
        }
        std::fs::hard_link(path, &backup_path).map_err(|e| {
            let _ = std::fs::remove_file(&temp_path);
            MapletError::Internal(format!(
                "Failed to hard-link backup {}: {e}",
                backup_path.display()
            ))
        })?;
    }

    std::fs::rename(&temp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp_path);
        MapletError::Internal(format!("Failed to install compacted AOF: {e}"))
    })?;
    sync_parent_dir(path)?;

    Ok(AofCompactionReport {
        input_bytes,
        output_bytes,
        records_read: live.records_read,
        records_written,
        keys_retained: offsets.len() as u64,
        tombstones_dropped: live.tombstones_dropped,
    })
}

#[async_trait]
impl Storage for AOFStorage {
    async fn get(&self, key: &str) -> MapletResult<Option<Vec<u8>>> {
        let start = Instant::now();
        let result = self.cache_get(key);
        #[allow(clippy::cast_possible_truncation)] // Microseconds won't exceed u64
        let latency = start.elapsed().as_micros() as u64;

        self.update_stats(|stats| {
            stats.operations_count += 1;
            stats.avg_latency_us = u64::midpoint(stats.avg_latency_us, latency);
        })
        .await;

        Ok(result)
    }

    async fn set(&self, key: String, value: Vec<u8>) -> MapletResult<()> {
        let start = Instant::now();

        // Update cache
        self.cache_insert(&key, value.clone());

        // Append to AOF
        let entry = AOFEntry::Set { key, value };
        self.append_to_aof(&entry)?;

        #[allow(clippy::cast_possible_truncation)] // Microseconds won't exceed u64
        let latency = start.elapsed().as_micros() as u64;

        self.update_stats(|stats| {
            stats.operations_count += 1;
            stats.avg_latency_us = u64::midpoint(stats.avg_latency_us, latency);
            stats.total_keys = self.cache.len() as u64;
            stats.memory_usage = self.calculate_memory_usage();
            stats.disk_usage = self.calculate_disk_usage();
        })
        .await;

        Ok(())
    }

    async fn delete(&self, key: &str) -> MapletResult<bool> {
        let start = Instant::now();
        let existed = self.cache_remove(key);

        // A bounded cache may have evicted the key, so a cache miss does not
        // prove the AOF never saw it: tombstone whenever a budget is configured.
        if existed || self.config.max_memory.is_some() {
            // Append delete to AOF
            let entry = AOFEntry::Delete {
                key: key.to_string(),
            };
            self.append_to_aof(&entry)?;
        }

        #[allow(clippy::cast_possible_truncation)] // Microseconds won't exceed u64
        let latency = start.elapsed().as_micros() as u64;

        self.update_stats(|stats| {
            stats.operations_count += 1;
            stats.avg_latency_us = u64::midpoint(stats.avg_latency_us, latency);
            stats.total_keys = self.cache.len() as u64;
            stats.memory_usage = self.calculate_memory_usage();
            stats.disk_usage = self.calculate_disk_usage();
        })
        .await;

        Ok(existed)
    }

    async fn exists(&self, key: &str) -> MapletResult<bool> {
        let start = Instant::now();
        let exists = self.cache.contains_key(key);
        #[allow(clippy::cast_possible_truncation)] // Microseconds won't exceed u64
        let latency = start.elapsed().as_micros() as u64;

        self.update_stats(|stats| {
            stats.operations_count += 1;
            stats.avg_latency_us = u64::midpoint(stats.avg_latency_us, latency);
        })
        .await;

        Ok(exists)
    }

    async fn keys(&self) -> MapletResult<Vec<String>> {
        let start = Instant::now();
        let keys: Vec<String> = self.cache.iter().map(|entry| entry.key().clone()).collect();
        #[allow(clippy::cast_possible_truncation)] // Microseconds won't exceed u64
        let latency = start.elapsed().as_micros() as u64;

        self.update_stats(|stats| {
            stats.operations_count += 1;
            stats.avg_latency_us = u64::midpoint(stats.avg_latency_us, latency);
        })
        .await;

        Ok(keys)
    }

    async fn clear_database(&self) -> MapletResult<()> {
        let start = Instant::now();
        {
            let _guard = self.lock_cache();
            self.cache.clear();
            self.cached_bytes.store(0, Ordering::Relaxed);
        }

        // Clear AOF file
        std::fs::write(&self.aof_path, "")
            .map_err(|e| MapletError::Internal(format!("Failed to clear AOF file: {e}")))?;

        #[allow(clippy::cast_possible_truncation)] // Microseconds won't exceed u64
        let latency = start.elapsed().as_micros() as u64;

        self.update_stats(|stats| {
            stats.operations_count += 1;
            stats.avg_latency_us = u64::midpoint(stats.avg_latency_us, latency);
            stats.total_keys = 0;
            stats.memory_usage = 0;
            stats.disk_usage = 0;
        })
        .await;

        Ok(())
    }

    async fn flush(&self) -> MapletResult<()> {
        let start = Instant::now();

        // Force sync AOF file to disk. A fresh data dir may have no AOF yet
        // before the first write; nothing to sync in that case.
        if self.aof_path.exists() {
            std::fs::File::open(&self.aof_path)
                .and_then(|f| f.sync_all())
                .map_err(|e| MapletError::Internal(format!("Failed to sync AOF file: {e}")))?;
        }

        #[allow(clippy::cast_possible_truncation)] // Microseconds won't exceed u64
        let latency = start.elapsed().as_micros() as u64;

        self.update_stats(|stats| {
            stats.operations_count += 1;
            stats.avg_latency_us = u64::midpoint(stats.avg_latency_us, latency);
        })
        .await;

        Ok(())
    }

    async fn close(&self) -> MapletResult<()> {
        // Cancel background sync task
        if let Some(_handle) = &self.sync_handle {
            // Task is cancelled when the storage is dropped.
        }

        // Final sync
        self.flush().await?;

        Ok(())
    }

    async fn stats(&self) -> MapletResult<StorageStats> {
        let mut stats = self.stats.read().await.clone();
        stats.total_keys = self.cache.len() as u64;
        stats.memory_usage = self.calculate_memory_usage();
        stats.disk_usage = self.calculate_disk_usage();
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_aof_storage_basic_operations() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        // Test set and get
        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();
        let value = storage.get("key1").await.unwrap();
        assert_eq!(value, Some(b"value1".to_vec()));

        // Test exists
        assert!(storage.exists("key1").await.unwrap());
        assert!(!storage.exists("key2").await.unwrap());

        // Test delete
        let deleted = storage.delete("key1").await.unwrap();
        assert!(deleted);
        assert!(!storage.exists("key1").await.unwrap());
    }

    #[tokio::test]
    async fn test_aof_load_replays_concatenated_entries() {
        let temp_dir = TempDir::new().unwrap();
        let mut body = String::new();
        for key in ["survivor", "first", "second"] {
            body.push_str(
                &serde_json::to_string(&AOFEntry::Set {
                    key: key.to_string(),
                    value: b"v".to_vec(),
                })
                .unwrap(),
            );
            body.push('\n');
        }
        // Two appenders landed before the first newline: two complete records,
        // one line. Both deletes must still take effect, and loading continues.
        for key in ["first", "second"] {
            body.push_str(
                &serde_json::to_string(&AOFEntry::Delete {
                    key: key.to_string(),
                })
                .unwrap(),
            );
        }
        body.push('\n');
        body.push_str(
            &serde_json::to_string(&AOFEntry::Set {
                key: "last".to_string(),
                value: b"v".to_vec(),
            })
            .unwrap(),
        );
        body.push('\n');
        std::fs::write(temp_dir.path().join("mappy.aof"), body).unwrap();

        let storage = AOFStorage::new(StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(storage.get("survivor").await.unwrap(), Some(b"v".to_vec()));
        assert_eq!(storage.get("last").await.unwrap(), Some(b"v".to_vec()));
        assert_eq!(storage.get("first").await.unwrap(), None);
        assert_eq!(storage.get("second").await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_aof_load_skips_garbage_line() {
        let temp_dir = TempDir::new().unwrap();
        let set = |key: &str| {
            format!(
                "{}\n",
                serde_json::to_string(&AOFEntry::Set {
                    key: key.to_string(),
                    value: b"v".to_vec(),
                })
                .unwrap()
            )
        };
        let body = format!("{}{}not json\n{}", set("before"), "{}\n", set("after"));
        std::fs::write(temp_dir.path().join("mappy.aof"), body).unwrap();

        let storage = AOFStorage::new(StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(storage.get("before").await.unwrap(), Some(b"v".to_vec()));
        assert_eq!(storage.get("after").await.unwrap(), Some(b"v".to_vec()));
    }

    #[tokio::test]
    async fn test_compact_aof_keeps_last_set_and_honors_delete() {
        let temp_dir = TempDir::new().unwrap();
        let aof_path = temp_dir.path().join("mappy.aof");
        let entries = [
            AOFEntry::Set {
                key: "live".to_string(),
                value: b"first".to_vec(),
            },
            AOFEntry::Set {
                key: "dead".to_string(),
                value: b"gone".to_vec(),
            },
            AOFEntry::Delete {
                key: "dead".to_string(),
            },
            AOFEntry::Set {
                key: "live".to_string(),
                value: b"second".to_vec(),
            },
        ];
        let body = entries
            .iter()
            .map(|entry| serde_json::to_string(entry).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&aof_path, format!("{body}\n")).unwrap();

        let report = compact_aof(&aof_path, CompactOptions::default()).unwrap();
        assert_eq!(report.records_read, 4);
        assert_eq!(report.records_written, 1);
        assert_eq!(report.keys_retained, 1);
        assert_eq!(report.tombstones_dropped, 1);
        assert!(report.output_bytes < report.input_bytes);
        assert!(aof_path.with_extension("aof.pre-compact").exists());

        let storage = AOFStorage::new(StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(storage.get("live").await.unwrap(), Some(b"second".to_vec()));
        assert_eq!(storage.get("dead").await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_compact_aof_skips_malformed_line() {
        let temp_dir = TempDir::new().unwrap();
        let aof_path = temp_dir.path().join("mappy.aof");
        let body = format!(
            "not json\n{}\n",
            serde_json::to_string(&AOFEntry::Set {
                key: "kept".to_string(),
                value: b"v".to_vec(),
            })
            .unwrap()
        );
        std::fs::write(&aof_path, &body).unwrap();

        let report = compact_aof(&aof_path, CompactOptions::default()).unwrap();
        assert_eq!(report.records_read, 1);
        assert_eq!(report.records_written, 1);
        assert!(aof_path.with_extension("aof.pre-compact").exists());
        let storage = AOFStorage::new(StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(storage.get("kept").await.unwrap(), Some(b"v".to_vec()));
    }

    #[tokio::test]
    async fn test_aof_storage_persistence() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };

        // Create storage and write data
        {
            let storage = AOFStorage::new(config.clone()).unwrap();
            storage
                .set("key1".to_string(), b"value1".to_vec())
                .await
                .unwrap();
            storage.flush().await.unwrap();
        }

        // Reopen storage and verify data persists
        {
            let storage = AOFStorage::new(config).unwrap();
            let value = storage.get("key1").await.unwrap();
            assert_eq!(value, Some(b"value1".to_vec()));
        }
    }

    #[tokio::test]
    async fn test_aof_storage_stats() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();

        let stats = storage.stats().await.unwrap();
        assert_eq!(stats.total_keys, 1);
        assert!(stats.memory_usage > 0);
        assert!(stats.disk_usage > 0);
        assert!(stats.operations_count > 0);
    }

    #[tokio::test]
    async fn test_aof_storage_clear() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();

        storage.clear_database().await.unwrap();

        assert_eq!(storage.get("key1").await.unwrap(), None);
        assert_eq!(storage.keys().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_aof_storage_keys() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();
        storage
            .set("key2".to_string(), b"value2".to_vec())
            .await
            .unwrap();

        let keys = storage.keys().await.unwrap();
        assert_eq!(keys.len(), 2);
    }

    #[tokio::test]
    async fn test_aof_storage_flush() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();

        assert!(storage.flush().await.is_ok());
    }

    #[tokio::test]
    async fn test_aof_storage_close() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();

        assert!(storage.close().await.is_ok());
    }

    #[tokio::test]
    async fn test_aof_storage_delete_nonexistent() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        let deleted = storage.delete("nonexistent").await.unwrap();
        assert!(!deleted);
    }

    #[tokio::test]
    async fn test_aof_storage_get_nonexistent() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        let value = storage.get("nonexistent").await.unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    async fn test_aof_storage_empty_keys() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        let keys = storage.keys().await.unwrap();
        assert_eq!(keys.len(), 0);
    }

    #[tokio::test]
    async fn test_aof_storage_overwrite() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();
        storage
            .set("key1".to_string(), b"value2".to_vec())
            .await
            .unwrap();

        let value = storage.get("key1").await.unwrap();
        assert_eq!(value, Some(b"value2".to_vec()));
    }

    #[tokio::test]
    async fn test_aof_storage_large_value() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        let large_value = vec![0u8; 10000];
        storage
            .set("key1".to_string(), large_value.clone())
            .await
            .unwrap();

        let value = storage.get("key1").await.unwrap();
        assert_eq!(value, Some(large_value));
    }

    #[tokio::test]
    async fn test_aof_storage_multiple_deletes() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        storage
            .set("key1".to_string(), b"value1".to_vec())
            .await
            .unwrap();
        storage
            .set("key2".to_string(), b"value2".to_vec())
            .await
            .unwrap();

        storage.delete("key1").await.unwrap();
        storage.delete("key2").await.unwrap();

        assert_eq!(storage.keys().await.unwrap().len(), 0);
    }

    #[test]
    fn test_aof_entry_serialization() {
        let entry = AOFEntry::Set {
            key: "test".to_string(),
            value: vec![1, 2, 3],
        };

        let serialized = serde_json::to_string(&entry).expect("Failed to serialize");
        let deserialized: AOFEntry =
            serde_json::from_str(&serialized).expect("Failed to deserialize");

        match deserialized {
            AOFEntry::Set { key, value } => {
                assert_eq!(key, "test");
                assert_eq!(value, vec![1, 2, 3]);
            }
            AOFEntry::Delete { .. } => panic!("Expected Set entry"),
        }
    }

    #[test]
    fn test_aof_entry_delete_serialization() {
        let entry = AOFEntry::Delete {
            key: "test".to_string(),
        };

        let serialized = serde_json::to_string(&entry).expect("Failed to serialize");
        let deserialized: AOFEntry =
            serde_json::from_str(&serialized).expect("Failed to deserialize");

        match deserialized {
            AOFEntry::Delete { key } => {
                assert_eq!(key, "test");
            }
            AOFEntry::Set { .. } => panic!("Expected Delete entry"),
        }
    }

    #[tokio::test]
    async fn test_aof_flush_on_fresh_dir_without_writes() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let storage = AOFStorage::new(config).unwrap();

        // No writes: AOF file may not exist yet. Flush should be a no-op.
        storage.flush().await.unwrap();
    }

    fn bounded_config(data_dir: &TempDir, max_memory: u64) -> StorageConfig {
        StorageConfig {
            data_dir: data_dir.path().to_string_lossy().to_string(),
            max_memory: Some(max_memory),
            sync_interval: 1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_aof_max_memory_evicts_and_evicted_keys_miss() {
        let temp_dir = TempDir::new().unwrap();
        let max_memory = 4096;
        let storage = AOFStorage::new(bounded_config(&temp_dir, max_memory)).unwrap();

        let value = vec![7_u8; 1024];
        for i in 0..8 {
            storage.set(format!("key{i}"), value.clone()).await.unwrap();
            let stats = storage.stats().await.unwrap();
            assert!(
                stats.memory_usage <= max_memory,
                "usage {} exceeds budget {max_memory}",
                stats.memory_usage
            );
            assert!(stats.total_keys < 8, "nothing was evicted");
        }

        // An evicted key is an honest miss, not a stale or wrong value.
        assert_eq!(storage.get("key0").await.unwrap(), None);
        assert_eq!(storage.get("key7").await.unwrap(), Some(value));
    }

    #[tokio::test]
    async fn test_aof_max_memory_evicts_least_recently_used() {
        let temp_dir = TempDir::new().unwrap();
        let storage = AOFStorage::new(bounded_config(&temp_dir, 4096)).unwrap();
        let value = vec![7_u8; 1024];

        for i in 0..3 {
            storage.set(format!("key{i}"), value.clone()).await.unwrap();
        }

        // key0 is read before every insert, so it stays the hottest key while
        // the untouched key1 and key2 age out.
        for i in 3..8 {
            assert_eq!(storage.get("key0").await.unwrap(), Some(value.clone()));
            storage.set(format!("key{i}"), value.clone()).await.unwrap();
        }

        assert_eq!(storage.get("key0").await.unwrap(), Some(value.clone()));
        assert_eq!(storage.get("key1").await.unwrap(), None);
        assert_eq!(storage.get("key7").await.unwrap(), Some(value));
    }

    #[tokio::test]
    async fn test_aof_max_memory_overwrite_after_eviction_is_not_stale() {
        let temp_dir = TempDir::new().unwrap();
        let storage = AOFStorage::new(bounded_config(&temp_dir, 4096)).unwrap();

        storage
            .set("key0".to_string(), vec![1_u8; 1024])
            .await
            .unwrap();
        for i in 1..8 {
            storage
                .set(format!("key{i}"), vec![2_u8; 1024])
                .await
                .unwrap();
        }
        assert_eq!(storage.get("key0").await.unwrap(), None);

        storage
            .set("key0".to_string(), vec![3_u8; 16])
            .await
            .unwrap();
        assert_eq!(storage.get("key0").await.unwrap(), Some(vec![3_u8; 16]));
    }

    #[tokio::test]
    async fn test_aof_max_memory_bounds_replay() {
        let temp_dir = TempDir::new().unwrap();
        let aof_path = temp_dir.path().join("mappy.aof");
        let mut body = String::new();
        for i in 0..32 {
            let entry = AOFEntry::Set {
                key: format!("replay{i}"),
                value: vec![1_u8; 512],
            };
            body.push_str(&serde_json::to_string(&entry).unwrap());
            body.push('\n');
        }
        std::fs::write(&aof_path, body).unwrap();

        let storage = AOFStorage::new(bounded_config(&temp_dir, 4096)).unwrap();
        let stats = storage.stats().await.unwrap();
        assert!(stats.memory_usage <= 4096);
        assert!(stats.total_keys < 32);
        assert_eq!(storage.get("replay0").await.unwrap(), None);
        assert_eq!(
            storage.get("replay31").await.unwrap(),
            Some(vec![1_u8; 512])
        );
    }

    #[tokio::test]
    async fn test_aof_budget_charges_entry_overhead() {
        // Eight 16-byte values with 2-byte keys are 144 payload bytes; a
        // budget of 1000 fits all eight only if the per-entry overhead is
        // ignored. Charging it (146 bytes each), the cache holds six.
        let temp_dir = TempDir::new().unwrap();
        let storage = AOFStorage::new(bounded_config(&temp_dir, 1000)).unwrap();
        for i in 0..8 {
            storage.set(format!("k{i}"), vec![7_u8; 16]).await.unwrap();
        }
        let stats = storage.stats().await.unwrap();
        assert!(stats.memory_usage <= 1000);
        assert!(
            stats.total_keys < 8,
            "payload alone fits; overhead must evict, got {}",
            stats.total_keys
        );
    }

    #[tokio::test]
    async fn test_aof_replay_shrinks_sparse_table() {
        // A long replay trimmed to a small budget must not leave the table's
        // peak capacity resident.
        let temp_dir = TempDir::new().unwrap();
        let aof_path = temp_dir.path().join("mappy.aof");
        let mut body = String::new();
        for i in 0..20_000 {
            let entry = AOFEntry::Set {
                key: format!("wide{i}"),
                value: vec![1_u8; 64],
            };
            body.push_str(&serde_json::to_string(&entry).unwrap());
            body.push('\n');
        }
        std::fs::write(&aof_path, body).unwrap();

        let storage = AOFStorage::new(bounded_config(&temp_dir, 4096)).unwrap();
        let stats = storage.stats().await.unwrap();
        assert!(stats.total_keys < 64);
        assert!(
            storage.cache.capacity() < 20_000,
            "table kept its peak capacity: {}",
            storage.cache.capacity()
        );
    }

    #[tokio::test]
    async fn test_aof_max_memory_delete_after_eviction_survives_reopen() {
        let temp_dir = TempDir::new().unwrap();
        let bounded = bounded_config(&temp_dir, 4096);
        {
            let storage = AOFStorage::new(bounded).unwrap();
            storage
                .set("gone".to_string(), vec![1_u8; 1024])
                .await
                .unwrap();
            for i in 0..8 {
                storage
                    .set(format!("key{i}"), vec![2_u8; 1024])
                    .await
                    .unwrap();
            }
            assert_eq!(storage.get("gone").await.unwrap(), None);
            // The cache miss is eviction, not proof of absence: the tombstone
            // must still reach the AOF so a replay cannot resurrect the key.
            storage.delete("gone").await.unwrap();
            storage.flush().await.unwrap();
        }

        let unbounded = StorageConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            sync_interval: 1,
            ..Default::default()
        };
        let reopened = AOFStorage::new(unbounded).unwrap();
        assert_eq!(reopened.get("gone").await.unwrap(), None);
        assert_eq!(reopened.get("key7").await.unwrap(), Some(vec![2_u8; 1024]));
    }

    #[tokio::test]
    async fn test_aof_max_memory_keeps_a_value_larger_than_the_budget() {
        let temp_dir = TempDir::new().unwrap();
        let storage = AOFStorage::new(bounded_config(&temp_dir, 1024)).unwrap();
        let value = vec![9_u8; 4096];

        storage.set("big".to_string(), value.clone()).await.unwrap();

        // The just-written key is protected, so one oversized value still
        // reads back exactly instead of being evicted under its own write.
        assert_eq!(storage.get("big").await.unwrap(), Some(value));
    }
}
