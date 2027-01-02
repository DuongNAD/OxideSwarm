//! Persistent remote worker pause orders (`worker_pauses.json`, design 0131 D4 / P13-D).
//!
//! Stores active remote pause orders in `<state_dir>/worker_pauses.json` (private `0600` atomic
//! write on Unix, protected owner-only DACL on Windows) so open orders survive master restarts,
//! move with a master handover, are re-sent whenever a worker registers, and expire automatically
//! on `until_epoch_ms`. Also tracks in-flight worker confirmation waiters (`PauseState`).

use std::collections::HashMap;
use std::fs;
#[cfg(not(windows))]
use std::fs::OpenOptions;
#[cfg(not(windows))]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::fs_safety::is_link_or_reparse;

/// Filename inside `<state_dir>` holding persisted remote pause orders (design 0131 D4).
pub const WORKER_PAUSES_FILE: &str = "worker_pauses.json";

/// Schema version of [`WORKER_PAUSES_FILE`].
const WORKER_PAUSES_VERSION: u32 = 1;

/// Maximum on-disk size accepted when loading `worker_pauses.json` (4 MiB).
const MAX_WORKER_PAUSES_BYTES: u64 = 4 * 1024 * 1024;

/// Default maximum wait for a worker to confirm `MasterMessage::SetPause` (design 0131 D4).
pub const DEFAULT_REMOTE_PAUSE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum supported horizon for a timed remote pause (`1` year, matching local worker pause).
pub const MAX_REMOTE_PAUSE_DURATION_MS: u64 = 365 * 24 * 3600 * 1000;

/// One active remote pause order persisted by the Master.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePauseOrder {
    pub worker_id: Uuid,
    pub order_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub created_at_epoch_ms: u64,
}

impl RemotePauseOrder {
    /// Returns `true` when `until_epoch_ms` is set and has elapsed at `now_epoch_ms`.
    pub fn is_expired_at(&self, now_epoch_ms: u64) -> bool {
        self.until_epoch_ms
            .is_some_and(|until| until <= now_epoch_ms)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerPausesFile {
    version: u32,
    next_order_id: u64,
    #[serde(default)]
    orders: Vec<RemotePauseOrder>,
}

impl Default for WorkerPausesFile {
    fn default() -> Self {
        Self {
            version: WORKER_PAUSES_VERSION,
            next_order_id: 1,
            orders: Vec::new(),
        }
    }
}

struct PauseStoreInner {
    save_path: Option<PathBuf>,
    next_order_id: u64,
    orders: HashMap<Uuid, RemotePauseOrder>,
}

type ConfirmWaiterMap = HashMap<(Uuid, u64), oneshot::Sender<bool>>;

/// Thread-safe store of active remote worker pause orders and pending confirmation waiters.
#[derive(Clone)]
pub struct WorkerPauseStore {
    inner: Arc<Mutex<PauseStoreInner>>,
    confirm_waiters: Arc<Mutex<ConfirmWaiterMap>>,
}

impl std::fmt::Debug for WorkerPauseStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.inner.lock().map(|g| g.orders.len()).unwrap_or(0);
        f.debug_struct("WorkerPauseStore")
            .field("active_orders", &count)
            .finish()
    }
}

/// Returns current wall-clock Unix timestamp in milliseconds.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Sanitizes an optional remote pause reason into a single line of at most 256 chars.
pub fn sanitize_pause_reason(raw: Option<String>) -> Option<String> {
    let cleaned: String = raw?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    Some(cleaned.chars().take(256).collect())
}

/// Validates `until_epoch_ms` for a remote pause request (`pause == true`).
pub fn validate_remote_pause_until(until_epoch_ms: Option<u64>) -> Result<(), String> {
    let Some(target_ms) = until_epoch_ms else {
        return Ok(());
    };
    let now_ms = now_epoch_ms();
    if target_ms <= now_ms {
        return Err("until_epoch_ms is already in the past".to_string());
    }
    if target_ms.saturating_sub(now_ms) > MAX_REMOTE_PAUSE_DURATION_MS {
        return Err("until_epoch_ms is too far in the future (maximum 1 year)".to_string());
    }
    Ok(())
}

