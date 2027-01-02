//! Thread-safe worker registry tracking registered worker nodes, capabilities,
//! operational status, and connection sessions.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, RwLock};
use tokio::task::AbortHandle;
use uuid::Uuid;

use rusty_grid_core::capabilities::{MobileCapabilities, MobileLiveStatus};
use rusty_grid_core::protocol::ProtocolCapabilities;
use rusty_grid_core::{GridError, GridResult, MasterMessage, TaskRequirements, WorkerCapabilities};

use crate::liveness::RxClock;

/// A connection whose heartbeat is overdue but whose socket still delivers bytes (a large
/// `TaskResult` upload on the single TCP lane) is kept alive until the heartbeat has been missing
/// for this many reaper timeouts. It bounds how long a trickling peer can hold its tasks hostage.
pub const RX_LIVENESS_CEILING_FACTOR: u32 = 60;

/// First cooldown applied to a worker that rejected a task; doubles per consecutive rejection.
pub const REJECTION_COOLDOWN_BASE: Duration = Duration::from_secs(5);
/// Upper bound of the rejection cooldown.
pub const REJECTION_COOLDOWN_MAX: Duration = Duration::from_secs(60);
/// First hold-back applied to a worker that reports `paused` or `no gpu tasks` (`design 0113` D3);
/// doubles per consecutive pause refusal up to [`PAUSE_HOLDBACK_MAX`].
pub const PAUSE_HOLDBACK_BASE: Duration = Duration::from_secs(60);
/// Upper bound of the contributor-pause hold-back (`design 0113` D3).
pub const PAUSE_HOLDBACK_MAX: Duration = Duration::from_secs(600);
/// Maximum time a newly registered or re-registered mobile worker connection is held back from
/// scheduling while waiting for its first post-`RegisterAck` `WorkerMessage::MobileTelemetry` frame
/// (`2 × MOBILE_TELEMETRY_CHECK_INTERVAL`).
pub const MOBILE_INITIAL_TELEMETRY_HOLD: Duration = Duration::from_secs(4);
/// Maximum time a re-registered mobile worker retains the previous session's `battery_temperature`
/// and `thermal_tier` when the new session has not yet sent `WorkerMessage::MobileTelemetry`.
pub const PRESERVED_THERMAL_TTL: Duration = Duration::from_secs(10);

/// Aborts a connection task unless the caller *is* that task.
///
/// The registry stores the abort handle of each connection's own task, and the connection's
/// disconnect cleanup runs inside that same task. Aborting it from there would cancel the
/// cleanup (the failover sweep) at its first contended await.
fn abort_unless_current(handle: AbortHandle) {
    if tokio::task::try_id() == Some(handle.id()) {
        return;
    }
    handle.abort();
}

/// Operational lifecycle state of a registered Worker node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    /// Connected, healthy, and idle (ready to accept new tasks).
    Connected,
    /// Connected and executing tasks up to active capacity.
    Busy,
    /// Connection severed, heartbeat timed out, or unregister in progress.
    Disconnected,
}

impl WorkerStatus {
    /// The state's name as it is serialized (`connected`, `busy`, `disconnected`).
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkerStatus::Connected => "connected",
            WorkerStatus::Busy => "busy",
            WorkerStatus::Disconnected => "disconnected",
        }
    }
}

/// Internal mutable state for a single connected worker.
pub struct WorkerEntry {
    pub worker_id: Uuid,
    pub session_id: u64,
    pub capabilities: WorkerCapabilities,
    pub status: WorkerStatus,
    /// Monotonic timestamp for accurate heartbeat timeout calculation (immune to NTP skew).
    pub last_heartbeat_instant: Instant,
    /// Wall-clock epoch timestamp (seconds) reported by worker.
    pub last_heartbeat_timestamp: u64,
    pub registered_at_instant: Instant,
    pub registered_timestamp: u64,
    /// Tasks the master has dispatched to this worker and not yet seen finish (its own books:
    /// `reserve_dispatch` / `increment_active_tasks` add, `decrement_active_tasks` removes). A
    /// heartbeat never overwrites it.
    pub active_tasks: usize,
    /// Running-task count the worker last reported in a heartbeat. Informational: a worker
    /// counts a task only once it holds a concurrency permit, so it under-reports whenever tasks
    /// are queued locally, and trusting it made the master top such a worker up on every beat.
    pub reported_active_tasks: usize,
    pub remote_addr: SocketAddr,
    /// Outbound channel sender to worker's writer task.
    pub sender: mpsc::Sender<MasterMessage>,
    /// High-priority control-lane sender (`ctrl_reply_tx`) for urgent control directives such as
    /// `PrepareTakeover` (and `SetPause`) that must never queue behind tasks or blob chunks.
    pub control_sender: Option<mpsc::Sender<MasterMessage>>,
    /// Optional abort handle to terminate worker connection tasks when unregistering/reaping.
    pub abort_handle: Option<AbortHandle>,
    pub cpu_usage_pct: f32,
    pub ram_available_mb: u64,
    /// Receive-side liveness clock of the connection (any inbound bytes count as proof of life).
    pub rx_clock: Option<Arc<RxClock>>,
    /// Consecutive tasks this worker rejected without running them (circuit breaker input).
    pub consecutive_rejections: u32,
    /// Scheduling exclusion deadline after rejections; the worker stays registered meanwhile.
    pub excluded_until: Option<Instant>,
    /// Consecutive pause refusals (`Task rejected by worker: paused: ...`) in this hold-back streak.
    pub consecutive_pause_rejections: u32,
    /// Scheduling hold-back deadline while contributor-paused; surfaced as `state:paused`.
    pub paused_until: Option<Instant>,
    /// Consecutive GPU-only pause refusals (`Task rejected by worker: no gpu tasks`).
    pub consecutive_gpu_pause_rejections: u32,
    /// GPU scheduling hold-back deadline while `--no-gpu-tasks` is active; CPU tasks still schedule.
    pub gpu_paused_until: Option<Instant>,
    /// Configured or dynamically negotiated heartbeat interval.
    pub heartbeat_interval: Option<Duration>,
    /// Negotiated protocol capabilities (Requirement R2).
    pub features: ProtocolCapabilities,
    /// Latest live mobile telemetry snapshot reported by the worker (or seeded from `capabilities.mobile`).
    pub mobile_status: Option<MobileLiveStatus>,
    /// Wire protocol version the worker registered with (design 0083 D2). Fixed for the session.
    pub peer_version: u32,
    /// Deadline after which a `battery_temperature` / `thermal_tier` carried over from a previous
    /// session expires if the new session never sends `WorkerMessage::MobileTelemetry`.
    pub preserved_thermal_until: Option<Instant>,
    /// Per-session liveness flag cleared under `WorkerRegistry::inner`'s write lock whenever
    /// this session ends (disconnect, reap, remove, prune, or supersede), strictly before any
    /// queue failover sweep runs.
    pub session_live: Arc<AtomicBool>,
}

/// Dynamically calculates the Master dead-peer liveness timeout window for a worker ($W_{\text{dead}} = \max(2\text{s}, 4 \times \tau_{\text{worker}})$).
pub fn calculate_master_dead_peer_window(tau: Duration) -> Duration {
    std::cmp::max(Duration::from_secs(2), tau.saturating_mul(4))
}

/// Serializable public snapshot of worker metadata for CLI queries and monitoring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub worker_id: Uuid,
    pub session_id: u64,
    pub capabilities: WorkerCapabilities,
    pub status: WorkerStatus,
    pub last_heartbeat_timestamp: u64,
    pub registered_timestamp: u64,
    pub active_tasks: usize,
    pub remote_addr: String,
    #[serde(default)]
    pub cpu_usage_pct: f32,
    #[serde(default)]
    pub ram_available_mb: u64,
    #[serde(default)]
    pub features: ProtocolCapabilities,
    /// Latest live mobile telemetry snapshot reported by the worker (or seeded from `capabilities.mobile`).
    #[serde(default)]
    pub mobile_status: Option<MobileLiveStatus>,
    /// True while the worker is held back after a contributor-pause rejection (`state:paused`).
    #[serde(default)]
    pub paused: bool,
    /// True while GPU tasks are held back after a `no gpu tasks` rejection (`design 0113` D3).
    #[serde(default)]
    pub gpu_paused: bool,
}

impl WorkerInfo {
    /// Live usable GPU memory in MiB for placement and `workers` reporting (design 0067 D2,
    /// FEAT-9b). For unified-memory GPUs (`opt:unified-vram`), caps `capabilities.vram_mb` at
    /// `ram_available_mb` when positive.
    pub fn usable_vram_mb(&self) -> Option<u64> {
        let cap = self.capabilities.vram_mb?;
        if rusty_grid_core::placement::has_unified_vram_tag(&self.capabilities.tags)
            && self.ram_available_mb > 0
        {
            Some(cap.min(self.ram_available_mb))
        } else {
            Some(cap)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        worker_id: Uuid,
        session_id: u64,
        capabilities: WorkerCapabilities,
        status: WorkerStatus,
        last_heartbeat_timestamp: u64,
        registered_timestamp: u64,
        active_tasks: usize,
        remote_addr: String,
    ) -> Self {
        let ram = capabilities.ram_mb;
        let mobile_status = capabilities.mobile.as_ref().map(|m| m.live_status());
        Self {
            worker_id,
            session_id,
            capabilities,
            status,
            last_heartbeat_timestamp,
            registered_timestamp,
            active_tasks,
            remote_addr,
            cpu_usage_pct: 0.0,
            ram_available_mb: ram,
            features: ProtocolCapabilities::empty(),
            mobile_status,
            paused: false,
            gpu_paused: false,
        }
    }
}

impl WorkerEntry {
    /// The larger of the master's own count and the worker's report: what to display, and whether
    /// the worker counts as busy. The scheduler does not use it for capacity (it derives that from
    /// the queue's assignment set).
    fn visible_active_tasks(&self) -> usize {
        self.active_tasks.max(self.reported_active_tasks)
    }

    /// True when the worker has shown no sign of life for longer than `timeout`.
    ///
    /// A heartbeat inside the window is always enough. Past it, bytes arriving on the connection
    /// still count (a multi-MB result upload starves heartbeats on the single TCP lane), but only
    /// until the heartbeat has been missing for [`RX_LIVENESS_CEILING_FACTOR`] timeouts.
    pub fn is_silent(&self, now: Instant, timeout: Duration) -> bool {
        let effective_timeout = match self.heartbeat_interval {
            Some(tau) => calculate_master_dead_peer_window(tau),
            None => timeout,
        };
        let since_heartbeat = now.saturating_duration_since(self.last_heartbeat_instant);
        if since_heartbeat <= effective_timeout {
            return false;
        }
        match &self.rx_clock {
            Some(clock) => {
                now.saturating_duration_since(clock.last_rx()) > effective_timeout
                    || since_heartbeat
                        > effective_timeout.saturating_mul(RX_LIVENESS_CEILING_FACTOR)
            }
            None => true,
        }
    }

    pub fn to_info(&self) -> WorkerInfo {
        let mut mobile_status = self.mobile_status.clone();
        if self
            .preserved_thermal_until
            .is_some_and(|until| Instant::now() >= until)
        {
            if let Some(ref mut status) = mobile_status {
                status.battery_temperature = None;
                status.thermal_tier = None;
            }
        }
        // The master adds the protocol version the worker registered with as `proto:<n>`
        // (design 0083 D4), next to the tags `listed_worker` adds for listings.
        let mut capabilities = self.capabilities.clone();
        capabilities.tags.push(format!(
            "{}{}",
            rusty_grid_core::placement::PROTO_TAG_PREFIX,
            self.peer_version
        ));
        let now = Instant::now();
        WorkerInfo {
            worker_id: self.worker_id,
            session_id: self.session_id,
            capabilities,
            status: self.status,
            last_heartbeat_timestamp: self.last_heartbeat_timestamp,
            registered_timestamp: self.registered_timestamp,
            active_tasks: self.visible_active_tasks(),
            remote_addr: self.remote_addr.to_string(),
            cpu_usage_pct: self.cpu_usage_pct,
            ram_available_mb: self.ram_available_mb,
            features: self.features,
            mobile_status,
            paused: matches!(self.paused_until, Some(until) if until > now),
            gpu_paused: matches!(self.gpu_paused_until, Some(until) if until > now),
        }
    }
}

/// Result of [`WorkerRegistry::register_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registration {
    /// Session id allocated to the new connection.
    pub session_id: u64,
    /// The live session this registration replaced, if any (see `register_session`).
    pub superseded_session: Option<u64>,
}

/// Result of [`WorkerRegistry::record_heartbeat_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatOutcome {
    /// Telemetry refreshed.
    Applied,
    /// The worker had been marked `Disconnected` (reaped) but its live session is heartbeating
    /// again, so it is schedulable once more. Its old tasks were already failed over.
    Revived,
    /// The heartbeat belongs to a superseded session and was ignored.
    StaleSession,
}

async fn flush_bookkeeping_async(
    store: &crate::server::members::MemberStore,
    pending: crate::server::members::PendingBookkeepingPersist,
) {
    if tokio::runtime::Handle::try_current().is_ok() {
        let store = store.clone();
        let _ = tokio::task::spawn_blocking(move || {
            store.flush_bookkeeping_persist(pending);
        })
        .await;
    } else {
        store.flush_bookkeeping_persist(pending);
    }
}

async fn flush_bookkeeping_checked_async(
    store: &crate::server::members::MemberStore,
    pending: crate::server::members::PendingBookkeepingPersist,
) -> GridResult<()> {
    if tokio::runtime::Handle::try_current().is_ok() {
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.flush_bookkeeping_persist_checked(pending))
            .await
            .map_err(|e| GridError::Config(format!("member store flush task panicked: {e}")))?
    } else {
        store.flush_bookkeeping_persist_checked(pending)
    }
}

struct WorkerRegistryInner {
    workers: HashMap<Uuid, WorkerEntry>,
    network_types: HashMap<Uuid, Option<String>>,
    owner_member_ids: HashMap<Uuid, Option<String>>,
    p2p_sessions: HashMap<Uuid, u64>,
    next_session_id: u64,
    registration_epoch: u64,
}

/// Central in-memory registry of all worker nodes connected to the Master.
///
/// Backed by an `Arc<RwLock<...>>`, making it cheaply cloneable across async tasks.
#[derive(Clone)]
pub struct WorkerRegistry {
    inner: Arc<RwLock<WorkerRegistryInner>>,
    speed_book: Arc<std::sync::Mutex<Option<crate::speed::SharedSpeedBook>>>,
}

