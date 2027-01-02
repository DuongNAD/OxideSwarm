//! Worker TCP client, registration handshake, and communication event loop.
//!
//! # Connection lifecycle
//!
//! One *session* is one registered connection to the Master. Its inbound frames are read by one
//! task per lane, its outbound frames are written by one task per lane, and a single loop in
//! [`WorkerClient::run`]'s helper `run_session` reacts to what arrives. That split matters:
//!
//! * A multi-megabyte `TaskResult` being written no longer stops the worker from reading
//!   (`CancelTask`, `Shutdown`, `HeartbeatAck`), and heartbeats and other control traffic always
//!   go out *between* frames ahead of queued task data (a frame already on the wire cannot be
//!   interleaved on one TCP stream; the Master counts received bytes as liveness meanwhile).
//! * A Master that vanishes without a FIN or RST is noticed by [`crate::heartbeat::IoClock`]: no byte received for
//!   several heartbeat intervals (progress of a bulk upload counts as life, a stalled one does not).
//! * When a session ends, **every task still running is cancelled** and awaited before the worker
//!   reconnects. The Master binds each result to the session the task was assigned in and drops
//!   results from any other, and it has already requeued the work, so letting the old runs finish
//!   would only burn CPU (and battery) on output nobody can receive, and would collide with a
//!   re-dispatch of the same task id (same sandbox directory). Results are therefore never
//!   buffered across reconnects.
//! * A `Shutdown` frame from the Master is a disconnect, not an order for the worker to exit: the
//!   worker waits and reconnects (a restarted Master is the common case). Only the local shutdown
//!   signal ends [`WorkerClient::run`].

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, RwLock, Semaphore};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use uuid::Uuid;

use rusty_grid_core::capabilities::{
    detect_live_mobile_status, suppress_windows_error_dialogs, WorkerCapabilities,
};
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::noise_auth::{NodeKeypair, PublicKey};
use rusty_grid_core::protocol::{ProtocolCapabilities, WireCodec, WorkerMessage};
use rusty_grid_core::task::TaskId;

use crate::backoff::{BackoffConfig, ExponentialBackoff};
use crate::blob_cache::DEFAULT_BLOB_CACHE_MAX_BYTES;
use crate::blob_client::BlobClient;
use crate::gpu::{
    apply_gpu_policy_with_cuda_detailed, probe_real_gpu, GpuNotice, GpuRequest, NoticeLevel,
};
use crate::heartbeat::{spawn_mobile_poller, HeartbeatTracker, MobileTelemetryHandle};
use crate::identity::{default_worker_id_path, load_or_create_worker_id};
use crate::isolation::IsolationLevel;
use crate::process_tree::ProcessPriority;
use crate::runner::{RunnerConfig, TaskRunner, DEFAULT_MAX_OUTPUT_BYTES};
use crate::sandbox::SandboxConfig;
use crate::staging::{OutputLimits, DEFAULT_OUTPUT_LIMIT_BYTES};
use crate::workspace::{WorkspaceLimits, DEFAULT_MAX_WORKSPACES, DEFAULT_WORKSPACE_LIMIT_MB};

mod handover;
mod portal;
mod session;
mod tasks;

pub use handover::{MasterHandoverCallback, MasterHandoverEvent};

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub use portal::fuzzing as portal_fuzzing;
#[allow(unused_imports)]
pub(crate) use portal::is_loopback_master_addr;
use portal::{portal_host_of, url_host};
pub use portal::{
    spawn_worker_redirection_portal, spawn_worker_redirection_portal_with_secret, PortalTarget,
};
pub use session::WorkerStreamMode;
pub use tasks::{compute_effective_resume_grace, MAX_RESUME_OUTBOX_BYTES, RESUME_SAFETY_MARGIN};

#[cfg(test)]
#[allow(unused_imports)]
pub(in crate::client) use {
    crate::runner::{EXIT_CODE_CANCELLED, EXIT_CODE_GENERAL_ERROR},
    portal::*,
    rusty_grid_core::capabilities::MobileLiveStatus,
    rusty_grid_core::protocol::{
        master_features, MasterMessage, MessageReader, MessageTransport, MessageWriter,
        PROTOCOL_VERSION_CURRENT,
    },
    rusty_grid_core::task::{Task, TaskResult, TaskStatus},
    session::*,
    std::net::IpAddr,
    tasks::*,
    tokio::net::TcpStream,
};

/// Execution handle for an actively running task on this worker.
pub struct TaskExecutionHandle {
    pub task_id: TaskId,
    pub cancel_tx: Option<oneshot::Sender<String>>,
    pub abort_handle: tokio::task::AbortHandle,
    pub child_pid: Arc<AtomicU32>,
    pub started_at_epoch_sec: u64,
    /// Which run of `task_id` this is. A task id can be run twice on one worker (a re-dispatch
    /// after a reconnect); the old run's cleanup must only ever remove *its own* table entry.
    pub attempt: u64,
    /// When set, the run's final result is discarded instead of being sent: the run was cancelled
    /// by the worker itself (connection lost, superseded), not by the Master's `CancelTask`, and a
    /// stray exit-130 result would make the Master record the task as cancelled.
    pub suppress_result: Arc<AtomicBool>,
    /// Completion of the run's task, awaited when the run is cancelled so that its process tree,
    /// sandbox directory and concurrency permit are gone before anything replaces it.
    pub join: Option<JoinHandle<()>>,
}

/// Verified remote handover directive received from the master over an authenticated OXS-AUTH v3
/// member session (design 0131 D6, protocol 13).
#[derive(Clone)]
pub struct TakeoverDirective {
    /// Single-use 32-byte handover secret passed to `oxideswarm handover take` on standard input.
    pub handover_secret: rusty_grid_core::noise_auth::RedactedBytes32,
    /// `HOST:PORT` of the old master's encrypted handover data channel.
    pub giver_data_addr: String,
    /// Next handover epoch (`current_epoch + 1`).
    pub next_epoch: u64,
    /// Optional old-master grid `HOST:PORT` for step-7 fallback polling.
    pub old_master_probe_addr: Option<String>,
    /// Pinned master v3 public key authenticated by this worker session (design 0131 D6a).
    pub expected_master_pubkey: Option<rusty_grid_core::noise_auth::PublicKey>,
}

impl std::fmt::Debug for TakeoverDirective {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TakeoverDirective")
            .field("handover_secret", &"[REDACTED]")
            .field("giver_data_addr", &self.giver_data_addr)
            .field("next_epoch", &self.next_epoch)
            .field("old_master_probe_addr", &self.old_master_probe_addr)
            .field(
                "expected_master_pubkey",
                &self
                    .expected_master_pubkey
                    .as_ref()
                    .map(|pk| pk.fingerprint()),
            )
            .finish()
    }
}

/// Callback invoked by an opt-in `--standby-master` worker when it receives an authenticated
/// `MasterMessage::PrepareTakeover` over a v3 member session (design 0131 D6).
#[derive(Clone)]
pub struct StandbyTakeoverCallback(pub Arc<dyn Fn(TakeoverDirective) + Send + Sync>);

impl std::fmt::Debug for StandbyTakeoverCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StandbyTakeoverCallback(..)")
    }
}

/// Thread-safe registry of active tasks executing on the worker.
pub type ActiveTaskTable = Arc<RwLock<HashMap<TaskId, TaskExecutionHandle>>>;

/// Tracks a cancelled run whose child process and sandbox teardown are still finishing
/// asynchronously so a subsequent `AssignTask` for the same `TaskId` waits for teardown
/// before creating a new sandbox (`BUG-53`).
pub(super) struct RetiringTask {
    pub(super) attempt: u64,
    pub(super) abort_handle: tokio::task::AbortHandle,
    pub(super) done_rx: tokio::sync::watch::Receiver<bool>,
}

/// Thread-safe registry of cancelled runs whose teardown is still in flight (`BUG-53`).
pub(super) type RetiringTaskTable = Arc<std::sync::Mutex<HashMap<TaskId, RetiringTask>>>;

/// Protocol capabilities advertised by this worker build.
///
/// [`ProtocolCapabilities::THREE_D`] is advertised only when `rusty_grid_worker` is compiled with
/// the `3d` Cargo feature.
pub fn advertised_protocol_capabilities() -> ProtocolCapabilities {
    #[allow(unused_mut)]
    let mut caps = ProtocolCapabilities::all_supported();
    #[cfg(not(feature = "3d"))]
    caps.remove(ProtocolCapabilities::THREE_D);
    caps
}

/// Default upper bound for establishing the transport to the Master (TCP connect or P2P dial).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimum pause before reconnecting after the Master refused the cluster secret (or demanded one
/// this worker does not have). Retrying faster cannot succeed with the same secret and would only
/// hammer the Master (which itself delays every failed authentication).
pub const AUTH_FAILURE_MIN_BACKOFF: Duration = Duration::from_secs(30);

/// Maximum pre-jitter pause before redialing while the worker is inside its session-resume window
/// (`resume_deadline` set; `SCHED-6`, design 0126 D2; also used during master handover, design
/// 0127). This applies to every worker in the resume window, with or without running tasks, so
/// idle workers also reconnect promptly after a master restart or handover. With a 12 s
/// closed-connection hold on the master, a 1 s cap ensures a worker cut off for 9 s redials by
/// ~10.2 s while keeping the ordinary 10 s backoff cap once the resume window ends.
pub const RESUME_DIAL_PAUSE_MAX: Duration = Duration::from_secs(1);

/// Computes the reconnect dial delay for the next attempt, applying [`RESUME_DIAL_PAUSE_MAX`]
/// while `resume_window_open` is true and preserving any `delay_hint` floor (such as
/// [`AUTH_FAILURE_MIN_BACKOFF`]).
pub(crate) fn reconnect_dial_delay(
    backoff: &mut ExponentialBackoff,
    resume_window_open: bool,
    delay_hint: Option<Duration>,
) -> Duration {
    let mut delay = if resume_window_open {
        backoff.next_delay_with_max(RESUME_DIAL_PAUSE_MAX)
    } else {
        backoff.next_delay()
    };
    if let Some(min_delay) = delay_hint {
        delay = delay.max(min_delay);
    }
    delay
}

type EvacuationHook = Box<dyn Fn() -> Option<String> + Send + Sync>;

static EVACUATION_REASON_HOOK: std::sync::RwLock<Option<EvacuationHook>> =
    std::sync::RwLock::new(None);

/// Registers an external hook for querying an active evacuation reason (e.g. from Android bridge).
pub fn set_evacuation_reason_hook<F: Fn() -> Option<String> + Send + Sync + 'static>(f: F) {
    if let Ok(mut guard) = EVACUATION_REASON_HOOK.write() {
        *guard = Some(Box::new(f));
    }
}

/// Retrieves the active evacuation reason if set by an evacuation hook.
pub fn current_evacuation_reason() -> Option<String> {
    if let Ok(guard) = EVACUATION_REASON_HOOK.read() {
        if let Some(hook) = guard.as_ref() {
            return hook();
        }
    }
    None
}

/// A Master that sends nothing for this many heartbeat intervals is considered gone.
pub const DEAD_PEER_HEARTBEAT_FACTOR: u32 = 4;

/// Floor of the dead-peer timeout, so a 1 s heartbeat interval cannot make the worker twitchy.
pub const MIN_DEAD_PEER_TIMEOUT: Duration = Duration::from_secs(2);

