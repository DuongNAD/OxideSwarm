//! Master-side content-addressed action cache (`CACHE-1`, design 0100).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use rusty_grid_core::blob::BlobId;
use rusty_grid_core::task::{ActionCacheKey, TaskResult};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::blob_store::BlobStore;

/// Default maximum total footprint of cached action outputs + result payloads (`512 MiB`).
pub const DEFAULT_ACTION_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Relative filename under `--state-dir` for durable action cache metadata.
pub const ACTION_CACHE_FILE: &str = "action_cache.json";

/// Bounds the action cache to at most one quarter of the blob store's `max_bytes` (`BUG-183`).
///
/// Terminal task output pins may hold up to half of the blob store (`BUG-182`). Capping the
/// action cache at one quarter leaves at least a quarter of `max_bytes` unpinned for newly
/// uploaded inputs and outputs. Returns `(effective_bytes, warning_line)` where `warning_line` is
/// a single line naming both `--action-cache-mb` and `--blob-store-mb` only when clamped.
pub fn clamp_action_cache_max_bytes(
    requested_bytes: u64,
    blob_store_max_bytes: Option<u64>,
) -> (u64, Option<String>) {
    let Some(store_max) = blob_store_max_bytes else {
        return (requested_bytes, None);
    };
    let cap = store_max / 4;
    if requested_bytes > cap {
        let warning = format!(
            "Action cache limit --action-cache-mb ({}) exceeds one quarter of --blob-store-mb ({}); clamping action cache to {} so cached results cannot fill the blob store",
            format_byte_limit(requested_bytes),
            format_byte_limit(store_max),
            format_byte_limit(cap),
        );
        (cap, Some(warning))
    } else {
        (requested_bytes, None)
    }
}

fn format_byte_limit(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes == 0 {
        "0 MiB".to_string()
    } else if bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

const ACTION_CACHE_PERSIST_VERSION: u32 = 1;

/// Configuration for [`ActionCache`].
#[derive(Debug, Clone)]
pub struct ActionCacheConfig {
    /// Maximum total bytes of retained cache entries (`0` disables caching).
    pub max_bytes: u64,
    /// Optional path (typically `<state_dir>/action_cache.json`) for durable persistence.
    pub persist_path: Option<PathBuf>,
}

impl Default for ActionCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_ACTION_CACHE_MAX_BYTES,
            persist_path: None,
        }
    }
}

/// Point-in-time counters and occupancy of the action cache.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub bytes: u64,
    pub max_bytes: u64,
}

#[derive(Clone)]
struct CacheEntry {
    result: TaskResult,
    size_bytes: u64,
    tick: u64,
    last_used_unix_secs: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<ActionCacheKey, CacheEntry>,
    lru: BTreeMap<u64, ActionCacheKey>,
    tick: u64,
    total_bytes: u64,
}

impl CacheState {
    fn remove_key(&mut self, key: &ActionCacheKey) -> Option<CacheEntry> {
        let entry = self.entries.remove(key)?;
        self.lru.remove(&entry.tick);
        self.total_bytes = self.total_bytes.saturating_sub(entry.size_bytes);
        Some(entry)
    }

    fn touch(&mut self, key: &ActionCacheKey, now_unix: u64) {
        self.tick += 1;
        let next_tick = self.tick;
        if let Some(entry) = self.entries.get_mut(key) {
            self.lru.remove(&entry.tick);
            entry.tick = next_tick;
            entry.last_used_unix_secs = now_unix;
            self.lru.insert(next_tick, *key);
        }
    }

    fn evict_oldest(&mut self) -> Option<ActionCacheKey> {
        let oldest_tick = *self.lru.keys().next()?;
        let key = self.lru.remove(&oldest_tick)?;
        if let Some(entry) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.size_bytes);
        }
        Some(key)
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedActionCache {
    version: u32,
    entries: Vec<PersistedCacheEntry>,
}

#[derive(Serialize, Deserialize)]
struct PersistedCacheEntry {
    key_hex: String,
    last_used_unix_secs: u64,
    result: TaskResult,
}