impl Default for WorkerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerRegistry {
    /// Creates a new, empty worker registry.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(WorkerRegistryInner {
                workers: HashMap::new(),
                network_types: HashMap::new(),
                owner_member_ids: HashMap::new(),
                p2p_sessions: HashMap::new(),
                next_session_id: 1,
                registration_epoch: 0,
            })),
            speed_book: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Attaches the scheduler's [`crate::speed::SpeedBook`] so terminal task results and worker
    /// pruning update it under the scheduler's own lock (`0060` D1).
    pub(crate) fn set_speed_book(&self, speed_book: crate::speed::SharedSpeedBook) {
        *self.speed_book.lock().unwrap_or_else(|e| e.into_inner()) = Some(speed_book);
    }

    /// Returns the attached [`crate::speed::SpeedBook`], if a [`crate::scheduler::WorkloadScheduler`]
    /// has been bound to this registry.
    pub fn speed_book(&self) -> Option<crate::speed::SharedSpeedBook> {
        self.speed_book
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Registers a new worker or reconnects an existing worker.
    ///
    /// Allocates a new monotonic `session_id`. If an existing connection for `worker_id`
    /// was active, its old abort handle is cancelled to prevent race conditions.
    /// Returns the newly assigned `session_id`.
    ///
    /// This does not touch the task queue: callers that own one must use
    /// [`register_session`](Self::register_session) and fail over the superseded session.
    pub async fn register(
        &self,
        worker_id: Uuid,
        capabilities: WorkerCapabilities,
        remote_addr: SocketAddr,
        sender: mpsc::Sender<MasterMessage>,
        abort_handle: Option<AbortHandle>,
    ) -> GridResult<u64> {
        self.register_session(
            worker_id,
            capabilities,
            ProtocolCapabilities::empty(),
            remote_addr,
            sender,
            abort_handle,
        )
        .await
        .map(|registration| registration.session_id)
    }

    /// Like [`register`](Self::register), but also reports the session it replaced and accepts negotiated features.
    ///
    /// When `worker_id` re-registers while its previous session is still live (the master never
    /// saw an EOF, e.g. a Wi-Fi to LTE handoff), the old connection is aborted and its in-flight
    /// tasks lost their only channel to the worker. `superseded_session` names that session so the
    /// caller can fail its tasks over exactly once; the aborted handler never runs its own cleanup.
    pub async fn register_session(
        &self,
        worker_id: Uuid,
        capabilities: WorkerCapabilities,
        features: ProtocolCapabilities,
        remote_addr: SocketAddr,
        sender: mpsc::Sender<MasterMessage>,
        abort_handle: Option<AbortHandle>,
    ) -> GridResult<Registration> {
        self.register_session_with_owner(
            worker_id,
            capabilities,
            features,
            remote_addr,
            sender,
            abort_handle,
            None,
        )
        .await
    }

    /// Like [`register_session`](Self::register_session), but also atomically checks and records
    /// `owner_member_id` (`Some(member_id)` for v3 members, `None` for v2/open) under the single
    /// write lock before mutating or aborting any existing session (`N7`).
    #[allow(clippy::too_many_arguments)]
    pub async fn register_session_with_owner(
        &self,
        worker_id: Uuid,
        capabilities: WorkerCapabilities,
        features: ProtocolCapabilities,
        remote_addr: SocketAddr,
        sender: mpsc::Sender<MasterMessage>,
        abort_handle: Option<AbortHandle>,
        owner_member_id: Option<String>,
    ) -> GridResult<Registration> {
        self.register_session_with_member_store(
            worker_id,
            capabilities,
            features,
            remote_addr,
            sender,
            abort_handle,
            owner_member_id,
            false,
            None,
        )
        .await
    }

    /// Registers a worker session while holding the registry write lock across both the in-memory
    /// owner check and the in-memory [`crate::server::members::MemberStore`] claim / LRU eviction
    /// (flushing `members.json` bookkeeping after releasing the registry write lock) so that:
    /// 1. `is_live` sees the exact live worker state under the registry write lock (no reconnecting
    ///    live worker can be evicted between reading `live_worker_ids` and claiming);
    /// 2. if registration is refused by the registry or member store, no session, claim, or
    ///    eviction is left behind;
    /// 3. a cluster-secret (v2) worker (`owner_member_id.is_none() && is_v2_authenticated`) can
    ///    reclaim a `worker_id` held by a non-live v3 member claim in memory under the lock and
    ///    flush the updated `v2_worker_seq` after the lock is released.
    #[allow(clippy::too_many_arguments)]
    pub async fn register_session_with_member_store(
        &self,
        worker_id: Uuid,
        capabilities: WorkerCapabilities,
        features: ProtocolCapabilities,
        remote_addr: SocketAddr,
        sender: mpsc::Sender<MasterMessage>,
        abort_handle: Option<AbortHandle>,
        owner_member_id: Option<String>,
        is_v2_authenticated: bool,
        members: Option<&crate::server::members::MemberStore>,
    ) -> GridResult<Registration> {
        let mut inner = self.inner.write().await;
        if let Some(existing_owner) = inner.owner_member_ids.get(&worker_id) {
            if existing_owner.as_deref() != owner_member_id.as_deref() {
                let is_live_in_registry = inner
                    .workers
                    .get(&worker_id)
                    .is_some_and(|e| e.status != WorkerStatus::Disconnected);
                let v2_can_reclaim_non_live_v3 = owner_member_id.is_none()
                    && is_v2_authenticated
                    && existing_owner.is_some()
                    && !is_live_in_registry;
                let v3_can_reclaim_non_live_v2_in_members_mode = owner_member_id.is_some()
                    && existing_owner.is_none()
                    && !is_live_in_registry
                    && members.is_some_and(|s| !s.auth_mode().allows_secret());
                if !v2_can_reclaim_non_live_v3 && !v3_can_reclaim_non_live_v2_in_members_mode {
                    let owner_desc = existing_owner.as_deref().unwrap_or("v2 peer");
                    let caller_desc = owner_member_id.as_deref().unwrap_or("v2 peer");
                    let release_hint = if existing_owner.is_none() && owner_member_id.is_some() {
                        format!(
                            " (an admin can release a stopped worker's ID with: oxideswarm members release-worker {worker_id})"
                        )
                    } else {
                        String::new()
                    };
                    return Err(GridError::AuthFailed(format!(
                        "worker_id {worker_id} is owned by another peer ({owner_desc}); {caller_desc} cannot take over its registration{release_hint}"
                    )));
                }
            }
        }
        let mut pending_persist = None;
        if let Some(store) = members {
            let workers_ref = &inner.workers;
            let is_live = |wid: &Uuid| {
                workers_ref
                    .get(wid)
                    .is_some_and(|e| e.status != WorkerStatus::Disconnected)
            };
            if let Some(ref mid) = owner_member_id {
                let (evicted, pending) =
                    store.claim_worker_id_evicting_deferred(worker_id, mid, is_live)?;
                for evicted_wid in evicted {
                    inner.owner_member_ids.remove(&evicted_wid);
                }
                pending_persist = pending;
            } else {
                pending_persist =
                    store.claim_v2_worker_id_deferred(worker_id, is_v2_authenticated, is_live)?;
            }
        }
        let session_id = inner.next_session_id;
        inner.next_session_id += 1;

        let now_instant = Instant::now();
        let now_epoch = crate::now_utc_secs();
        let mut superseded_session = None;

        if let Some(existing) = inner.workers.get_mut(&worker_id) {
            if existing.status != WorkerStatus::Disconnected {
                superseded_session = Some(existing.session_id);
            }
            existing.session_live.store(false, Ordering::Release);
            // Cancel old connection tasks if still running
            if let Some(old_abort) = existing.abort_handle.take() {
                abort_unless_current(old_abort);
            }
            let ram = capabilities.ram_mb;
            existing.session_id = session_id;
            existing.session_live = Arc::new(AtomicBool::new(true));
            existing.capabilities = capabilities;
            existing.features = features;
            existing.status = WorkerStatus::Connected;
            existing.last_heartbeat_instant = now_instant;
            existing.last_heartbeat_timestamp = now_epoch;
            existing.remote_addr = remote_addr;
            existing.sender = sender;
            existing.control_sender = None;
            existing.abort_handle = abort_handle;
            existing.ram_available_mb = ram;
            // The old session's tasks are failed over by the caller; the new session starts empty.
            existing.active_tasks = 0;
            existing.reported_active_tasks = 0;
            existing.rx_clock = None;
            // A fresh Register carries a fresh capability snapshot, so past rejection/pause streaks no longer apply.
            existing.consecutive_rejections = 0;
            existing.consecutive_pause_rejections = 0;
            existing.paused_until = None;
            existing.consecutive_gpu_pause_rejections = 0;
            existing.gpu_paused_until = None;
            // Hold a re-registering mobile worker until its first post-RegisterAck
            // `MobileTelemetry` frame arrives (capped at `MOBILE_INITIAL_TELEMETRY_HOLD`) so a
            // phone that was Normal in session 1 and heated up while disconnected is not scheduled
            // before its new session's telemetry arrives.
            existing.excluded_until = existing
                .capabilities
                .mobile
                .as_ref()
                .map(|_| now_instant + MOBILE_INITIAL_TELEMETRY_HOLD);
            let thermal_expired = existing
                .preserved_thermal_until
                .is_some_and(|until| now_instant >= until);
            if thermal_expired {
                existing.preserved_thermal_until = None;
            }
            existing.mobile_status = match (
                existing.mobile_status.take(),
                existing.capabilities.mobile.as_ref(),
            ) {
                (Some(mut prev), Some(m)) => {
                    prev.battery_pct = m.battery_pct;
                    prev.is_charging = m.is_charging;
                    prev.thermal_throttled = m.thermal_throttled;
                    // `Register` carries a fresh `battery_pct` and `is_charging` snapshot, so any
                    // cached `battery_tier` from the previous session must be cleared.
                    prev.battery_tier = None;
                    if thermal_expired {
                        prev.battery_temperature = None;
                        prev.thermal_tier = None;
                    }
                    Some(prev)
                }
                (_, maybe_m) => maybe_m.map(|m| m.live_status()),
            };
            if existing
                .mobile_status
                .as_ref()
                .is_some_and(|s| s.battery_temperature.is_some() || s.thermal_tier.is_some())
            {
                existing
                    .preserved_thermal_until
                    .get_or_insert(now_instant + PRESERVED_THERMAL_TTL);
            } else {
                existing.preserved_thermal_until = None;
            }
            // Keep a 4 × 60 s window for a worker with `capabilities.mobile` until its first
            // `MobileTelemetry` of the session reports whether a mobile `network_type` is present.
            existing.heartbeat_interval = existing
                .capabilities
                .mobile
                .as_ref()
                .map(|_| Duration::from_secs(60));
            inner.network_types.remove(&worker_id);
            inner.p2p_sessions.remove(&worker_id);
            inner.owner_member_ids.insert(worker_id, owner_member_id);
            tracing::info!(worker_id = %worker_id, session_id = session_id, superseded = ?superseded_session, "Rebound existing worker registration");
        } else {
            let ram = capabilities.ram_mb;
            let mobile_status = capabilities.mobile.as_ref().map(|m| m.live_status());
            let hb_interval = mobile_status.as_ref().map(|_| Duration::from_secs(60));
            inner.network_types.remove(&worker_id);
            inner.p2p_sessions.remove(&worker_id);
            inner.owner_member_ids.insert(worker_id, owner_member_id);
            // Hold a newly registered mobile worker connection until its first post-RegisterAck
            // `MobileTelemetry` frame arrives (capped at `MOBILE_INITIAL_TELEMETRY_HOLD`, i.e.
            // `2 × MOBILE_TELEMETRY_CHECK_INTERVAL`) so the background scheduler does not place
            // queued work on the un-hydrated `Register` snapshot over slow LTE or relay links.
            let excluded_until = mobile_status
                .as_ref()
                .map(|_| now_instant + MOBILE_INITIAL_TELEMETRY_HOLD);
            let entry = WorkerEntry {
                worker_id,
                session_id,
                capabilities,
                features,
                status: WorkerStatus::Connected,
                last_heartbeat_instant: now_instant,
                last_heartbeat_timestamp: now_epoch,
                registered_at_instant: now_instant,
                registered_timestamp: now_epoch,
                active_tasks: 0,
                reported_active_tasks: 0,
                remote_addr,
                sender,
                control_sender: None,
                abort_handle,
                cpu_usage_pct: 0.0,
                ram_available_mb: ram,
                rx_clock: None,
                consecutive_rejections: 0,
                excluded_until,
                consecutive_pause_rejections: 0,
                paused_until: None,
                consecutive_gpu_pause_rejections: 0,
                gpu_paused_until: None,
                heartbeat_interval: hb_interval,
                mobile_status,
                peer_version: rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT,
                preserved_thermal_until: None,
                session_live: Arc::new(AtomicBool::new(true)),
            };
            inner.workers.insert(worker_id, entry);
            tracing::info!(worker_id = %worker_id, session_id = session_id, "Registered new worker");
        }
        inner.registration_epoch = inner.registration_epoch.wrapping_add(1);
        drop(inner);

        if let (Some(store), Some(pending)) = (members, pending_persist) {
            flush_bookkeeping_async(store, pending).await;
        }

        Ok(Registration {
            session_id,
            superseded_session,
        })
    }

    /// Releases a non-live `worker_id` claim in memory in both the registry and
    /// [`crate::server::members::MemberStore`] under the registry write lock, then flushes
    /// `members.json` after releasing the lock. Refuses if `worker_id` currently has a connected
    /// worker session, and restores the claim in memory if the `members.json` write fails (`M1`).
    pub async fn release_non_live_worker_id(
        &self,
        worker_id: Uuid,
        members: &crate::server::members::MemberStore,
    ) -> GridResult<()> {
        let (prev_registry_owner, pending) = {
            let mut inner = self.inner.write().await;
            if inner
                .workers
                .get(&worker_id)
                .is_some_and(|e| e.status != WorkerStatus::Disconnected)
            {
                return Err(GridError::Config(format!(
                    "worker {worker_id} is currently connected; stop the worker before releasing its worker_id"
                )));
            }
            let prev_registry_owner = inner.owner_member_ids.get(&worker_id).cloned();
            let pending =
                members.release_worker_id_deferred(worker_id, prev_registry_owner.is_some())?;
            inner.owner_member_ids.remove(&worker_id);
            (prev_registry_owner, pending)
        };
        if let Some((pending, released_claim)) = pending {
            if let Err(e) = flush_bookkeeping_checked_async(members, pending).await {
                let mut inner = self.inner.write().await;
                match inner.owner_member_ids.entry(worker_id) {
                    std::collections::hash_map::Entry::Occupied(_) => {
                        members.mark_dirty();
                    }
                    std::collections::hash_map::Entry::Vacant(vacant) => {
                        if members.restore_released_worker_claim_if_unclaimed(&released_claim) {
                            if let Some(prev_owner) = prev_registry_owner {
                                vacant.insert(prev_owner);
                            }
                        }
                    }
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Read-only check verifying that `worker_id` is not already owned in this registry by another
    /// peer (including a temporarily `Disconnected` v2 worker).
    pub async fn check_worker_owner(
        &self,
        worker_id: &Uuid,
        caller_member_id: Option<&str>,
    ) -> GridResult<()> {
        let inner = self.inner.read().await;
        if let Some(existing_owner) = inner.owner_member_ids.get(worker_id) {
            if existing_owner.as_deref() != caller_member_id {
                let owner_desc = existing_owner.as_deref().unwrap_or("v2 peer");
                let caller_desc = caller_member_id.unwrap_or("v2 peer");
                return Err(GridError::AuthFailed(format!(
                    "worker_id {worker_id} is owned by another peer ({owner_desc}); {caller_desc} cannot take over its registration"
                )));
            }
        }
        Ok(())
    }

    /// Returns the set of `worker_id`s that currently have a live (`Connected` or `Busy`) session.
    pub async fn live_worker_ids(&self) -> HashSet<Uuid> {
        let inner = self.inner.read().await;
        inner
            .workers
            .iter()
            .filter(|(_, entry)| entry.status != WorkerStatus::Disconnected)
            .map(|(wid, _)| *wid)
            .collect()
    }

    /// Releases the recorded owner of `worker_id` (used when a member is revoked or a non-live
    /// worker claim is LRU-evicted).
    pub async fn release_worker_owner(&self, worker_id: &Uuid) {
        let mut inner = self.inner.write().await;
        inner.owner_member_ids.remove(worker_id);
    }

    /// Releases and returns all `worker_id`s currently recorded as owned by `member_id`.
    pub async fn release_workers_owned_by(&self, member_id: &str) -> Vec<Uuid> {
        let mut inner = self.inner.write().await;
        let mut released = Vec::new();
        inner.owner_member_ids.retain(|wid, owner| {
            if owner.as_deref() == Some(member_id) {
                released.push(*wid);
                false
            } else {
                true
            }
        });
        released
    }

    /// The protocol version `session_id`'s worker registered with, if that session is live.
    pub async fn peer_version_of(&self, worker_id: &Uuid, session_id: u64) -> Option<u32> {
        let inner = self.inner.read().await;
        inner
            .workers
            .get(worker_id)
            .filter(|e| e.session_id == session_id)
            .map(|e| e.peer_version)
    }

    /// Records the protocol version `session_id`'s worker registered with (design 0083 D2).
    pub async fn set_peer_version(&self, worker_id: &Uuid, session_id: u64, version: u32) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            if entry.session_id == session_id {
                entry.peer_version = version;
            }
        }
    }

    /// Attaches the receive-side liveness clock of `session_id`'s connection.
    pub async fn set_rx_clock(&self, worker_id: &Uuid, session_id: u64, clock: Arc<RxClock>) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            if entry.session_id == session_id {
                entry.rx_clock = Some(clock);
            }
        }
    }

    /// Marks a worker as disconnected.
    ///
    /// If `expected_session` is supplied, unregisters only if the worker's current
    /// `session_id` matches. This prevents stale connection disconnects from unregistering
    /// a worker that has already reconnected on a newer session.
    pub async fn unregister(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
    ) -> GridResult<bool> {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            if let Some(expected) = expected_session {
                if entry.session_id != expected {
                    tracing::debug!(
                        worker_id = %worker_id,
                        expected = expected,
                        current = entry.session_id,
                        "Ignoring unregister from stale session"
                    );
                    return Ok(false);
                }
            }
            // IDEMPOTENCY: If already disconnected, do not trigger failover again
            if entry.status == WorkerStatus::Disconnected {
                entry.session_live.store(false, Ordering::Release);
                return Ok(false);
            }
            entry.status = WorkerStatus::Disconnected;
            entry.session_live.store(false, Ordering::Release);
            entry.active_tasks = 0; // Clear active tasks on eviction
            entry.reported_active_tasks = 0;
            if let Some(abort) = entry.abort_handle.take() {
                abort_unless_current(abort);
            }
            tracing::info!(worker_id = %worker_id, "Worker marked as Disconnected");
            return Ok(true);
        }
        Ok(false)
    }

    /// Convenience wrapper to unconditionally mark a worker as Disconnected.
    pub async fn mark_disconnected(&self, worker_id: &Uuid) -> GridResult<bool> {
        self.unregister(worker_id, None).await
    }

    /// Unconditionally removes a worker from the registry (closing any active abort handle).
    pub async fn remove_worker(&self, worker_id: &Uuid) -> Option<WorkerInfo> {
        let removed = {
            let mut inner = self.inner.write().await;
            inner.network_types.remove(worker_id);
            inner.p2p_sessions.remove(worker_id);
            inner.owner_member_ids.remove(worker_id);
            if let Some(entry) = inner.workers.remove(worker_id) {
                entry.session_live.store(false, Ordering::Release);
                inner.registration_epoch = inner.registration_epoch.wrapping_add(1);
                if let Some(abort) = entry.abort_handle.clone() {
                    abort_unless_current(abort);
                }
                Some(entry.to_info())
            } else {
                None
            }
        };
        if removed.is_some() {
            if let Some(sb) = self.speed_book() {
                crate::speed::mutate_shared_speed_book(&sb, |book| book.remove_worker(worker_id));
            }
        }
        removed
    }

    /// Evicts disconnected workers whose last heartbeat or registration occurred longer ago than `stale_timeout`.
    pub async fn prune_stale_workers(&self, stale_timeout: Duration) -> usize {
        let to_remove = {
            let mut inner = self.inner.write().await;
            let now = Instant::now();
            let mut to_remove = Vec::new();
            for (id, entry) in &inner.workers {
                if entry.status == WorkerStatus::Disconnected
                    && now.duration_since(entry.last_heartbeat_instant) >= stale_timeout
                {
                    to_remove.push(*id);
                }
            }
            for id in &to_remove {
                inner.network_types.remove(id);
                inner.p2p_sessions.remove(id);
                inner.owner_member_ids.remove(id);
                if let Some(entry) = inner.workers.remove(id) {
                    entry.session_live.store(false, Ordering::Release);
                    if let Some(abort) = entry.abort_handle {
                        abort_unless_current(abort);
                    }
                }
            }
            if !to_remove.is_empty() {
                inner.registration_epoch = inner.registration_epoch.wrapping_add(1);
            }
            to_remove
        };
        let count = to_remove.len();
        if count > 0 {
            if let Some(sb) = self.speed_book() {
                crate::speed::mutate_shared_speed_book(&sb, |book| {
                    book.remove_workers(&to_remove);
                });
            }
        }
        count
    }

    /// Updates worker status with session validation.
    pub async fn set_status(
        &self,
        worker_id: &Uuid,
        status: WorkerStatus,
        expected_session: Option<u64>,
    ) -> GridResult<()> {
        let mut inner = self.inner.write().await;
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or(GridError::WorkerNotFound(*worker_id))?;
        if let Some(expected) = expected_session {
            if entry.session_id != expected {
                return Ok(());
            }
        }
        let was_disconnected = entry.status == WorkerStatus::Disconnected;
        entry.status = status;
        if status == WorkerStatus::Disconnected {
            entry.session_live.store(false, Ordering::Release);
        } else if was_disconnected {
            entry.session_live = Arc::new(AtomicBool::new(true));
        }
        Ok(())
    }

    /// Records heartbeat update, refreshing monotonic timestamp, epoch timestamp, active tasks, and telemetry.
    pub async fn record_heartbeat(
        &self,
        worker_id: &Uuid,
        active_tasks: usize,
        timestamp: u64,
        cpu_usage_pct: f32,
        ram_available_mb: u64,
        expected_session: Option<u64>,
    ) -> GridResult<()> {
        self.record_heartbeat_session(
            worker_id,
            active_tasks,
            timestamp,
            cpu_usage_pct,
            ram_available_mb,
            expected_session,
        )
        .await
        .map(|_| ())
    }

    /// Like [`record_heartbeat`](Self::record_heartbeat), but reports what happened.
    ///
    /// A heartbeat carrying the *current* session id (`expected_session`) from a worker that was
    /// marked `Disconnected` revives it: the connection is evidently alive (a QUIC link that
    /// survived a stall, a reap that raced a late heartbeat), and leaving it `Disconnected` would
    /// make it permanently unschedulable while it keeps heartbeating. The tasks of the reaped
    /// period were already failed over, so nothing is restored beyond the status.
    pub async fn record_heartbeat_session(
        &self,
        worker_id: &Uuid,
        active_tasks: usize,
        timestamp: u64,
        cpu_usage_pct: f32,
        ram_available_mb: u64,
        expected_session: Option<u64>,
    ) -> GridResult<HeartbeatOutcome> {
        let mut inner = self.inner.write().await;
        let has_telemetry = inner.network_types.contains_key(worker_id);
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or(GridError::WorkerNotFound(*worker_id))?;
        if let Some(expected) = expected_session {
            if entry.session_id != expected {
                tracing::debug!(
                    worker_id = %worker_id,
                    expected = expected,
                    current = entry.session_id,
                    "Ignoring heartbeat from stale session"
                );
                return Ok(HeartbeatOutcome::StaleSession);
            }
        }
        entry.last_heartbeat_instant = Instant::now();
        entry.last_heartbeat_timestamp = timestamp;
        // Only the report is stored: `active_tasks` is the master's own dispatch count and must
        // survive a heartbeat sampled before the latest AssignTask reached the worker.
        entry.reported_active_tasks = active_tasks;
        entry.cpu_usage_pct = cpu_usage_pct;
        entry.ram_available_mb = ram_available_mb;
        if has_telemetry {
            entry.heartbeat_interval = entry
                .mobile_status
                .as_ref()
                .and_then(|status| status.adaptive_keepalive_interval(active_tasks));
        }
        let revive = entry.status == WorkerStatus::Disconnected && expected_session.is_some();
        if entry.status != WorkerStatus::Disconnected || revive {
            entry.status = if entry.visible_active_tasks() > 0 {
                WorkerStatus::Busy
            } else {
                WorkerStatus::Connected
            };
        }
        if revive {
            entry.session_live = Arc::new(AtomicBool::new(true));
            tracing::warn!(
                worker_id = %worker_id,
                session_id = entry.session_id,
                "Heartbeat resumed on a reaped session; worker is schedulable again"
            );
            return Ok(HeartbeatOutcome::Revived);
        }
        Ok(HeartbeatOutcome::Applied)
    }

    /// Applies a worker's live battery/thermal report to its advertised capabilities.
    ///
    /// `Register` only carries the snapshot taken when the worker connected; the scheduler's
    /// battery and thermal gates (and the dashboard) read `mobile_status` and
    /// `capabilities.mobile`, so without this a phone that registered at 90% and has since drained
    /// to 4% (or heated to 45°C) would keep receiving heavy work. A report from a superseded
    /// session is ignored. Returns whether anything changed.
    pub async fn update_mobile_telemetry(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
        status: MobileLiveStatus,
    ) -> GridResult<bool> {
        let mut inner = self.inner.write().await;
        let had_reported_net = inner
            .network_types
            .get(worker_id)
            .and_then(|n| n.as_ref())
            .is_some();
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or(GridError::WorkerNotFound(*worker_id))?;
        if let Some(expected) = expected_session {
            if entry.session_id != expected {
                return Ok(false);
            }
        }
        let mut status = status;
        status.network_type = status
            .network_type
            .as_deref()
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case("unknown")
                    && !s.eq_ignore_ascii_case("none")
            })
            .map(str::to_string);
        let known_net = status.network_type.clone();
        if status.network_type.is_none() {
            status.network_type = entry
                .mobile_status
                .as_ref()
                .and_then(|prev| prev.network_type.clone());
        }
        let candidate = status.adaptive_keepalive_interval(entry.reported_active_tasks);
        // Never shorten an already-established dead-peer window on a telemetry push: the worker
        // keeps its old heartbeat timer until its next tick (or restarts its timer when the new
        // reading is shorter and sends a Heartbeat within that shorter interval). `record_heartbeat`
        // applies the shortened or `None` window once the worker's next Heartbeat arrives.
        entry.heartbeat_interval = match (entry.heartbeat_interval, candidate) {
            (Some(prev), Some(next))
                if had_reported_net || entry.active_tasks > entry.reported_active_tasks =>
            {
                Some(prev.max(next))
            }
            (Some(prev), None) => Some(prev),
            (_, next) => next,
        };
        let updated = match entry.capabilities.mobile.as_ref() {
            Some(current) => current.with_live_status(status.clone()),
            // The worker registered without mobile data but now reports some (an app feeding
            // platform telemetry): there is no OS/SoC descriptor to keep.
            None => MobileCapabilities {
                os_version: "unknown".into(),
                soc_model: "unknown".into(),
                battery_pct: status.battery_pct,
                is_charging: status.is_charging,
                thermal_throttled: status.thermal_throttled,
            },
        };
        let changed = entry.capabilities.mobile.as_ref() != Some(&updated)
            || entry.mobile_status.as_ref() != Some(&status);
        entry.capabilities.mobile = Some(updated);
        entry.mobile_status = Some(status);
        entry.preserved_thermal_until = None;
        if entry.consecutive_rejections == 0 {
            entry.excluded_until = None;
        }
        inner.network_types.insert(*worker_id, known_net);
        Ok(changed)
    }

    /// Atomically reserves a dispatch slot on `session_id`'s connection and returns its channel
    /// along with the per-session liveness flag.
    ///
    /// Fails with `ConnectionClosed` when the worker has since been disconnected or re-registered
    /// on a newer session, so a task assigned against a stale snapshot is never delivered to (or
    /// accounted against) a different connection than the one it was assigned for.
    pub async fn reserve_dispatch(
        &self,
        worker_id: &Uuid,
        session_id: u64,
    ) -> GridResult<(mpsc::Sender<MasterMessage>, Arc<AtomicBool>)> {
        let mut inner = self.inner.write().await;
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or(GridError::WorkerNotFound(*worker_id))?;
        if entry.session_id != session_id || entry.status == WorkerStatus::Disconnected {
            return Err(GridError::ConnectionClosed);
        }
        entry.active_tasks += 1;
        if entry.status == WorkerStatus::Connected {
            entry.status = WorkerStatus::Busy;
        }
        Ok((entry.sender.clone(), Arc::clone(&entry.session_live)))
    }

    fn release_dispatch_entry(entry: &mut WorkerEntry) {
        entry.active_tasks = entry.active_tasks.saturating_sub(1);
        if let Some(ref status) = entry.mobile_status {
            let active = entry.visible_active_tasks();
            if let Some(candidate) = status.adaptive_keepalive_interval(active) {
                entry.heartbeat_interval = Some(
                    entry
                        .heartbeat_interval
                        .map_or(candidate, |prev| prev.max(candidate)),
                );
            }
        }
        if entry.status == WorkerStatus::Busy && entry.visible_active_tasks() == 0 {
            entry.status = WorkerStatus::Connected;
        }
    }

    /// Gives back the slot [`reserve_dispatch`](Self::reserve_dispatch) took on `session_id`
    /// because the task was not delivered after all. A worker that has re-registered since started
    /// its books from zero, so its counter is left alone.
    pub async fn release_dispatch(&self, worker_id: &Uuid, session_id: u64) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            if entry.session_id == session_id {
                Self::release_dispatch_entry(entry);
            }
        }
    }

    /// Gives back the slot [`reserve_dispatch`](Self::reserve_dispatch) took on `session_id`
    /// only while `entry` still holds the exact same live reservation handle (`session_live`).
    ///
    /// When a worker times out (`reap_stale_sessions_at` zeros `active_tasks` and sets
    /// `session_live = false`) and is later revived on the same `session_id`
    /// (`HeartbeatOutcome::Revived` replaces `entry.session_live` with a new `Arc`), a stale
    /// pre-reap reservation handle is rejected so it cannot decrement post-revive `active_tasks`.
    pub async fn release_dispatch_if_live(
        &self,
        worker_id: &Uuid,
        session_id: u64,
        session_live: &Arc<AtomicBool>,
    ) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            if entry.session_id == session_id
                && entry.status != WorkerStatus::Disconnected
                && Arc::ptr_eq(&entry.session_live, session_live)
                && session_live.load(Ordering::Acquire)
            {
                Self::release_dispatch_entry(entry);
            }
        }
    }

    /// Credits `count` adopted tasks (`WorkerMessage::ResumeSession`) to `session_id`'s active task
    /// count and marks the worker `Busy` if it was `Connected`.
    ///
    /// Returns the live reservation handle (`session_live`) when credited so the caller can bind
    /// the adopted `TaskEntry` records to the exact session handle.
    pub async fn add_adopted_tasks(
        &self,
        worker_id: &Uuid,
        session_id: u64,
        count: usize,
    ) -> Option<Arc<AtomicBool>> {
        if count == 0 {
            return None;
        }
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            if entry.session_id == session_id && entry.status != WorkerStatus::Disconnected {
                entry.active_tasks = entry.active_tasks.saturating_add(count);
                if entry.status == WorkerStatus::Connected {
                    entry.status = WorkerStatus::Busy;
                }
                return Some(Arc::clone(&entry.session_live));
            }
        }
        None
    }

    /// Returns `session_id`'s current `session_live` handle without modifying `active_tasks`.
    ///
    /// Returns `Some` whenever the worker still tracks `session_id` (even if currently
    /// `Disconnected`, in which case the returned `AtomicBool` is already `false`) so callers can
    /// bind an uninitialized `assigned_session_live` field rather than leaving it `None`.
    pub async fn session_live_handle(
        &self,
        worker_id: &Uuid,
        session_id: u64,
    ) -> Option<Arc<AtomicBool>> {
        let inner = self.inner.read().await;
        inner
            .workers
            .get(worker_id)
            .filter(|entry| entry.session_id == session_id)
            .map(|entry| Arc::clone(&entry.session_live))
    }

    /// Records that `worker_id` handed a task back without running it (battery, capability or
    /// sandbox rejection) and excludes it from scheduling for an exponentially growing cooldown.
    ///
    /// Without this an instantly-rejecting worker looks permanently idle and wins every
    /// least-loaded placement, silently failing a large share of the cluster's work.
    /// Returns the cooldown applied, or `None` if the worker is unknown or the session is stale.
    pub async fn record_rejection(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
    ) -> Option<Duration> {
        let mut inner = self.inner.write().await;
        let entry = inner.workers.get_mut(worker_id)?;
        if let Some(expected) = expected_session {
            if entry.session_id != expected {
                return None;
            }
        }
        entry.consecutive_rejections = entry.consecutive_rejections.saturating_add(1);
        let doublings = (entry.consecutive_rejections - 1).min(16);
        let cooldown = REJECTION_COOLDOWN_BASE
            .saturating_mul(1u32 << doublings)
            .min(REJECTION_COOLDOWN_MAX);
        entry.excluded_until = Some(Instant::now() + cooldown);
        tracing::warn!(
            worker_id = %worker_id,
            consecutive = entry.consecutive_rejections,
            cooldown_secs = cooldown.as_secs(),
            "Worker rejected a task; excluding it from scheduling for a cooldown"
        );
        Some(cooldown)
    }

    /// Clears the rejection streak of a worker that ran a task (successfully or not).
    pub async fn clear_rejections(&self, worker_id: &Uuid) {
        // Called for every finished task; take the write lock only when there is a streak to clear.
        let has_streak = {
            let inner = self.inner.read().await;
            inner
                .workers
                .get(worker_id)
                .is_some_and(|e| e.consecutive_rejections > 0 || e.excluded_until.is_some())
        };
        if !has_streak {
            return;
        }
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            entry.consecutive_rejections = 0;
            entry.excluded_until = None;
        }
    }

    /// Remaining scheduling exclusion of a worker, if it is cooling down after rejections.
    pub async fn exclusion_remaining(&self, worker_id: &Uuid) -> Option<Duration> {
        let inner = self.inner.read().await;
        let entry = inner.workers.get(worker_id)?;
        let until = entry.excluded_until?;
        until.checked_duration_since(Instant::now())
    }

    fn advance_pause_holdback(
        now: Instant,
        consecutive: &mut u32,
        until: &mut Option<Instant>,
    ) -> (Duration, bool) {
        if let Some(remaining) = until.and_then(|u| u.checked_duration_since(now)) {
            if !remaining.is_zero() {
                return (remaining, false);
            }
        }
        *consecutive = consecutive.saturating_add(1);
        let doublings = (*consecutive - 1).min(16);
        let hold = PAUSE_HOLDBACK_BASE
            .saturating_mul(1u32 << doublings)
            .min(PAUSE_HOLDBACK_MAX);
        *until = Some(now + hold);
        (hold, true)
    }

    /// Holds a paused worker back from all scheduling for an exponentially backing-off window
    /// (`60 s` doubling to `10 min`, `design 0113` D3) and surfaces `state:paused`.
    ///
    /// Simultaneous hand-backs within an already active hold-back window do not double again;
    /// each lapsed pause window increments once.
    pub async fn record_pause_holdback(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
    ) -> Option<Duration> {
        let now = Instant::now();
        let mut inner = self.inner.write().await;
        let entry = inner.workers.get_mut(worker_id)?;
        if let Some(expected) = expected_session {
            if entry.session_id != expected {
                return None;
            }
        }
        let (hold, advanced) = Self::advance_pause_holdback(
            now,
            &mut entry.consecutive_pause_rejections,
            &mut entry.paused_until,
        );
        if advanced {
            tracing::info!(
                worker_id = %worker_id,
                consecutive = entry.consecutive_pause_rejections,
                hold_secs = hold.as_secs(),
                "Worker reported paused; holding back from scheduling (state:paused)"
            );
        }
        Some(hold)
    }

    /// Marks or refreshes a connected session's pause hold-back (`60 s`, `state:paused`) in
    /// response to a proactive pause/limit-hold announcement (`BUG-44`) without escalating the
    /// consecutive-refusal backoff counter beyond `1`.
    pub async fn refresh_pause_holdback(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
    ) -> Option<Duration> {
        let now = Instant::now();
        let mut inner = self.inner.write().await;
        let entry = inner.workers.get_mut(worker_id)?;
        if let Some(expected) = expected_session {
            if entry.session_id != expected {
                return None;
            }
        }
        let was_paused = entry.paused_until.is_some_and(|u| u > now);
        entry.consecutive_pause_rejections = entry.consecutive_pause_rejections.max(1);
        let new_until = now + PAUSE_HOLDBACK_BASE;
        entry.paused_until = Some(entry.paused_until.map_or(new_until, |u| u.max(new_until)));
        if was_paused {
            tracing::debug!(
                worker_id = %worker_id,
                hold_secs = PAUSE_HOLDBACK_BASE.as_secs(),
                "Worker refreshed active pause hold-back window (state:paused)"
            );
        } else {
            tracing::info!(
                worker_id = %worker_id,
                hold_secs = PAUSE_HOLDBACK_BASE.as_secs(),
                "Worker announced local pause or limit hold; holding back from scheduling (state:paused)"
            );
        }
        Some(PAUSE_HOLDBACK_BASE)
    }

    /// Holds a worker back from GPU task scheduling (`60 s` doubling to `10 min`) while
    /// keeping CPU tasks eligible (`design 0113` D3).
    pub async fn record_gpu_pause_holdback(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
    ) -> Option<Duration> {
        let now = Instant::now();
        let mut inner = self.inner.write().await;
        let entry = inner.workers.get_mut(worker_id)?;
        if let Some(expected) = expected_session {
            if entry.session_id != expected {
                return None;
            }
        }
        let (hold, advanced) = Self::advance_pause_holdback(
            now,
            &mut entry.consecutive_gpu_pause_rejections,
            &mut entry.gpu_paused_until,
        );
        if advanced {
            tracing::info!(
                worker_id = %worker_id,
                consecutive = entry.consecutive_gpu_pause_rejections,
                hold_secs = hold.as_secs(),
                "Worker reported no gpu tasks; holding back GPU assignments while keeping CPU work"
            );
        }
        Some(hold)
    }

    /// Clears contributor-pause hold-backs when the worker completes or executes a task cleanly.
    /// Completing a CPU task clears `paused_until`; `gpu_paused_until` is cleared only when a GPU
    /// task completes (or on session re-registration).
    pub async fn clear_pause_holdback(&self, worker_id: &Uuid, is_gpu_task: bool) {
        let has_holdback = {
            let inner = self.inner.read().await;
            inner.workers.get(worker_id).is_some_and(|e| {
                e.consecutive_pause_rejections > 0
                    || e.paused_until.is_some()
                    || (is_gpu_task
                        && (e.consecutive_gpu_pause_rejections > 0 || e.gpu_paused_until.is_some()))
            })
        };
        if !has_holdback {
            return;
        }
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            entry.consecutive_pause_rejections = 0;
            entry.paused_until = None;
            if is_gpu_task {
                entry.consecutive_gpu_pause_rejections = 0;
                entry.gpu_paused_until = None;
            }
        }
    }

    /// Remaining full-worker pause hold-back duration, if any.
    pub async fn pause_holdback_remaining(&self, worker_id: &Uuid) -> Option<Duration> {
        let inner = self.inner.read().await;
        let entry = inner.workers.get(worker_id)?;
        let until = entry.paused_until?;
        until.checked_duration_since(Instant::now())
    }

    /// Remaining GPU-only pause hold-back duration, if any.
    pub async fn gpu_pause_holdback_remaining(&self, worker_id: &Uuid) -> Option<Duration> {
        let inner = self.inner.read().await;
        let entry = inner.workers.get(worker_id)?;
        let until = entry.gpu_paused_until?;
        until.checked_duration_since(Instant::now())
    }

    /// Atomically increments the active task count for a worker and updates status to Busy.
    pub async fn increment_active_tasks(&self, worker_id: &Uuid) -> GridResult<usize> {
        let mut inner = self.inner.write().await;
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or(GridError::WorkerNotFound(*worker_id))?;
        entry.active_tasks += 1;
        if entry.status == WorkerStatus::Connected {
            entry.status = WorkerStatus::Busy;
        }
        Ok(entry.active_tasks)
    }

    /// Atomically decrements the active task count for a worker and updates status to Connected if 0.
    pub async fn decrement_active_tasks(&self, worker_id: &Uuid) -> GridResult<usize> {
        let mut inner = self.inner.write().await;
        let entry = inner
            .workers
            .get_mut(worker_id)
            .ok_or(GridError::WorkerNotFound(*worker_id))?;
        entry.active_tasks = entry.active_tasks.saturating_sub(1);
        if let Some(ref status) = entry.mobile_status {
            let active = entry.visible_active_tasks();
            if let Some(candidate) = status.adaptive_keepalive_interval(active) {
                entry.heartbeat_interval = Some(
                    entry
                        .heartbeat_interval
                        .map_or(candidate, |prev| prev.max(candidate)),
                );
            }
        }
        if entry.status == WorkerStatus::Busy && entry.visible_active_tasks() == 0 {
            entry.status = WorkerStatus::Connected;
        }
        Ok(entry.active_tasks)
    }

    /// Returns the last mobile `network_type` reported by `worker_id`, if any.
    pub async fn worker_network_type(&self, worker_id: &Uuid) -> Option<String> {
        let inner = self.inner.read().await;
        inner
            .network_types
            .get(worker_id)
            .and_then(|n| n.as_ref())
            .cloned()
    }

    #[cfg(test)]
    pub(crate) async fn last_heartbeat_instant(&self, worker_id: &Uuid) -> Option<Instant> {
        let inner = self.inner.read().await;
        inner
            .workers
            .get(worker_id)
            .map(|entry| entry.last_heartbeat_instant)
    }

    #[cfg(test)]
    pub(crate) async fn expire_preserved_thermal(&self, worker_id: &Uuid) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            entry.preserved_thermal_until = Some(Instant::now());
        }
    }

    #[cfg(test)]
    pub(crate) async fn expire_initial_telemetry_hold(&self, worker_id: &Uuid) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            entry.excluded_until = None;
        }
    }

    /// Retrieves a single worker's metadata snapshot.
    pub async fn get_worker(&self, worker_id: Uuid) -> Option<WorkerInfo> {
        let inner = self.inner.read().await;
        inner.workers.get(&worker_id).map(|e| e.to_info())
    }

    /// Returns snapshots of all registered workers regardless of operational status.
    ///
    /// When a [`crate::speed::SpeedBook`] is attached, connected workers with shared-key samples
    /// receive a computed `speed:<factor>` tag (`0060` D4).
    pub async fn list_all_workers(&self) -> Vec<WorkerInfo> {
        let (mut workers, active_ids) = {
            let inner = self.inner.read().await;
            let mut workers = Vec::with_capacity(inner.workers.len());
            let mut active_ids = HashSet::with_capacity(inner.workers.len());
            for e in inner.workers.values() {
                if e.status != WorkerStatus::Disconnected {
                    active_ids.insert(e.worker_id);
                }
                workers.push(e.to_info());
            }
            (workers, active_ids)
        };
        if active_ids.len() >= 2 {
            if let Some(sb) = self.speed_book() {
                let book = sb.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if !book.is_empty() {
                    let factors = book.relative_speed_factors(&active_ids);
                    for w in &mut workers {
                        if let Some(&factor) = factors.get(&w.worker_id) {
                            if !w.capabilities.tags.iter().any(|t| {
                                t.starts_with(rusty_grid_core::placement::SPEED_TAG_PREFIX)
                            }) {
                                w.capabilities.tags.push(format!(
                                    "{}{}",
                                    rusty_grid_core::placement::SPEED_TAG_PREFIX,
                                    crate::speed::format_speed_factor(factor)
                                ));
                            }
                        }
                    }
                }
            }
        }
        workers
    }

    /// Alias for `list_all_workers`.
    pub async fn list_workers(&self) -> Vec<WorkerInfo> {
        self.list_all_workers().await
    }

    /// Returns active (Connected or Busy) workers.
    pub async fn list_active_workers(&self) -> Vec<WorkerInfo> {
        let inner = self.inner.read().await;
        inner
            .workers
            .values()
            .filter(|e| e.status != WorkerStatus::Disconnected)
            .map(|e| e.to_info())
            .collect()
    }

    /// Returns the workers the scheduler may place tasks on: active (Connected or Busy) and not
    /// cooling down after rejecting tasks (see [`record_rejection`](Self::record_rejection)).
    pub async fn list_schedulable_workers(&self) -> Vec<WorkerInfo> {
        let inner = self.inner.read().await;
        let now = Instant::now();
        inner
            .workers
            .values()
            .filter(|e| e.status != WorkerStatus::Disconnected)
            .filter(|e| !matches!(e.excluded_until, Some(until) if until > now))
            .filter(|e| !matches!(e.paused_until, Some(until) if until > now))
            .map(|e| e.to_info())
            .collect()
    }

    /// Returns `(schedulable_workers, registered_workers, registration_epoch)` under a single read
    /// lock so a scheduling pass sees a consistent snapshot of currently schedulable workers and
    /// all registered workers (including `Disconnected` and cooling-down ones).
    pub async fn scheduler_snapshot(&self) -> (Vec<WorkerInfo>, Vec<WorkerInfo>, u64) {
        let inner = self.inner.read().await;
        let now = Instant::now();
        let mut schedulable = Vec::with_capacity(inner.workers.len());
        let mut registered = Vec::with_capacity(inner.workers.len());
        for e in inner.workers.values() {
            let info = e.to_info();
            if e.status != WorkerStatus::Disconnected
                && !matches!(e.excluded_until, Some(until) if until > now)
                && !matches!(e.paused_until, Some(until) if until > now)
            {
                schedulable.push(info.clone());
            }
            registered.push(info);
        }
        (schedulable, registered, inner.registration_epoch)
    }

    /// Returns available (Connected and idle) workers ready for task assignment.
    pub async fn list_available_workers(&self) -> Vec<WorkerInfo> {
        let inner = self.inner.read().await;
        inner
            .workers
            .values()
            .filter(|e| e.status == WorkerStatus::Connected)
            .map(|e| e.to_info())
            .collect()
    }

    /// Returns active workers possessing GPU compute capabilities (physical or simulated).
    pub async fn list_gpu_workers(&self) -> Vec<WorkerInfo> {
        let inner = self.inner.read().await;
        inner
            .workers
            .values()
            .filter(|e| e.status != WorkerStatus::Disconnected && e.capabilities.can_execute_gpu())
            .map(|e| e.to_info())
            .collect()
    }

    /// Returns active workers that do NOT have GPU capabilities (CPU-only).
    pub async fn list_non_gpu_workers(&self) -> Vec<WorkerInfo> {
        let inner = self.inner.read().await;
        inner
            .workers
            .values()
            .filter(|e| e.status != WorkerStatus::Disconnected && !e.capabilities.can_execute_gpu())
            .map(|e| e.to_info())
            .collect()
    }

    /// Finds active workers satisfying the specific requirements of a task.
    pub async fn find_eligible_workers(&self, requirements: &TaskRequirements) -> Vec<WorkerInfo> {
        let inner = self.inner.read().await;
        inner
            .workers
            .values()
            .filter(|e| {
                e.status != WorkerStatus::Disconnected && e.capabilities.satisfies(requirements)
            })
            .map(|e| e.to_info())
            .collect()
    }

    /// Sends a MasterMessage to a specific worker without holding the registry lock during transmission.
    pub async fn send_to_worker(&self, worker_id: &Uuid, msg: MasterMessage) -> GridResult<()> {
        let sender = {
            let inner = self.inner.read().await;
            let entry = inner
                .workers
                .get(worker_id)
                .ok_or(GridError::WorkerNotFound(*worker_id))?;
            if entry.status == WorkerStatus::Disconnected {
                return Err(GridError::ConnectionClosed);
            }
            entry.sender.clone()
        };

        sender
            .send(msg)
            .await
            .map_err(|_| GridError::ConnectionClosed)?;
        Ok(())
    }

    /// Sends a MasterMessage to `(worker_id, expected_session)` if connected on that session.
    pub async fn send_to_worker_session(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
        msg: MasterMessage,
    ) -> GridResult<()> {
        let sender = {
            let inner = self.inner.read().await;
            let entry = inner
                .workers
                .get(worker_id)
                .ok_or(GridError::WorkerNotFound(*worker_id))?;
            if entry.status == WorkerStatus::Disconnected
                || expected_session.is_some_and(|s| entry.session_id != s)
            {
                return Err(GridError::ConnectionClosed);
            }
            entry.sender.clone()
        };

        sender
            .send(msg)
            .await
            .map_err(|_| GridError::ConnectionClosed)?;
        Ok(())
    }

    /// Attaches a session's dedicated control-lane sender (`ctrl_reply_tx`) so urgent directives
    /// (`PrepareTakeover`, etc.) bypass full task/blob queues on both TCP and QUIC.
    pub async fn set_control_sender(
        &self,
        worker_id: &Uuid,
        session_id: u64,
        control_sender: mpsc::Sender<MasterMessage>,
    ) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.workers.get_mut(worker_id) {
            if entry.session_id == session_id && entry.status != WorkerStatus::Disconnected {
                entry.control_sender = Some(control_sender);
            }
        }
    }

    /// Returns the enrolled OXS-AUTH v3 member ID owning `worker_id`, or `None` for v2/open workers.
    pub async fn get_worker_owner_member_id(&self, worker_id: &Uuid) -> Option<String> {
        let inner = self.inner.read().await;
        inner
            .owner_member_ids
            .get(worker_id)
            .and_then(|opt| opt.clone())
    }

    /// Records whether `(worker_id, session_id)` is connected over P2P (iroh QUIC) rather than a
    /// direct TCP socket.
    pub async fn set_p2p_session(&self, worker_id: &Uuid, session_id: u64, is_p2p: bool) {
        let mut inner = self.inner.write().await;
        if inner
            .workers
            .get(worker_id)
            .is_some_and(|e| e.session_id == session_id && e.status != WorkerStatus::Disconnected)
        {
            if is_p2p {
                inner.p2p_sessions.insert(*worker_id, session_id);
            } else {
                inner.p2p_sessions.remove(worker_id);
            }
        }
    }

    /// Returns `true` when `worker_id`'s live session is connected over P2P (no direct TCP peer
    /// address).
    pub async fn is_worker_p2p(&self, worker_id: &Uuid) -> bool {
        let inner = self.inner.read().await;
        inner.workers.get(worker_id).is_some_and(|e| {
            e.status != WorkerStatus::Disconnected
                && inner.p2p_sessions.get(worker_id) == Some(&e.session_id)
        })
    }

    /// Sends a control-lane `MasterMessage` to `(worker_id, expected_session)`, using its dedicated
    /// `control_sender` when registered (falling back to `sender` in unit tests).
    pub async fn send_control_to_worker_session(
        &self,
        worker_id: &Uuid,
        expected_session: Option<u64>,
        msg: MasterMessage,
    ) -> GridResult<()> {
        let sender = {
            let inner = self.inner.read().await;
            let entry = inner
                .workers
                .get(worker_id)
                .ok_or(GridError::WorkerNotFound(*worker_id))?;
            if entry.status == WorkerStatus::Disconnected
                || expected_session.is_some_and(|s| entry.session_id != s)
            {
                return Err(GridError::ConnectionClosed);
            }
            entry
                .control_sender
                .clone()
                .unwrap_or_else(|| entry.sender.clone())
        };

        sender
            .send(msg)
            .await
            .map_err(|_| GridError::ConnectionClosed)?;
        Ok(())
    }

    /// Sends a `MasterMessage::CancelTask` carrying [`master_features::format_result_ack_reason`]
    /// to `(worker_id, session_id)` if the session is still connected and negotiated
    /// [`ProtocolCapabilities::SESSION_RESUME`].
    pub async fn send_result_ack(
        &self,
        worker_id: &Uuid,
        session_id: Option<u64>,
        task_id: rusty_grid_core::task::TaskId,
        ack_token: u64,
    ) {
        let sender = {
            let inner = self.inner.read().await;
            let Some(entry) = inner.workers.get(worker_id) else {
                return;
            };
            if entry.status == WorkerStatus::Disconnected
                || !entry
                    .features
                    .contains(ProtocolCapabilities::SESSION_RESUME)
                || session_id.is_some_and(|s| entry.session_id != s)
            {
                return;
            }
            entry.sender.clone()
        };
        let _ = sender
            .send(MasterMessage::CancelTask {
                task_id,
                reason: Some(
                    rusty_grid_core::protocol::master_features::format_result_ack_reason(ack_token),
                ),
            })
            .await;
    }

    /// Broadcasts a MasterMessage to all active workers. Returns the count of successful transmissions.
    pub async fn broadcast(&self, msg: MasterMessage) -> GridResult<usize> {
        let senders: Vec<(Uuid, mpsc::Sender<MasterMessage>)> = {
            let inner = self.inner.read().await;
            inner
                .workers
                .iter()
                .filter(|(_, e)| e.status != WorkerStatus::Disconnected)
                .map(|(id, e)| (*id, e.sender.clone()))
                .collect()
        };

        let mut sent_count = 0;
        for (worker_id, sender) in senders {
            if sender.send(msg.clone()).await.is_ok() {
                sent_count += 1;
            } else {
                let _ = self.unregister(&worker_id, None).await;
            }
        }
        Ok(sent_count)
    }

    /// Scans active workers and transitions any exceeding `timeout` to Disconnected.
    ///
    /// Implements a two-phase check (read lock candidate search followed by write lock double-check)
    /// to avoid unnecessary lock contention.
    /// Returns the list of newly reaped worker UUIDs.
    pub async fn reap_stale_workers(&self, timeout: Duration) -> Vec<Uuid> {
        self.reap_stale_sessions(timeout)
            .await
            .into_iter()
            .map(|(worker_id, _)| worker_id)
            .collect()
    }

    /// Like [`reap_stale_workers`](Self::reap_stale_workers), but also returns the reaped session
    /// of each worker so the caller can fail over exactly that session's tasks. A worker that
    /// re-registers between the reap and the failover sweep keeps the tasks of its new session.
    ///
    /// A worker counts as alive while it heartbeats *or* its connection delivers any bytes (see
    /// [`RxClock`]); a connection that goes completely silent is reaped after `timeout` as before.
    pub async fn reap_stale_sessions(&self, timeout: Duration) -> Vec<(Uuid, u64)> {
        self.reap_stale_sessions_at(Instant::now(), timeout).await
    }

    /// Like [`reap_stale_sessions`](Self::reap_stale_sessions), evaluated at `now`.
    pub async fn reap_stale_sessions_at(
        &self,
        now: Instant,
        timeout: Duration,
    ) -> Vec<(Uuid, u64)> {
        // Phase 1: Read lock candidate identification
        let candidates: Vec<Uuid> = {
            let inner = self.inner.read().await;
            inner
                .workers
                .values()
                .filter(|entry| {
                    entry.status != WorkerStatus::Disconnected && entry.is_silent(now, timeout)
                })
                .map(|entry| entry.worker_id)
                .collect()
        };

        if candidates.is_empty() {
            return Vec::new();
        }

        // Phase 2: Targeted write lock mutation
        let mut reaped = Vec::with_capacity(candidates.len());
        let mut inner = self.inner.write().await;
        let now = now.max(Instant::now());

        for id in candidates {
            if let Some(entry) = inner.workers.get_mut(&id) {
                // Double check to prevent race condition with concurrent heartbeat or inbound bytes
                if entry.status != WorkerStatus::Disconnected && entry.is_silent(now, timeout) {
                    let elapsed = now.saturating_duration_since(entry.last_heartbeat_instant);
                    entry.status = WorkerStatus::Disconnected;
                    entry.session_live.store(false, Ordering::Release);
                    entry.active_tasks = 0;
                    entry.reported_active_tasks = 0;
                    if let Some(abort) = entry.abort_handle.take() {
                        abort_unless_current(abort);
                    }
                    tracing::warn!(
                        worker_id = %id,
                        worker_name = %entry.capabilities.name,
                        last_seen_secs = elapsed.as_secs(),
                        timeout_secs = timeout.as_secs(),
                        "Worker heartbeat timed out; transitioned to Disconnected"
                    );
                    reaped.push((id, entry.session_id));
                }
            }
        }

        reaped
    }

    /// Alias for `reap_stale_workers`.
    pub async fn reap_timed_out_workers(&self, timeout: Duration) -> Vec<Uuid> {
        self.reap_stale_workers(timeout).await
    }

    /// Returns cluster counts: `(total_registered, active_connected_or_busy, active_gpu)`.
    pub async fn counts(&self) -> (usize, usize, usize) {
        let inner = self.inner.read().await;
        let total = inner.workers.len();
        let active = inner
            .workers
            .values()
            .filter(|e| e.status != WorkerStatus::Disconnected)
            .count();
        let gpu = inner
            .workers
            .values()
            .filter(|e| e.status != WorkerStatus::Disconnected && e.capabilities.can_execute_gpu())
            .count();
        (total, active, gpu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_registry_registration_and_status() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let worker_id = Uuid::new_v4();
        let caps = WorkerCapabilities::new("worker-1", 4, 8192, false, false, None);
        let addr = "127.0.0.1:9001".parse().unwrap();

        let session_1 = registry
            .register(worker_id, caps.clone(), addr, tx.clone(), None)
            .await
            .unwrap();
        assert_eq!(session_1, 1);

        let info = registry.get_worker(worker_id).await.unwrap();
        assert_eq!(info.status, WorkerStatus::Connected);
        assert_eq!(info.capabilities.cpu_cores, 4);
        assert_eq!(info.active_tasks, 0);

        // Heartbeat with active tasks transitions to Busy
        registry
            .record_heartbeat(&worker_id, 2, 1000, 45.0, 4096, Some(session_1))
            .await
            .unwrap();
        let info = registry.get_worker(worker_id).await.unwrap();
        assert_eq!(info.status, WorkerStatus::Busy);
        assert_eq!(info.active_tasks, 2);
        assert_eq!(info.cpu_usage_pct, 45.0);
        assert_eq!(info.ram_available_mb, 4096);

        // Heartbeat back to 0 tasks transitions to Connected
        registry
            .record_heartbeat(&worker_id, 0, 1003, 5.0, 7000, Some(session_1))
            .await
            .unwrap();
        let info = registry.get_worker(worker_id).await.unwrap();
        assert_eq!(info.status, WorkerStatus::Connected);
        assert_eq!(info.cpu_usage_pct, 5.0);
        assert_eq!(info.ram_available_mb, 7000);
    }

    #[tokio::test]
    async fn test_registry_session_isolation_on_reconnect() {
        let registry = WorkerRegistry::new();
        let (tx1, _rx1) = mpsc::channel(16);
        let (tx2, _rx2) = mpsc::channel(16);
        let worker_id = Uuid::new_v4();
        let caps = WorkerCapabilities::new("worker-1", 4, 8192, false, false, None);
        let addr = "127.0.0.1:9001".parse().unwrap();

        let session_1 = registry
            .register(worker_id, caps.clone(), addr, tx1, None)
            .await
            .unwrap();

        // Worker reconnects with session 2
        let session_2 = registry
            .register(worker_id, caps.clone(), addr, tx2, None)
            .await
            .unwrap();
        assert!(session_2 > session_1);

        // Stale unregister from session 1 should be ignored
        let unreg_stale = registry
            .unregister(&worker_id, Some(session_1))
            .await
            .unwrap();
        assert!(!unreg_stale);
        assert_eq!(
            registry.get_worker(worker_id).await.unwrap().status,
            WorkerStatus::Connected
        );

        // Unregister with session 2 should succeed
        let unreg_valid = registry
            .unregister(&worker_id, Some(session_2))
            .await
            .unwrap();
        assert!(unreg_valid);
        assert_eq!(
            registry.get_worker(worker_id).await.unwrap().status,
            WorkerStatus::Disconnected
        );
    }

    #[tokio::test]
    async fn test_registry_gpu_capability_filtering() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);

        let cpu_id = Uuid::new_v4();
        let cpu_caps = WorkerCapabilities::new("cpu-worker", 4, 4096, false, false, None);
        registry
            .register(
                cpu_id,
                cpu_caps,
                "127.0.0.1:9001".parse().unwrap(),
                tx.clone(),
                None,
            )
            .await
            .unwrap();

        let gpu_id = Uuid::new_v4();
        let gpu_caps = WorkerCapabilities::new(
            "gpu-worker",
            8,
            16384,
            true,
            true,
            Some("Simulated GPU".into()),
        );
        registry
            .register(
                gpu_id,
                gpu_caps,
                "127.0.0.1:9002".parse().unwrap(),
                tx.clone(),
                None,
            )
            .await
            .unwrap();

        let gpu_workers = registry.list_gpu_workers().await;
        assert_eq!(gpu_workers.len(), 1);
        assert_eq!(gpu_workers[0].worker_id, gpu_id);

        let non_gpu = registry.list_non_gpu_workers().await;
        assert_eq!(non_gpu.len(), 1);
        assert_eq!(non_gpu[0].worker_id, cpu_id);

        let (total, active, gpu_count) = registry.counts().await;
        assert_eq!(total, 2);
        assert_eq!(active, 2);
        assert_eq!(gpu_count, 1);
    }

    #[tokio::test]
    async fn test_unregister_idempotency_and_active_tasks_reset() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let worker_id = Uuid::new_v4();
        let caps = WorkerCapabilities::new("w-test", 4, 8192, false, false, None);

        let session_id = registry
            .register(worker_id, caps, "127.0.0.1:9099".parse().unwrap(), tx, None)
            .await
            .unwrap();

        // Increment active tasks
        registry.increment_active_tasks(&worker_id).await.unwrap();
        registry.increment_active_tasks(&worker_id).await.unwrap();
        let entry = registry.get_worker(worker_id).await.unwrap();
        assert_eq!(entry.active_tasks, 2);
        assert_eq!(entry.status, WorkerStatus::Busy);

        // First unregister: returns Ok(true), status becomes Disconnected, active_tasks reset to 0
        let unreg1 = registry
            .unregister(&worker_id, Some(session_id))
            .await
            .unwrap();
        assert!(unreg1, "First unregister must succeed");

        let entry_disconnected = registry.get_worker(worker_id).await.unwrap();
        assert_eq!(entry_disconnected.status, WorkerStatus::Disconnected);
        assert_eq!(
            entry_disconnected.active_tasks, 0,
            "active_tasks must be reset to 0 on disconnect"
        );

        // Second unregister: returns Ok(false) due to idempotency
        let unreg2 = registry
            .unregister(&worker_id, Some(session_id))
            .await
            .unwrap();
        assert!(!unreg2, "Second unregister must return false (idempotent)");
    }

    #[tokio::test]
    async fn test_remove_worker_and_prune_stale_workers() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let worker_1 = Uuid::new_v4();
        let worker_2 = Uuid::new_v4();
        let caps = WorkerCapabilities::new("w-prune", 2, 4096, false, false, None);

        registry
            .register(
                worker_1,
                caps.clone(),
                "127.0.0.1:9101".parse().unwrap(),
                tx.clone(),
                None,
            )
            .await
            .unwrap();
        registry
            .register(worker_2, caps, "127.0.0.1:9102".parse().unwrap(), tx, None)
            .await
            .unwrap();

        // Remove worker 1 explicitly
        let removed = registry.remove_worker(&worker_1).await;
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().worker_id, worker_1);
        assert!(registry.get_worker(worker_1).await.is_none());

        // Disconnect worker 2
        registry.mark_disconnected(&worker_2).await.unwrap();

        // Prune with large timeout should not remove worker 2 yet
        let pruned = registry.prune_stale_workers(Duration::from_secs(60)).await;
        assert_eq!(pruned, 0);
        assert!(registry.get_worker(worker_2).await.is_some());

        // Prune with 0 timeout removes disconnected worker 2
        let pruned = registry.prune_stale_workers(Duration::from_millis(0)).await;
        assert_eq!(pruned, 1);
        assert!(registry.get_worker(worker_2).await.is_none());
    }

    fn caps(name: &str) -> WorkerCapabilities {
        WorkerCapabilities::new(name, 4, 8192, false, false, None)
    }

    #[tokio::test]
    async fn test_register_session_reports_a_live_session_it_supersedes() {
        let registry = WorkerRegistry::new();
        let (tx1, _rx1) = mpsc::channel(4);
        let (tx2, _rx2) = mpsc::channel(4);
        let (tx3, _rx3) = mpsc::channel(4);
        let id = Uuid::new_v4();
        let addr: SocketAddr = "127.0.0.1:9001".parse().unwrap();

        let first = registry
            .register_session(
                id,
                caps("w"),
                ProtocolCapabilities::empty(),
                addr,
                tx1,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            first.superseded_session, None,
            "a brand new worker supersedes nothing"
        );

        // Re-registering while the previous session is still live supersedes it.
        registry.increment_active_tasks(&id).await.unwrap();
        let second = registry
            .register_session(
                id,
                caps("w"),
                ProtocolCapabilities::empty(),
                addr,
                tx2,
                None,
            )
            .await
            .unwrap();
        assert_eq!(second.superseded_session, Some(first.session_id));
        assert_eq!(
            registry.get_worker(id).await.unwrap().active_tasks,
            0,
            "the new session starts with an empty task count"
        );

        // Re-registering over an already-disconnected entry supersedes nothing: whoever
        // disconnected it already owns the failover.
        registry
            .unregister(&id, Some(second.session_id))
            .await
            .unwrap();
        let third = registry
            .register_session(
                id,
                caps("w"),
                ProtocolCapabilities::empty(),
                addr,
                tx3,
                None,
            )
            .await
            .unwrap();
        assert_eq!(third.superseded_session, None);
    }

    /// Registers the abort handle of a freshly spawned task running `body` with the registry.
    async fn spawn_registered<F, Fut>(
        registry: &WorkerRegistry,
        id: Uuid,
        body: F,
    ) -> (u64, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(WorkerRegistry, Uuid, u64) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<AbortHandle>();
        let (session_tx, session_rx) = tokio::sync::oneshot::channel::<u64>();
        let reg = registry.clone();
        let handle = tokio::spawn(async move {
            let session = session_rx.await.unwrap();
            let _own_abort = abort_rx.await.unwrap();
            body(reg, id, session).await;
        });
        let (tx, _rx) = mpsc::channel(4);
        let session = registry
            .register(
                id,
                caps("conn"),
                "127.0.0.1:9002".parse().unwrap(),
                tx,
                Some(handle.abort_handle()),
            )
            .await
            .unwrap();
        session_tx.send(session).unwrap();
        abort_tx.send(handle.abort_handle()).unwrap();
        (session, handle)
    }

    #[tokio::test]
    async fn test_unregister_from_the_connection_task_itself_does_not_cancel_its_cleanup() {
        // The failover sweep runs in the connection task right after unregister(); the abort handle
        // stored in the registry belongs to that very task, so aborting it would cancel the sweep
        // at its first await that returns Pending.
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let (_session, handle) =
            spawn_registered(&registry, id, move |reg, id, session| async move {
                assert!(reg.unregister(&id, Some(session)).await.unwrap());
                tokio::task::yield_now().await; // the first contended await of a real sweep
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _ = done_tx.send(());
            })
            .await;
        tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .expect("cleanup finished")
            .expect("the connection task was aborted by its own unregister()");
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_unregister_from_another_task_still_aborts_the_connection() {
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (_session, handle) = spawn_registered(&registry, id, |_, _, _| async move {
            std::future::pending::<()>().await;
        })
        .await;
        registry.unregister(&id, None).await.unwrap();
        let joined = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("aborted task finishes");
        assert!(joined.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn test_reregistration_aborts_the_superseded_connection_task() {
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (_session, handle) = spawn_registered(&registry, id, |_, _, _| async move {
            std::future::pending::<()>().await;
        })
        .await;
        let (tx, _rx) = mpsc::channel(4);
        registry
            .register(id, caps("new"), "127.0.0.1:9003".parse().unwrap(), tx, None)
            .await
            .unwrap();
        let joined = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("aborted task finishes");
        assert!(joined.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn test_inbound_bytes_keep_a_heartbeat_starved_worker_alive() {
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(4);
        let session = registry
            .register(
                id,
                caps("uploader"),
                "127.0.0.1:9004".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();
        let clock = RxClock::new();
        registry.set_rx_clock(&id, session, clock.clone()).await;

        // No heartbeat for longer than the timeout, but bytes keep arriving (a big result upload).
        let timeout = Duration::from_millis(120);
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            clock.touch();
            assert!(
                registry.reap_stale_sessions(timeout).await.is_empty(),
                "a connection that is receiving data must not be reaped"
            );
        }
        assert_eq!(
            registry.get_worker(id).await.unwrap().status,
            WorkerStatus::Connected
        );

        // Once the bytes stop too, it is reaped like any silent worker, reporting the session.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            registry.reap_stale_sessions(timeout).await,
            vec![(id, session)]
        );
    }

    #[tokio::test]
    async fn test_silent_connection_without_rx_clock_is_reaped_as_before() {
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(4);
        registry
            .register(
                id,
                caps("silent"),
                "127.0.0.1:9005".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            registry.reap_stale_workers(Duration::from_millis(40)).await,
            vec![id]
        );
    }

    #[tokio::test]
    async fn test_rx_liveness_is_bounded_by_a_ceiling() {
        // A peer that trickles a byte now and then must not hold its tasks hostage forever.
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(4);
        let session = registry
            .register(
                id,
                caps("trickle"),
                "127.0.0.1:9006".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();
        let clock = RxClock::new();
        registry.set_rx_clock(&id, session, clock.clone()).await;

        let timeout = Duration::from_millis(2);
        let ceiling = timeout * RX_LIVENESS_CEILING_FACTOR;
        tokio::time::sleep(ceiling + Duration::from_millis(30)).await;
        clock.touch(); // fresh bytes, but the heartbeat has been missing for far too long
        assert_eq!(
            registry.reap_stale_sessions(timeout).await,
            vec![(id, session)]
        );
    }

    #[tokio::test]
    async fn test_heartbeat_on_the_live_session_revives_a_reaped_worker() {
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(4);
        let session = registry
            .register(
                id,
                caps("quic"),
                "127.0.0.1:9007".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            registry
                .reap_stale_sessions(Duration::from_millis(10))
                .await,
            vec![(id, session)]
        );
        assert!(registry.list_schedulable_workers().await.is_empty());

        // Heartbeat from a different (older) session, or without session info, revives nothing.
        let stale = registry
            .record_heartbeat_session(&id, 0, 1, 0.0, 100, Some(session + 5))
            .await
            .unwrap();
        assert_eq!(stale, HeartbeatOutcome::StaleSession);
        let anonymous = registry
            .record_heartbeat_session(&id, 0, 1, 0.0, 100, None)
            .await
            .unwrap();
        assert_eq!(anonymous, HeartbeatOutcome::Applied);
        assert_eq!(
            registry.get_worker(id).await.unwrap().status,
            WorkerStatus::Disconnected
        );

        // Heartbeat on the current session: schedulable again, Busy if it reports running tasks.
        let revived = registry
            .record_heartbeat_session(&id, 2, 2, 5.0, 4096, Some(session))
            .await
            .unwrap();
        assert_eq!(revived, HeartbeatOutcome::Revived);
        let info = registry.get_worker(id).await.unwrap();
        assert_eq!(info.status, WorkerStatus::Busy);
        assert_eq!(info.active_tasks, 2);
        assert_eq!(registry.list_schedulable_workers().await.len(), 1);
    }

    #[tokio::test]
    async fn test_rejecting_worker_is_excluded_with_growing_cooldown_until_it_runs_something() {
        let registry = WorkerRegistry::new();
        let (good_tx, _good_rx) = mpsc::channel(4);
        let (bad_tx, _bad_rx) = mpsc::channel(4);
        let good = Uuid::new_v4();
        let bad = Uuid::new_v4();
        registry
            .register(
                good,
                caps("good"),
                "127.0.0.1:9008".parse().unwrap(),
                good_tx,
                None,
            )
            .await
            .unwrap();
        let bad_session = registry
            .register(
                bad,
                caps("bad"),
                "127.0.0.1:9009".parse().unwrap(),
                bad_tx,
                None,
            )
            .await
            .unwrap();
        assert_eq!(registry.list_schedulable_workers().await.len(), 2);

        // A stale session cannot penalise the current one.
        assert!(registry
            .record_rejection(&bad, Some(bad_session + 1))
            .await
            .is_none());

        assert_eq!(
            registry.record_rejection(&bad, Some(bad_session)).await,
            Some(REJECTION_COOLDOWN_BASE)
        );
        assert_eq!(
            registry.record_rejection(&bad, Some(bad_session)).await,
            Some(REJECTION_COOLDOWN_BASE * 2)
        );
        let schedulable: Vec<Uuid> = registry
            .list_schedulable_workers()
            .await
            .into_iter()
            .map(|w| w.worker_id)
            .collect();
        assert_eq!(
            schedulable,
            vec![good],
            "the rejecting worker is out of the rotation"
        );
        assert_eq!(
            registry.list_active_workers().await.len(),
            2,
            "but it stays registered and visible"
        );
        assert!(registry.exclusion_remaining(&bad).await.is_some());

        for _ in 0..10 {
            registry.record_rejection(&bad, None).await;
        }
        assert_eq!(
            registry.record_rejection(&bad, None).await,
            Some(REJECTION_COOLDOWN_MAX),
            "the cooldown is capped"
        );

        // Running a task for real clears the streak.
        registry.clear_rejections(&bad).await;
        assert!(registry.exclusion_remaining(&bad).await.is_none());
        assert_eq!(registry.list_schedulable_workers().await.len(), 2);
    }

    #[tokio::test]
    async fn test_reserve_dispatch_is_bound_to_the_session_it_was_assigned_on() {
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (tx1, _rx1) = mpsc::channel(4);
        let (tx2, mut rx2) = mpsc::channel(4);
        let addr: SocketAddr = "127.0.0.1:9010".parse().unwrap();
        let old = registry
            .register(id, caps("w"), addr, tx1, None)
            .await
            .unwrap();
        let new = registry
            .register(id, caps("w"), addr, tx2, None)
            .await
            .unwrap();

        // An assignment made against the old snapshot must not land on (or count against) the new connection.
        assert!(registry.reserve_dispatch(&id, old).await.is_err());
        assert_eq!(registry.get_worker(id).await.unwrap().active_tasks, 0);

        let (sender, session_live) = registry.reserve_dispatch(&id, new).await.unwrap();
        assert!(session_live.load(Ordering::Acquire));
        assert_eq!(registry.get_worker(id).await.unwrap().active_tasks, 1);
        sender
            .send(MasterMessage::HeartbeatAck { timestamp: 7 })
            .await
            .unwrap();
        assert!(matches!(
            rx2.recv().await,
            Some(MasterMessage::HeartbeatAck { timestamp: 7 })
        ));

        registry.unregister(&id, Some(new)).await.unwrap();
        assert!(!session_live.load(Ordering::Acquire));
        assert!(registry.reserve_dispatch(&id, new).await.is_err());
    }

    #[tokio::test]
    async fn test_heartbeat_never_overwrites_the_masters_own_dispatch_count() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let caps = WorkerCapabilities::new("phone", 10, 8192, false, false, None);
        let session = registry
            .register(id, caps, "127.0.0.1:9020".parse().unwrap(), tx, None)
            .await
            .unwrap();

        // The master hands out 6 tasks; the worker has a lower concurrency limit than its core
        // count, so its heartbeat only counts the 4 it is actually running.
        for _ in 0..6 {
            registry.reserve_dispatch(&id, session).await.unwrap();
        }
        registry
            .record_heartbeat(&id, 4, 1000, 10.0, 4096, Some(session))
            .await
            .unwrap();
        let info = registry.get_worker(id).await.unwrap();
        assert_eq!(
            info.active_tasks, 6,
            "the heartbeat must not shrink the master's own count"
        );
        assert_eq!(info.status, WorkerStatus::Busy);

        // A heartbeat that reports more than the master knows (tasks it lost track of) is shown.
        registry
            .record_heartbeat(&id, 9, 1003, 10.0, 4096, Some(session))
            .await
            .unwrap();
        assert_eq!(registry.get_worker(id).await.unwrap().active_tasks, 9);

        // Results release the master's count one at a time...
        for _ in 0..6 {
            registry.decrement_active_tasks(&id).await.unwrap();
        }
        // ...and an idle report with nothing outstanding on the master's side means idle.
        registry
            .record_heartbeat(&id, 0, 1006, 5.0, 8000, Some(session))
            .await
            .unwrap();
        let info = registry.get_worker(id).await.unwrap();
        assert_eq!(info.active_tasks, 0);
        assert_eq!(info.status, WorkerStatus::Connected);
    }

    fn phone_caps(
        battery_pct: u8,
        is_charging: bool,
        thermal_throttled: bool,
    ) -> WorkerCapabilities {
        WorkerCapabilities::new("phone", 8, 8192, false, false, None).with_mobile(Some(
            MobileCapabilities {
                os_version: "Android 14".into(),
                soc_model: "Snapdragon".into(),
                battery_pct: Some(battery_pct),
                is_charging: Some(is_charging),
                thermal_throttled,
            },
        ))
    }

    #[tokio::test]
    async fn test_live_mobile_telemetry_replaces_the_register_time_snapshot() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let session = registry
            .register(
                id,
                phone_caps(90, true, false),
                "127.0.0.1:9030".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();

        let drained = MobileLiveStatus {
            battery_pct: Some(4),
            is_charging: Some(false),
            thermal_throttled: true,
            ..Default::default()
        };
        assert!(registry
            .update_mobile_telemetry(&id, Some(session), drained.clone())
            .await
            .unwrap());
        let mobile = registry
            .get_worker(id)
            .await
            .unwrap()
            .capabilities
            .mobile
            .unwrap();
        assert_eq!(mobile.battery_pct, Some(4));
        assert_eq!(mobile.is_charging, Some(false));
        assert!(mobile.thermal_throttled);
        // The static descriptors of the registration survive.
        assert_eq!(mobile.os_version, "Android 14");
        assert_eq!(mobile.soc_model, "Snapdragon");

        // Re-sending the same reading reports no change (the caller does not wake the scheduler).
        assert!(!registry
            .update_mobile_telemetry(&id, Some(session), drained)
            .await
            .unwrap());

        // A report from a superseded session is ignored.
        let stale = MobileLiveStatus {
            battery_pct: Some(100),
            is_charging: Some(true),
            thermal_throttled: false,
            ..Default::default()
        };
        assert!(!registry
            .update_mobile_telemetry(&id, Some(session + 1), stale.clone())
            .await
            .unwrap());
        assert_eq!(
            registry
                .get_worker(id)
                .await
                .unwrap()
                .capabilities
                .mobile
                .unwrap()
                .battery_pct,
            Some(4)
        );

        // Unknown worker.
        assert!(registry
            .update_mobile_telemetry(&Uuid::new_v4(), None, stale)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_live_telemetry_creates_mobile_data_for_a_worker_that_registered_without() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let session = registry
            .register(
                id,
                WorkerCapabilities::new("app", 4, 4096, false, false, None),
                "127.0.0.1:9031".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();
        assert!(registry
            .get_worker(id)
            .await
            .unwrap()
            .capabilities
            .mobile
            .is_none());

        let status = MobileLiveStatus {
            battery_pct: Some(50),
            is_charging: None,
            thermal_throttled: false,
            ..Default::default()
        };
        assert!(registry
            .update_mobile_telemetry(&id, Some(session), status)
            .await
            .unwrap());
        let mobile = registry
            .get_worker(id)
            .await
            .unwrap()
            .capabilities
            .mobile
            .unwrap();
        assert_eq!(mobile.battery_pct, Some(50));
        assert_eq!(mobile.is_charging, None);
    }

    /// End to end through the real registry: the scheduler keeps giving heavy work to a phone
    /// until its live telemetry says the battery is nearly flat, then stops, then resumes once it
    /// is charging again. With only the registration snapshot (90%, charging) it never stops.
    #[tokio::test]
    async fn test_scheduler_gates_on_live_battery_and_thermal_telemetry() {
        use crate::scheduler::{SchedulerConfig, WorkloadScheduler};
        use rusty_grid_core::{Task, TaskRequirements, TaskSpec};

        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let session = registry
            .register(
                id,
                phone_caps(90, true, false),
                "127.0.0.1:9032".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();

        let config = SchedulerConfig::default();
        let compile = || {
            Task::new(
                TaskSpec::rust_compilation("c", Default::default(), vec![]),
                TaskRequirements::generic(1, 60),
            )
        };
        let multi_core = || {
            Task::new(
                TaskSpec::command("true", vec![]),
                TaskRequirements::generic(2, 60),
            )
        };
        let placed = |tasks: Vec<Task>, workers: Vec<WorkerInfo>| {
            WorkloadScheduler::matchmake(&config, &tasks, &workers)
                .assignments
                .len()
        };

        let workers = registry.list_active_workers().await;
        assert_eq!(
            placed(vec![compile()], workers.clone()),
            1,
            "healthy phone takes the build"
        );
        assert_eq!(placed(vec![multi_core()], workers), 1);

        // Unplugged and drained to 35%: heavy work stops, light work still goes.
        registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(35),
                    is_charging: Some(false),
                    thermal_throttled: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let workers = registry.list_active_workers().await;
        assert_eq!(
            placed(vec![compile()], workers.clone()),
            0,
            "a low battery must not get builds"
        );
        assert_eq!(placed(vec![multi_core()], workers), 1);

        // Plugged back in: eligible again.
        registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(35),
                    is_charging: Some(true),
                    thermal_throttled: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let workers = registry.list_active_workers().await;
        assert_eq!(placed(vec![compile()], workers), 1);

        // Overheated: multi-core and heavy work stop.
        registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(80),
                    is_charging: Some(true),
                    thermal_throttled: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let workers = registry.list_active_workers().await;
        assert_eq!(placed(vec![multi_core()], workers.clone()), 0);
        assert_eq!(placed(vec![compile()], workers), 0);
    }

    #[tokio::test]
    async fn test_adaptive_keepalive_registry_intervals_for_laptop_wifi_and_cellular() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let session = registry
            .register(
                id,
                phone_caps(85, false, false),
                "127.0.0.1:9033".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();

        // 1. A newly registered mobile worker keeps a 4 × 60 s window (`Some(60s)`) until its
        // first `MobileTelemetry` AND next `Heartbeat` of the session; a battery laptop
        // (`network_type: None`) keeps `Some(60s)` across `update_mobile_telemetry` and switches
        // to the negotiated/reaper timeout (`None`) on its next `record_heartbeat`.
        {
            let inner = registry.inner.read().await;
            assert_eq!(
                inner.workers[&id].heartbeat_interval,
                Some(Duration::from_secs(60))
            );
        }
        registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(84),
                    is_charging: Some(false),
                    network_type: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        {
            let inner = registry.inner.read().await;
            assert_eq!(
                inner.workers[&id].heartbeat_interval,
                Some(Duration::from_secs(60)),
                "update_mobile_telemetry with network_type=None must preserve the previous window until the next heartbeat"
            );
        }
        registry
            .record_heartbeat(&id, 0, 100, 10.0, 4096, Some(session))
            .await
            .unwrap();
        {
            let inner = registry.inner.read().await;
            assert_eq!(inner.workers[&id].heartbeat_interval, None);
        }

        // 2. Wi-Fi idle -> 60s; dispatching a task does NOT lower the interval before the worker's
        // next heartbeat; Wi-Fi heartbeat with 1 active task -> 10s (40s dead-worker window).
        registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(84),
                    is_charging: Some(false),
                    network_type: Some("wifi".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        {
            let inner = registry.inner.read().await;
            assert_eq!(
                inner.workers[&id].heartbeat_interval,
                Some(Duration::from_secs(60))
            );
        }
        registry.reserve_dispatch(&id, session).await.unwrap();
        {
            let inner = registry.inner.read().await;
            assert_eq!(
                inner.workers[&id].heartbeat_interval,
                Some(Duration::from_secs(60)),
                "reserve_dispatch must not lower heartbeat_interval before the worker heartbeats"
            );
        }
        registry
            .record_heartbeat(&id, 1, 101, 50.0, 4096, Some(session))
            .await
            .unwrap();
        {
            let inner = registry.inner.read().await;
            let entry = &inner.workers[&id];
            assert_eq!(entry.heartbeat_interval, Some(Duration::from_secs(10)));
            let base = entry.last_heartbeat_instant;
            assert!(!entry.is_silent(base + Duration::from_secs(39), Duration::from_secs(5)));
            assert!(entry.is_silent(base + Duration::from_secs(41), Duration::from_secs(5)));
        }

        // 3. Cellular idle stays 25s across heartbeats; cellular active -> 10s.
        registry.decrement_active_tasks(&id).await.unwrap();
        registry
            .record_heartbeat(&id, 0, 102, 5.0, 4096, Some(session))
            .await
            .unwrap();
        registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(80),
                    is_charging: Some(false),
                    network_type: Some("cellular".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        registry
            .record_heartbeat(&id, 0, 103, 5.0, 4096, Some(session))
            .await
            .unwrap();
        {
            let inner = registry.inner.read().await;
            assert_eq!(
                inner.workers[&id].heartbeat_interval,
                Some(Duration::from_secs(25))
            );
        }
    }

    #[tokio::test]
    async fn test_mobile_thermal_state_kept_on_master_gates_hot_to_one_slot_and_critical_to_zero() {
        use crate::scheduler::{SchedulerConfig, WorkloadScheduler};
        use rusty_grid_core::capabilities::ThermalTier;
        use rusty_grid_core::task::{Task, TaskSpec};

        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let session = registry
            .register(
                id,
                phone_caps(90, true, false),
                "127.0.0.1:9034".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();

        let config = SchedulerConfig::default();
        let light_tasks: Vec<Task> = (0..4)
            .map(|i| {
                Task::new(
                    TaskSpec::command("echo", vec![i.to_string()]),
                    TaskRequirements::generic(1, 60),
                )
            })
            .collect();
        let multi_core = Task::new(
            TaskSpec::command("true", vec![]),
            TaskRequirements::generic(2, 60),
        );

        // 1. Hot telemetry (explicit tier or >40°C temperature): at most 1 slot assigned out of 4
        // queued 1-core tasks on a 4-core phone, and 0 for a 2-core task.
        let changed = registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(90),
                    is_charging: Some(true),
                    thermal_throttled: false,
                    battery_temperature: Some(41.5),
                    thermal_tier: Some(ThermalTier::Hot),
                    network_type: Some("cellular".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(changed, "new thermal telemetry must report a state change");

        let workers = registry.list_schedulable_workers().await;
        assert_eq!(
            workers[0]
                .mobile_status
                .as_ref()
                .and_then(|s| s.thermal_tier),
            Some(ThermalTier::Hot)
        );
        let hot_report = WorkloadScheduler::matchmake(&config, &light_tasks, &workers);
        assert_eq!(
            hot_report.assignments.len(),
            1,
            "Hot thermal telemetry on a 4-core phone must yield at most 1 slot"
        );
        let hot_multicore =
            WorkloadScheduler::matchmake(&config, std::slice::from_ref(&multi_core), &workers);
        assert_eq!(
            hot_multicore.assignments.len(),
            0,
            "Hot thermal telemetry must reject multi-core work"
        );

        // 2. Critical telemetry (explicit tier or >42°C temperature): 0 assignments even for a
        // 1-core command task.
        let changed = registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(90),
                    is_charging: Some(true),
                    thermal_throttled: false,
                    battery_temperature: Some(45.0),
                    thermal_tier: Some(ThermalTier::Critical),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(
            changed,
            "transition from Hot to Critical must report a change"
        );

        // Cellular interval stays 25s across heartbeats even when a subsequent telemetry frame
        // omitted `network_type`.
        registry
            .record_heartbeat(&id, 0, 200, 10.0, 4096, Some(session))
            .await
            .unwrap();
        {
            let inner = registry.inner.read().await;
            assert_eq!(
                inner.workers[&id].heartbeat_interval,
                Some(Duration::from_secs(25))
            );
        }

        let workers = registry.list_schedulable_workers().await;
        let crit_report = WorkloadScheduler::matchmake(&config, &light_tasks, &workers);
        assert_eq!(
            crit_report.assignments.len(),
            0,
            "Critical thermal telemetry (45°C) must yield 0 assignments"
        );
    }

    #[tokio::test]
    async fn test_reregister_preserves_critical_thermal_until_telemetry_or_expiry_and_clears_battery_tier(
    ) {
        use crate::scheduler::{SchedulerConfig, WorkloadScheduler};
        use rusty_grid_core::capabilities::{BatteryTier, ThermalTier};
        use rusty_grid_core::task::{Task, TaskSpec};

        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let config = SchedulerConfig::default();
        let task = Task::new(
            TaskSpec::command("echo", vec!["1".into()]),
            TaskRequirements::generic(1, 60),
        );

        // 1. Item 5: register -> Critical thermal report -> re-register -> 0 slots from matchmake
        // before any telemetry of the new session arrives.
        let s1 = registry
            .register(
                id,
                phone_caps(90, true, false),
                "127.0.0.1:9035".parse().unwrap(),
                tx.clone(),
                None,
            )
            .await
            .unwrap();
        registry
            .update_mobile_telemetry(
                &id,
                Some(s1),
                MobileLiveStatus {
                    battery_pct: Some(90),
                    is_charging: Some(true),
                    thermal_throttled: false,
                    battery_temperature: Some(45.0),
                    thermal_tier: Some(ThermalTier::Critical),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let _s2 = registry
            .register(
                id,
                phone_caps(90, true, false),
                "127.0.0.1:9035".parse().unwrap(),
                tx.clone(),
                None,
            )
            .await
            .unwrap();
        // Expire the 4 s initial telemetry hold so that `list_schedulable_workers` tests the 10 s
        // `PRESERVED_THERMAL_TTL` retention specifically.
        registry.expire_initial_telemetry_hold(&id).await;
        let workers = registry.list_schedulable_workers().await;
        let report_before_telemetry =
            WorkloadScheduler::matchmake(&config, std::slice::from_ref(&task), &workers);
        assert_eq!(
            report_before_telemetry.assignments.len(),
            0,
            "Re-registered phone must keep Critical thermal state and receive 0 slots before new telemetry arrives"
        );

        // 2. Item 6 (thermal expiry): if the new session never sends MobileTelemetry, the kept
        // thermal tier expires after PRESERVED_THERMAL_TTL so the worker is not idle forever.
        registry.expire_preserved_thermal(&id).await;
        let workers_after_expiry = registry.list_schedulable_workers().await;
        let report_after_expiry = WorkloadScheduler::matchmake(
            &config,
            std::slice::from_ref(&task),
            &workers_after_expiry,
        );
        assert_eq!(
            report_after_expiry.assignments.len(),
            1,
            "Once preserved_thermal_until expires without MobileTelemetry, the phone must receive 1 slot"
        );

        // 3. Item 6 (battery_tier cleared on re-register): a phone at BatteryTier::Critical (5 %)
        // that registers again at 100 % and charging gets 1 slot immediately.
        let bat_id = Uuid::new_v4();
        let b1 = registry
            .register(
                bat_id,
                phone_caps(5, false, false),
                "127.0.0.1:9036".parse().unwrap(),
                tx.clone(),
                None,
            )
            .await
            .unwrap();
        registry
            .update_mobile_telemetry(
                &bat_id,
                Some(b1),
                MobileLiveStatus {
                    battery_pct: Some(5),
                    is_charging: Some(false),
                    battery_tier: Some(BatteryTier::Critical),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let _b2 = registry
            .register(
                bat_id,
                phone_caps(100, true, false),
                "127.0.0.1:9036".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();
        let bat_worker = registry.get_worker(bat_id).await.unwrap();
        assert_eq!(
            bat_worker
                .mobile_status
                .as_ref()
                .and_then(|s| s.battery_tier),
            None,
            "battery_tier must be cleared on re-registration because Register carries a fresh battery reading"
        );
        let bat_report =
            WorkloadScheduler::matchmake(&config, std::slice::from_ref(&task), &[bat_worker]);
        assert_eq!(
            bat_report.assignments.len(),
            1,
            "Phone re-registering at 100% charging after BatteryTier::Critical must receive 1 slot"
        );
    }

    #[tokio::test]
    async fn test_unknown_none_and_empty_network_strings_treated_as_none_before_retention() {
        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let session = registry
            .register(
                id,
                phone_caps(85, false, false),
                "127.0.0.1:9037".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();

        registry
            .update_mobile_telemetry(
                &id,
                Some(session),
                MobileLiveStatus {
                    battery_pct: Some(85),
                    is_charging: Some(false),
                    network_type: Some("cellular".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        for sentinel in ["unknown", "none", ""] {
            registry
                .update_mobile_telemetry(
                    &id,
                    Some(session),
                    MobileLiveStatus {
                        battery_pct: Some(84),
                        is_charging: Some(false),
                        network_type: Some(sentinel.into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            registry
                .record_heartbeat(&id, 0, 300, 5.0, 4096, Some(session))
                .await
                .unwrap();
            let inner = registry.inner.read().await;
            let entry = &inner.workers[&id];
            assert_eq!(
                entry
                    .mobile_status
                    .as_ref()
                    .and_then(|s| s.network_type.as_deref()),
                Some("cellular"),
                "sentinel network_type {sentinel:?} must be sanitized to None before retention"
            );
            assert_eq!(
                entry.heartbeat_interval,
                Some(Duration::from_secs(25)),
                "sentinel network_type {sentinel:?} must retain the 25 s cellular interval instead of dropping to None"
            );
        }
    }

    #[tokio::test]
    async fn test_reregister_holds_normal_mobile_worker_until_telemetry_or_hold_cap() {
        use crate::scheduler::{SchedulerConfig, WorkloadScheduler};
        use rusty_grid_core::capabilities::{BatteryTier, ThermalTier};
        use rusty_grid_core::task::{Task, TaskSpec};

        assert_eq!(
            MOBILE_INITIAL_TELEMETRY_HOLD,
            Duration::from_secs(4),
            "MOBILE_INITIAL_TELEMETRY_HOLD must be 4 s (2 × 2 s MOBILE_TELEMETRY_CHECK_INTERVAL)"
        );

        let registry = WorkerRegistry::new();
        let (tx, _rx) = mpsc::channel(16);
        let id = Uuid::new_v4();
        let config = SchedulerConfig::default();
        let task = Task::new(
            TaskSpec::command("echo", vec!["1".into()]),
            TaskRequirements::generic(1, 60),
        );

        // Session 1: registers and reports Normal battery and thermal state.
        let s1 = registry
            .register(
                id,
                phone_caps(90, true, false),
                "127.0.0.1:9038".parse().unwrap(),
                tx.clone(),
                None,
            )
            .await
            .unwrap();
        registry
            .update_mobile_telemetry(
                &id,
                Some(s1),
                MobileLiveStatus {
                    battery_pct: Some(90),
                    is_charging: Some(true),
                    thermal_throttled: false,
                    battery_temperature: Some(33.0),
                    battery_tier: Some(BatteryTier::Normal),
                    thermal_tier: Some(ThermalTier::Normal),
                    network_type: Some("wifi".into()),
                },
            )
            .await
            .unwrap();
        let workers_s1 = registry.list_schedulable_workers().await;
        assert_eq!(
            WorkloadScheduler::matchmake(&config, std::slice::from_ref(&task), &workers_s1)
                .assignments
                .len(),
            1,
            "Healthy phone in session 1 must receive 1 slot after telemetry"
        );

        // Session 2: re-registers with mobile data. Before session 2's first telemetry arrives,
        // `matchmake` (fed by `list_schedulable_workers`) must return 0 assignments.
        let _s2 = registry
            .register(
                id,
                phone_caps(90, true, false),
                "127.0.0.1:9038".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();
        let workers_before_telemetry = registry.list_schedulable_workers().await;
        assert_eq!(
            WorkloadScheduler::matchmake(
                &config,
                std::slice::from_ref(&task),
                &workers_before_telemetry,
            )
            .assignments
            .len(),
            0,
            "Worker that was Normal in session 1 and re-registers must get 0 from matchmake before telemetry"
        );

        // After `MOBILE_INITIAL_TELEMETRY_HOLD` (4 s) expires, `matchmake` returns 1 assignment.
        registry.expire_initial_telemetry_hold(&id).await;
        let workers_after_cap = registry.list_schedulable_workers().await;
        assert_eq!(
            WorkloadScheduler::matchmake(&config, std::slice::from_ref(&task), &workers_after_cap)
                .assignments
                .len(),
            1,
            "Worker that was Normal in session 1 and re-registers must get 1 from matchmake after the hold cap"
        );
    }

    #[tokio::test]
    async fn test_release_non_live_worker_id_flushes_outside_registry_lock() {
        let dir = tempfile::tempdir().unwrap();
        let members_dir = dir.path().join("members");
        // The v3 claim below belongs to an enrolled member: a reload drops non-members' claims.
        let v3_kp = rusty_grid_core::noise_auth::NodeKeypair::generate().unwrap();
        let members = crate::server::members::MemberStore::from_entries(vec![
            crate::server::members::MemberEntry::new(
                "v3-worker",
                *v3_kp.public_key(),
                vec![crate::server::members::MemberRole::Worker],
            ),
        ])
        .with_save_path(members_dir.join(crate::server::members::MEMBERS_FILE_NAME))
        .with_auth_mode(crate::server::members::AuthMode::Both);
        let registry = WorkerRegistry::new();
        let wid = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(8);

        let reg = registry
            .register_session_with_member_store(
                wid,
                WorkerCapabilities::new("v2-worker", 2, 4096, false, false, None),
                ProtocolCapabilities::empty(),
                "127.0.0.1:9040".parse().unwrap(),
                tx.clone(),
                None,
                None,
                true,
                Some(&members),
            )
            .await
            .unwrap();
        assert_eq!(members.persist_count(), 1);

        // Live worker cannot be released.
        assert!(registry
            .release_non_live_worker_id(wid, &members)
            .await
            .is_err());

        // Disconnect, then hold `members.write_lock` on a blocking thread while spawning
        // `release_non_live_worker_id` so the disk flush blocks; verify another task can acquire
        // the `WorkerRegistry` write lock before `members.write_lock` is released (round 6 NIT 4).
        registry
            .unregister(&wid, Some(reg.session_id))
            .await
            .unwrap();

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (unlock_tx, unlock_rx) = std::sync::mpsc::channel();
        let members_blocker = members.clone();
        let blocker_thread = std::thread::spawn(move || {
            let _guard = members_blocker.hold_write_lock_for_test();
            locked_tx.send(()).unwrap();
            unlock_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();

        let release_reg = registry.clone();
        let release_members = members.clone();
        let release_task = tokio::spawn(async move {
            release_reg
                .release_non_live_worker_id(wid, &release_members)
                .await
        });

        // Wait until `release_non_live_worker_id` has exited `registry.inner.write()` (observable
        // by `check_worker_owner` seeing `wid` cleared in memory while the flush is still blocked).
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if registry
                    .check_worker_owner(&wid, Some("probe-member"))
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("in-memory release must complete before flush finishes");
        assert!(
            !release_task.is_finished(),
            "release_non_live_worker_id flush must still be blocked on members.write_lock"
        );
        assert_eq!(members.persist_count(), 1);

        // Take the `WorkerRegistry` write lock (`register` + `unregister`) while the flush is
        // still blocked on `members.write_lock`.
        let wid_concurrent = Uuid::new_v4();
        let reg_concurrent = tokio::time::timeout(
            Duration::from_secs(2),
            registry.register_session(
                wid_concurrent,
                WorkerCapabilities::new("concurrent-peer", 2, 4096, false, false, None),
                ProtocolCapabilities::empty(),
                "127.0.0.1:9042".parse().unwrap(),
                tx.clone(),
                None,
            ),
        )
        .await
        .expect("WorkerRegistry write lock must not be held across blocked MemberStore flush")
        .unwrap();
        registry
            .unregister(&wid_concurrent, Some(reg_concurrent.session_id))
            .await
            .unwrap();
        assert!(!release_task.is_finished());

        // Unblock `members.write_lock` and verify the flush finishes cleanly.
        unlock_tx.send(()).unwrap();
        blocker_thread.join().unwrap();
        tokio::time::timeout(Duration::from_secs(5), release_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(members.persist_count(), 2);

        // Enrolled member can now claim `wid` immediately.
        let v3_member_id = v3_kp.member_id();
        registry
            .register_session_with_member_store(
                wid,
                WorkerCapabilities::new("v3-worker", 2, 4096, false, false, None),
                ProtocolCapabilities::empty(),
                "127.0.0.1:9041".parse().unwrap(),
                tx,
                None,
                Some(v3_member_id.clone()),
                false,
                Some(&members),
            )
            .await
            .unwrap();
        assert_eq!(members.workers_owned_by(&v3_member_id), vec![wid]);
        let reloaded =
            crate::server::members::MemberStore::load_from_dir(Some(&members_dir)).unwrap();
        assert_eq!(reloaded.workers_owned_by(&v3_member_id), vec![wid]);
    }

    #[tokio::test]
    async fn test_release_non_live_worker_id_propagates_write_error_and_restores_claim() {
        let dir = tempfile::tempdir().unwrap();
        // v3 claims are refused for keys that are not enrolled, so the v3 owner is a member.
        let v3_kp = rusty_grid_core::noise_auth::NodeKeypair::generate().unwrap();
        let members = crate::server::members::MemberStore::from_entries(vec![
            crate::server::members::MemberEntry::new(
                "v3-worker",
                *v3_kp.public_key(),
                vec![crate::server::members::MemberRole::Worker],
            ),
        ])
        .with_save_path(dir.path().join(crate::server::members::MEMBERS_FILE_NAME))
        .with_auth_mode(crate::server::members::AuthMode::Both);
        let registry = WorkerRegistry::new();
        let wid_v2 = Uuid::new_v4();
        let wid_v3 = Uuid::new_v4();
        let v3_member_id = v3_kp.member_id();
        let (tx, _rx) = mpsc::channel(8);

        let reg_v2 = registry
            .register_session_with_member_store(
                wid_v2,
                WorkerCapabilities::new("v2-worker", 2, 4096, false, false, None),
                ProtocolCapabilities::empty(),
                "127.0.0.1:9050".parse().unwrap(),
                tx.clone(),
                None,
                None,
                true,
                Some(&members),
            )
            .await
            .unwrap();
        registry
            .unregister(&wid_v2, Some(reg_v2.session_id))
            .await
            .unwrap();

        let reg_v3 = registry
            .register_session_with_member_store(
                wid_v3,
                WorkerCapabilities::new("v3-worker", 2, 4096, false, false, None),
                ProtocolCapabilities::empty(),
                "127.0.0.1:9051".parse().unwrap(),
                tx,
                None,
                Some(v3_member_id.clone()),
                false,
                Some(&members),
            )
            .await
            .unwrap();
        registry
            .unregister(&wid_v3, Some(reg_v3.session_id))
            .await
            .unwrap();

        // Point `save_path` under a regular file (works on Unix, Windows, and as root).
        let blocker = dir.path().join("regular-file");
        std::fs::write(&blocker, b"not-a-directory").unwrap();
        members.set_save_path(Some(blocker.join("members.json")));

        assert!(
            registry
                .release_non_live_worker_id(wid_v2, &members)
                .await
                .is_err(),
            "M1: release_non_live_worker_id must return Err when members.json write fails (v2)"
        );
        assert!(
            registry
                .check_worker_owner(&wid_v2, Some(&v3_member_id))
                .await
                .is_err(),
            "M1: failed release must restore v2 owner in WorkerRegistry"
        );
        assert!(
            members.claim_worker_id(wid_v2, &v3_member_id).is_err(),
            "M1: failed release must restore v2_worker_seq claim in MemberStore"
        );

        assert!(
            registry
                .release_non_live_worker_id(wid_v3, &members)
                .await
                .is_err(),
            "M1: release_non_live_worker_id must return Err when members.json write fails (v3)"
        );
        assert!(
            registry
                .check_worker_owner(&wid_v3, Some("other-member-id0"))
                .await
                .is_err(),
            "M1: failed release must restore v3 owner in WorkerRegistry"
        );
        assert_eq!(members.workers_owned_by(&v3_member_id), vec![wid_v3]);
    }

    #[tokio::test]
    async fn test_release_dispatch_if_live_ignores_pre_reap_handle_after_revive() {
        let registry = WorkerRegistry::new();
        let id = Uuid::new_v4();
        let (tx, _rx) = mpsc::channel(4);
        let session = registry
            .register(
                id,
                caps("revive-race-worker"),
                "127.0.0.1:9060".parse().unwrap(),
                tx,
                None,
            )
            .await
            .unwrap();

        let (_sender_pre, pre_live) = registry.reserve_dispatch(&id, session).await.unwrap();
        assert!(pre_live.load(Ordering::Acquire));
        let pre_info = registry.get_worker(id).await.unwrap();
        assert_eq!(pre_info.active_tasks, 1);
        assert_eq!(pre_info.status, WorkerStatus::Busy);

        // Reaping clears active_tasks and sets pre_live to false without bumping session_id.
        let reaped = registry
            .reap_stale_sessions_at(
                Instant::now() + Duration::from_secs(60),
                Duration::from_secs(10),
            )
            .await;
        assert_eq!(reaped, vec![(id, session)]);
        assert!(!pre_live.load(Ordering::Acquire));
        let reaped_info = registry.get_worker(id).await.unwrap();
        assert_eq!(reaped_info.status, WorkerStatus::Disconnected);
        assert_eq!(reaped_info.active_tasks, 0);

        // Calling release_dispatch_if_live while Disconnected is a safe no-op.
        registry
            .release_dispatch_if_live(&id, session, &pre_live)
            .await;
        let still_reaped = registry.get_worker(id).await.unwrap();
        assert_eq!(still_reaped.status, WorkerStatus::Disconnected);
        assert_eq!(still_reaped.active_tasks, 0);

        // Reviving on the same session_id replaces entry.session_live with a fresh Arc.
        let revived = registry
            .record_heartbeat_session(&id, 0, 100, 10.0, 4096, Some(session))
            .await
            .unwrap();
        assert_eq!(revived, HeartbeatOutcome::Revived);

        let (_sender_post, post_live) = registry.reserve_dispatch(&id, session).await.unwrap();
        assert!(post_live.load(Ordering::Acquire));
        assert!(!Arc::ptr_eq(&pre_live, &post_live));
        let post_reserved = registry.get_worker(id).await.unwrap();
        assert_eq!(post_reserved.active_tasks, 1);
        assert_eq!(post_reserved.status, WorkerStatus::Busy);

        // A stale pre-reap rollback on the same session_id must NOT clobber post-revive state.
        registry
            .release_dispatch_if_live(&id, session, &pre_live)
            .await;
        let after_stale_release = registry.get_worker(id).await.unwrap();
        assert_eq!(after_stale_release.active_tasks, 1);
        assert_eq!(after_stale_release.status, WorkerStatus::Busy);

        // The live post-revive handle releases its own reservation cleanly.
        registry
            .release_dispatch_if_live(&id, session, &post_live)
            .await;
        let after_live_release = registry.get_worker(id).await.unwrap();
        assert_eq!(after_live_release.active_tasks, 0);
        assert_eq!(after_live_release.status, WorkerStatus::Connected);
    }

    #[tokio::test]
    async fn test_net9a_pause_and_gpu_pause_holdbacks() {
        let registry = WorkerRegistry::new();
        let w_id = Uuid::new_v4();
        let caps = WorkerCapabilities::new("gpu-box", 8, 16_384, true, true, None);
        let addr: SocketAddr = "127.0.0.1:4100".parse().unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let reg = registry
            .register_session(
                w_id,
                caps.clone(),
                ProtocolCapabilities::empty(),
                addr,
                tx.clone(),
                None,
            )
            .await
            .unwrap();

        let hold = registry
            .record_gpu_pause_holdback(&w_id, Some(reg.session_id))
            .await
            .unwrap();
        assert_eq!(hold, PAUSE_HOLDBACK_BASE);
        // Simultaneous hand-backs during an active hold-back do not re-double.
        let hold_same = registry
            .record_gpu_pause_holdback(&w_id, Some(reg.session_id))
            .await
            .unwrap();
        assert!(hold_same <= PAUSE_HOLDBACK_BASE);
        let expired = match Instant::now().checked_sub(Duration::from_secs(1)) {
            Some(t) => t,
            None => {
                let past = Instant::now();
                tokio::time::sleep(Duration::from_millis(2)).await;
                past
            }
        };
        {
            let mut inner = registry.inner.write().await;
            inner.workers.get_mut(&w_id).unwrap().gpu_paused_until = Some(expired);
        }
        let hold2 = registry
            .record_gpu_pause_holdback(&w_id, Some(reg.session_id))
            .await
            .unwrap();
        assert_eq!(hold2, PAUSE_HOLDBACK_BASE * 2);

        // GPU hold-back leaves worker schedulable for CPU work, with gpu_paused=true.
        let (sched, reg_list, _) = registry.scheduler_snapshot().await;
        assert_eq!(sched.len(), 1);
        assert!(sched[0].gpu_paused);
        assert!(!sched[0].paused);
        assert_eq!(reg_list.len(), 1);

        // Completing a CPU task does NOT clear gpu_paused.
        registry.clear_pause_holdback(&w_id, false).await;
        assert!(registry.gpu_pause_holdback_remaining(&w_id).await.is_some());

        // Completing a GPU task clears gpu_paused.
        registry.clear_pause_holdback(&w_id, true).await;
        assert!(registry.gpu_pause_holdback_remaining(&w_id).await.is_none());

        // Full pause excludes worker from schedulable list while keeping it in registered list,
        // and 5 simultaneous hand-back refusals count as 1 doubling (`60 s`).
        for _ in 0..5 {
            let p_hold = registry
                .record_pause_holdback(&w_id, Some(reg.session_id))
                .await
                .unwrap();
            assert!(p_hold <= PAUSE_HOLDBACK_BASE);
        }
        assert_eq!(
            registry
                .inner
                .read()
                .await
                .workers
                .get(&w_id)
                .unwrap()
                .consecutive_pause_rejections,
            1
        );
        let (sched, reg_list, _) = registry.scheduler_snapshot().await;
        assert!(sched.is_empty());
        assert_eq!(reg_list.len(), 1);
        assert!(reg_list[0].paused);
        assert!(registry.list_schedulable_workers().await.is_empty());

        // Re-registration clears both hold-backs immediately.
        let (tx2, _rx2) = mpsc::channel(4);
        let _reg2 = registry
            .register_session(w_id, caps, ProtocolCapabilities::empty(), addr, tx2, None)
            .await
            .unwrap();
        let (sched, _, _) = registry.scheduler_snapshot().await;
        assert_eq!(sched.len(), 1);
        assert!(!sched[0].paused);
        assert!(!sched[0].gpu_paused);
    }

    #[tokio::test]
    async fn refresh_pause_holdback_sets_and_extends_without_backoff_escalation() {
        let registry = WorkerRegistry::new();
        let w_id = Uuid::new_v4();
        let caps = WorkerCapabilities::new("bug44-worker", 2, 1024, false, false, None);
        let addr: std::net::SocketAddr = "127.0.0.1:9001".parse().unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let reg = registry
            .register_session(w_id, caps, ProtocolCapabilities::empty(), addr, tx, None)
            .await
            .unwrap();

        // Wrong session must be ignored.
        assert!(registry
            .refresh_pause_holdback(&w_id, Some(reg.session_id + 1))
            .await
            .is_none());
        assert!(!registry.list_workers().await[0].paused);

        // First proactive announcement marks `state:paused` without bumping past 1.
        let hold = registry
            .refresh_pause_holdback(&w_id, Some(reg.session_id))
            .await
            .unwrap();
        assert_eq!(hold, PAUSE_HOLDBACK_BASE);
        assert!(registry.list_workers().await[0].paused);
        assert!(registry.list_schedulable_workers().await.is_empty());

        // Shorten paused_until to 10s, refresh again -> extends back to 60s without doubling.
        let short_until = Instant::now() + Duration::from_secs(10);
        {
            let mut inner = registry.inner.write().await;
            inner.workers.get_mut(&w_id).unwrap().paused_until = Some(short_until);
        }
        let hold2 = registry
            .refresh_pause_holdback(&w_id, Some(reg.session_id))
            .await
            .unwrap();
        assert_eq!(hold2, PAUSE_HOLDBACK_BASE);
        assert_eq!(
            registry
                .inner
                .read()
                .await
                .workers
                .get(&w_id)
                .unwrap()
                .consecutive_pause_rejections,
            1
        );
        assert!(registry.pause_holdback_remaining(&w_id).await.unwrap() > Duration::from_secs(30));

        // Clearing hold-back restores schedulability.
        registry.clear_pause_holdback(&w_id, false).await;
        assert!(!registry.list_workers().await[0].paused);
        assert_eq!(registry.list_schedulable_workers().await.len(), 1);
    }

    #[test]
    fn worker_info_usable_vram_mb_clamps_unified_memory_by_available_ram() {
        let addr: SocketAddr = "127.0.0.1:9455".parse().unwrap();
        let mut unified = WorkerInfo::new(
            Uuid::new_v4(),
            1,
            WorkerCapabilities::new("mac", 8, 32_768, true, false, None)
                .with_vram_mb(Some(21_845))
                .with_tags(vec![
                    rusty_grid_core::placement::OPT_UNIFIED_VRAM_TAG.to_string()
                ]),
            WorkerStatus::Connected,
            1000,
            1000,
            0,
            addr.to_string(),
        );
        unified.ram_available_mb = 8_192;
        assert_eq!(unified.usable_vram_mb(), Some(8_192));

        unified.ram_available_mb = 28_000;
        assert_eq!(unified.usable_vram_mb(), Some(21_845));

        unified.ram_available_mb = 0;
        assert_eq!(unified.usable_vram_mb(), Some(21_845));

        let mut discrete = WorkerInfo::new(
            Uuid::new_v4(),
            1,
            WorkerCapabilities::new("rtx", 16, 65_536, true, false, None)
                .with_vram_mb(Some(16_384)),
            WorkerStatus::Connected,
            1000,
            1000,
            0,
            addr.to_string(),
        );
        discrete.ram_available_mb = 2_048;
        assert_eq!(discrete.usable_vram_mb(), Some(16_384));

        let no_vram = WorkerInfo::new(
            Uuid::new_v4(),
            1,
            WorkerCapabilities::new("cpu", 4, 8_192, false, false, None),
            WorkerStatus::Connected,
            1000,
            1000,
            0,
            addr.to_string(),
        );
        assert_eq!(no_vram.usable_vram_mb(), None);
    }

    #[tokio::test]
    async fn owner_claims_takeover_guards_reclaim_and_release_helpers() {
        let registry = WorkerRegistry::new();
        let addr: SocketAddr = "127.0.0.1:9501".parse().unwrap();
        let wid_v3 = Uuid::new_v4();
        let wid_v2 = Uuid::new_v4();
        let wid_extra = Uuid::new_v4();

        // v3 member A registers wid_v3.
        let (tx1, _rx1) = mpsc::channel(8);
        registry
            .register_session_with_owner(
                wid_v3,
                caps("v3-a"),
                ProtocolCapabilities::empty(),
                addr,
                tx1,
                None,
                Some("member-a".into()),
            )
            .await
            .unwrap();

        // check_worker_owner allows same owner and unclaimed worker, rejects conflicting owner.
        registry
            .check_worker_owner(&wid_v3, Some("member-a"))
            .await
            .unwrap();
        registry
            .check_worker_owner(&Uuid::new_v4(), Some("member-b"))
            .await
            .unwrap();
        let owner_err = registry
            .check_worker_owner(&wid_v3, Some("member-b"))
            .await
            .unwrap_err();
        assert!(
            matches!(owner_err, GridError::AuthFailed(_)),
            "{owner_err:?}"
        );
        assert!(
            owner_err.to_string().contains("owned by another peer"),
            "{owner_err}"
        );

        // Another v3 member cannot take over wid_v3.
        let (tx_bad, _rx_bad) = mpsc::channel(8);
        let takeover_err = registry
            .register_session_with_owner(
                wid_v3,
                caps("v3-b"),
                ProtocolCapabilities::empty(),
                addr,
                tx_bad,
                None,
                Some("member-b".into()),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(takeover_err, GridError::AuthFailed(_)),
            "{takeover_err:?}"
        );

        // Live v3 worker cannot be reclaimed even by an authenticated v2 peer.
        let (tx_v2_live, _rx_v2_live) = mpsc::channel(8);
        let v2_live_err = registry
            .register_session_with_member_store(
                wid_v3,
                caps("v2-try"),
                ProtocolCapabilities::empty(),
                addr,
                tx_v2_live,
                None,
                None,
                true,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(v2_live_err, GridError::AuthFailed(_)),
            "{v2_live_err:?}"
        );

        // Once wid_v3 disconnects, unauthenticated v2 still fails, but authenticated v2 can reclaim.
        assert!(registry.mark_disconnected(&wid_v3).await.unwrap());
        let (tx_unauth, _rx_unauth) = mpsc::channel(8);
        assert!(registry
            .register_session_with_member_store(
                wid_v3,
                caps("v2-unauth"),
                ProtocolCapabilities::empty(),
                addr,
                tx_unauth,
                None,
                None,
                false,
                None,
            )
            .await
            .is_err());

        let (tx_reclaim, _rx_reclaim) = mpsc::channel(8);
        let reclaimed = registry
            .register_session_with_member_store(
                wid_v3,
                caps("v2-reclaim"),
                ProtocolCapabilities::empty(),
                addr,
                tx_reclaim,
                None,
                None,
                true,
                None,
            )
            .await
            .unwrap();
        assert_eq!(reclaimed.superseded_session, None);

        // v2-owned worker refuses v3 takeover with the admin release-worker hint.
        let (tx_v2, _rx_v2) = mpsc::channel(8);
        registry
            .register_session_with_owner(
                wid_v2,
                caps("v2-node"),
                ProtocolCapabilities::empty(),
                addr,
                tx_v2,
                None,
                None,
            )
            .await
            .unwrap();
        let (tx_v3_try, _rx_v3_try) = mpsc::channel(8);
        let hint_err = registry
            .register_session_with_owner(
                wid_v2,
                caps("v3-try"),
                ProtocolCapabilities::empty(),
                addr,
                tx_v3_try,
                None,
                Some("member-c".into()),
            )
            .await
            .unwrap_err();
        assert!(
            hint_err
                .to_string()
                .contains("oxideswarm members release-worker"),
            "{hint_err}"
        );

        // live_worker_ids reflects only Connected/Busy workers.
        let live = registry.live_worker_ids().await;
        assert!(live.contains(&wid_v3));
        assert!(live.contains(&wid_v2));
        assert!(registry.mark_disconnected(&wid_v2).await.unwrap());
        let live_after = registry.live_worker_ids().await;
        assert!(!live_after.contains(&wid_v2));

        // release_worker_owner frees wid_v2 so member-c can register it.
        registry.release_worker_owner(&wid_v2).await;
        let (tx_c1, _rx_c1) = mpsc::channel(8);
        registry
            .register_session_with_owner(
                wid_v2,
                caps("c1"),
                ProtocolCapabilities::empty(),
                addr,
                tx_c1,
                None,
                Some("member-c".into()),
            )
            .await
            .unwrap();
        let (tx_c2, _rx_c2) = mpsc::channel(8);
        registry
            .register_session_with_owner(
                wid_extra,
                caps("c2"),
                ProtocolCapabilities::empty(),
                addr,
                tx_c2,
                None,
                Some("member-c".into()),
            )
            .await
            .unwrap();

        // release_workers_owned_by removes all claims for member-c while preserving wid_v3's owner.
        let mut released = registry.release_workers_owned_by("member-c").await;
        released.sort();
        let mut expected = vec![wid_v2, wid_extra];
        expected.sort();
        assert_eq!(released, expected);
        // wid_v3 is still owned by v2 peer (None) so member-b is still rejected.
        assert!(registry
            .check_worker_owner(&wid_v3, Some("member-b"))
            .await
            .is_err());
        // wid_v2's claim was released so member-b passes check_worker_owner.
        registry
            .check_worker_owner(&wid_v2, Some("member-b"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn peer_version_adopted_tasks_session_live_handle_and_result_ack_paths() {
        let registry = WorkerRegistry::new();
        let addr: SocketAddr = "127.0.0.1:9502".parse().unwrap();
        let w_resume = Uuid::new_v4();
        let w_plain = Uuid::new_v4();
        let unknown = Uuid::new_v4();

        let (tx_res, mut rx_res) = mpsc::channel(8);
        let reg_res = registry
            .register_session(
                w_resume,
                caps("resume-worker"),
                ProtocolCapabilities::SESSION_RESUME,
                addr,
                tx_res,
                None,
            )
            .await
            .unwrap();

        let (tx_plain, mut rx_plain) = mpsc::channel(8);
        let reg_plain = registry
            .register_session(
                w_plain,
                caps("plain-worker"),
                ProtocolCapabilities::empty(),
                addr,
                tx_plain,
                None,
            )
            .await
            .unwrap();

        // peer_version_of & set_peer_version honor exact session_id and ignore stale sessions.
        assert_eq!(
            registry
                .peer_version_of(&w_resume, reg_res.session_id)
                .await,
            Some(rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT)
        );
        assert_eq!(
            registry
                .peer_version_of(&w_resume, reg_res.session_id + 99)
                .await,
            None
        );
        assert_eq!(registry.peer_version_of(&unknown, 1).await, None);
        registry
            .set_peer_version(&w_resume, reg_res.session_id + 99, 9)
            .await;
        assert_eq!(
            registry
                .peer_version_of(&w_resume, reg_res.session_id)
                .await,
            Some(rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT)
        );
        registry
            .set_peer_version(&w_resume, reg_res.session_id, 9)
            .await;
        assert_eq!(
            registry
                .peer_version_of(&w_resume, reg_res.session_id)
                .await,
            Some(9)
        );

        // add_adopted_tasks ignores count == 0, unknown worker, and stale session; credits live session.
        assert!(registry
            .add_adopted_tasks(&w_resume, reg_res.session_id, 0)
            .await
            .is_none());
        assert!(registry.add_adopted_tasks(&unknown, 1, 2).await.is_none());
        assert!(registry
            .add_adopted_tasks(&w_resume, reg_res.session_id + 1, 2)
            .await
            .is_none());
        let adopted_handle = registry
            .add_adopted_tasks(&w_resume, reg_res.session_id, 3)
            .await
            .expect("live session adopts tasks");
        assert!(adopted_handle.load(Ordering::Acquire));
        let info = registry.get_worker(w_resume).await.unwrap();
        assert_eq!(info.active_tasks, 3);
        assert_eq!(info.status, WorkerStatus::Busy);

        // session_live_handle returns Some(true) while live, Some(false) after disconnect, None for stale.
        let handle = registry
            .session_live_handle(&w_resume, reg_res.session_id)
            .await
            .unwrap();
        assert!(handle.load(Ordering::Acquire));
        assert!(registry
            .session_live_handle(&w_resume, reg_res.session_id + 1)
            .await
            .is_none());
        assert!(registry.session_live_handle(&unknown, 1).await.is_none());

        // send_result_ack delivers only when connected, SESSION_RESUME negotiated, and session matches.
        let tid = rusty_grid_core::task::TaskId::new();
        let ack_id: u64 = 42;
        registry.send_result_ack(&unknown, None, tid, ack_id).await;
        registry
            .send_result_ack(&w_plain, Some(reg_plain.session_id), tid, ack_id)
            .await;
        assert!(rx_plain.try_recv().is_err());
        registry
            .send_result_ack(&w_resume, Some(reg_res.session_id + 1), tid, ack_id)
            .await;
        assert!(rx_res.try_recv().is_err());

        registry
            .send_result_ack(&w_resume, Some(reg_res.session_id), tid, ack_id)
            .await;
        match rx_res.try_recv().unwrap() {
            MasterMessage::CancelTask { task_id, reason } => {
                assert_eq!(task_id, tid);
                assert_eq!(reason.as_deref(), Some("oxs:result-ack:000000000000002a"));
            }
            other => panic!("expected CancelTask result ack, got {other:?}"),
        }

        // After disconnect: add_adopted_tasks returns None, session_live_handle is false, send_result_ack is no-op.
        assert!(registry.mark_disconnected(&w_resume).await.unwrap());
        assert!(registry
            .add_adopted_tasks(&w_resume, reg_res.session_id, 1)
            .await
            .is_none());
        let dead_handle = registry
            .session_live_handle(&w_resume, reg_res.session_id)
            .await
            .unwrap();
        assert!(!dead_handle.load(Ordering::Acquire));
        registry
            .send_result_ack(&w_resume, Some(reg_res.session_id), tid, ack_id)
            .await;
        assert!(rx_res.try_recv().is_err());
    }

    #[tokio::test]
    async fn send_to_worker_session_and_broadcast_error_and_eviction_paths() {
        let registry = WorkerRegistry::new();
        let addr: SocketAddr = "127.0.0.1:9503".parse().unwrap();
        let w_live = Uuid::new_v4();
        let w_dead_chan = Uuid::new_v4();
        let w_disc = Uuid::new_v4();
        let unknown = Uuid::new_v4();

        let (tx_live, mut rx_live) = mpsc::channel(8);
        let reg_live = registry
            .register_session(
                w_live,
                caps("live"),
                ProtocolCapabilities::empty(),
                addr,
                tx_live,
                None,
            )
            .await
            .unwrap();

        let (tx_dead, rx_dead) = mpsc::channel(8);
        registry
            .register(w_dead_chan, caps("dead-chan"), addr, tx_dead, None)
            .await
            .unwrap();
        drop(rx_dead);

        let (tx_disc, _rx_disc) = mpsc::channel(8);
        registry
            .register(w_disc, caps("disc"), addr, tx_disc, None)
            .await
            .unwrap();
        assert!(registry.mark_disconnected(&w_disc).await.unwrap());

        let ping = MasterMessage::HeartbeatAck { timestamp: 123 };

        // send_to_worker and send_to_worker_session error paths.
        assert!(matches!(
            registry.send_to_worker(&unknown, ping.clone()).await,
            Err(GridError::WorkerNotFound(id)) if id == unknown
        ));
        assert!(matches!(
            registry.send_to_worker(&w_disc, ping.clone()).await,
            Err(GridError::ConnectionClosed)
        ));
        assert!(matches!(
            registry.send_to_worker(&w_dead_chan, ping.clone()).await,
            Err(GridError::ConnectionClosed)
        ));
        assert!(matches!(
            registry
                .send_to_worker_session(&unknown, Some(1), ping.clone())
                .await,
            Err(GridError::WorkerNotFound(id)) if id == unknown
        ));
        assert!(matches!(
            registry
                .send_to_worker_session(&w_live, Some(reg_live.session_id + 1), ping.clone())
                .await,
            Err(GridError::ConnectionClosed)
        ));
        assert!(matches!(
            registry
                .send_to_worker_session(&w_disc, None, ping.clone())
                .await,
            Err(GridError::ConnectionClosed)
        ));

        // Successful session-scoped send.
        registry
            .send_to_worker_session(&w_live, Some(reg_live.session_id), ping.clone())
            .await
            .unwrap();
        assert!(matches!(
            rx_live.try_recv().unwrap(),
            MasterMessage::HeartbeatAck { timestamp: 123 }
        ));

        // broadcast sends to live worker, skips disconnected, and auto-unregisters dead channel.
        let sent = registry.broadcast(ping).await.unwrap();
        assert_eq!(sent, 1);
        assert!(matches!(
            rx_live.try_recv().unwrap(),
            MasterMessage::HeartbeatAck { timestamp: 123 }
        ));
        assert_eq!(
            registry.get_worker(w_dead_chan).await.unwrap().status,
            WorkerStatus::Disconnected
        );
    }

    #[tokio::test]
    async fn status_active_counters_snapshots_speed_tags_and_reap_aliases() {
        assert_eq!(WorkerStatus::Connected.as_str(), "connected");
        assert_eq!(WorkerStatus::Busy.as_str(), "busy");
        assert_eq!(WorkerStatus::Disconnected.as_str(), "disconnected");

        let registry = WorkerRegistry::new();
        let speed_book = crate::speed::new_shared_speed_book();
        registry.set_speed_book(Arc::clone(&speed_book));
        let addr: SocketAddr = "127.0.0.1:9504".parse().unwrap();

        let w_gpu = Uuid::new_v4();
        let w_cpu = Uuid::new_v4();
        let w_tagged = Uuid::new_v4();
        let unknown = Uuid::new_v4();

        let (tx1, _rx1) = mpsc::channel(8);
        let gpu_caps = WorkerCapabilities::new("gpu-box", 8, 16_384, true, false, None);
        let reg_gpu = registry
            .register_session(
                w_gpu,
                gpu_caps,
                ProtocolCapabilities::empty(),
                addr,
                tx1,
                None,
            )
            .await
            .unwrap();

        let (tx2, _rx2) = mpsc::channel(8);
        let cpu_caps = WorkerCapabilities::new("cpu-box", 4, 8_192, false, false, None);
        registry
            .register(w_cpu, cpu_caps, addr, tx2, None)
            .await
            .unwrap();

        let (tx3, _rx3) = mpsc::channel(8);
        let pre_tagged_caps = WorkerCapabilities::new("pre-tagged", 4, 8_192, false, false, None)
            .with_tags(vec!["speed:9.9".to_string()]);
        registry
            .register(w_tagged, pre_tagged_caps, addr, tx3, None)
            .await
            .unwrap();

        // set_status error, stale-session no-op, disconnect -> false handle, revive -> fresh true handle.
        assert!(matches!(
            registry
                .set_status(&unknown, WorkerStatus::Busy, None)
                .await,
            Err(GridError::WorkerNotFound(id)) if id == unknown
        ));
        registry
            .set_status(
                &w_gpu,
                WorkerStatus::Disconnected,
                Some(reg_gpu.session_id + 1),
            )
            .await
            .unwrap();
        assert_eq!(
            registry.get_worker(w_gpu).await.unwrap().status,
            WorkerStatus::Connected
        );

        let old_handle = registry
            .session_live_handle(&w_gpu, reg_gpu.session_id)
            .await
            .unwrap();
        registry
            .set_status(&w_gpu, WorkerStatus::Disconnected, Some(reg_gpu.session_id))
            .await
            .unwrap();
        assert!(!old_handle.load(Ordering::Acquire));
        registry
            .set_status(&w_gpu, WorkerStatus::Connected, Some(reg_gpu.session_id))
            .await
            .unwrap();
        let revived_handle = registry
            .session_live_handle(&w_gpu, reg_gpu.session_id)
            .await
            .unwrap();
        assert!(revived_handle.load(Ordering::Acquire));
        assert!(!old_handle.load(Ordering::Acquire));

        // increment_active_tasks / decrement_active_tasks transitions and saturation.
        assert!(matches!(
            registry.increment_active_tasks(&unknown).await,
            Err(GridError::WorkerNotFound(id)) if id == unknown
        ));
        assert!(matches!(
            registry.decrement_active_tasks(&unknown).await,
            Err(GridError::WorkerNotFound(id)) if id == unknown
        ));
        assert_eq!(registry.increment_active_tasks(&w_gpu).await.unwrap(), 1);
        assert_eq!(
            registry.get_worker(w_gpu).await.unwrap().status,
            WorkerStatus::Busy
        );
        assert_eq!(registry.list_available_workers().await.len(), 2);
        assert_eq!(registry.decrement_active_tasks(&w_gpu).await.unwrap(), 0);
        assert_eq!(
            registry.get_worker(w_gpu).await.unwrap().status,
            WorkerStatus::Connected
        );
        assert_eq!(registry.decrement_active_tasks(&w_gpu).await.unwrap(), 0);

        // SpeedBook injects speed:<factor> onto connected workers without duplicating pre-existing tags.
        let key = crate::speed::TaskKey(12345);
        crate::speed::mutate_shared_speed_book(&speed_book, |sb| {
            assert!(sb.record_sample(w_gpu, key, 100, 60));
            assert!(sb.record_sample(w_cpu, key, 200, 60));
            assert!(sb.record_sample(w_tagged, key, 400, 60));
        });
        let all = registry.list_workers().await;
        assert_eq!(all.len(), 3);
        let gpu_info = all.iter().find(|w| w.worker_id == w_gpu).unwrap();
        let cpu_info = all.iter().find(|w| w.worker_id == w_cpu).unwrap();
        let tagged_info = all.iter().find(|w| w.worker_id == w_tagged).unwrap();
        assert!(gpu_info.capabilities.tags.iter().any(|t| t == "speed:1.0"));
        assert!(cpu_info.capabilities.tags.iter().any(|t| t == "speed:2.0"));
        assert_eq!(
            tagged_info
                .capabilities
                .tags
                .iter()
                .filter(|t| t.starts_with("speed:"))
                .count(),
            1
        );

        // Filtering queries, scheduler_snapshot, and counts.
        assert_eq!(registry.list_active_workers().await.len(), 3);
        assert_eq!(registry.list_gpu_workers().await.len(), 1);
        assert_eq!(registry.list_non_gpu_workers().await.len(), 2);
        assert_eq!(
            registry
                .find_eligible_workers(&TaskRequirements::gpu(60))
                .await
                .len(),
            1
        );
        assert_eq!(registry.counts().await, (3, 3, 1));

        // Pause hold-back excludes w_cpu from schedulable_workers while keeping it in registered.
        registry
            .record_pause_holdback(&w_cpu, None)
            .await
            .expect("pause holdback recorded");
        assert_eq!(registry.list_schedulable_workers().await.len(), 2);
        let (sched, reg_all, epoch1) = registry.scheduler_snapshot().await;
        assert_eq!(sched.len(), 2);
        assert_eq!(reg_all.len(), 3);
        assert!(epoch1 >= 3);

        // reap_timed_out_workers (alias of reap_stale_workers) reaps silent workers at Duration::ZERO.
        let reaped = registry.reap_timed_out_workers(Duration::ZERO).await;
        assert_eq!(reaped.len(), 3);
        assert_eq!(registry.counts().await, (3, 0, 0));
        assert!(registry.reap_stale_workers(Duration::ZERO).await.is_empty());
    }
}