/// How long cancelled tasks get to kill their process tree and clean their sandbox when a
/// session ends, before they are aborted outright.
pub const TASK_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the session loop compares the shared mobile telemetry with what the Master last heard.
pub const MOBILE_TELEMETRY_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// How often a worker that reads its own battery / thermal state (no platform app feeding it)
/// re-reads it.
pub const MOBILE_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Aborts the wrapped task when dropped unless gracefully awaited via [`AbortOnDrop::shutdown_gracefully`].
pub(super) struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    pub(super) fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    pub(super) fn is_finished(&self) -> bool {
        self.0.as_ref().is_none_or(JoinHandle::is_finished)
    }

    async fn shutdown_gracefully(
        mut self,
        stop_tx: &tokio::sync::watch::Sender<bool>,
        timeout: Duration,
    ) {
        let _ = stop_tx.send(true);
        if let Some(handle) = self.0.as_mut() {
            if tokio::time::timeout(timeout, handle).await.is_ok() {
                self.0 = None;
            }
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Configuration options for initializing and connecting a Worker client.
#[derive(Clone)]
pub struct WorkerConfig {
    /// Address of the Master node to connect to (e.g. "127.0.0.1:8088"; the dashboard is on :8080).
    pub master_addr: String,
    /// Optional P2P connection ticket for connecting over iroh QUIC NAT traversal. When
    /// `master_addr` is also set, a failed P2P dial falls back to TCP.
    pub p2p_ticket: Option<String>,
    /// When `true`, builds the worker's iroh P2P endpoint with
    /// `iroh::endpoint::presets::Minimal` (no n0 DERP relay or pkarr/DNS address lookup) so tests
    /// stay off the network. Production defaults to `false` (`presets::N0`); the CLI resolves
    /// `RUSTY_GRID_P2P_MINIMAL`.
    pub p2p_minimal_preset: bool,
    /// Optional custom iroh relay URL (`https://...`). When set, builds the worker's P2P endpoint
    /// with `iroh::RelayMode::Custom(iroh::RelayMap::from(url))` instead of `presets::N0`.
    pub p2p_relay_url: Option<String>,
    /// Worker UUID. If `None`, it is read from `worker_id_file` / the default id file when
    /// persistence is enabled (see [`WorkerConfig::with_persistent_worker_id`]), otherwise generated
    /// once at client initialization; either way it is preserved across reconnects.
    pub worker_id: Option<Uuid>,
    /// File the worker id is persisted in (created with mode 0600). Setting it enables persistence.
    pub worker_id_file: Option<PathBuf>,
    /// Persist the worker id at `worker_id_file`, `RUSTY_GRID_WORKER_ID_FILE`, or
    /// `~/.oxideswarm/worker_id[.<name>]`, in that order. Off by default so that library users and
    /// tests never touch the real home directory; the CLI turns it on.
    pub persist_worker_id: bool,
    /// Optional human-readable worker name override (CLI `--name`).
    pub name: Option<String>,
    /// Optional CPU core count override (CLI `--cores`).
    pub cores: Option<usize>,
    /// Optional total RAM MB override (CLI `--ram-mb`).
    pub ram_mb: Option<u64>,
    /// Explicit physical GPU presence toggle (CLI `--gpu`). `Some(true)` is a request, not a
    /// claim: the worker advertises a real GPU only if its binary has the wgpu engine (feature
    /// `gpu-wgpu`) and an adapter starts, and otherwise advertises none and says why
    /// ([`WorkerClient::gpu_notices`]).
    pub gpu: Option<bool>,
    /// Look for a real GPU even without `--gpu` (the CLI turns this on, unless `--no-gpu`).
    /// Off by default so that library users and tests never get GPU workers they did not ask for;
    /// `RUSTY_GRID_ENABLE_PHYSICAL_GPU=1` has the same effect. Needs the `gpu-wgpu` feature.
    pub auto_detect_gpu: bool,
    /// Explicitly disable all GPU capabilities (CLI `--no-gpu`).
    pub no_gpu: bool,
    /// Whether to advertise simulated GPU compute capabilities (CLI `--simulate-gpu`).
    pub simulate_gpu: bool,
    /// Custom GPU model/device name (CLI `--gpu-name`).
    pub gpu_name: Option<String>,
    /// Maximum concurrent task execution limit (CLI `--max-concurrency`). When unset the worker
    /// leaves one core free (see [`default_max_concurrency`]) so that it never saturates the
    /// machine it shares with its owner.
    pub max_concurrency: Option<usize>,
    /// CPU priority of task processes. `None`: `RUSTY_GRID_TASK_PRIORITY`, else below normal.
    pub process_priority: Option<ProcessPriority>,
    /// How strongly task processes are confined (CLI `--isolation`, default `off`; design 0033).
    /// A level this host cannot enforce makes [`WorkerClient::run`] fail at start-up.
    pub isolation: IsolationLevel,
    /// Additional read-only directories accessible to isolated tasks (`--isolation-read-dir`,
    /// `RUSTY_GRID_ISOLATION_READ_DIRS`, `[worker].isolation_read_dirs`; design 0074).
    pub isolation_read_dirs: Vec<PathBuf>,
    /// Files a confined task must not read even though they are outside the denied home: the
    /// cluster secret file and the config file in use (CLI, with `--isolation`).
    pub protected_files: Vec<std::path::PathBuf>,
    /// Fallback heartbeat interval if not specified by Master in `RegisterAck` (default: 3s).
    pub default_heartbeat_interval: Duration,
    /// Maximum duration to await Master response during registration handshake (default: 5s).
    pub handshake_timeout: Duration,
    /// Maximum duration to establish the transport to the Master: TCP connect or P2P dial
    /// (default: 10s). A hung SYN would otherwise block for the OS timeout (about 2 minutes).
    pub connect_timeout: Duration,
    /// How long the Master may stay completely silent before the connection is dropped and
    /// re-established. `None` (default): [`DEAD_PEER_HEARTBEAT_FACTOR`] heartbeat intervals, at
    /// least [`MIN_DEAD_PEER_TIMEOUT`].
    pub dead_peer_timeout: Option<Duration>,
    /// Shared cluster secret. When set (and `master_public_key` is not set), the worker proves
    /// knowledge of it to the Master (`rusty_grid_core::cluster_auth`) on every connect and
    /// reconnect, TCP and P2P alike, before it sends `Register`, and refuses a Master that cannot
    /// prove it holds the same secret. A worker without a secret or pinned master key only joins
    /// masters that run without authentication.
    pub cluster_secret: Option<ClusterSecret>,
    /// Static per-machine X25519 key pair (`~/.oxideswarm/node.key`) used for the OXS-AUTH v3
    /// (Noise `IK`) handshake when `master_public_key` is configured.
    pub node_key: Option<NodeKeypair>,
    /// Pinned static X25519 public key of the Master (`--master-key`, `RUSTY_GRID_MASTER_KEY`, or
    /// `master_key` in config). When set, the worker authenticates with OXS-AUTH v3 instead of v2.
    pub master_public_key: Option<PublicKey>,
    /// Live battery / thermal state shared with whoever can read it (the Android app, via the JNI
    /// bridge). When set, the worker neither polls the OS itself nor trusts the snapshot taken at
    /// startup: it registers with the handle's state, gates incoming tasks on it, and reports every
    /// change to the Master. When `None` (default) a battery-powered host is polled every
    /// [`MOBILE_POLL_INTERVAL`].
    pub mobile_telemetry: Option<MobileTelemetryHandle>,
    /// Optional categorization tags for worker routing.
    pub tags: Vec<String>,
    /// Base directory for task sandbox isolation.
    pub sandbox_base_dir: Option<PathBuf>,
    /// Whether to keep sandbox directories after task completion.
    pub keep_sandboxes: bool,
    /// Maximum bytes to buffer for stdout and stderr before truncation.
    pub max_output_bytes: usize,
    /// Bound of the blob cache of task input and output files in
    /// `<sandbox base>/cache/blobs` (default: [`DEFAULT_BLOB_CACHE_MAX_BYTES`]).
    pub blob_cache_bytes: u64,
    /// Most bytes of output files (`Task::output_globs`) one task may bring back (default:
    /// [`DEFAULT_OUTPUT_LIMIT_BYTES`]).
    pub output_limit_bytes: u64,
    /// Whether to enable standby HTTP redirection portal on worker node (default: true).
    pub enable_redirection_portal: bool,
    /// Port for standby HTTP redirection portal (default: 8080).
    pub redirection_portal_port: u16,
    /// Wire serialization codec (Bincode or Json, default: Bincode).
    pub wire_codec: WireCodec,
    /// Explicit Blender availability override (CLI `--blender`).
    pub blender: Option<bool>,
    /// Explicitly disable Blender capability (CLI `--no-blender`).
    pub no_blender: bool,
    /// Optional explicit path to Blender executable (CLI `--blender-path`).
    pub blender_path: Option<String>,
    /// Optional explicit Blender version string override (CLI `--blender-version`).
    pub blender_version: Option<String>,
    /// Optional explicit GPU VRAM in MB override (CLI `--vram-mb`).
    pub vram_mb: Option<u64>,
    /// Explicit CUDA availability override (CLI `--cuda`).
    pub cuda: Option<bool>,
    /// Explicitly disable CUDA capability (CLI `--no-cuda`).
    pub no_cuda: bool,
    /// Explicitly disable host battery and mobile capability probing (`RUSTY_GRID_NO_BATTERY`).
    pub no_battery: bool,
    /// Optional operator cap on the worker's session-resume grace window
    /// (`--session-resume-grace-secs` / `RUSTY_GRID_SESSION_RESUME_GRACE_SECS`). `None` uses the
    /// Master's advertised `session-resume=<secs>` bounded by the worker's dead-peer inequality;
    /// `Some(Duration::ZERO)` disables keeping tasks alive across disconnects.
    pub session_resume_grace_cap: Option<Duration>,
    /// Opt-in flag enabling persistent named workspaces (CLI `--workspaces`, design 0039).
    /// Off by default; only when `true` does the worker open its [`crate::workspace::WorkspaceStore`]
    /// at start-up and advertise [`ProtocolCapabilities::WORKSPACES`] in `Register`.
    pub workspaces: bool,
    /// Root directory of the persistent workspace store (CLI `--workspace-root`). When `None`,
    /// uses [`crate::workspace::default_root`].
    pub workspace_root: Option<PathBuf>,
    /// Maximum disk size per workspace in MiB (CLI `--workspace-limit-mb`, default:
    /// [`DEFAULT_WORKSPACE_LIMIT_MB`]).
    pub workspace_limit_mb: u64,
    /// Maximum number of workspaces kept on disk before LRU eviction (CLI `--max-workspaces`,
    /// default: [`DEFAULT_MAX_WORKSPACES`]).
    pub max_workspaces: usize,
    /// Optional URL of rendezvous registry for cross-subnet discovery (`--rendezvous` /
    /// `OXIDESWARM_RENDEZVOUS`).
    pub rendezvous_url: Option<String>,
    /// Optional in-process synthetic task runner (`SCALE-1`).
    pub fake_runner: Option<crate::sim::FakeRunnerConfig>,
    /// Optional simulated link shaping and byte/disconnect instrumentation (`SCALE-1`).
    pub simulated_link: Option<crate::sim::SimulatedLinkConfig>,
    /// Optional local same-user control IPC endpoint (`design 0113` D2).
    pub control_endpoint: Option<crate::control::ControlEndpoint>,
    /// Initial contributor-configured worker limits (`design 0113` D1/D2).
    pub initial_limits: crate::control::WorkerLimitsConfig,
    /// Path to the active config file displayed by `oxideswarm worker status`.
    pub control_config_path: Option<PathBuf>,
    /// Persistence callback invoked by `oxideswarm worker limits set` to update `[worker]` TOML keys.
    pub limit_persist_hook: Option<crate::control::LimitPersistHook>,
    /// Also hand back already-running tasks when an automatic contributor limit holds (`NET-9b`).
    pub hold_ends_tasks: bool,
    /// Interval for re-evaluating automatic contributor limits (default: [`crate::limits::LIMITS_EVAL_INTERVAL`]).
    pub limit_eval_interval: Duration,
    /// Optional battery probe override (for tests; defaults to [`crate::limits::SystemBatteryProbe`] unless `no_battery`).
    pub battery_probe: Option<Arc<dyn crate::limits::BatteryProbe>>,
    /// Optional metered-network probe override (for tests; defaults to [`crate::limits::SystemMeteredNetworkProbe`]).
    pub metered_probe: Option<Arc<dyn crate::limits::MeteredNetworkProbe>>,
    /// Optional host CPU probe override (for tests; defaults to [`crate::limits::SystemHostCpuProbe`]).
    pub cpu_probe: Option<Arc<dyn crate::limits::HostCpuProbe>>,
    /// Optional local wall-clock override (for tests; defaults to [`crate::limits::SystemLocalClock`]).
    pub local_clock: Option<Arc<dyn crate::limits::LocalClock>>,
    /// Optional wake-detection clock override (for tests; defaults to [`crate::heartbeat::SystemWakeClock`]).
    #[doc(hidden)]
    pub wake_clock: Option<Arc<dyn crate::heartbeat::WakeClock>>,
    /// Optional private state file path to persist daily task-hours usage across restarts.
    pub daily_budget_path: Option<PathBuf>,
    /// Optional directory where the daily budget file (`daily-budget.<name>.json` for a named worker,
    /// `daily-budget.json` otherwise; never keyed by the per-process worker id) is stored when `daily_budget_path` is not explicitly specified.
    pub daily_budget_dir: Option<PathBuf>,
    /// Subscribe to OS suspend/resume notifications so the worker drains tasks and sends
    /// `WorkerMessage::Disconnecting { reason: "system sleep" }` before the host sleeps
    /// (`design 0121` D4, `PWR-3`). Enabled by default for real workers; disabled by
    /// [`Self::simulated`] and [`WorkerClient::for_testing`].
    pub enable_os_power_monitor: bool,
    /// Enable the OS idle-sleep assertion (`PWR-4`, `design 0121` D5, `Q115`) so real workers
    /// prevent idle sleep while tasks run on mains power (never on battery). Enabled by default
    /// for real workers; disabled by [`Self::simulated`] and [`WorkerClient::for_testing`].
    pub enable_os_keep_awake: bool,
    /// Optional explicit keep-awake controller override (for tests; overrides
    /// `enable_os_keep_awake`).
    #[doc(hidden)]
    pub keep_awake_controller: Option<Arc<crate::power::KeepAwakeController>>,
    /// Minimum handover epoch already seen for this cluster (design 0127 D5). Any master
    /// announcing a lower `master-epoch` is refused.
    pub initial_master_epoch: u64,
    /// Optional callback invoked once after the first accepted registration on a new master
    /// following an authenticated handover redirect (design 0127 D6; also used by Android AN2).
    pub handover_callback: Option<MasterHandoverCallback>,
    /// Opt-in flag allowing this worker (when authenticated as a v3 member with its own key) to
    /// advertise [`ProtocolCapabilities::STANDBY_MASTER`] and accept `MasterMessage::PrepareTakeover`
    /// (CLI `--standby-master`, `[worker].standby_master = true`, design 0131 D6). Off by default;
    /// can never be toggled remotely.
    pub standby_master: bool,
    /// Optional callback invoked when a `--standby-master` v3 member worker receives
    /// `MasterMessage::PrepareTakeover` (in the CLI, spawns `oxideswarm handover take` detached
    /// from the task process tree and pipes the secret on stdin).
    pub standby_takeover_callback: Option<StandbyTakeoverCallback>,
}

impl std::fmt::Debug for WorkerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerConfig")
            .field("master_addr", &self.master_addr)
            .field("name", &self.name)
            .field("no_battery", &self.no_battery)
            .field("hold_ends_tasks", &self.hold_ends_tasks)
            .field("limit_eval_interval", &self.limit_eval_interval)
            .finish_non_exhaustive()
    }
}