/// Thread-safe, LRU-bounded content-addressed cache of deterministic successful task results.
pub struct ActionCache {
    max_bytes: u64,
    persist_path: Option<PathBuf>,
    blob_store: Option<Arc<BlobStore>>,
    state: Mutex<CacheState>,
    persist_lock: Mutex<()>,
    hits: AtomicU64,
    misses: AtomicU64,
    #[cfg(test)]
    before_disk_write: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl ActionCache {
    /// Creates (and, when `config.persist_path` exists, reloads) an [`ActionCache`].
    ///
    /// Persisted entries whose output blobs are missing from `blob_store` (or that exceed
    /// `max_bytes`) are pruned cleanly on load.
    pub fn open(config: ActionCacheConfig, blob_store: Option<Arc<BlobStore>>) -> Arc<Self> {
        let cache = Arc::new(Self {
            max_bytes: config.max_bytes,
            persist_path: config.persist_path.clone(),
            blob_store,
            state: Mutex::new(CacheState::default()),
            persist_lock: Mutex::new(()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            #[cfg(test)]
            before_disk_write: Mutex::new(None),
        });

        if cache.max_bytes > 0 {
            cache.load_from_disk();
        }
        cache
    }

    /// Looks up `key`, returning a cached [`TaskResult`] with `cached: true` if present and all
    /// referenced output blobs still exist in [`BlobStore`].
    pub fn lookup(&self, key: &ActionCacheKey) -> Option<TaskResult> {
        if self.max_bytes == 0 {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        let now_unix = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
        enum ProbeOutcome {
            Miss,
            Hit(Box<TaskResult>),
            Stale,
        }

        let probe = {
            let mut st = self.lock_state();
            match st.entries.get(key) {
                None => ProbeOutcome::Miss,
                Some(entry) => {
                    let outputs_valid = if entry.result.outputs.is_empty() {
                        true
                    } else if let Some(ref store) = self.blob_store {
                        entry
                            .result
                            .outputs
                            .iter()
                            .all(|file| store.contains(&file.id))
                    } else {
                        false
                    };

                    if outputs_valid {
                        st.touch(key, now_unix);
                        let mut res = st.entries[key].result.clone();
                        res.cached = true;
                        ProbeOutcome::Hit(Box::new(res))
                    } else {
                        st.remove_key(key);
                        ProbeOutcome::Stale
                    }
                }
            }
        };

        match probe {
            ProbeOutcome::Miss => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            ProbeOutcome::Hit(res) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(*res)
            }
            ProbeOutcome::Stale => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                if let Some(ref store) = self.blob_store {
                    if store.unpin_cache_entry_sync(&key.0) {
                        store.spawn_evict_if_over_limit();
                    }
                }
                self.persist_current();
                None
            }
        }
    }

    /// Inserts a terminal successful `result` under `key`, pinning any output blobs and evicting
    /// oldest LRU entries if `max_bytes` would be exceeded.
    ///
    /// Returns `false` if caching is disabled, `result` failed, `result` exceeds `max_bytes`, or
    /// any output blob cannot be pinned in [`BlobStore`].
    pub fn insert(&self, key: ActionCacheKey, result: &TaskResult) -> bool {
        if self.max_bytes == 0 || !result.is_success() {
            return false;
        }

        let size_bytes = entry_bytes(result);
        if size_bytes > self.max_bytes {
            debug!(
                key = %key,
                size_bytes,
                max_bytes = self.max_bytes,
                "Action cache skipping oversized result"
            );
            return false;
        }

        let output_ids = unique_output_ids(result);
        if !output_ids.is_empty() {
            let Some(ref store) = self.blob_store else {
                return false;
            };
            if !store.pin_cache_entry(key.0, &output_ids) {
                debug!(
                    key = %key,
                    "Action cache skipped entry because an output blob could not be pinned"
                );
                return false;
            }
        } else if let Some(ref store) = self.blob_store {
            let _ = store.unpin_cache_entry_sync(&key.0);
        }

        let mut normalized = result.clone();
        normalized.cached = false;
        let now_unix = u64::try_from(Utc::now().timestamp()).unwrap_or(0);

        let evicted = {
            let _persist_guard = self.lock_persist();
            let mut evicted = Vec::new();
            let snapshot = {
                let mut st = self.lock_state();
                if st.entries.contains_key(&key) {
                    st.remove_key(&key);
                }
                while st.total_bytes.saturating_add(size_bytes) > self.max_bytes {
                    match st.evict_oldest() {
                        Some(old_key) => evicted.push(old_key),
                        None => break,
                    }
                }
                st.tick += 1;
                let tick = st.tick;
                st.entries.insert(
                    key,
                    CacheEntry {
                        result: normalized,
                        size_bytes,
                        tick,
                        last_used_unix_secs: now_unix,
                    },
                );
                st.lru.insert(tick, key);
                st.total_bytes = st.total_bytes.saturating_add(size_bytes);
                self.snapshot_for_disk(&st)
            };
            if let Some(ref snap) = snapshot {
                #[cfg(test)]
                self.run_before_disk_write_hook();
                self.write_snapshot_locked(snap);
            }
            evicted
        };

        self.unpin_and_evict_keys(&evicted);
        true
    }

    /// Removes `key` from the cache, releases any output blob pins, and updates disk state.
    pub fn invalidate(&self, key: &ActionCacheKey) {
        let removed = {
            let _persist_guard = self.lock_persist();
            let (removed, snapshot) = {
                let mut st = self.lock_state();
                let removed = st.remove_key(key).is_some();
                let snap = if removed {
                    self.snapshot_for_disk(&st)
                } else {
                    None
                };
                (removed, snap)
            };
            if let Some(ref snap) = snapshot {
                #[cfg(test)]
                self.run_before_disk_write_hook();
                self.write_snapshot_locked(snap);
            }
            removed
        };
        if removed {
            if let Some(ref store) = self.blob_store {
                if store.unpin_cache_entry_sync(&key.0) {
                    store.spawn_evict_if_over_limit();
                }
            }
        }
    }

    /// Returns point-in-time action cache statistics.
    pub fn stats(&self) -> ActionCacheStats {
        let st = self.lock_state();
        ActionCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            entries: st.entries.len(),
            bytes: st.total_bytes,
            max_bytes: self.max_bytes,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_persist(&self) -> std::sync::MutexGuard<'_, ()> {
        self.persist_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn set_before_disk_write_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .before_disk_write
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    #[cfg(test)]
    fn run_before_disk_write_hook(&self) {
        let hook = self
            .before_disk_write
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(f) = hook {
            f();
        }
    }

    fn unpin_and_evict_keys(&self, keys: &[ActionCacheKey]) {
        if keys.is_empty() {
            return;
        }
        if let Some(ref store) = self.blob_store {
            let mut need_evict = false;
            for key in keys {
                if store.unpin_cache_entry_sync(&key.0) {
                    need_evict = true;
                }
            }
            if need_evict {
                store.spawn_evict_if_over_limit();
            }
        }
    }

    fn load_from_disk(&self) {
        let Some(ref path) = self.persist_path else {
            return;
        };
        if !path.exists() {
            return;
        }
        let raw = match fs::read_to_string(path) {
            Ok(data) => data,
            Err(e) => {
                warn!(path = %path.display(), error = %e, "Failed to read persisted action cache; starting empty");
                return;
            }
        };
        let mut parsed: PersistedActionCache = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                warn!(path = %path.display(), error = %e, "Corrupt persisted action cache; starting empty");
                return;
            }
        };
        if parsed.version != ACTION_CACHE_PERSIST_VERSION {
            warn!(
                path = %path.display(),
                version = parsed.version,
                "Unsupported action cache version; starting empty"
            );
            return;
        }

        // Oldest last_used first so LRU order matches pre-restart recency.
        parsed.entries.sort_by_key(|e| e.last_used_unix_secs);

        let mut dirty = false;
        let mut evicted = Vec::new();
        {
            let _persist_guard = self.lock_persist();
            let snapshot = {
                let mut st = self.lock_state();

                for item in parsed.entries {
                    let Ok(key) = ActionCacheKey::from_hex(&item.key_hex) else {
                        dirty = true;
                        continue;
                    };
                    if !item.result.is_success() {
                        dirty = true;
                        continue;
                    }
                    let size_bytes = entry_bytes(&item.result);
                    if size_bytes > self.max_bytes {
                        dirty = true;
                        continue;
                    }

                    let output_ids = unique_output_ids(&item.result);
                    if !output_ids.is_empty() {
                        let Some(ref store) = self.blob_store else {
                            dirty = true;
                            continue;
                        };
                        if !store.pin_cache_entry(key.0, &output_ids) {
                            dirty = true;
                            continue;
                        }
                    }

                    if st.entries.contains_key(&key) {
                        st.remove_key(&key);
                        dirty = true;
                    }
                    while st.total_bytes.saturating_add(size_bytes) > self.max_bytes {
                        match st.evict_oldest() {
                            Some(old_key) => {
                                evicted.push(old_key);
                                dirty = true;
                            }
                            None => break,
                        }
                    }

                    let mut normalized = item.result;
                    normalized.cached = false;
                    st.tick += 1;
                    let tick = st.tick;
                    st.entries.insert(
                        key,
                        CacheEntry {
                            result: normalized,
                            size_bytes,
                            tick,
                            last_used_unix_secs: item.last_used_unix_secs,
                        },
                    );
                    st.lru.insert(tick, key);
                    st.total_bytes = st.total_bytes.saturating_add(size_bytes);
                }

                if dirty {
                    self.snapshot_for_disk(&st)
                } else {
                    None
                }
            };

            if let Some(ref snap) = snapshot {
                self.write_snapshot_locked(snap);
            }
        }

        self.unpin_and_evict_keys(&evicted);
    }

