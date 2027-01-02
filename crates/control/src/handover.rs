//! Authenticated client-side handover follow tracking, rate limiting, and callbacks
//! (design 0127 D6, shared between `rusty_grid_cli` and `rusty_grid_control`).

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::handover::MAX_MOVES_PER_MINUTE;
use rusty_grid_core::noise_auth::PublicKey;

const MOVE_RATE_WINDOW: Duration = Duration::from_secs(60);

/// Event reported once after a client follows an authenticated master handover and completes
/// its `Hello` probe on the new master (design 0127 D6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHandoverEvent {
    pub old_master_addr: String,
    pub new_master_addr: String,
    pub epoch: u64,
    pub all_addrs: Vec<String>,
}

/// Optional callback invoked when a client follows a master handover.
#[derive(Clone)]
pub struct ClientHandoverCallback(pub Arc<dyn Fn(&ClientHandoverEvent) + Send + Sync>);

impl fmt::Debug for ClientHandoverCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientHandoverCallback(..)")
    }
}

static DEFAULT_CLIENT_HANDOVER_CALLBACK: Mutex<Option<ClientHandoverCallback>> = Mutex::new(None);
static CLIENT_FOLLOW_GUARD: Mutex<Option<ClientFollowGuard>> = Mutex::new(None);

tokio::task_local! {
    static CLIENT_HANDOVER_CALLBACK: Option<ClientHandoverCallback>;
}

/// Sets a process-wide callback invoked after a client follows a master handover.
pub fn set_default_client_handover_callback(cb: Option<ClientHandoverCallback>) {
    if let Ok(mut guard) = DEFAULT_CLIENT_HANDOVER_CALLBACK.lock() {
        *guard = cb;
    }
}

/// Scopes a [`ClientHandoverCallback`] across an async client call.
pub async fn with_client_handover_callback<F>(
    cb: Option<ClientHandoverCallback>,
    fut: F,
) -> F::Output
where
    F: std::future::Future,
{
    CLIENT_HANDOVER_CALLBACK.scope(cb, fut).await
}

/// Invokes the active scoped or process-wide handover callback, if any.
pub fn notify_client_handover(event: &ClientHandoverEvent) {
    let cb = CLIENT_HANDOVER_CALLBACK
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .or_else(|| {
            DEFAULT_CLIENT_HANDOVER_CALLBACK
                .lock()
                .ok()
                .and_then(|g| g.clone())
        });
    if let Some(callback) = cb {
        (callback.0)(event);
    }
}

/// Computes a non-secret cluster identity key for client-side epoch & rate-limit tracking.
pub fn auth_identity_key(
    v3_master_pub: Option<&PublicKey>,
    secret: Option<&ClusterSecret>,
) -> Option<String> {
    if let Some(pk) = v3_master_pub {
        return Some(format!("v3:{}", pk.to_hex()));
    }
    secret.map(|s| format!("v2:{}", s.derive_hex("oxs-client-handover-key-id-v1")))
}

#[derive(Default)]
struct ClientFollowGuard {
    highest_epoch: HashMap<String, u64>,
    recent_moves: HashMap<String, VecDeque<Instant>>,
}

impl ClientFollowGuard {
    fn check_and_reserve_move(&mut self, key_id: &str, epoch: u64, now: Instant) -> bool {
        let highest = self.highest_epoch.get(key_id).copied().unwrap_or(0);
        if epoch <= highest {
            return false;
        }
        let history = self.recent_moves.entry(key_id.to_string()).or_default();
        while history
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= MOVE_RATE_WINDOW)
        {
            history.pop_front();
        }
        if history.len() >= MAX_MOVES_PER_MINUTE {
            return false;
        }
        history.push_back(now);
        true
    }

    fn record_epoch(&mut self, key_id: &str, epoch: u64) {
        let entry = self.highest_epoch.entry(key_id.to_string()).or_insert(0);
        if epoch > *entry {
            *entry = epoch;
        }
    }
}

/// Checks epoch monotonicity and the 3-moves/min rate limit before following a client redirect.
pub fn client_check_and_reserve_move(key_id: &str, epoch: u64) -> bool {
    let mut lock = CLIENT_FOLLOW_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let guard = lock.get_or_insert_with(ClientFollowGuard::default);
    guard.check_and_reserve_move(key_id, epoch, Instant::now())
}

/// Commits the followed epoch after the new master proves the cluster identity and answers `Hello`.
pub fn client_record_epoch(key_id: &str, epoch: u64) {
    let mut lock = CLIENT_FOLLOW_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let guard = lock.get_or_insert_with(ClientFollowGuard::default);
    guard.record_epoch(key_id, epoch);
}

/// Resets process-wide client follow state (used by integration tests).
pub fn reset_client_follow_state_for_testing() {
    if let Ok(mut lock) = CLIENT_FOLLOW_GUARD.lock() {
        *lock = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_follow_guard_enforces_epoch_and_three_moves_per_minute() {
        let mut guard = ClientFollowGuard::default();
        let now = Instant::now();
        assert!(guard.check_and_reserve_move("v3:abc", 1, now));
        guard.record_epoch("v3:abc", 1);
        assert!(!guard.check_and_reserve_move("v3:abc", 1, now));
        assert!(!guard.check_and_reserve_move("v3:abc", 0, now));
        assert!(guard.check_and_reserve_move("v3:abc", 2, now));
        guard.record_epoch("v3:abc", 2);
        assert!(guard.check_and_reserve_move("v3:abc", 3, now));
        guard.record_epoch("v3:abc", 3);
        assert!(!guard.check_and_reserve_move("v3:abc", 4, now));
        assert!(guard.check_and_reserve_move("v3:def", 1, now));
    }
}