impl WorkerConfig {
    pub fn new(master_addr: impl Into<String>) -> Self {
        Self {
            master_addr: master_addr.into(),
            p2p_ticket: None,
            p2p_minimal_preset: false,
            p2p_relay_url: None,
            worker_id: None,
            worker_id_file: None,
            persist_worker_id: false,
            name: None,
            cores: None,
            ram_mb: None,
            gpu: None,
            auto_detect_gpu: false,
            no_gpu: false,
            simulate_gpu: false,
            gpu_name: None,
            blender: None,
            no_blender: false,
            blender_path: None,
            blender_version: None,
            vram_mb: None,
            cuda: None,
            no_cuda: false,
            no_battery: false,
            session_resume_grace_cap: None,
            workspaces: false,
            workspace_root: None,
            workspace_limit_mb: DEFAULT_WORKSPACE_LIMIT_MB,
            max_workspaces: DEFAULT_MAX_WORKSPACES,
            max_concurrency: None,
            process_priority: None,
            isolation: IsolationLevel::Off,
            isolation_read_dirs: Vec::new(),
            protected_files: Vec::new(),
            default_heartbeat_interval: Duration::from_secs(3),
            handshake_timeout: Duration::from_secs(5),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            dead_peer_timeout: None,
            cluster_secret: None,
            node_key: None,
            master_public_key: None,
            mobile_telemetry: None,
            tags: Vec::new(),
            sandbox_base_dir: None,
            keep_sandboxes: false,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            blob_cache_bytes: DEFAULT_BLOB_CACHE_MAX_BYTES,
            output_limit_bytes: DEFAULT_OUTPUT_LIMIT_BYTES,
            enable_redirection_portal: true,
            redirection_portal_port: 8080,
            wire_codec: WireCodec::default(),
            rendezvous_url: None,
            fake_runner: None,
            simulated_link: None,
            control_endpoint: None,
            initial_limits: crate::control::WorkerLimitsConfig::default(),
            control_config_path: None,
            limit_persist_hook: None,
            hold_ends_tasks: false,
            limit_eval_interval: crate::limits::LIMITS_EVAL_INTERVAL,
            battery_probe: None,
            metered_probe: None,
            cpu_probe: None,
            local_clock: None,
            wake_clock: None,
            daily_budget_path: None,
            daily_budget_dir: None,
            enable_os_power_monitor: true,
            enable_os_keep_awake: true,
            keep_awake_controller: None,
            initial_master_epoch: 0,
            handover_callback: None,
            standby_master: false,
            standby_takeover_callback: None,
        }
    }

    /// Enables or disables `--standby-master` opt-in on this worker (design 0131 D6).
    pub fn with_standby_master(mut self, enable: bool) -> Self {
        self.standby_master = enable;
        self
    }

    /// Sets the handler invoked on `MasterMessage::PrepareTakeover` (design 0131 D6).
    pub fn with_standby_takeover_callback(mut self, callback: StandbyTakeoverCallback) -> Self {
        self.standby_takeover_callback = Some(callback);
        self
    }

    /// Sets the minimum handover epoch already seen for this cluster (`design 0127` D5).
    pub fn with_initial_master_epoch(mut self, epoch: u64) -> Self {
        self.initial_master_epoch = epoch;
        self
    }

    /// Registers a callback invoked once after the worker follows an authenticated master
    /// handover and completes its first accepted registration on the new master (`design 0127` D6).
    pub fn with_handover_callback(mut self, callback: MasterHandoverCallback) -> Self {
        self.handover_callback = Some(callback);
        self
    }

    pub fn with_redirection_portal(mut self, enable: bool) -> Self {
        self.enable_redirection_portal = enable;
        self
    }

    pub fn with_redirection_portal_port(mut self, port: u16) -> Self {
        self.redirection_portal_port = port;
        self
    }

    pub fn with_p2p_ticket(mut self, ticket: impl Into<String>) -> Self {
        self.p2p_ticket = Some(ticket.into());
        self
    }

    /// Selects `iroh::endpoint::presets::Minimal` (no relay or external address lookup) for the
    /// worker's P2P endpoint when `minimal` is `true`, keeping tests off the network while
    /// production keeps `presets::N0` (`false`).
    pub fn with_p2p_minimal_preset(mut self, minimal: bool) -> Self {
        self.p2p_minimal_preset = minimal;
        self
    }

    /// Configures a custom iroh relay URL (`https://...`) so the worker's P2P endpoint uses
    /// `iroh::RelayMode::Custom` instead of `presets::N0`.
    pub fn with_p2p_relay_url(mut self, url: impl Into<String>) -> Self {
        self.p2p_relay_url = Some(url.into());
        self
    }

    /// Sets or clears the optional custom iroh relay URL (`https://...`).
    pub fn with_relay_url(mut self, url: Option<String>) -> Self {
        self.p2p_relay_url = url;
        self
    }

    /// Sets or clears the optional HTTP rendezvous registry URL (`http://...`).
    pub fn with_rendezvous_url(mut self, url: Option<String>) -> Self {
        self.rendezvous_url = url;
        self
    }

    pub fn with_worker_id(mut self, id: Uuid) -> Self {
        self.worker_id = Some(id);
        self
    }

    /// Persists the worker id in `path` (and enables persistence).
    pub fn with_worker_id_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.worker_id_file = Some(path.into());
        self.persist_worker_id = true;
        self
    }

    /// Keeps the worker id across restarts: in `RUSTY_GRID_WORKER_ID_FILE` if set, otherwise in
    /// `~/.oxideswarm/worker_id` (`worker_id.<name>` for a worker with an explicit name, so
    /// several named workers on one machine stay distinct). If the file cannot be used the worker
    /// warns and runs with an id that lasts only as long as the process.
    pub fn with_persistent_worker_id(mut self) -> Self {
        self.persist_worker_id = true;
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_cores(mut self, cores: usize) -> Self {
        self.cores = Some(cores);
        self
    }

    pub fn with_ram_mb(mut self, ram_mb: u64) -> Self {
        self.ram_mb = Some(ram_mb);
        self
    }

    pub fn with_gpu(mut self, gpu: bool) -> Self {
        self.gpu = Some(gpu);
        self
    }

    /// Looks for a real GPU at start-up even without `--gpu` (see [`WorkerConfig::auto_detect_gpu`]).
    pub fn with_gpu_autodetect(mut self, auto_detect: bool) -> Self {
        self.auto_detect_gpu = auto_detect;
        self
    }

    pub fn with_no_gpu(mut self, no_gpu: bool) -> Self {
        self.no_gpu = no_gpu;
        self
    }

    pub fn with_simulate_gpu(mut self, simulate_gpu: bool) -> Self {
        self.simulate_gpu = simulate_gpu;
        self
    }

    pub fn with_gpu_name(mut self, name: impl Into<String>) -> Self {
        self.gpu_name = Some(name.into());
        self
    }

    pub fn with_blender(mut self, blender: bool) -> Self {
        self.blender = Some(blender);
        self
    }

    pub fn with_no_blender(mut self, no_blender: bool) -> Self {
        self.no_blender = no_blender;
        self
    }

    pub fn with_blender_path(mut self, path: impl Into<String>) -> Self {
        self.blender_path = Some(path.into());
        self
    }

    pub fn with_blender_version(mut self, version: impl Into<String>) -> Self {
        self.blender_version = Some(version.into());
        self
    }

    pub fn with_vram_mb(mut self, vram_mb: u64) -> Self {
        self.vram_mb = Some(vram_mb);
        self
    }

    pub fn with_cuda(mut self, cuda: bool) -> Self {
        self.cuda = Some(cuda);
        self
    }

    pub fn with_no_cuda(mut self, no_cuda: bool) -> Self {
        self.no_cuda = no_cuda;
        self
    }

    pub fn with_no_battery(mut self, no_battery: bool) -> Self {
        self.no_battery = no_battery;
        self
    }

    pub fn with_max_concurrency(mut self, max: usize) -> Self {
        self.max_concurrency = Some(max);
        self
    }

    pub fn with_process_priority(mut self, priority: ProcessPriority) -> Self {
        self.process_priority = Some(priority);
        self
    }

    pub fn with_isolation(mut self, level: IsolationLevel) -> Self {
        self.isolation = level;
        self
    }

    pub fn with_isolation_read_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.isolation_read_dirs = dirs;
        self
    }

    pub fn with_protected_files(mut self, files: Vec<std::path::PathBuf>) -> Self {
        self.protected_files = files;
        self
    }

    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Overrides how long a completely silent Master is tolerated before the worker reconnects.
    pub fn with_dead_peer_timeout(mut self, timeout: Duration) -> Self {
        self.dead_peer_timeout = Some(timeout);
        self
    }

    /// Makes the worker authenticate to the Master with `secret` before registering.
    pub fn with_cluster_secret(mut self, secret: ClusterSecret) -> Self {
        self.cluster_secret = Some(secret);
        self
    }

    /// Sets the worker's static X25519 key pair for OXS-AUTH v3 (Noise `IK`).
    pub fn with_node_key(mut self, node_key: NodeKeypair) -> Self {
        self.node_key = Some(node_key);
        self
    }

    /// Sets the Master's pinned static X25519 public key for OXS-AUTH v3 (Noise `IK`).
    pub fn with_master_public_key(mut self, master_public_key: PublicKey) -> Self {
        self.master_public_key = Some(master_public_key);
        self
    }

    /// Configures both the worker's `node.key` and the Master's pinned public key for OXS-AUTH v3.
    pub fn with_v3_auth(mut self, node_key: NodeKeypair, master_public_key: PublicKey) -> Self {
        self.node_key = Some(node_key);
        self.master_public_key = Some(master_public_key);
        self
    }

    /// Lets a platform app feed live battery / thermal state into the running worker.
    pub fn with_mobile_telemetry(mut self, handle: MobileTelemetryHandle) -> Self {
        self.mobile_telemetry = Some(handle);
        self
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    pub fn with_sandbox_base_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.sandbox_base_dir = Some(path.into());
        self
    }

    pub fn with_keep_sandboxes(mut self, keep: bool) -> Self {
        self.keep_sandboxes = keep;
        self
    }

    pub fn with_max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes;
        self
    }

    pub fn with_blob_cache_bytes(mut self, bytes: u64) -> Self {
        self.blob_cache_bytes = bytes;
        self
    }

    pub fn with_output_limit_bytes(mut self, bytes: u64) -> Self {
        self.output_limit_bytes = bytes;
        self
    }

    pub fn with_wire_codec(mut self, codec: WireCodec) -> Self {
        self.wire_codec = codec;
        self
    }

    /// Caps how long the worker keeps running tasks alive across a disconnect
    /// (`Some(Duration::ZERO)` disables session resume on the worker; `None` uses the Master's
    /// advertised window bounded by the worker's dead-peer inequality).
    pub fn with_session_resume_grace_cap(mut self, cap: Option<Duration>) -> Self {
        self.session_resume_grace_cap = cap;
        self
    }

    /// Enables or disables persistent named workspaces on this worker (`--workspaces`).
    pub fn with_workspaces(mut self, enable: bool) -> Self {
        self.workspaces = enable;
        self
    }

    /// Overrides the root directory of the persistent workspace store (`--workspace-root`).
    pub fn with_workspace_root(mut self, root: Option<PathBuf>) -> Self {
        self.workspace_root = root;
        self
    }

    /// Sets the per-workspace disk quota in MiB (`--workspace-limit-mb`).
    pub fn with_workspace_limit_mb(mut self, limit_mb: u64) -> Self {
        self.workspace_limit_mb = limit_mb;
        self
    }

    /// Sets the maximum number of workspaces kept on disk before LRU eviction (`--max-workspaces`).
    pub fn with_max_workspaces(mut self, max: usize) -> Self {
        self.max_workspaces = max;
        self
    }

    /// Configures an in-process synthetic runner for simulated worker fleets (`SCALE-1`).
    pub fn with_fake_runner(mut self, fake: crate::sim::FakeRunnerConfig) -> Self {
        self.fake_runner = Some(fake);
        self
    }

    /// Configures simulated link shaping and instrumentation for the worker connection (`SCALE-1`).
    pub fn with_simulated_link(mut self, link: crate::sim::SimulatedLinkConfig) -> Self {
        self.simulated_link = Some(link);
        self
    }

    /// Configures the local same-user control endpoint served while the worker runs.
    pub fn with_control_endpoint(
        mut self,
        endpoint: Option<crate::control::ControlEndpoint>,
    ) -> Self {
        self.control_endpoint = endpoint;
        self
    }

    /// Configures the initial contributor limits state (`design 0113` D1/D2).
    pub fn with_initial_limits(mut self, limits: crate::control::WorkerLimitsConfig) -> Self {
        self.hold_ends_tasks = limits.hold_ends_tasks;
        self.initial_limits = limits;
        self
    }

    /// Records the configuration file path reported by `worker status` / `limits`.
    pub fn with_control_config_path(mut self, path: Option<PathBuf>) -> Self {
        self.control_config_path = path;
        self
    }

    /// Registers a persistence callback invoked when `limits set` mutates `[worker]` settings.
    pub fn with_limit_persist_hook(
        mut self,
        hook: Option<crate::control::LimitPersistHook>,
    ) -> Self {
        self.limit_persist_hook = hook;
        self
    }

    /// Configures `--hold-ends-tasks`: hand back running tasks on automatic limit holds (`NET-9b`).
    pub fn with_hold_ends_tasks(mut self, enabled: bool) -> Self {
        self.hold_ends_tasks = enabled;
        self.initial_limits.hold_ends_tasks = enabled;
        self
    }

    /// Overrides the periodic evaluation cadence for automatic contributor limits.
    pub fn with_limit_eval_interval(mut self, interval: Duration) -> Self {
        self.limit_eval_interval = interval;
        self
    }

    /// Injects a custom [`BatteryProbe`] (used by `net9b` integration tests).
    pub fn with_battery_probe(
        mut self,
        probe: Option<Arc<dyn crate::limits::BatteryProbe>>,
    ) -> Self {
        self.battery_probe = probe;
        self
    }

    /// Injects a custom [`MeteredNetworkProbe`] (used by `net9b` integration tests).
    pub fn with_metered_probe(
        mut self,
        probe: Option<Arc<dyn crate::limits::MeteredNetworkProbe>>,
    ) -> Self {
        self.metered_probe = probe;
        self
    }

    /// Injects a custom [`HostCpuProbe`] (used by `net9b` integration tests).
    pub fn with_cpu_probe(mut self, probe: Option<Arc<dyn crate::limits::HostCpuProbe>>) -> Self {
        self.cpu_probe = probe;
        self
    }

    /// Injects a custom [`LocalClock`] (used by `net9b` integration tests).
    pub fn with_local_clock(mut self, clock: Option<Arc<dyn crate::limits::LocalClock>>) -> Self {
        self.local_clock = clock;
        self
    }

    /// Injects a custom [`crate::heartbeat::WakeClock`] (used by `PWR-2` wake-detection tests).
    #[doc(hidden)]
    pub fn with_wake_clock(mut self, clock: Option<Arc<dyn crate::heartbeat::WakeClock>>) -> Self {
        self.wake_clock = clock;
        self
    }

    /// Sets the private state file path for persisting daily contributor task-hours across restarts.
    pub fn with_daily_budget_path(mut self, path: Option<PathBuf>) -> Self {
        self.daily_budget_path = path;
        self
    }

    /// Sets the directory in which the daily budget file (`daily-budget.<name>.json` or `daily-budget.json`)
    /// is stored when [`Self::with_daily_budget_path`] is not set.
    pub fn with_daily_budget_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.daily_budget_dir = dir;
        self
    }

    /// Enables or disables the OS system sleep/wake notification listener (`design 0121` D4).
    pub fn with_os_power_monitor(mut self, enable: bool) -> Self {
        self.enable_os_power_monitor = enable;
        self
    }

    /// Enables or disables the OS keep-awake idle-sleep assertion backend (`design 0121` D5).
    pub fn with_os_keep_awake(mut self, enable: bool) -> Self {
        self.enable_os_keep_awake = enable;
        self
    }

    /// Injects a custom [`crate::power::KeepAwakeController`] (used by `PWR-4` tests).
    #[doc(hidden)]
    pub fn with_keep_awake_controller(
        mut self,
        controller: Arc<crate::power::KeepAwakeController>,
    ) -> Self {
        self.keep_awake_controller = Some(controller);
        self
    }

    /// Builds a baseline simulated worker config with host hardware probes and portals disabled.
    pub fn simulated(
        master_addr: impl Into<String>,
        name: Option<String>,
        cores: Option<usize>,
        fake_runner: crate::sim::FakeRunnerConfig,
        simulated_link: Option<crate::sim::SimulatedLinkConfig>,
    ) -> Self {
        let mut config = Self::new(master_addr)
            .with_name(name.unwrap_or_else(|| "sim-worker".to_string()))
            .with_cores(cores.unwrap_or(4))
            .with_ram_mb(4096)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false)
            .with_os_keep_awake(false)
            .with_fake_runner(fake_runner);
        config.enable_redirection_portal = false;
        if let Some(link) = simulated_link {
            config = config.with_simulated_link(link);
        }
        config
    }
}