impl WorkerPauseStore {
    /// Creates an in-memory store with no disk backing (for tests without a state directory).
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(PauseStoreInner {
                save_path: None,
                next_order_id: 1,
                orders: HashMap::new(),
            })),
            confirm_waiters: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Loads `<state_dir>/worker_pauses.json` if present (pruning expired orders), or initializes
    /// an empty store backed by `<state_dir>/worker_pauses.json`.
    pub fn load_from_dir(state_dir: Option<&Path>) -> GridResult<Self> {
        let Some(dir) = state_dir else {
            return Ok(Self::in_memory());
        };
        let path = dir.join(WORKER_PAUSES_FILE);
        if !path.exists() {
            return Ok(Self {
                inner: Arc::new(Mutex::new(PauseStoreInner {
                    save_path: Some(path),
                    next_order_id: 1,
                    orders: HashMap::new(),
                })),
                confirm_waiters: Arc::new(Mutex::new(HashMap::new())),
            });
        }
        let sym_meta = fs::symlink_metadata(&path).map_err(GridError::Io)?;
        if is_link_or_reparse(&sym_meta) {
            return Err(GridError::Config(format!(
                "refusing symlink or reparse point for worker pauses file: {}",
                path.display()
            )));
        }
        if !sym_meta.is_file() {
            return Err(GridError::Config(format!(
                "worker pauses path is not a regular file: {}",
                path.display()
            )));
        }
        if sym_meta.len() > MAX_WORKER_PAUSES_BYTES {
            return Err(GridError::Config(format!(
                "worker pauses file {} exceeds maximum size ({} bytes)",
                path.display(),
                MAX_WORKER_PAUSES_BYTES
            )));
        }
        let raw = fs::read_to_string(&path).map_err(GridError::Io)?;
        let parsed: WorkerPausesFile = serde_json::from_str(&raw).map_err(|e| {
            GridError::Config(format!(
                "invalid worker pauses file {}: {e}",
                path.display()
            ))
        })?;
        if parsed.version != WORKER_PAUSES_VERSION {
            return Err(GridError::Config(format!(
                "unsupported worker pauses schema version {} in {}",
                parsed.version,
                path.display()
            )));
        }
        let now_ms = now_epoch_ms();
        let mut orders = HashMap::new();
        let mut max_seen_id = parsed.next_order_id.saturating_sub(1);
        let mut pruned_any = false;
        for order in parsed.orders {
            max_seen_id = max_seen_id.max(order.order_id);
            if order.is_expired_at(now_ms) {
                pruned_any = true;
                continue;
            }
            orders.insert(order.worker_id, order);
        }
        let next_order_id = parsed
            .next_order_id
            .max(max_seen_id.saturating_add(1))
            .max(1);
        let store = Self {
            inner: Arc::new(Mutex::new(PauseStoreInner {
                save_path: Some(path),
                next_order_id,
                orders,
            })),
            confirm_waiters: Arc::new(Mutex::new(HashMap::new())),
        };
        if pruned_any {
            let guard = store.inner.lock().unwrap_or_else(|e| e.into_inner());
            persist_snapshot(
                guard.save_path.as_deref(),
                guard.next_order_id,
                &guard.orders,
            )?;
        }
        Ok(store)
    }

    /// Allocates a new monotonic `order_id`, writes `worker_pauses.json` atomically, and only
    /// updates in-memory state once persistence succeeds.
    pub fn record_pause(
        &self,
        worker_id: Uuid,
        until_epoch_ms: Option<u64>,
        reason: Option<String>,
    ) -> GridResult<RemotePauseOrder> {
        let now_ms = now_epoch_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let order_id = guard.next_order_id.max(1);
        let next_order_id = order_id.saturating_add(1);
        let order = RemotePauseOrder {
            worker_id,
            order_id,
            until_epoch_ms,
            reason: sanitize_pause_reason(reason),
            created_at_epoch_ms: now_ms,
        };
        let mut staged_orders = guard.orders.clone();
        staged_orders.insert(worker_id, order.clone());
        persist_snapshot(guard.save_path.as_deref(), next_order_id, &staged_orders)?;
        guard.next_order_id = next_order_id;
        guard.orders = staged_orders;
        Ok(order)
    }

    /// Allocates a monotonic `order_id` for a remote resume directive, writes `worker_pauses.json`
    /// without any open pause order for `worker_id`, and only updates in-memory state once
    /// persistence succeeds. Returns `(order_id, had_open)`.
    pub fn record_resume(&self, worker_id: Uuid) -> GridResult<(u64, bool)> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let order_id = guard.next_order_id.max(1);
        let next_order_id = order_id.saturating_add(1);
        let mut staged_orders = guard.orders.clone();
        let had_open = staged_orders.remove(&worker_id).is_some();
        persist_snapshot(guard.save_path.as_deref(), next_order_id, &staged_orders)?;
        guard.next_order_id = next_order_id;
        guard.orders = staged_orders;
        Ok((order_id, had_open))
    }

    /// Clears the persisted pause order for `worker_id` if its `order_id` matches (called when a
    /// worker reports `WorkerMessage::PauseState { order_id, paused: false }`, e.g. after local
    /// `worker resume` or expiry), writing disk before mutating memory. Returns `true` if a
    /// persisted order was removed.
    pub fn clear_if_order_matches(&self, worker_id: Uuid, order_id: u64) -> GridResult<bool> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = guard
            .orders
            .get(&worker_id)
            .is_some_and(|o| o.order_id == order_id);
        if !matches {
            return Ok(false);
        }
        let mut staged_orders = guard.orders.clone();
        staged_orders.remove(&worker_id);
        persist_snapshot(
            guard.save_path.as_deref(),
            guard.next_order_id,
            &staged_orders,
        )?;
        guard.orders = staged_orders;
        Ok(true)
    }

    /// Returns the active (non-expired) remote pause order for `worker_id`, pruning and
    /// persisting if it expired.
    pub fn active_order_for_worker(&self, worker_id: Uuid) -> Option<RemotePauseOrder> {
        let now_ms = now_epoch_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .orders
            .get(&worker_id)
            .is_some_and(|o| o.is_expired_at(now_ms));
        if expired {
            guard.orders.remove(&worker_id);
            if let Err(e) = persist_snapshot(
                guard.save_path.as_deref(),
                guard.next_order_id,
                &guard.orders,
            ) {
                tracing::warn!(error = %e, worker_id = %worker_id, "Failed to persist pruned remote pause order");
            }
            return None;
        }
        guard.orders.get(&worker_id).cloned()
    }

    /// Returns `true` if `worker_id` currently has an active (non-expired) persisted pause order.
    pub fn has_active_order(&self, worker_id: Uuid) -> bool {
        self.active_order_for_worker(worker_id).is_some()
    }

    /// Removes all expired pause orders from memory and disk, returning their worker UUIDs.
    pub fn prune_expired(&self) -> Vec<Uuid> {
        let now_ms = now_epoch_ms();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired_ids: Vec<Uuid> = guard
            .orders
            .iter()
            .filter_map(|(wid, o)| o.is_expired_at(now_ms).then_some(*wid))
            .collect();
        if expired_ids.is_empty() {
            return Vec::new();
        }
        for wid in &expired_ids {
            guard.orders.remove(wid);
        }
        if let Err(e) = persist_snapshot(
            guard.save_path.as_deref(),
            guard.next_order_id,
            &guard.orders,
        ) {
            tracing::warn!(error = %e, "Failed to persist expired remote pause pruning");
        }
        expired_ids
    }

    /// Registers a one-shot waiter awaiting `WorkerMessage::PauseState` for `(worker_id, order_id)`.
    pub fn register_confirm_waiter(
        &self,
        worker_id: Uuid,
        order_id: u64,
    ) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.confirm_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((worker_id, order_id), tx);
        rx
    }

    /// Cancels an unexpired confirm waiter (called on timeout or send failure).
    pub fn remove_confirm_waiter(&self, worker_id: Uuid, order_id: u64) {
        self.confirm_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(worker_id, order_id));
    }

    /// Resolves any waiting confirm request for `(worker_id, order_id)` with the worker's
    /// reported `paused` state.
    pub fn resolve_confirm_waiter(&self, worker_id: Uuid, order_id: u64, paused: bool) -> bool {
        let waiter = self
            .confirm_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(worker_id, order_id));
        match waiter {
            Some(tx) => tx.send(paused).is_ok(),
            None => false,
        }
    }
}