    fn snapshot_for_disk(&self, st: &CacheState) -> Option<PersistedActionCache> {
        self.persist_path.as_ref()?;
        let entries = st
            .lru
            .values()
            .filter_map(|key| {
                st.entries.get(key).map(|entry| PersistedCacheEntry {
                    key_hex: key.to_hex(),
                    last_used_unix_secs: entry.last_used_unix_secs,
                    result: entry.result.clone(),
                })
            })
            .collect();
        Some(PersistedActionCache {
            version: ACTION_CACHE_PERSIST_VERSION,
            entries,
        })
    }

    fn persist_current(&self) {
        if self.persist_path.is_none() {
            return;
        }
        let _persist_guard = self.lock_persist();
        let snapshot = {
            let st = self.lock_state();
            self.snapshot_for_disk(&st)
        };
        if let Some(ref snap) = snapshot {
            self.write_snapshot_locked(snap);
        }
    }

    /// Caller must hold `self.persist_lock`.
    fn write_snapshot_locked(&self, snapshot: &PersistedActionCache) {
        let Some(ref path) = self.persist_path else {
            return;
        };
        if let Err(e) = write_json_atomic(path, snapshot) {
            warn!(path = %path.display(), error = %e, "Failed to persist action cache");
        }
    }
}

fn entry_bytes(result: &TaskResult) -> u64 {
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for out in &result.outputs {
        if seen.insert(out.id) {
            total = total.saturating_add(out.size);
        }
    }
    total = total
        .saturating_add(result.stdout.len() as u64)
        .saturating_add(result.stderr.len() as u64)
        .saturating_add(result.asset_bytes.as_ref().map_or(0, |b| b.len() as u64));
    for art in &result.artifacts {
        total = total.saturating_add(art.data.len() as u64);
    }
    total.max(1)
}