/// Concurrent tasks a worker runs by default on a machine with `detected_cores` cores: one less
/// than the cores, never fewer than one. A build or compute job on every core would starve the
/// owner's own work on the phone, the gaming PC or the Mac.
pub fn default_max_concurrency(detected_cores: usize) -> usize {
    detected_cores.saturating_sub(1).max(1)
}

/// File name of the persisted daily task-hours budget: keyed by the worker name when named, one
/// stable file per state directory when unnamed. It is never keyed by the worker id, because an
/// unnamed worker gets a fresh id per process and the cap would reset on every restart.
fn daily_budget_file_name(name: Option<&str>) -> String {
    match name
        .map(crate::identity::sanitize_name)
        .filter(|n| !n.is_empty())
    {
        Some(n) => format!("daily-budget.{n}.json"),
        None => "daily-budget.json".to_string(),
    }
}

/// Picks the worker id: explicit id, then the persisted one, then a fresh random one.
fn resolve_worker_id(config: &WorkerConfig) -> Uuid {
    if let Some(id) = config.worker_id {
        return id;
    }
    if config.persist_worker_id || config.worker_id_file.is_some() {
        let path = config
            .worker_id_file
            .clone()
            .or_else(|| default_worker_id_path(config.name.as_deref()));
        match path {
            Some(path) => {
                if let Some(id) = load_or_create_worker_id(&path) {
                    info!(
                        worker_id = %id,
                        path = %path.display(),
                        "Using the persistent worker id (several workers on one machine need distinct --name values, or they would share it)"
                    );
                    return id;
                }
                warn!(
                    path = %path.display(),
                    "Could not persist the worker id; using one that lasts only until this process exits"
                );
            }
            None => warn!(
                "No home directory to keep the worker id in (set RUSTY_GRID_WORKER_ID_FILE); using one that lasts only until this process exits"
            ),
        }
    }
    Uuid::new_v4()
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CachedLimitProbes {
    pub(super) battery: crate::limits::BatteryStatus,
    pub(super) metered: crate::limits::MeteredStatus,
    pub(super) host_cpu_pct: Option<f32>,
}

impl Default for CachedLimitProbes {
    fn default() -> Self {
        Self {
            battery: crate::limits::BatteryStatus::Unknown,
            metered: crate::limits::MeteredStatus::Unknown,
            host_cpu_pct: None,
        }
    }
}

/// Autonomous Worker client managing connection, registration, task execution, and communication with Master.
pub struct WorkerClient {
    config: WorkerConfig,
    worker_id: Uuid,
    capabilities: WorkerCapabilities,
    /// What start-up had to say about the GPU (see [`WorkerClient::gpu_notices`]).
    gpu_notices: Vec<GpuNotice>,
    /// Live whole-card free-VRAM monitor for discrete NVIDIA GPUs (`FEAT-9b`, design 0129).
    gpu_memory_monitor: Option<crate::gpu_memory::GpuMemoryMonitor>,
    active_tasks: Arc<AtomicUsize>,
    heartbeat_tracker: Arc<HeartbeatTracker>,
    backoff_config: BackoffConfig,
    runner: Arc<TaskRunner>,
    active_task_table: ActiveTaskTable,
    retiring_tasks: RetiringTaskTable,
    concurrency_semaphore: Arc<Semaphore>,
    master_beacon: Arc<RwLock<Option<rusty_grid_core::discovery::MasterBeacon>>>,
    /// Live battery / thermal state; `capabilities.mobile` is only the snapshot taken at startup.
    mobile: MobileTelemetryHandle,
    /// True when the platform app feeds `mobile`, so the worker must not poll the OS itself.
    mobile_fed_externally: bool,
    /// Optional delay before sending the session's initial `MobileTelemetry` after `RegisterAck`
    /// (used by integration tests to simulate slow LTE / relay round trips).
    initial_telemetry_delay: Duration,
    /// Base directory the runner creates `<task id>` sandboxes in.
    sandbox_base_dir: PathBuf,
    /// Source of [`TaskExecutionHandle::attempt`].
    next_attempt: Arc<AtomicU64>,
    /// The last few task ids the Master cancelled before this worker had heard of them, oldest
    /// first: an `AssignTask` for one of them that arrives later is refused, not run.
    cancelled_unseen: std::sync::Mutex<VecDeque<TaskId>>,
    /// Set when the last session ended because the Master announced its own shutdown.
    master_shutdown_announced: bool,
    /// Whether the Master of the current connection announced that it understands
    /// `WorkerMessage::MobileTelemetry` (see `rusty_grid_core::protocol::master_features`). A
    /// Master built before that variant existed treats it as a corrupt frame and drops the worker.
    master_takes_mobile_telemetry: AtomicBool,
    /// Whether the Master of the current connection announced a blob store
    /// (`master_features::BLOBS`): only then are task inputs fetched and outputs uploaded.
    master_has_blobs: AtomicBool,
    /// Intersection of `ProtocolCapabilities` advertised by this worker and acknowledged by the
    /// Master in the current connection's `RegisterAck` (`features & all_supported()`).
    negotiated_features: AtomicU64,
    /// Protocol version echoed by the Master in the current connection's `RegisterAck`.
    negotiated_protocol_version: AtomicU32,
    /// The blob requester of the current session, if its Master has a blob store.
    blob_client: Arc<std::sync::RwLock<Option<Arc<BlobClient>>>>,
    /// Current session's outbound data channel (`Some` while `run_session` is active).
    session_data_tx: Arc<std::sync::RwLock<Option<mpsc::Sender<WorkerMessage>>>>,
    /// Current session's dedicated low-priority live-output channel (`Some` while `run_session`
    /// is active), strictly isolated from `session_data_tx` (design 0109 D2).
    session_live_tx: Arc<std::sync::RwLock<Option<mpsc::Sender<WorkerMessage>>>>,
    /// `session-resume=<secs>` negotiated in the current session's `RegisterAck` (`0` if disabled).
    current_session_hold_secs: Arc<AtomicU64>,
    /// `session-resume=<secs>` negotiated in the most recent connected session.
    last_negotiated_hold_secs: AtomicU64,
    /// Heartbeat interval (in milliseconds) from the most recent `RegisterAck`.
    last_heartbeat_interval_ms: AtomicU64,
    /// True while disconnected within an active session-resume grace window.
    resume_window_active: Arc<AtomicBool>,
    /// Deadline and origin of the active session-resume grace window (renewed on authenticated
    /// `[oxs-moving v1]` answers up to 5 minutes from disconnect, design 0127 D6).
    resume_window: handover::ResumeWindowState,
    /// Outbox for checkpoints and completed task results produced while disconnected within the
    /// session-resume grace window.
    pending_resume_outbox: Arc<std::sync::Mutex<tasks::PendingResumeOutbox>>,
    /// Local pause/resume & contributor-limits control state (`design 0113` D2).
    control: Arc<crate::control::ControlHandle>,
    /// Why the initial contributor limits were rejected; `run` refuses to start with it.
    initial_limits_error: Option<String>,
    /// Set by `run_session` when a pause-resume asks for an immediate reconnect without backoff.
    resume_reconnect_pending: AtomicBool,
    /// Set by `run_session` when `WakeDetector` (`PWR-2`) detects a wall-clock jump > 2x heartbeat
    /// interval so `WorkerClient::run` drops backoff and reconnects immediately.
    wake_reconnect_pending: AtomicBool,
    /// Pending detected wake jump to report on the next successful `Register` log (`PWR-2`).
    pending_wake_jump: std::sync::Mutex<Option<Duration>>,
    /// Most recently reported wake jump duration in milliseconds (`0` if none reported yet).
    last_reported_wake_jump_ms: AtomicU64,
    /// Clock source for [`crate::heartbeat::WakeDetector`] (`PWR-2`).
    wake_clock: Arc<dyn crate::heartbeat::WakeClock>,
    /// Optional injected power-event channel (used by tests; overrides the OS power listener).
    power_events_rx: Option<mpsc::Receiver<crate::power::SystemPowerEvent>>,
    /// True after `SystemPowerEvent::WillSleep` until `DidWake`, `SleepCancelled`, or safety timeout.
    host_sleeping: bool,
    /// Set by `run_session` when `SystemPowerEvent::DidWake` arrives during an active session so
    /// the supervisor drops the stale connection and reconnects immediately without backoff.
    power_wake_reconnect_pending: AtomicBool,
    /// Safety fallback timeout while `host_sleeping == true` in case the OS omits a wake notice.
    sleep_wait_safety_timeout: Duration,
    /// Keep-awake-while-working assertion controller (`design 0121` D5, `PWR-4`, `Q115`).
    pub(super) keep_awake: Arc<crate::power::KeepAwakeController>,
    /// Stateful D1 limits evaluator (30 s CPU averager + daily task-hours budget + weekly hours).
    limits_evaluator: Arc<std::sync::Mutex<crate::limits::LimitsEvaluator>>,
    /// Wakes `run_session` after completed tasks record daily runtime or background probes refresh.
    limits_reeval_notify: Arc<tokio::sync::Notify>,
    /// Wakes the background OS probe poller when limits change.
    probe_refresh_notify: Arc<tokio::sync::Notify>,
    /// Monotonic start instant of the most recently launched task (for CPU tree start grace).
    last_task_start: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// Resolved daily task-hours persistence file path (`None` when persistence is disabled).
    #[cfg(test)]
    daily_budget_path: Option<PathBuf>,
    cached_limit_probes: Arc<std::sync::Mutex<CachedLimitProbes>>,
    battery_probe: Option<Arc<dyn crate::limits::BatteryProbe>>,
    metered_probe: Arc<dyn crate::limits::MeteredNetworkProbe>,
    cpu_probe: Option<Arc<dyn crate::limits::HostCpuProbe>>,
    local_clock: Arc<dyn crate::limits::LocalClock>,
    #[cfg(feature = "p2p")]
    p2p_endpoint: Arc<tokio::sync::Mutex<Option<iroh::Endpoint>>>,
    #[cfg(feature = "p2p")]
    p2p_conn: Arc<tokio::sync::RwLock<Option<iroh::endpoint::Connection>>>,
    /// Consecutive failed P2P dials (reset by a successful one).
    #[cfg(feature = "p2p")]
    p2p_failures: AtomicU32,
    /// Master handover epoch & authenticated redirect state machine (design 0127 D5-D6).
    handover: std::sync::Mutex<handover::WorkerHandoverState>,
    /// `true` iff the current active session authenticated via OXS-AUTH v3 (member key), never
    /// cluster-secret-only or open (gates `STANDBY_MASTER` / `PrepareTakeover`, design 0131 D6).
    pub(super) session_is_v3_member: AtomicBool,
    /// Peer TCP socket address of the current live session (`None` when disconnected or connected
    /// over P2P). Used by `handle_prepare_takeover` instead of startup `config.master_addr` so a
    /// second handover or `--master auto` always dials the current master.
    pub(super) live_master_tcp_peer: std::sync::RwLock<Option<std::net::SocketAddr>>,
}

/// Task runner tasks are spawned and hold a clone of `active_task_table`, so they would outlive a
/// dropped `WorkerClient` (for example when a caller aborts the task running `WorkerClient::run`)
/// and keep child processes alive in the background. Dropping `WorkerClient` signals any remaining
/// active runs to stop via their cancellation channel and drains them asynchronously so their
/// process trees and sandboxes clean up off the runtime thread before falling back to `abort()`.
impl Drop for WorkerClient {
    fn drop(&mut self) {
        if let Ok(mut retiring) = self.retiring_tasks.lock() {
            for (_, entry) in retiring.drain() {
                entry.abort_handle.abort();
            }
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            if let Ok(mut lock) = self.active_task_table.try_write() {
                for (_, handle) in lock.drain() {
                    if let Some(join) = Self::begin_stop(handle, "WorkerClient dropped") {
                        join.abort();
                    }
                }
            }
            return;
        };
        let mut joins = Vec::new();
        if let Ok(mut lock) = self.active_task_table.try_write() {
            for (_, handle) in lock.drain() {
                if let Some(join) = Self::begin_stop(handle, "WorkerClient dropped") {
                    joins.push(join);
                }
            }
        } else {
            let table = Arc::clone(&self.active_task_table);
            rt.spawn(async move {
                let handles: Vec<TaskExecutionHandle> = {
                    let mut lock = table.write().await;
                    lock.drain().map(|(_, h)| h).collect()
                };
                let joins: Vec<JoinHandle<()>> = handles
                    .into_iter()
                    .filter_map(|h| Self::begin_stop(h, "WorkerClient dropped"))
                    .collect();
                let deadline = tokio::time::Instant::now() + TASK_DRAIN_TIMEOUT;
                for mut join in joins {
                    if tokio::time::timeout_at(deadline, &mut join).await.is_err() {
                        join.abort();
                    }
                }
            });
            return;
        }
        if !joins.is_empty() {
            rt.spawn(async move {
                let deadline = tokio::time::Instant::now() + TASK_DRAIN_TIMEOUT;
                for mut join in joins {
                    if tokio::time::timeout_at(deadline, &mut join).await.is_err() {
                        join.abort();
                    }
                }
            });
        }
    }
}

/// What the worker advertises in `WorkerCapabilities::tags`: its system tags (`os:`, `arch:`, see
/// `rusty_grid_core::placement`), its effective task concurrency (`slots:<n>`), its isolation
/// level (`iso:<level>`), its probed host tools (`tool:<name>`), the extensions it understands
/// (`ext:<id>`, design 0082), then the
/// configured user tags that are not among them.
///
/// On Windows, when the worker process is elevated (`elevated_on_windows`) and `isolation` is
/// `Fs` or `FsNet`, `"tool:cargo"` is omitted because opening `NUL` (`\??\NUL`, used by
/// `Stdio::null()` inside `cargo`) fails with `Access is denied (os error 5)` inside an
/// AppContainer under an elevated logon session (design 0033 D4).
fn advertised_tags(
    user_tags: &[String],
    slots: usize,
    isolation: IsolationLevel,
    tool_tags: &[String],
    elevated_on_windows: bool,
) -> Vec<String> {
    let drop_cargo = elevated_on_windows && isolation != IsolationLevel::Off;
    let mut tags = rusty_grid_core::placement::system_tags();
    tags.push(format!(
        "{}{}",
        rusty_grid_core::placement::SLOTS_TAG_PREFIX,
        slots.max(1)
    ));
    tags.push(isolation.tag());
    for tag in tool_tags {
        if drop_cargo && tag == "tool:cargo" {
            continue;
        }
        if tag.starts_with(rusty_grid_core::placement::TOOL_TAG_PREFIX) && !tags.contains(tag) {
            tags.push(tag.clone());
        }
    }
    // One `ext:<id>` tag per extension this build understands (design 0082 D4).
    for tag in rusty_grid_core::task::worker_extension_tags() {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    for tag in user_tags {
        if !tags.contains(tag)
            && !tag.starts_with(rusty_grid_core::placement::SLOTS_TAG_PREFIX)
            && !tag.starts_with(rusty_grid_core::placement::TOOL_TAG_PREFIX)
            && !tag.starts_with(rusty_grid_core::placement::EXT_TAG_PREFIX)
        {
            tags.push(tag.clone());
        }
    }
    tags
}

/// `RUSTY_GRID_ENABLE_PHYSICAL_GPU=1`: look for a real GPU without `--gpu` (the library-level
/// opt-in; the CLI always looks unless `--no-gpu`).
fn physical_gpu_requested_by_env() -> bool {
    std::env::var("RUSTY_GRID_ENABLE_PHYSICAL_GPU").as_deref() == Ok("1")
}

impl WorkerClient {
    /// Initializes a new WorkerClient, detecting host hardware and honoring CLI overrides.
    pub fn new(config: WorkerConfig) -> Self {
        suppress_windows_error_dialogs();
        let worker_id = resolve_worker_id(&config);
        let overrides = rusty_grid_core::capabilities::HardwareOverrides {
            name: config.name.clone(),
            cores: config.cores,
            ram_mb: config.ram_mb,
            gpu: config.gpu,
            no_gpu: config.no_gpu,
            simulate_gpu: config.simulate_gpu,
            gpu_name: config.gpu_name.clone(),
            blender: config.blender,
            no_blender: config.no_blender,
            blender_path: config.blender_path.clone(),
            blender_version: config.blender_version.clone(),
            vram_mb: config.vram_mb,
            cuda: config.cuda,
            no_cuda: config.no_cuda,
            no_battery: config.no_battery,
        };
        let mut capabilities = WorkerCapabilities::detect_with_overrides(overrides);
        let concurrency_permits = config
            .max_concurrency
            .unwrap_or_else(|| {
                // Cores the owner named (`--cores`) are capacity they chose to offer; only the
                // detected count gets the headroom.
                if config.cores.is_some() {
                    capabilities.cpu_cores
                } else {
                    default_max_concurrency(capabilities.cpu_cores)
                }
            })
            .max(1);
        let tool_tags = capabilities.tags.clone();
        let elevated_on_windows = {
            #[cfg(windows)]
            {
                crate::isolation::windows::is_process_elevated()
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        if elevated_on_windows && config.isolation != IsolationLevel::Off {
            warn!(
                worker_id = %worker_id,
                isolation = %config.isolation,
                "Worker is running under an elevated Windows token with --isolation {}; cargo and other programs that open NUL (\\??\\NUL) will fail with Access is denied (os error 5) because the elevated logon session's DosDevices directory has no ACE for CurrentUser. Run the worker non-elevated; dropping tool:cargo from advertised tags",
                config.isolation
            );
        }
        capabilities = capabilities.with_tags(advertised_tags(
            &config.tags,
            concurrency_permits,
            config.isolation,
            &tool_tags,
            elevated_on_windows,
        ));
        let (gpu_notices, gpu_memory_monitor) =
            Self::configure_gpu_capabilities(&config, &mut capabilities);

        let (mobile, mobile_fed_externally) = match config.mobile_telemetry.clone() {
            Some(handle) => {
                // The app may only learn the live readings after the worker is built, or may have
                // pushed them before it existed; either way fill the gaps with what the OS probe
                // found (descriptors) rather than advertising nothing.
                match (handle.snapshot(), capabilities.mobile.as_ref()) {
                    (None, probed) => handle.set(probed.cloned()),
                    (Some(_), Some(probed)) => handle.fill_unknown_descriptors(probed),
                    (Some(_), None) => {}
                }
                (handle, true)
            }
            None => (
                MobileTelemetryHandle::new(capabilities.mobile.clone()),
                false,
            ),
        };

        let active_tasks = Arc::new(AtomicUsize::new(0));
        let heartbeat_tracker = Arc::new(HeartbeatTracker::new(Arc::clone(&active_tasks)));

        let mut sandbox_cfg = SandboxConfig::default();
        if let Some(ref sb) = config.sandbox_base_dir {
            sandbox_cfg.base_dir = sb.clone();
        }
        sandbox_cfg.keep_sandboxes = config.keep_sandboxes;
        let sandbox_base_dir = sandbox_cfg.base_dir.clone();

        let mut runner_cfg = RunnerConfig::new(sandbox_cfg)
            .with_max_output_bytes(config.max_output_bytes)
            .with_blob_cache_bytes(config.blob_cache_bytes)
            .with_blender_path(config.blender_path.clone())
            .with_output_limits(OutputLimits {
                max_bytes: config.output_limit_bytes,
                ..OutputLimits::default()
            });
        if let Some(priority) = config.process_priority {
            runner_cfg = runner_cfg.with_process_priority(priority);
        }
        let host_dirs = crate::isolation::HostDirs::detect()
            .with_extra_read_only_dirs(config.isolation_read_dirs.clone());
        runner_cfg = runner_cfg
            .with_isolation(config.isolation)
            .with_host_dirs(host_dirs)
            .with_protected_files(config.protected_files.clone())
            .with_workspaces(config.workspaces)
            .with_workspace_root(config.workspace_root.clone())
            .with_workspace_limits(WorkspaceLimits {
                limit_mb: config.workspace_limit_mb,
                max_workspaces: config.max_workspaces,
                ..WorkspaceLimits::default()
            })
            .with_fake_runner(config.fake_runner.clone());
        let runner = Arc::new(TaskRunner::new(worker_id, capabilities.clone(), runner_cfg));
        let active_task_table = Arc::new(RwLock::new(HashMap::new()));
        let retiring_tasks = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let concurrency_semaphore = Arc::new(Semaphore::new(concurrency_permits));

        let initial_beacon = if config.p2p_ticket.is_none()
            && !config.master_addr.is_empty()
            && !config.master_addr.eq_ignore_ascii_case("auto")
            && !config.master_addr.starts_with("auto:")
        {
            portal_host_of(config.master_addr.trim()).map(|host| {
                rusty_grid_core::discovery::MasterBeacon::new(
                    config.master_addr.clone(),
                    format!("http://{}:8080", url_host(&host)),
                    "KnownMaster",
                    0,
                )
            })
        } else {
            None
        };
        let master_beacon = Arc::new(RwLock::new(initial_beacon));

        if config.no_battery {
            warn!(
                worker_id = %worker_id,
                "Host battery and thermal protection is disabled (no_battery=true); this worker will accept tasks regardless of battery level or thermal state"
            );
        }
        if config.p2p_minimal_preset {
            warn!(
                worker_id = %worker_id,
                "P2P minimal preset is enabled (p2p_minimal_preset=true); DERP relay and pkarr/DNS address lookup are disabled"
            );
        }

        info!(
            worker_id = %worker_id,
            name = %capabilities.name,
            cpu_cores = capabilities.cpu_cores,
            ram_mb = capabilities.ram_mb,
            has_gpu = capabilities.has_gpu,
            is_simulated_gpu = capabilities.is_simulated_gpu,
            has_cuda = capabilities.has_cuda,
            "Worker client initialized"
        );

        let mut initial_features = advertised_protocol_capabilities();
        if config.session_resume_grace_cap == Some(Duration::ZERO) {
            initial_features.remove(ProtocolCapabilities::SESSION_RESUME);
        }
        if config.workspaces {
            initial_features.insert(ProtocolCapabilities::WORKSPACES);
        }

        let local_clock: Arc<dyn crate::limits::LocalClock> = config
            .local_clock
            .clone()
            .unwrap_or_else(|| Arc::new(crate::limits::SystemLocalClock));
        let wake_clock: Arc<dyn crate::heartbeat::WakeClock> = config
            .wake_clock
            .clone()
            .unwrap_or_else(|| Arc::new(crate::heartbeat::SystemWakeClock));
        let battery_probe = config.battery_probe.clone().or_else(|| {
            (!config.no_battery).then(|| {
                Arc::new(crate::limits::SystemBatteryProbe) as Arc<dyn crate::limits::BatteryProbe>
            })
        });
        let metered_probe: Arc<dyn crate::limits::MeteredNetworkProbe> = config
            .metered_probe
            .clone()
            .unwrap_or_else(|| Arc::new(crate::limits::SystemMeteredNetworkProbe));
        let cpu_probe = config.cpu_probe.clone();
        let mut initial_limits = config.initial_limits.clone();
        initial_limits.hold_ends_tasks |= config.hold_ends_tasks;
        let init_limits = crate::limits::WorkerLimits::from_control_config(&initial_limits);
        let daily_budget_path = config.daily_budget_path.clone().or_else(|| {
            config
                .daily_budget_dir
                .as_ref()
                .map(|dir| dir.join(daily_budget_file_name(config.name.as_deref())))
        });
        let init_day = local_clock.local_now().date();
        let mut initial_limits_error = None;
        let (limits_evaluator, effective_control_limits) =
            match crate::limits::LimitsEvaluator::with_budget_path(
                init_limits,
                init_day,
                daily_budget_path.clone(),
            ) {
                Ok(eval) => (eval, initial_limits),
                Err(e) => {
                    error!(error = %e, "Invalid initial contributor limits; the worker will refuse to start");
                    initial_limits_error = Some(e);
                    (
                        crate::limits::LimitsEvaluator::with_budget_path(
                            crate::limits::WorkerLimits::default(),
                            init_day,
                            daily_budget_path.clone(),
                        )
                        .expect("default limits are valid"),
                        crate::control::WorkerLimitsConfig::default(),
                    )
                }
            };
        if config.no_battery
            && config.battery_probe.is_none()
            && effective_control_limits.no_tasks_on_battery == Some(true)
        {
            warn!(
                worker_id = %worker_id,
                "Both no_battery and --no-tasks-on-battery are set; battery probing is disabled so --no-tasks-on-battery will never hold tasks"
            );
        }

        let keep_awake =
            resolve_keep_awake_controller(&config, effective_control_limits.keep_awake);
        let handover = std::sync::Mutex::new(handover::WorkerHandoverState::new(
            config.master_addr.clone(),
            config.initial_master_epoch,
        ));

        let control = crate::control::ControlHandle::new(
            worker_id,
            capabilities.name.clone(),
            Arc::clone(&active_tasks),
            effective_control_limits,
            config.control_config_path.clone(),
            config.limit_persist_hook.clone(),
        );

        Self {
            config,
            worker_id,
            capabilities,
            gpu_notices,
            gpu_memory_monitor,
            active_tasks,
            heartbeat_tracker,
            backoff_config: BackoffConfig::default(),
            runner,
            active_task_table,
            retiring_tasks,
            concurrency_semaphore,
            master_beacon,
            mobile,
            mobile_fed_externally,
            initial_telemetry_delay: Duration::ZERO,
            sandbox_base_dir,
            next_attempt: Arc::new(AtomicU64::new(0)),
            cancelled_unseen: std::sync::Mutex::new(VecDeque::new()),
            master_shutdown_announced: false,
            master_takes_mobile_telemetry: AtomicBool::new(false),
            master_has_blobs: AtomicBool::new(false),
            negotiated_features: AtomicU64::new(initial_features.bits()),
            negotiated_protocol_version: AtomicU32::new(
                rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT,
            ),
            blob_client: Arc::new(std::sync::RwLock::new(None)),
            session_data_tx: Arc::new(std::sync::RwLock::new(None)),
            session_live_tx: Arc::new(std::sync::RwLock::new(None)),
            current_session_hold_secs: Arc::new(AtomicU64::new(0)),
            last_negotiated_hold_secs: AtomicU64::new(0),
            last_heartbeat_interval_ms: AtomicU64::new(0),
            resume_window_active: Arc::new(AtomicBool::new(false)),
            resume_window: handover::ResumeWindowState::default(),
            pending_resume_outbox: Arc::new(std::sync::Mutex::new(
                tasks::PendingResumeOutbox::with_capacity(2 * concurrency_permits.max(1)),
            )),
            control,
            initial_limits_error,
            resume_reconnect_pending: AtomicBool::new(false),
            wake_reconnect_pending: AtomicBool::new(false),
            pending_wake_jump: std::sync::Mutex::new(None),
            last_reported_wake_jump_ms: AtomicU64::new(0),
            wake_clock,
            power_events_rx: None,
            host_sleeping: false,
            power_wake_reconnect_pending: AtomicBool::new(false),
            sleep_wait_safety_timeout: crate::power::SLEEP_WAIT_SAFETY_TIMEOUT,
            keep_awake,
            limits_evaluator: Arc::new(std::sync::Mutex::new(limits_evaluator)),
            limits_reeval_notify: Arc::new(tokio::sync::Notify::new()),
            probe_refresh_notify: Arc::new(tokio::sync::Notify::new()),
            last_task_start: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(test)]
            daily_budget_path,
            cached_limit_probes: Arc::new(std::sync::Mutex::new(CachedLimitProbes::default())),
            battery_probe,
            metered_probe,
            cpu_probe,
            local_clock,
            #[cfg(feature = "p2p")]
            p2p_endpoint: Arc::new(tokio::sync::Mutex::new(None)),
            #[cfg(feature = "p2p")]
            p2p_conn: Arc::new(tokio::sync::RwLock::new(None)),
            #[cfg(feature = "p2p")]
            p2p_failures: AtomicU32::new(0),
            handover,
            session_is_v3_member: AtomicBool::new(false),
            live_master_tcp_peer: std::sync::RwLock::new(None),
        }
    }

    /// Returns a shared handle to the worker's local pause/resume and limits state.
    pub fn control_handle(&self) -> Arc<crate::control::ControlHandle> {
        Arc::clone(&self.control)
    }

    /// Returns the active P2P path information, if connected via P2P.
    #[cfg(feature = "p2p")]
    pub async fn active_p2p_path_info(&self) -> Option<rusty_grid_core::transport::P2pPathInfo> {
        let guard = self.p2p_conn.read().await;
        guard
            .as_ref()
            .and_then(rusty_grid_core::transport::inspect_connection_paths)
    }

    /// Returns a shared reference to the active P2P connection handle.
    #[cfg(feature = "p2p")]
    pub fn p2p_connection(&self) -> Arc<tokio::sync::RwLock<Option<iroh::endpoint::Connection>>> {
        Arc::clone(&self.p2p_conn)
    }

    /// Sets an explicit pre-configured P2P endpoint (e.g. for testing relay fallback or specific network constraints).
    #[cfg(feature = "p2p")]
    pub fn with_p2p_endpoint(self, endpoint: iroh::Endpoint) -> Self {
        if let Ok(mut guard) = self.p2p_endpoint.try_lock() {
            *guard = Some(endpoint);
        }
        self
    }

    /// Returns a shared reference to the discovered master beacon state.
    pub fn master_beacon(&self) -> Arc<RwLock<Option<rusty_grid_core::discovery::MasterBeacon>>> {
        Arc::clone(&self.master_beacon)
    }

    /// Handle to the live battery / thermal state of this device. A platform app calls
    /// [`MobileTelemetryHandle::update`] on it from its battery and thermal callbacks (or passes
    /// its own handle in through [`WorkerConfig::with_mobile_telemetry`]); the running worker
    /// reports every change to the Master and refuses tasks on a critically low battery.
    pub fn mobile_telemetry(&self) -> MobileTelemetryHandle {
        self.mobile.clone()
    }

    /// Convenience constructor initializing WorkerClient directly with common CLI options.
    pub fn from_options(
        master_addr: impl Into<String>,
        name: Option<String>,
        cores: Option<usize>,
        simulate_gpu: bool,
    ) -> Self {
        let mut config = WorkerConfig::new(master_addr);
        config.enable_redirection_portal = false;
        if let Some(n) = name {
            config = config.with_name(n);
        }
        if let Some(c) = cores {
            config = config.with_cores(c);
        }
        config = config.with_simulate_gpu(simulate_gpu);
        Self::new(config)
    }

    /// Test-only constructor initializing `WorkerClient` with host battery probing, CLI hardware
    /// probes, and the redirection portal disabled so tests do not depend on the test runner's
    /// battery state or installed host tools.
    pub fn for_testing(
        master_addr: impl Into<String>,
        name: Option<String>,
        cores: Option<usize>,
        simulate_gpu: bool,
    ) -> Self {
        let mut config = WorkerConfig::new(master_addr)
            .with_ram_mb(4096)
            .with_no_battery(true)
            .with_no_gpu(!simulate_gpu)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false)
            .with_os_keep_awake(false);
        config.enable_redirection_portal = false;
        if let Some(n) = name {
            config = config.with_name(n);
        }
        if let Some(c) = cores {
            config = config.with_cores(c);
        }
        config = config.with_simulate_gpu(simulate_gpu);
        Self::new(config)
    }

    /// Constructs an in-process simulated `WorkerClient` with host probes and sandboxes bypassed
    /// for high-fanout load testing (`SCALE-1`).
    pub fn simulated(
        master_addr: impl Into<String>,
        name: Option<String>,
        cores: Option<usize>,
        fake_runner: crate::sim::FakeRunnerConfig,
        simulated_link: Option<crate::sim::SimulatedLinkConfig>,
    ) -> Self {
        Self::new(WorkerConfig::simulated(
            master_addr,
            name,
            cores,
            fake_runner,
            simulated_link,
        ))
    }

    /// Alias for `from_options`.
    pub fn with_options(
        master_addr: impl Into<String>,
        name: Option<String>,
        cores: Option<usize>,
        simulate_gpu: bool,
    ) -> Self {
        Self::from_options(master_addr, name, cores, simulate_gpu)
    }

    /// Returns the persistent worker UUID.
    pub fn worker_id(&self) -> Uuid {
        self.worker_id
    }

    /// Returns the advertised worker capabilities.
    pub fn capabilities(&self) -> &WorkerCapabilities {
        &self.capabilities
    }

    /// Replaces the advertised [`WorkerCapabilities`] on this client (e.g. in tests that construct
    /// a worker with specific capability tags).
    pub fn with_capabilities(mut self, capabilities: WorkerCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Injects a custom [`crate::gpu_memory::GpuMemoryMonitor`] for live GPU free-memory tests
    /// (`FEAT-9b`, design 0129).
    #[doc(hidden)]
    pub fn with_gpu_memory_monitor(mut self, monitor: crate::gpu_memory::GpuMemoryMonitor) -> Self {
        self.gpu_memory_monitor = Some(monitor);
        self
    }

    fn configure_gpu_capabilities(
        config: &WorkerConfig,
        capabilities: &mut WorkerCapabilities,
    ) -> (Vec<GpuNotice>, Option<crate::gpu_memory::GpuMemoryMonitor>) {
        // A real GPU is advertised only if this binary can compute on one (see `gpu`).
        let vram_explicitly_overridden = config.vram_mb.is_some()
            || std::env::var("RUSTY_GRID_VRAM_MB")
                .or_else(|_| std::env::var("OXIDE_SWARM_VRAM_MB"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .is_some();
        let cuda_override = rusty_grid_core::capabilities::explicit_cuda_override(
            config.no_gpu,
            config.no_cuda,
            config.cuda,
        );
        let gpu_request = GpuRequest {
            no_gpu: config.no_gpu,
            simulate_gpu: config.simulate_gpu,
            gpu: config.gpu,
            auto_detect: config.auto_detect_gpu || physical_gpu_requested_by_env(),
            gpu_name: config.gpu_name.clone(),
            allow_probe_vram_override: !vram_explicitly_overridden,
            cuda_override,
        };
        let gpu_outcome = apply_gpu_policy_with_cuda_detailed(
            capabilities,
            &gpu_request,
            probe_real_gpu,
            |found| {
                rusty_grid_core::capabilities::detect_cuda_support_for_adapter(
                    true,
                    Some(&found.device_name),
                )
            },
        );
        for notice in &gpu_outcome.notices {
            match notice.level {
                NoticeLevel::Info => info!("{}", notice.message),
                NoticeLevel::Warn => warn!("{}", notice.message),
            }
        }
        let monitor = if capabilities.has_gpu
            && !capabilities.is_simulated_gpu
            && !vram_explicitly_overridden
            && !rusty_grid_core::placement::has_unified_vram_tag(&capabilities.tags)
            && !gpu_outcome.initial_memory.is_some_and(|m| m.unified_memory)
        {
            gpu_outcome
                .real_adapter_name
                .filter(|name| rusty_grid_core::capabilities::is_nvidia_adapter_name(name))
                .map(|adapter_name| {
                    crate::gpu_memory::GpuMemoryMonitor::new_nvidia(
                        adapter_name,
                        capabilities.vram_mb,
                    )
                })
        } else {
            None
        };
        (gpu_outcome.notices, monitor)
    }

    async fn run_initial_gpu_memory_probe(&mut self, shutdown_rx: &mut watch::Receiver<bool>) {
        let Some(probe) = self
            .gpu_memory_monitor
            .as_ref()
            .filter(|m| !m.is_disabled())
            .map(crate::gpu_memory::GpuMemoryMonitor::probe_arc)
        else {
            return;
        };
        let probe_fut = tokio::task::spawn_blocking(move || probe.probe_free_memory());
        tokio::select! {
            res = probe_fut => {
                if let Ok(outcome) = res {
                    if let Some(monitor) = self.gpu_memory_monitor.as_mut() {
                        if let Some(effective_mb) = monitor.apply_initial_sample(outcome) {
                            let prev = self.capabilities.vram_mb;
                            self.capabilities.vram_mb = Some(effective_mb);
                            if prev != Some(effective_mb) {
                                info!(
                                    worker_id = %self.worker_id,
                                    budget_cap_mb = prev,
                                    effective_vram_mb = effective_mb,
                                    "Initial live GPU free-memory probe updated advertised VRAM"
                                );
                            }
                        } else if monitor.take_ambiguous_warning_needed() {
                            warn!(
                                worker_id = %self.worker_id,
                                "Multiple NVIDIA GPUs detected and adapter name did not uniquely match one; keeping initial VRAM figure"
                            );
                        }
                    }
                }
            }
            _ = shutdown_rx.changed() => {}
        }
    }

    fn log_immediate_wake_reconnect(&self) {
        if self
            .pending_wake_jump
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            info!(
                worker_id = %self.worker_id,
                "Worker detected system wake; reconnecting immediately without backoff"
            );
        } else {
            info!(
                worker_id = %self.worker_id,
                vram_mb = self.capabilities.vram_mb,
                "Worker re-registering immediately without backoff with updated capabilities"
            );
        }
    }

    /// Test hook scaling `BuiltinTest` sleep durations by `multiplier.max(1)` on this worker's
    /// [`TaskRunner`] (`docs/design/0060-speed-aware-placement.md` integration test). Exists for
    /// integration tests only and is not exposed via CLI, environment variables, or wire messages.
    #[doc(hidden)]
    pub fn with_test_sleep_multiplier(mut self, multiplier: u32) -> Self {
        let runner_cfg = self
            .runner
            .config()
            .clone()
            .with_test_sleep_multiplier(multiplier);
        self.runner = Arc::new(TaskRunner::new(
            self.worker_id,
            self.capabilities.clone(),
            runner_cfg,
        ));
        self
    }

    /// Test hook adding `offset_ms` to `BuiltinTest` sleep durations on this worker's
    /// [`TaskRunner`] (`docs/design/0060-speed-aware-placement.md` integration test). Exists for
    /// integration tests only and is not exposed via CLI, environment variables, or wire messages.
    #[doc(hidden)]
    pub fn with_test_sleep_offset_ms(mut self, offset_ms: u64) -> Self {
        let runner_cfg = self
            .runner
            .config()
            .clone()
            .with_test_sleep_offset_ms(offset_ms);
        self.runner = Arc::new(TaskRunner::new(
            self.worker_id,
            self.capabilities.clone(),
            runner_cfg,
        ));
        self
    }

    /// What start-up decided about the GPU and why: the real adapter in use, or, if the owner
    /// asked for a GPU that cannot be used, a warning saying how to get one. The CLI prints these.
    pub fn gpu_notices(&self) -> &[GpuNotice] {
        &self.gpu_notices
    }

    /// Returns a reference to the active tasks counter.
    pub fn active_tasks_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.active_tasks)
    }

    /// Returns a reference to the heartbeat tracker.
    pub fn heartbeat_tracker(&self) -> &Arc<HeartbeatTracker> {
        &self.heartbeat_tracker
    }

    /// Returns a reference to the inner TaskRunner.
    pub fn runner(&self) -> &Arc<TaskRunner> {
        &self.runner
    }

    /// Validates any `--isolation-read-dir` paths against the worker's host, sandbox, workspace,
    /// and protected secret files (`design 0074`).
    pub fn validate_isolation_config(&self) -> GridResult<()> {
        crate::isolation::validate_extra_read_only_dirs(
            &self.runner.config().host_dirs.extra_read_only_dirs,
            &self.runner.config().host_dirs,
            Some(&self.runner.config().sandbox_config.base_dir),
            self.config.workspace_root.as_deref(),
            &self.runner.config().protected_files,
        )
        .map_err(GridError::Config)
    }

    /// Returns a reference to the active task table.
    pub fn active_task_table(&self) -> &ActiveTaskTable {
        &self.active_task_table
    }

    /// Returns a reference to the concurrency semaphore.
    pub fn concurrency_semaphore(&self) -> &Arc<Semaphore> {
        &self.concurrency_semaphore
    }

    /// Sets the reconnection backoff configuration.
    pub fn set_backoff_config(&mut self, config: BackoffConfig) {
        self.backoff_config = config;
    }

    /// Delays the session's initial `WorkerMessage::MobileTelemetry` frame after `RegisterAck` by
    /// `delay` (for testing slow LTE / relay round-trip delivery).
    #[doc(hidden)]
    pub fn set_initial_telemetry_delay(&mut self, delay: Duration) {
        self.initial_telemetry_delay = delay;
    }

    /// Injects a synthetic stream of [`crate::power::SystemPowerEvent`]s so tests can exercise
    /// pre-sleep drain, `Disconnecting { reason: "system sleep" }`, and wake-reconnect without
    /// putting the host to sleep (`design 0121` D4). When set, the OS power listener is not
    /// started.
    pub fn with_power_events(mut self, rx: mpsc::Receiver<crate::power::SystemPowerEvent>) -> Self {
        self.power_events_rx = Some(rx);
        self
    }

    /// Overrides the safety fallback wait while `host_sleeping` is active (used by tests to verify
    /// fallback reconnect when an OS wake event is omitted).
    #[doc(hidden)]
    pub fn with_sleep_wait_safety_timeout(mut self, timeout: Duration) -> Self {
        self.sleep_wait_safety_timeout = timeout;
        self
    }

    /// Pauses reconnect attempts while `self.host_sleeping` is true until `DidWake`,
    /// `SleepCancelled`, `shutdown_rx`, or `self.sleep_wait_safety_timeout`.
    /// Returns `true` if shutdown was requested and the supervisor loop should exit.
    async fn wait_while_host_sleeping(
        &mut self,
        shutdown_rx: &mut watch::Receiver<bool>,
        power_events_rx: &mut Option<mpsc::Receiver<crate::power::SystemPowerEvent>>,
        backoff: &mut ExponentialBackoff,
    ) -> bool {
        self.control.set_disconnected(Some(
            crate::power::SYSTEM_SLEEP_DISCONNECT_REASON.to_string(),
        ));
        *self.master_beacon.write().await = None;
        info!(
            worker_id = %self.worker_id,
            "Host is entering sleep; pausing reconnect attempts until system wake"
        );
        let safety_sleep = tokio::time::sleep(self.sleep_wait_safety_timeout);
        tokio::pin!(safety_sleep);
        loop {
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        info!(
                            worker_id = %self.worker_id,
                            "Shutdown signal received while waiting for system wake"
                        );
                        self.host_sleeping = false;
                        self.keep_awake.release();
                        return true;
                    }
                }
                ev = crate::power::recv_power_event(power_events_rx) => {
                    match ev {
                        crate::power::SystemPowerEvent::DidWake => {
                            info!(
                                worker_id = %self.worker_id,
                                "System wake notice received; reconnecting immediately"
                            );
                            self.host_sleeping = false;
                            let ka = Arc::clone(&self.keep_awake);
                            let _ = tokio::task::spawn_blocking(move || ka.set_suspended(false))
                                .await;
                            backoff.reset();
                            return false;
                        }
                        crate::power::SystemPowerEvent::SleepCancelled => {
                            info!(
                                worker_id = %self.worker_id,
                                "System sleep cancelled; reconnecting immediately"
                            );
                            self.host_sleeping = false;
                            let ka = Arc::clone(&self.keep_awake);
                            let _ = tokio::task::spawn_blocking(move || ka.set_suspended(false))
                                .await;
                            backoff.reset();
                            return false;
                        }
                        crate::power::SystemPowerEvent::WillSleep { ack } => {
                            // Already drained and disconnected; acknowledge immediately.
                            drop(ack);
                        }
                    }
                }
                _ = &mut safety_sleep => {
                    warn!(
                        worker_id = %self.worker_id,
                        timeout_secs = self.sleep_wait_safety_timeout.as_secs(),
                        "No system wake notice received within safety timeout; resuming reconnect loop"
                    );
                    self.host_sleeping = false;
                    let ka = Arc::clone(&self.keep_awake);
                    let _ = tokio::task::spawn_blocking(move || ka.set_suspended(false)).await;
                    backoff.reset();
                    return false;
                }
            }
        }
    }

    /// Returns a snapshot observer of task IDs currently held in the worker's
    /// `pending_resume_outbox` awaiting `oxs:result-ack:<token>` from the master.
    #[doc(hidden)]
    pub fn pending_resume_result_task_ids_observer(
        &self,
    ) -> impl Fn() -> Vec<TaskId> + Send + Sync {
        let outbox = Arc::clone(&self.pending_resume_outbox);
        move || {
            outbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .results
                .iter()
                .map(|r| r.result.task_id)
                .collect()
        }
    }

    #[cfg(test)]
    pub(super) fn resolved_daily_budget_path(&self) -> Option<&std::path::Path> {
        self.daily_budget_path.as_deref()
    }

    /// Returns the active backoff configuration.
    pub fn backoff_config(&self) -> &BackoffConfig {
        &self.backoff_config
    }

    /// Returns the most recently reported system wake jump (`PWR-2`), if any.
    pub fn last_wake_jump(&self) -> Option<Duration> {
        let ms = self.last_reported_wake_jump_ms.load(Ordering::Acquire);
        (ms > 0).then(|| Duration::from_millis(ms))
    }

    /// How long the Master may stay silent before the connection is declared dead.
    fn dead_peer_timeout(&self, heartbeat_interval: Duration) -> Duration {
        self.config.dead_peer_timeout.unwrap_or_else(|| {
            heartbeat_interval
                .saturating_mul(DEAD_PEER_HEARTBEAT_FACTOR)
                .max(MIN_DEAD_PEER_TIMEOUT)
        })
    }

    /// Protocol capabilities advertised by this worker instance in `WorkerMessage::Register`.
    /// Omits `SESSION_RESUME` when `--session-resume-grace-secs 0` was configured, and adds
    /// `WORKSPACES` only when `--workspaces` (`WorkerConfig::workspaces`) is enabled.
    pub fn advertised_features(&self) -> ProtocolCapabilities {
        let mut caps = advertised_protocol_capabilities();
        if self.config.session_resume_grace_cap == Some(Duration::ZERO) {
            caps.remove(ProtocolCapabilities::SESSION_RESUME);
        }
        if self.config.workspaces {
            caps.insert(ProtocolCapabilities::WORKSPACES);
        }
        caps
    }

    /// Session-scoped capabilities advertised in `Register`: adds
    /// [`ProtocolCapabilities::STANDBY_MASTER`] ONLY when `--standby-master` is enabled AND the
    /// transport authenticated via OXS-AUTH v3 with a member key (never over secret-only or open
    /// sessions; design 0131 D6).
    pub fn advertised_features_for_session(&self, is_v3_member: bool) -> ProtocolCapabilities {
        let mut caps = self.advertised_features();
        if self.config.standby_master && is_v3_member {
            caps.insert(ProtocolCapabilities::STANDBY_MASTER);
        }
        caps
    }

    /// Effective keepalive interval for the current connection, accounting for negotiated
    /// `ADAPTIVE_KEEPALIVE` and mobile live status (matching `run_session`'s dead-peer watchdog).
    fn current_keepalive_interval(&self, base_interval: Duration) -> Duration {
        let adaptive_keepalive = self
            .negotiated_features()
            .contains(ProtocolCapabilities::ADAPTIVE_KEEPALIVE);
        if !adaptive_keepalive {
            return base_interval;
        }
        let active = self.heartbeat_tracker.active_tasks.load(Ordering::Relaxed);
        self.mobile
            .live_status()
            .map(|status| {
                status
                    .recommended_keepalive_interval_or(0, base_interval)
                    .max(status.recommended_keepalive_interval_or(active, base_interval))
            })
            .unwrap_or(base_interval)
            .max(base_interval)
    }

    /// Computes this worker's effective session-resume grace window from the most recent
    /// `RegisterAck`'s `session-resume=<secs>` and heartbeat interval (`design 0046 D2.4`).
    pub fn effective_resume_grace(&self) -> Duration {
        let hold_secs = self.last_negotiated_hold_secs.load(Ordering::Acquire);
        let hold = (hold_secs > 0).then(|| Duration::from_secs(hold_secs));
        let hb_ms = self.last_heartbeat_interval_ms.load(Ordering::Acquire);
        let base_hb = if hb_ms > 0 {
            Duration::from_millis(hb_ms)
        } else {
            self.config.default_heartbeat_interval
        };
        let hb = self.current_keepalive_interval(base_hb);
        let dead_peer = self.dead_peer_timeout(hb);
        compute_effective_resume_grace(hold, dead_peer, self.config.session_resume_grace_cap)
    }

    /// Primary entry point: runs the worker supervisor loop with automatic reconnection,
    /// exponential backoff, and jitter. Returns when the shutdown signal fires (or its sender is
    /// dropped), or with `GridError::Config` for a configuration no retry can fix (an unparsable
    /// P2P ticket). A Master going away, in any manner, only ever makes the worker reconnect.
    pub async fn run(&mut self, mut shutdown_rx: watch::Receiver<bool>) -> GridResult<()> {
        suppress_windows_error_dialogs();

        if let Some(reason) = &self.initial_limits_error {
            return Err(GridError::Config(format!(
                "Invalid contributor limits (fix the limit flags or the config file): {reason}"
            )));
        }

        if cfg!(target_os = "macos") && self.control.limits().no_tasks_on_metered == Some(true) {
            let msg = "--no-tasks-on-metered has no effect on macOS: the worker cannot tell whether the network is metered, so it treats it as unmetered";
            warn!("{msg}");
            eprintln!("notice: {msg}");
        }

        #[cfg(feature = "p2p")]
        rusty_grid_core::transport::resolve_p2p_relay_mode(
            self.config.p2p_minimal_preset,
            self.config.p2p_relay_url.as_deref(),
        )?;

        #[cfg(feature = "p2p")]
        if let Some(ticket) = self.config.p2p_ticket.as_deref() {
            if let Err(e) = rusty_grid_core::transport::parse_p2p_ticket(ticket) {
                let err = GridError::Config(format!("Invalid P2P ticket: {e}"));
                error!(worker_id = %self.worker_id, error = %err, "The configured P2P ticket cannot be used; fix --p2p-ticket (copy it again from the Master)");
                return Err(err);
            }
        }

        // A sandbox directory nobody can write to would fail every process task one by one, far
        // from its cause; refuse to start instead, with the fix in the message.
        if self.runner.config().fake_runner.is_none() || self.config.sandbox_base_dir.is_some() {
            if let Err(e) = self.runner.config().sandbox_config.ensure_usable().await {
                let err = GridError::Config(e.to_string());
                error!(worker_id = %self.worker_id, error = %err, "Task sandboxes cannot be created");
                return Err(err);
            }
        }

        // Validate explicit --isolation-read-dir allowlist paths before probing or accepting tasks.
        self.validate_isolation_config()?;

        // Isolation that was asked for and cannot be enforced must stop the worker here, not let
        // it run tasks with the owner's file access.
        if self.config.isolation != IsolationLevel::Off {
            if let Err(err) = crate::isolation::verify_isolation_support_with_config(
                self.config.isolation,
                &self.runner.config().sandbox_config.base_dir,
                &self.runner.config().host_dirs,
                &self.runner.config().protected_files,
            )
            .await
            {
                error!(worker_id = %self.worker_id, error = %err, "Task isolation cannot be enforced");
                return Err(err);
            }
        }

        // Only with `--workspaces` does the worker open the persistent workspace store at start-up
        // (and refuse to start with a clear error if its root fails the private-dir checks).
        if self.config.workspaces {
            if self.config.workspace_limit_mb == 0 {
                let err = GridError::Config(
                    "Invalid --workspace-limit-mb: must be greater than 0".to_string(),
                );
                error!(worker_id = %self.worker_id, error = %err, "Workspace configuration invalid");
                return Err(err);
            }
            if self.config.max_workspaces == 0 {
                let err = GridError::Config(
                    "Invalid --max-workspaces: must be greater than 0".to_string(),
                );
                error!(worker_id = %self.worker_id, error = %err, "Workspace configuration invalid");
                return Err(err);
            }
            if let Err(e) = self.runner.ensure_workspace_store().await {
                let err = GridError::Config(format!("Workspace store cannot be opened: {e}"));
                error!(worker_id = %self.worker_id, error = %err, "Persistent workspaces cannot be initialized");
                return Err(err);
            }
        }

        // A user tag that looks like a system one (`os:`, `link:`, ...) would mislead placement.
        if let Some(e) = self
            .config
            .tags
            .iter()
            .find_map(|t| rusty_grid_core::placement::validate_user_tag(t).err())
        {
            let err = GridError::Config(format!("Invalid worker tag: {e}"));
            error!(worker_id = %self.worker_id, error = %err, "The configured worker tags cannot be used");
            return Err(err);
        }

        let mut backoff = ExponentialBackoff::new(self.backoff_config.clone());

        let _portal_guard = self.config.enable_redirection_portal.then(|| {
            let portal_port = self.config.redirection_portal_port;
            let portal_shutdown_rx = shutdown_rx.clone();
            let beacon_ref = Arc::clone(&self.master_beacon);
            let secret = self.config.cluster_secret.clone();
            AbortOnDrop::new(tokio::spawn(async move {
                spawn_worker_redirection_portal_with_secret(
                    portal_port,
                    beacon_ref,
                    secret,
                    portal_shutdown_rx,
                )
                .await;
            }))
        });

        // A worker that reads its own battery (a laptop, Termux) keeps the shared reading fresh;
        // one fed by a platform app is updated by that app instead.
        let _mobile_poller = (!self.mobile_fed_externally
            && !self.mobile.is_externally_fed()
            && !self.config.no_battery
            && self.mobile.snapshot().is_some())
        .then(|| {
            AbortOnDrop::new(spawn_mobile_poller(
                self.mobile.clone(),
                MOBILE_POLL_INTERVAL,
                detect_live_mobile_status,
            ))
        });

        let (control_shutdown_tx, control_shutdown_rx) = watch::channel(false);
        let control_server_handle = self.config.control_endpoint.clone().map(|endpoint| {
            let handle = Arc::clone(&self.control);
            let mut merged_shutdown_rx = shutdown_rx.clone();
            let mut local_rx = control_shutdown_rx;
            let (srv_stop_tx, srv_stop_rx) = watch::channel(false);
            tokio::spawn(async move {
                let srv_handle = Arc::clone(&handle);
                let mut srv_fut = Box::pin(crate::control::serve_control_endpoint(
                    endpoint.clone(),
                    srv_handle,
                    srv_stop_rx,
                ));
                tokio::select! {
                    res = &mut srv_fut => {
                        if let Err(err) = res {
                            handle.set_control_server_error(Some(err.clone()));
                            tracing::error!(endpoint = %endpoint.display_target(), error = %err, "Local worker control server failed");
                            eprintln!(
                                "warning: local worker control server failed ({}): {err}",
                                endpoint.display_target()
                            );
                        }
                    }
                    _ = merged_shutdown_rx.changed() => {
                        let _ = srv_stop_tx.send(true);
                        let _ = tokio::time::timeout(Duration::from_secs(1), srv_fut).await;
                    }
                    _ = local_rx.changed() => {
                        let _ = srv_stop_tx.send(true);
                        let _ = tokio::time::timeout(Duration::from_secs(1), srv_fut).await;
                    }
                }
            })
        });

        let (initial_ready_tx, initial_ready_rx) = tokio::sync::oneshot::channel();
        let (poller_shutdown_tx, poller_shutdown_rx) = watch::channel(false);
        let limits_probe_poller = AbortOnDrop::new(
            self.spawn_limits_probe_poller(Some(initial_ready_tx), poller_shutdown_rx),
        );
        {
            let probe_wait = tokio::time::timeout(
                rusty_grid_core::capabilities::HOST_PROBE_TIMEOUT,
                initial_ready_rx,
            );
            tokio::select! {
                _ = probe_wait => {}
                _ = shutdown_rx.changed() => {}
            }
        }
        self.sync_and_evaluate_limits(false).await;
        self.run_initial_gpu_memory_probe(&mut shutdown_rx).await;

        let mut power_events_rx = self.power_events_rx.take();
        let mut power_monitor: Option<crate::power::SystemPowerMonitor> = None;
        if power_events_rx.is_none() && self.config.enable_os_power_monitor {
            match crate::power::SystemPowerMonitor::start() {
                Ok(Some((monitor, rx))) => {
                    info!(
                        worker_id = %self.worker_id,
                        "Subscribed to OS system sleep/wake notifications"
                    );
                    power_monitor = Some(monitor);
                    power_events_rx = Some(rx);
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        worker_id = %self.worker_id,
                        error = %err,
                        "Could not subscribe to OS system sleep/wake notifications; continuing without pre-sleep notice"
                    );
                }
            }
        }

        let mut run_result = Ok(());
        loop {
            if *shutdown_rx.borrow() {
                info!(worker_id = %self.worker_id, "Worker shutdown requested; exiting supervisor");
                self.resume_window.clear();
                self.expire_resume_window("FAST_SHUTDOWN").await;
                break;
            }

            if self.host_sleeping {
                if self
                    .wait_while_host_sleeping(&mut shutdown_rx, &mut power_events_rx, &mut backoff)
                    .await
                {
                    self.resume_window.clear();
                    self.expire_resume_window("FAST_SHUTDOWN").await;
                    break;
                }
                continue;
            }

            self.master_shutdown_announced = false;
            self.resume_reconnect_pending
                .store(false, Ordering::Release);
            self.wake_reconnect_pending.store(false, Ordering::Release);
            self.power_wake_reconnect_pending
                .store(false, Ordering::Release);
            let outcome = self
                .connect_and_run(&mut shutdown_rx, &mut power_events_rx, &mut backoff)
                .await;

            let is_shutdown = *shutdown_rx.borrow();
            let evac_reason = current_evacuation_reason();
            let cancel_reason = if let Some(ref r) = evac_reason {
                r.clone()
            } else if is_shutdown {
                "FAST_SHUTDOWN".to_string()
            } else if self.host_sleeping {
                crate::power::SYSTEM_SLEEP_DISCONNECT_REASON.to_string()
            } else {
                "connection to the Master ended".to_string()
            };

            let keep_for_resume = outcome.is_err()
                && !is_shutdown
                && evac_reason.is_none()
                && !self.host_sleeping
                && !self.resume_reconnect_pending.load(Ordering::Acquire)
                && self.resume_window.is_active(tokio::time::Instant::now());
            if !keep_for_resume {
                self.resume_window.clear();
                self.expire_resume_window(&cancel_reason).await;
            }

            match outcome {
                Ok(()) => {
                    self.control.set_disconnected(None);
                    info!(worker_id = %self.worker_id, "Worker connection ended cleanly");
                    break;
                }
                Err(e) => {
                    if *shutdown_rx.borrow() {
                        self.control.set_disconnected(None);
                        info!(worker_id = %self.worker_id, "Worker terminating on shutdown signal after connection notice");
                        self.resume_window.clear();
                        self.expire_resume_window("FAST_SHUTDOWN").await;
                        break;
                    }

                    if self.host_sleeping {
                        if self
                            .wait_while_host_sleeping(
                                &mut shutdown_rx,
                                &mut power_events_rx,
                                &mut backoff,
                            )
                            .await
                        {
                            self.resume_window.clear();
                            self.expire_resume_window("FAST_SHUTDOWN").await;
                            break;
                        }
                        continue;
                    }

                    if self
                        .power_wake_reconnect_pending
                        .swap(false, Ordering::AcqRel)
                    {
                        self.control.set_disconnected(None);
                        info!(
                            worker_id = %self.worker_id,
                            "System wake detected; reconnecting immediately without backoff"
                        );
                        backoff.reset();
                        continue;
                    }

                    if self.resume_reconnect_pending.swap(false, Ordering::AcqRel) {
                        self.control.set_disconnected(None);
                        info!(
                            worker_id = %self.worker_id,
                            "Worker resumed; reconnecting immediately to clear hold-back"
                        );
                        backoff.reset();
                        continue;
                    }

                    if self.wake_reconnect_pending.swap(false, Ordering::AcqRel) {
                        self.control.set_disconnected(None);
                        self.log_immediate_wake_reconnect();
                        backoff.reset();
                        continue;
                    }

                    self.control.set_disconnected(Some(e.to_string()));

                    if let GridError::Config(_) = e {
                        error!(worker_id = %self.worker_id, error = %e, "Worker configuration error; not retrying");
                        self.resume_window.clear();
                        self.expire_resume_window(&cancel_reason).await;
                        run_result = Err(e);
                        break;
                    }

                    if self.try_follow_handover_on_error(&e, &mut backoff) {
                        *self.master_beacon.write().await = None;
                        continue;
                    }

                    let delay_hint = self.log_reconnect_failure(&e, &backoff);

                    *self.master_beacon.write().await = None;

                    let delay = self.next_reconnect_delay(&mut backoff, delay_hint);
                    let sleep_fut = tokio::time::sleep(delay);
                    tokio::pin!(sleep_fut);
                    let mut should_break = false;
                    loop {
                        let resume_wait = async {
                            match self.resume_window.deadline() {
                                Some(d) => tokio::time::sleep_until(d).await,
                                None => std::future::pending::<()>().await,
                            }
                        };
                        tokio::select! {
                            biased;
                            res = shutdown_rx.changed() => {
                                if res.is_ok() && *shutdown_rx.borrow() {
                                    info!(worker_id = %self.worker_id, "Shutdown signal received during backoff wait");
                                    self.resume_window.clear();
                                    self.expire_resume_window("FAST_SHUTDOWN").await;
                                    should_break = true;
                                    break;
                                } else if res.is_err() {
                                    self.resume_window.clear();
                                    self.expire_resume_window("FAST_SHUTDOWN").await;
                                    should_break = true;
                                    break;
                                }
                            }
                            _ = resume_wait => {
                                self.resume_window.clear();
                                self.expire_resume_window("session-resume grace window expired").await;
                            }
                            ev = crate::power::recv_power_event(&mut power_events_rx) => {
                                match ev {
                                    crate::power::SystemPowerEvent::WillSleep { ack } => {
                                        info!(
                                            worker_id = %self.worker_id,
                                            "System sleep notice received during reconnect backoff; pausing until wake"
                                        );
                                        self.keep_awake.set_suspended(true);
                                        self.resume_window.clear();
                                        let _ = tokio::time::timeout(
                                            crate::power::PRESLEEP_DRAIN_BUDGET,
                                            self.expire_resume_window(
                                                crate::power::SYSTEM_SLEEP_DISCONNECT_REASON,
                                            ),
                                        )
                                        .await;
                                        drop(ack);
                                        self.host_sleeping = true;
                                        break;
                                    }
                                    crate::power::SystemPowerEvent::DidWake
                                    | crate::power::SystemPowerEvent::SleepCancelled => {
                                        info!(
                                            worker_id = %self.worker_id,
                                            "System wake notice received during reconnect backoff; reconnecting immediately"
                                        );
                                        self.host_sleeping = false;
                                        let ka = Arc::clone(&self.keep_awake);
                                        let _ = tokio::task::spawn_blocking(move || {
                                            ka.set_suspended(false)
                                        })
                                        .await;
                                        backoff.reset();
                                        break;
                                    }
                                }
                            }
                            _ = &mut sleep_fut => break,
                        }
                    }
                    if should_break {
                        break;
                    }
                }
            }
        }

        self.keep_awake.release();
        let _ = power_monitor.take();
        drop(power_events_rx);

        let _ = control_shutdown_tx.send(true);
        if let Some(mut handle) = control_server_handle {
            if tokio::time::timeout(Duration::from_secs(1), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }

        limits_probe_poller
            .shutdown_gracefully(&poller_shutdown_tx, Duration::from_secs(2))
            .await;

        let final_persist = self
            .limits_evaluator
            .lock()
            .ok()
            .and_then(|eval| eval.pending_budget_persist(true));
        if let Some(work) = final_persist {
            let day = work.day;
            let used_ms = work.used_ms;
            let persisted = tokio::task::spawn_blocking(move || match work.write_to_disk() {
                Ok(()) => true,
                Err(err) => {
                    warn!(error = %err, "Failed to persist daily task budget on shutdown");
                    false
                }
            })
            .await
            .unwrap_or(false);
            if persisted {
                if let Ok(mut eval) = self.limits_evaluator.lock() {
                    eval.mark_budget_persisted(day, used_ms);
                }
            }
        }
        run_result
    }

    fn next_reconnect_delay(
        &self,
        backoff: &mut ExponentialBackoff,
        delay_hint: Option<Duration>,
    ) -> Duration {
        reconnect_dial_delay(backoff, self.resume_window.deadline().is_some(), delay_hint)
    }

    /// Returns the currently active master TCP address (which may have moved after an
    /// authenticated handover redirect).
    pub fn current_master_addr(&self) -> String {
        self.handover
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_master_addr()
    }

    /// Highest master handover epoch accepted by this worker so far (design 0127 D5).
    pub fn highest_seen_master_epoch(&self) -> u64 {
        self.handover
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .highest_seen_epoch()
    }

    pub(super) fn is_authenticated_master(&self) -> bool {
        self.config.master_public_key.is_some() || self.config.cluster_secret.is_some()
    }

    pub(super) fn check_and_record_register_epoch(
        &self,
        ack_message: Option<&str>,
    ) -> Result<Option<MasterHandoverEvent>, GridError> {
        self.handover
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_register_accepted(ack_message)
    }

    pub(super) fn notify_master_handover(&self, event: &MasterHandoverEvent) {
        if let Some(ref cb) = self.config.handover_callback {
            (cb.0)(event);
        }
    }

    fn try_follow_handover_on_error(
        &mut self,
        err: &GridError,
        backoff: &mut ExponentialBackoff,
    ) -> bool {
        let action = self
            .handover
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_connection_error(
                err,
                self.is_authenticated_master(),
                std::time::Instant::now(),
            );
        match action {
            handover::HandoverAction::DialImmediately { .. } => {
                backoff.reset();
                true
            }
            handover::HandoverAction::Moving => {
                self.resume_window
                    .renew_on_moving(tokio::time::Instant::now());
                false
            }
            handover::HandoverAction::NotHandover => false,
        }
    }

    fn log_reconnect_failure(
        &self,
        e: &GridError,
        backoff: &ExponentialBackoff,
    ) -> Option<Duration> {
        let auth_failure = matches!(e, GridError::AuthFailed(_) | GridError::AuthRequired(_));
        if auth_failure {
            // One actionable line per attempt, and a long pause: the same secret cannot start
            // working by itself, so there is nothing to gain from a hot loop.
            error!(
                worker_id = %self.worker_id,
                error = %e,
                retry_in_secs = AUTH_FAILURE_MIN_BACKOFF.as_secs(),
                "Cluster authentication with the Master failed; this worker cannot register until it holds the Master's cluster secret (use --secret-file, OXIDESWARM_SECRET or ~/.oxideswarm/cluster.secret, then restart the worker)"
            );
            Some(AUTH_FAILURE_MIN_BACKOFF)
        } else if self.master_shutdown_announced {
            // Not an error and not a reason to exit: the Master is restarting (or going away for
            // good). The ordinary backoff rhythm applies, so a restart is noticed within about a
            // second and a long outage costs one cheap connection attempt every few seconds.
            info!(
                worker_id = %self.worker_id,
                attempt = backoff.attempt() + 1,
                "Master announced its shutdown; reconnecting with backoff until it is back"
            );
            None
        } else {
            warn!(
                worker_id = %self.worker_id,
                error = %e,
                attempt = backoff.attempt() + 1,
                "Connection dropped or failed; applying exponential backoff before reconnect"
            );
            None
        }
    }
}

fn resolve_keep_awake_controller(
    config: &WorkerConfig,
    enabled: bool,
) -> Arc<crate::power::KeepAwakeController> {
    if let Some(ctrl) = config.keep_awake_controller.clone() {
        ctrl.set_enabled(enabled);
        ctrl
    } else if config.enable_os_keep_awake {
        Arc::new(crate::power::KeepAwakeController::system(enabled))
    } else {
        Arc::new(crate::power::KeepAwakeController::noop(enabled))
    }
}

// LV-4: cfg(windows) WaitForSingleObject test probe in client/tests.rs (production client.rs stays denied).
#[cfg(test)]
#[allow(unsafe_code)]
mod tests;