fn persist_snapshot(
    save_path: Option<&Path>,
    next_order_id: u64,
    orders_map: &HashMap<Uuid, RemotePauseOrder>,
) -> GridResult<()> {
    let Some(path) = save_path else {
        return Ok(());
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if let Ok(existing_meta) = fs::symlink_metadata(path) {
        if is_link_or_reparse(&existing_meta) {
            return Err(GridError::Config(format!(
                "refusing to overwrite symlink or reparse point: {}",
                path.display()
            )));
        }
    }

    let mut orders: Vec<RemotePauseOrder> = orders_map.values().cloned().collect();
    orders.sort_by_key(|o| o.order_id);
    let payload = WorkerPausesFile {
        version: WORKER_PAUSES_VERSION,
        next_order_id,
        orders,
    };
    let mut json = serde_json::to_vec_pretty(&payload)
        .map_err(|e| GridError::Config(format!("failed to serialize worker pauses: {e}")))?;
    json.push(b'\n');

    #[cfg(windows)]
    {
        rusty_grid_core::private_file::create_private_dir_all(parent).map_err(GridError::Io)?;
        rusty_grid_core::private_file::write_private_replace(path, &json).map_err(GridError::Io)?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        fs::create_dir_all(parent).map_err(GridError::Io)?;
        let tmp_name = format!(
            ".{WORKER_PAUSES_FILE}.tmp.{}.{}",
            std::process::id(),
            Uuid::new_v4().simple()
        );
        let tmp_path = parent.join(tmp_name);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let write_res = (|| -> std::io::Result<()> {
            let mut f = opts.open(&tmp_path)?;
            f.write_all(&json)?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(GridError::Io(e));
        }

        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(GridError::Io(e));
        }
        #[cfg(unix)]
        if let Ok(dir_file) = fs::File::open(parent) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_pause_store_persists_reloads_clears_and_prunes_expired() {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkerPauseStore::load_from_dir(Some(dir.path())).unwrap();
        let wid_a = Uuid::new_v4();
        let wid_b = Uuid::new_v4();

        let order_a = store
            .record_pause(wid_a, None, Some("  desk\nwork  ".into()))
            .unwrap();
        assert_eq!(order_a.order_id, 1);
        assert_eq!(order_a.reason.as_deref(), Some("desk work"));

        // Past expiry order written via record_pause directly for pruning verification.
        let order_b = store.record_pause(wid_b, Some(1), None).unwrap();
        assert_eq!(order_b.order_id, 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(WORKER_PAUSES_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        #[cfg(windows)]
        {
            use rusty_grid_core::private_file::{current_user_sid, open_grants, read_dacl};
            let path = dir.path().join(WORKER_PAUSES_FILE);
            let sid = current_user_sid().unwrap();
            let (aces, _) = read_dacl(&path).unwrap();
            assert!(
                open_grants(&aces, &sid).is_empty(),
                "worker_pauses.json must not grant access to other users on Windows"
            );
        }

        // Reload prunes expired wid_b while retaining wid_a and monotonic next_order_id.
        let reloaded = WorkerPauseStore::load_from_dir(Some(dir.path())).unwrap();
        assert_eq!(
            reloaded.active_order_for_worker(wid_a),
            Some(order_a.clone())
        );
        assert_eq!(reloaded.active_order_for_worker(wid_b), None);

        // Wrong order_id must NOT clear wid_a; matching order_id clears it on disk too.
        assert!(!reloaded.clear_if_order_matches(wid_a, 999).unwrap());
        assert!(reloaded.has_active_order(wid_a));
        assert!(reloaded
            .clear_if_order_matches(wid_a, order_a.order_id)
            .unwrap());
        assert!(!reloaded.has_active_order(wid_a));

        let reloaded2 = WorkerPauseStore::load_from_dir(Some(dir.path())).unwrap();
        assert!(!reloaded2.has_active_order(wid_a));
        let next = reloaded2.record_pause(wid_a, None, None).unwrap();
        assert!(next.order_id >= 3);
    }

    #[test]
    fn worker_pause_store_write_failure_leaves_memory_and_order_id_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkerPauseStore::load_from_dir(Some(dir.path())).unwrap();
        let wid_a = Uuid::new_v4();
        let wid_b = Uuid::new_v4();

        let order_a = store.record_pause(wid_a, None, Some("ok".into())).unwrap();
        assert_eq!(order_a.order_id, 1);

        // Replace `worker_pauses.json` with a directory so atomic `rename` fails on every OS.
        let target = dir.path().join(WORKER_PAUSES_FILE);
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();

        // Failing `record_pause` must NOT store `wid_b` or burn `order_id`.
        assert!(store.record_pause(wid_b, None, None).is_err());
        assert!(!store.has_active_order(wid_b));
        assert_eq!(store.active_order_for_worker(wid_a), Some(order_a.clone()));

        // Failing `record_resume` must NOT remove `wid_a` or burn `order_id`.
        assert!(store.record_resume(wid_a).is_err());
        assert_eq!(store.active_order_for_worker(wid_a), Some(order_a.clone()));

        // Failing `clear_if_order_matches` must NOT remove `wid_a`.
        assert!(store
            .clear_if_order_matches(wid_a, order_a.order_id)
            .is_err());
        assert_eq!(store.active_order_for_worker(wid_a), Some(order_a.clone()));

        // Once the path is writable again, the next allocated `order_id` is still `2`.
        fs::remove_dir(&target).unwrap();
        let order_b = store.record_pause(wid_b, None, None).unwrap();
        assert_eq!(order_b.order_id, 2);
        assert!(store.has_active_order(wid_a));
        assert!(store.has_active_order(wid_b));
    }
}