fn unique_output_ids(result: &TaskResult) -> Vec<BlobId> {
    let mut seen = HashSet::new();
    let mut ids = Vec::with_capacity(result.outputs.len());
    for out in &result.outputs {
        if seen.insert(out.id) {
            ids.push(out.id);
        }
    }
    ids
}

fn write_json_atomic(path: &Path, snapshot: &PersistedActionCache) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let existed = parent.exists();
        #[cfg(windows)]
        rusty_grid_core::private_file::create_private_dir_all(parent)?;
        #[cfg(not(windows))]
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if !existed {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        #[cfg(not(unix))]
        let _ = existed;
    }

    let bytes = serde_json::to_vec(snapshot)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    #[cfg(windows)]
    {
        rusty_grid_core::private_file::write_private_replace(path, &bytes)
    }
    #[cfg(not(windows))]
    {
        use std::io::Write;

        let tmp = path.with_extension("json.tmp");
        let _ = fs::remove_file(&tmp);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let res = opts
            .open(&tmp)
            .and_then(|mut file| {
                file.write_all(&bytes)?;
                file.sync_all()
            })
            .and_then(|()| fs::rename(&tmp, path));
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob_store::BlobStoreConfig;
    use rusty_grid_core::blob::BlobFile;
    use rusty_grid_core::task::TaskId;
    use uuid::Uuid;

    fn blob_store_in(dir: &Path, max_bytes: u64) -> Arc<BlobStore> {
        let cfg = BlobStoreConfig::new(dir, max_bytes);
        BlobStore::open(&cfg).unwrap()
    }

    #[tokio::test]
    async fn hit_miss_counters_and_failures_are_never_cached() {
        let cache = ActionCache::open(ActionCacheConfig::default(), None);
        let worker = Uuid::new_v4();
        let tid1 = TaskId::new();
        let key1 = ActionCacheKey([1u8; 32]);

        assert!(cache.lookup(&key1).is_none());
        assert_eq!(cache.stats().misses, 1);

        let failed = TaskResult::failure(worker, tid1, 1, "bad", "err", 5, Some("boom".into()));
        assert!(!cache.insert(key1, &failed));
        assert_eq!(cache.stats().entries, 0);

        let ok = TaskResult::success(worker, tid1, "good", 5, false);
        assert!(cache.insert(key1, &ok));
        assert_eq!(cache.stats().entries, 1);

        let hit = cache.lookup(&key1).expect("cache hit");
        assert!(hit.cached);
        assert_eq!(hit.stdout.as_bytes(), b"good");
        assert_eq!(cache.stats().hits, 1);
    }

    #[tokio::test]
    async fn zero_max_bytes_disables_caching_and_oversized_entry_is_skipped() {
        let disabled = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 0,
                persist_path: None,
            },
            None,
        );
        let key = ActionCacheKey([2u8; 32]);
        let res = TaskResult::success(Uuid::new_v4(), TaskId::new(), "hi", 1, false);
        assert!(!disabled.insert(key, &res));
        assert!(disabled.lookup(&key).is_none());

        let tiny = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 4,
                persist_path: None,
            },
            None,
        );
        let big = TaskResult::success(Uuid::new_v4(), TaskId::new(), "0123456789", 1, false);
        assert!(!tiny.insert(key, &big));
        assert_eq!(tiny.stats().entries, 0);
    }

    #[tokio::test]
    async fn lru_eviction_releases_blob_pins_and_persisted_cache_prunes_missing_blobs() {
        let tmp = tempfile::tempdir().unwrap();
        let persist_path = tmp.path().join(ACTION_CACHE_FILE);
        let store = blob_store_in(&tmp.path().join("blobs"), 4096);

        let cache = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 100,
                persist_path: Some(persist_path.clone()),
            },
            Some(Arc::clone(&store)),
        );

        let b1 = store.put(&[b'1'; 60]).await.unwrap();
        let b2 = store.put(&[b'2'; 60]).await.unwrap();
        let k1 = ActionCacheKey([11u8; 32]);
        let k2 = ActionCacheKey([22u8; 32]);

        let r1 =
            TaskResult::success(Uuid::new_v4(), TaskId::new(), "", 1, false).with_outputs(vec![
                BlobFile {
                    path: "one.bin".into(),
                    id: b1,
                    size: 60,
                    executable: false,
                },
            ]);
        let r2 =
            TaskResult::success(Uuid::new_v4(), TaskId::new(), "", 1, false).with_outputs(vec![
                BlobFile {
                    path: "two.bin".into(),
                    id: b2,
                    size: 60,
                    executable: false,
                },
            ]);

        assert!(cache.insert(k1, &r1));
        assert!(cache.insert(k2, &r2));

        // 60 + 60 > 100 -> oldest entry k1 is evicted cleanly and k2 stays.
        assert!(cache.lookup(&k1).is_none());
        assert!(cache.lookup(&k2).is_some());
        assert_eq!(cache.stats().entries, 1);

        // Reopen with same state file + blob store -> k2 survives restart.
        drop(cache);
        let reopened = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 100,
                persist_path: Some(persist_path.clone()),
            },
            Some(Arc::clone(&store)),
        );
        assert!(reopened.lookup(&k2).is_some());
        drop(reopened);

        // Reopen with an empty blob store -> stale persisted entry with missing blob is pruned.
        let empty_store = blob_store_in(&tmp.path().join("blobs-empty"), 4096);
        let pruned = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 100,
                persist_path: Some(persist_path),
            },
            Some(empty_store),
        );
        assert_eq!(pruned.stats().entries, 0);
        assert!(pruned.lookup(&k2).is_none());
    }

    #[test]
    fn concurrent_insert_and_invalidate_never_overwrite_with_stale_snapshot() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let persist_path = tmp.path().join(ACTION_CACHE_FILE);

        let cache = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 1024 * 1024,
                persist_path: Some(persist_path.clone()),
            },
            None,
        );

        let k1 = ActionCacheKey([31u8; 32]);
        let k2 = ActionCacheKey([32u8; 32]);
        let k3 = ActionCacheKey([33u8; 32]);
        let r1 = TaskResult::success(Uuid::new_v4(), TaskId::new(), "one", 1, false);
        let r2 = TaskResult::success(Uuid::new_v4(), TaskId::new(), "two", 1, false);
        let r3 = TaskResult::success(Uuid::new_v4(), TaskId::new(), "three", 1, false);

        // Sub-case A: insert(k1) must not overwrite newer insert(k2) with stale snapshot.
        let fired_a = Arc::new(AtomicBool::new(false));
        let (entered_tx_a, entered_rx_a) = mpsc::channel();
        let (ready_tx_a, ready_rx_a) = mpsc::channel();
        let ready_rx_a = Arc::new(Mutex::new(Some(ready_rx_a)));
        let fired_a_hook = Arc::clone(&fired_a);
        cache.set_before_disk_write_hook(Some(Arc::new(move || {
            if !fired_a_hook.swap(true, Ordering::SeqCst) {
                let _ = entered_tx_a.send(());
                if let Some(rx) = ready_rx_a.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        })));

        let cache_a = Arc::clone(&cache);
        let r1_clone = r1.clone();
        let t_a = std::thread::spawn(move || {
            assert!(cache_a.insert(k1, &r1_clone));
        });

        entered_rx_a.recv().unwrap();
        let cache_b = Arc::clone(&cache);
        let r2_clone = r2.clone();
        let t_b = std::thread::spawn(move || {
            ready_tx_a.send(()).unwrap();
            assert!(cache_b.insert(k2, &r2_clone));
        });

        t_a.join().unwrap();
        t_b.join().unwrap();
        cache.set_before_disk_write_hook(None);

        let reopened_a = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 1024 * 1024,
                persist_path: Some(persist_path.clone()),
            },
            None,
        );
        assert!(
            reopened_a.lookup(&k1).is_some(),
            "first concurrent insert must persist"
        );
        assert!(
            reopened_a.lookup(&k2).is_some(),
            "second concurrent insert must not be overwritten by stale snapshot"
        );
        drop(reopened_a);

        // Sub-case B: insert(k3) paused before write must not resurrect k3 after invalidate(k3).
        let fired_b = Arc::new(AtomicBool::new(false));
        let (entered_tx_b, entered_rx_b) = mpsc::channel();
        let (ready_tx_b, ready_rx_b) = mpsc::channel();
        let ready_rx_b = Arc::new(Mutex::new(Some(ready_rx_b)));
        let fired_b_hook = Arc::clone(&fired_b);
        cache.set_before_disk_write_hook(Some(Arc::new(move || {
            if !fired_b_hook.swap(true, Ordering::SeqCst) {
                let _ = entered_tx_b.send(());
                if let Some(rx) = ready_rx_b.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        })));

        let cache_c = Arc::clone(&cache);
        let t_c = std::thread::spawn(move || {
            assert!(cache_c.insert(k3, &r3));
        });

        entered_rx_b.recv().unwrap();
        let cache_d = Arc::clone(&cache);
        let t_d = std::thread::spawn(move || {
            ready_tx_b.send(()).unwrap();
            cache_d.invalidate(&k3);
        });

        t_c.join().unwrap();
        t_d.join().unwrap();
        cache.set_before_disk_write_hook(None);
        drop(cache);

        let reopened_b = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 1024 * 1024,
                persist_path: Some(persist_path),
            },
            None,
        );
        assert!(
            reopened_b.lookup(&k3).is_none(),
            "invalidated entry must not be resurrected by stale snapshot write"
        );
    }

    #[test]
    fn persisted_action_cache_uses_private_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let persist_path = dir.join(ACTION_CACHE_FILE);

        let cache = ActionCache::open(
            ActionCacheConfig {
                max_bytes: 1024 * 1024,
                persist_path: Some(persist_path.clone()),
            },
            None,
        );
        let key = ActionCacheKey([41u8; 32]);
        let res = TaskResult::success(Uuid::new_v4(), TaskId::new(), "secret", 1, false);
        assert!(cache.insert(key, &res));
        drop(cache);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&persist_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "state dir must be mode 0700");
            assert_eq!(file_mode, 0o600, "action_cache.json must be mode 0600");
        }

        #[cfg(windows)]
        {
            use rusty_grid_core::private_file::{current_user_sid, open_grants, read_dacl};
            let user = current_user_sid().unwrap();
            let (dir_aces, dir_protected) = read_dacl(&dir).unwrap();
            assert!(dir_protected, "state dir DACL must not inherit");
            assert!(open_grants(&dir_aces, &user).is_empty(), "{dir_aces:?}");
            let (file_aces, file_protected) = read_dacl(&persist_path).unwrap();
            assert!(file_protected, "action_cache.json DACL must not inherit");
            assert!(open_grants(&file_aces, &user).is_empty(), "{file_aces:?}");
        }
    }

    #[test]
    fn bug183_clamp_keeps_default_and_within_quarter_unchanged() {
        const MIB: u64 = 1024 * 1024;
        // Default 4096 MiB blob store and 512 MiB action cache stays unchanged with no warning.
        assert_eq!(
            clamp_action_cache_max_bytes(
                DEFAULT_ACTION_CACHE_MAX_BYTES,
                Some(crate::blob_store::DEFAULT_BLOB_STORE_MAX_BYTES),
            ),
            (DEFAULT_ACTION_CACHE_MAX_BYTES, None)
        );
        // Exact quarter boundary stays unchanged with no warning.
        assert_eq!(
            clamp_action_cache_max_bytes(1024 * MIB, Some(4096 * MIB)),
            (1024 * MIB, None)
        );
        // Disabled cache (0) never warns even on a 0-byte store.
        assert_eq!(clamp_action_cache_max_bytes(0, Some(1024 * MIB)), (0, None));
        assert_eq!(clamp_action_cache_max_bytes(0, Some(0)), (0, None));
        // Without a blob store there is nothing to clamp against.
        assert_eq!(
            clamp_action_cache_max_bytes(DEFAULT_ACTION_CACHE_MAX_BYTES, None),
            (DEFAULT_ACTION_CACHE_MAX_BYTES, None)
        );
    }

    #[test]
    fn bug183_clamp_caps_at_quarter_and_emits_single_line_warning_naming_both_flags() {
        const KIB: u64 = 1024;
        const MIB: u64 = 1024 * 1024;

        let (eff, warn) = clamp_action_cache_max_bytes(512 * MIB, Some(1024 * MIB));
        assert_eq!(eff, 256 * MIB);
        let msg = warn.expect("expected clamp warning for 512 MiB on 1024 MiB store");
        assert!(!msg.contains('\n'), "warning must be a single line: {msg}");
        assert!(msg.contains("--action-cache-mb"), "{msg}");
        assert!(msg.contains("--blob-store-mb"), "{msg}");
        assert!(msg.contains("512 MiB"), "{msg}");
        assert!(msg.contains("1024 MiB"), "{msg}");
        assert!(msg.contains("256 MiB"), "{msg}");

        let (eff_small, warn_small) = clamp_action_cache_max_bytes(512 * MIB, Some(MIB));
        assert_eq!(eff_small, 256 * KIB);
        let msg_small = warn_small.expect("expected clamp warning for 1 MiB store");
        assert!(!msg_small.contains('\n'), "{msg_small}");
        assert!(msg_small.contains("--action-cache-mb"), "{msg_small}");
        assert!(msg_small.contains("--blob-store-mb"), "{msg_small}");
        assert!(msg_small.contains("256 KiB"), "{msg_small}");

        let (eff_zero, warn_zero) = clamp_action_cache_max_bytes(512 * MIB, Some(0));
        assert_eq!(eff_zero, 0);
        let msg_zero = warn_zero.expect("expected clamp warning for 0-byte store");
        assert!(msg_zero.contains("--action-cache-mb"), "{msg_zero}");
        assert!(msg_zero.contains("--blob-store-mb"), "{msg_zero}");
    }
}
