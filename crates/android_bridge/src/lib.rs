//! Android JNI Bridge for OxideSwarm Worker (`liboxideworker.so`).
//!
//! Provides genuine JNI exported functions allowing Android applications
//! (`com.oxideswarm.worker.service.OxideWorkerBridge` / `com.oxideswarm.worker.runner.OxideWorkerBridge`)
//! to start, monitor, and stop the OxideSwarm distributed grid worker
//! entirely in-process on native POSIX threads running multi-threaded Tokio runtimes.
//!
//! Running in-process produces 0 child processes for the worker loop itself, ensuring immunity
//! against the Android 12+ Phantom Process Killer (PPK) and W^X execution restrictions.

#![deny(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};
use uuid::Uuid;

pub mod logging;

use jni::objects::{JClass, JString};
use jni::refs::Reference;
use jni::sys::{jboolean, jfloat, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::{Env, EnvUnowned};
use rusty_grid_core::capabilities::MobileLiveStatus;
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_worker::{
    ControlHandle, ControlStatusSnapshot, MobileTelemetryHandle, PowerAckGuard, SandboxConfig,
    SandboxError, SystemPowerEvent, WorkerClient, WorkerConfig, PRESLEEP_ACK_HARD_DEADLINE,
    SYSTEM_SLEEP_DISCONNECT_REASON,
};

/// Safety fallback wait while Android Doze sleep is active (`AND-3`, design 0128 AN3).
///
/// Desktop suspend stops the host CPU, so its 60 s fallback is only a guard against an omitted
/// resume callback. On Android the app holds battery exemption and runs on a live CPU, so a 60 s
/// fallback would reconnect in the middle of Doze; use 24 h instead and pair it with
/// `PowerManager.isDeviceIdleMode` resync on `onStartCommand` and `MainActivity.onResume`.
pub const ANDROID_SLEEP_WAIT_SAFETY_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

fn build_android_worker_client(
    config: WorkerConfig,
    power_events_rx: mpsc::Receiver<SystemPowerEvent>,
) -> WorkerClient {
    WorkerClient::new(config)
        .with_power_events(power_events_rx)
        .with_sleep_wait_safety_timeout(ANDROID_SLEEP_WAIT_SAFETY_TIMEOUT)
}

// ==============================================================================
// Mobile Telemetry Model
// ==============================================================================

/// Mobile-specific hardware and environmental telemetry injected from the Android SDK.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MobileTelemetry {
    pub battery_pct: Option<u8>,
    pub battery_temperature: Option<f32>,
    pub is_charging: Option<bool>,
    pub thermal_throttled: bool,
    pub network_type: Option<String>,
}

impl MobileTelemetry {
    /// Convenience getter for battery temperature in degrees Celsius.
    pub fn battery_temp_c(&self) -> Option<f32> {
        self.battery_temperature
    }
}

// ==============================================================================
// Worker State & Lifecycle
// ==============================================================================

/// Global state representing the in-process worker instance.
struct WorkerState {
    lifecycle: Mutex<()>,
    running: AtomicBool,
    stopping: AtomicBool,
    host_sleeping: AtomicBool,
    sleep_disconnect_observed: AtomicBool,
    ever_connected: AtomicBool,
    generation: AtomicU64,
    p2p_minimal_preset: AtomicBool,
    worker_id: Mutex<Option<Uuid>>,
    worker_id_file: Mutex<Option<PathBuf>>,
    control_handle: Mutex<Option<Arc<ControlHandle>>>,
    p2p_ticket: Mutex<Option<String>>,
    cluster_secret: Mutex<Option<ClusterSecret>>,
    status: Mutex<String>,
    telemetry: Mutex<MobileTelemetry>,
    /// The same readings, shared with the running `WorkerClient`: it reports every change to the
    /// Master (`WorkerMessage::MobileTelemetry`) and refuses tasks on a critically low battery.
    mobile: MobileTelemetryHandle,
    /// Writable directory for task sandboxes, handed over by the app (its cache directory) before
    /// the worker starts. The default, `/data/local/tmp`, is closed to apps.
    sandbox_dir: Mutex<Option<PathBuf>>,
    evacuation_reason: Mutex<Option<String>>,
    power_events_tx: Mutex<Option<mpsc::Sender<SystemPowerEvent>>>,
    shutdown_tx: Mutex<Option<watch::Sender<bool>>>,
    thread_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            lifecycle: Mutex::new(()),
            running: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            host_sleeping: AtomicBool::new(false),
            sleep_disconnect_observed: AtomicBool::new(false),
            ever_connected: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            p2p_minimal_preset: AtomicBool::new(false),
            worker_id: Mutex::new(None),
            worker_id_file: Mutex::new(None),
            control_handle: Mutex::new(None),
            p2p_ticket: Mutex::new(None),
            cluster_secret: Mutex::new(None),
            status: Mutex::new("STOPPED".to_string()),
            telemetry: Mutex::new(MobileTelemetry::default()),
            mobile: MobileTelemetryHandle::default(),
            sandbox_dir: Mutex::new(None),
            evacuation_reason: Mutex::new(None),
            power_events_tx: Mutex::new(None),
            shutdown_tx: Mutex::new(None),
            thread_handle: Mutex::new(None),
        }
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

static LIVE_WORKER_THREADS: AtomicUsize = AtomicUsize::new(0);
static MAX_LIVE_WORKER_THREADS: AtomicUsize = AtomicUsize::new(0);

type StartClaimHook = Box<dyn FnOnce() + Send + 'static>;

static START_CLAIM_HOOK: Mutex<Option<StartClaimHook>> = Mutex::new(None);

struct WorkerThreadGuard;

impl WorkerThreadGuard {
    fn new() -> Self {
        let live = LIVE_WORKER_THREADS.fetch_add(1, Ordering::SeqCst) + 1;
        MAX_LIVE_WORKER_THREADS.fetch_max(live, Ordering::SeqCst);
        debug_assert!(
            live <= 1,
            "Invariant violated: multiple worker threads alive simultaneously (count={live})"
        );
        Self
    }
}

impl Drop for WorkerThreadGuard {
    fn drop(&mut self) {
        LIVE_WORKER_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Returns the current number of active worker threads (for testing).
#[doc(hidden)]
pub fn live_worker_threads_for_testing() -> usize {
    LIVE_WORKER_THREADS.load(Ordering::SeqCst)
}

/// Returns the maximum number of simultaneously active worker threads observed (for testing).
#[doc(hidden)]
pub fn max_live_worker_threads_for_testing() -> usize {
    MAX_LIVE_WORKER_THREADS.load(Ordering::SeqCst)
}

/// Resets the worker thread count and high-water mark (for testing).
#[doc(hidden)]
pub fn reset_worker_thread_counts_for_testing() {
    LIVE_WORKER_THREADS.store(0, Ordering::SeqCst);
    MAX_LIVE_WORKER_THREADS.store(0, Ordering::SeqCst);
}

static WORKER_STATE: OnceLock<Arc<WorkerState>> = OnceLock::new();

fn get_worker_state() -> Arc<WorkerState> {
    WORKER_STATE
        .get_or_init(|| {
            logging::init_android_logging();
            Arc::new(WorkerState::new())
        })
        .clone()
}

/// Names the persistent worker identity file inside the app's private storage (for example
/// `<filesDir>/worker_id`) so process restarts and device reboots reuse the same `worker_id`
/// (`AND-2`, design 0128 AN2 (b)). An empty string clears the setting.
pub fn set_worker_id_file_impl(path: String) -> bool {
    let trimmed = path.trim();
    *lock_unpoisoned(&get_worker_state().worker_id_file) =
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
    true
}

fn resolve_android_worker_id(state: &WorkerState, config: &WorkerConfig) -> Uuid {
    if let Some(id_path) = lock_unpoisoned(&state.worker_id_file).clone() {
        if let Some(persisted) = rusty_grid_worker::identity::load_or_create_worker_id(&id_path) {
            return persisted;
        }
    }
    config.worker_id.unwrap_or_else(Uuid::new_v4)
}

/// Names the directory task sandboxes are created in (the app's cache directory, for example
/// `<cacheDir>/sandboxes`). Call it before [`start_worker_impl`]; without it the worker falls back
/// to `RUSTY_GRID_SANDBOX_BASE_DIR`, `TMPDIR` and the platform temp dir, and on Android that last
/// one (`/data/local/tmp`) is not writable for an app. An empty string clears the setting.
pub fn set_sandbox_dir_impl(dir: String) -> bool {
    let dir = dir.trim();
    *lock_unpoisoned(&get_worker_state().sandbox_dir) =
        (!dir.is_empty()).then(|| PathBuf::from(dir));
    true
}

/// Selects `iroh::endpoint::presets::Minimal` (no relay or external address lookup) for the
/// in-process Android worker's P2P endpoint during tests.
#[doc(hidden)]
pub fn set_p2p_minimal_preset_for_testing(enabled: bool) {
    get_worker_state()
        .p2p_minimal_preset
        .store(enabled, Ordering::SeqCst);
}

/// Configures or clears the shared cluster secret for worker authentication against the Master node.
/// Accepts either a hex string (at least 32 hex chars / 16 bytes) or a file path to a cluster secret file.
/// Passing an empty string clears the secret.
pub fn set_cluster_secret_impl(secret_text: &str) -> bool {
    let state = get_worker_state();
    let trimmed = secret_text.trim();
    if trimmed.is_empty() {
        *lock_unpoisoned(&state.cluster_secret) = None;
        logging::set_redacted_secret(None);
        return true;
    }

    let secret = match ClusterSecret::from_hex(trimmed) {
        Ok(s) => s,
        Err(_) => {
            let path = PathBuf::from(trimmed);
            match ClusterSecret::load_file(&path) {
                Ok(s) => s,
                Err(e) => {
                    error!(error = %e, "Invalid cluster secret: neither valid hex nor loadable file");
                    *lock_unpoisoned(&state.status) = format!("ERROR: Invalid cluster secret: {e}");
                    return false;
                }
            }
        }
    };

    logging::set_redacted_secret(Some(secret.to_hex()));
    *lock_unpoisoned(&state.cluster_secret) = Some(secret);
    true
}

/// Same check as the worker's own start-up check (`SandboxConfig::ensure_usable`), without a
/// runtime: `start_worker_impl` has to answer the app synchronously, and may itself be called
/// from inside one. For the default base it first creates the private root with mode 700
/// (design 0021); the app's cache directory is used as given.
fn check_sandbox_usable(sandbox: &SandboxConfig) -> Result<(), SandboxError> {
    sandbox.ensure_private_root_blocking()?;
    let base_dir = &sandbox.base_dir;
    let unusable = |source: std::io::Error| SandboxError::BaseDirUnusable {
        path: base_dir.to_path_buf(),
        source,
    };
    std::fs::create_dir_all(base_dir).map_err(unusable)?;
    let probe = base_dir.join(format!(".write_probe_{}", std::process::id()));
    std::fs::write(&probe, b"probe").map_err(unusable)?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Core implementation for starting the native worker client in a background Tokio runtime.
/// Accepts an optional `p2p_ticket` for connecting across WAN/CGNAT via Iroh QUIC/DERP relays.
///
/// Returns `false`, with the reason in the status (`ERROR: ...` or `STOPPING`, see
/// [`get_worker_status_impl`]), when the worker cannot start at all: a previous worker is still
/// draining after [`stop_worker_impl`], no writable sandbox directory is configured, or the thread
/// cannot be spawned. A failure after that point (an invalid P2P ticket) is reported through the
/// status.
pub fn start_worker_impl(
    master_addr: String,
    p2p_ticket: Option<String>,
    worker_name: String,
    cores: i32,
    ram_mb: i64,
    simulate_gpu: bool,
    heartbeat_interval_secs: i64,
) -> bool {
    let state = get_worker_state();

    // If a previous `stop_worker_impl` call is still draining its worker thread, wait briefly
    // (up to 30 ms) outside the lifecycle lock for an already-idle runtime to finish joining.
    if state.stopping.load(Ordering::SeqCst) {
        let deadline = std::time::Instant::now() + Duration::from_millis(30);
        while state.stopping.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    let _lifecycle_guard = lock_unpoisoned(&state.lifecycle);

    // Claim `running` atomically under the lifecycle lock so two concurrent start calls start at
    // most one worker; every early-return error path below releases it (`running = false`).
    if state
        .running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        info!("Worker is already running in-process");
        return true;
    }

    // Test hook fired immediately after claiming `running`; production never sets this hook.
    if let Some(hook) = lock_unpoisoned(&START_CLAIM_HOOK).take() {
        hook();
    }

    // Re-check `stopping` under the lifecycle lock: if the previous worker is still draining tasks
    // after the short wait above, refuse the start immediately with status `STOPPING` rather than
    // blocking the calling UI thread on `join()` or running two workers at once.
    if state.stopping.load(Ordering::SeqCst) {
        *lock_unpoisoned(&state.status) = "STOPPING".to_string();
        state.running.store(false, Ordering::SeqCst);
        return false;
    }

    let mut config = WorkerConfig::new(&master_addr);
    if let Some(ticket) = p2p_ticket.as_ref().filter(|t| !t.trim().is_empty()) {
        config = config.with_p2p_ticket(ticket.clone());
    }
    if state.p2p_minimal_preset.load(Ordering::SeqCst) {
        config = config.with_p2p_minimal_preset(true);
    }
    if !worker_name.is_empty() {
        config = config.with_name(&worker_name);
    }
    if cores > 0 {
        config = config.with_cores(cores as usize);
    }
    if ram_mb > 0 {
        config = config.with_ram_mb(ram_mb as u64);
    }
    config = config
        .with_simulate_gpu(simulate_gpu)
        .with_no_gpu(!simulate_gpu)
        .with_no_blender(true)
        .with_no_cuda(true);
    if let Some(dir) = lock_unpoisoned(&state.sandbox_dir).clone() {
        config = config.with_sandbox_base_dir(dir);
    }
    if let Some(sec) = lock_unpoisoned(&state.cluster_secret).clone() {
        config = config.with_cluster_secret(sec);
    }
    // Battery / thermal readings pushed by the Android app (`update_telemetry_*`) flow into the
    // worker through this handle for as long as it runs.
    config = config.with_mobile_telemetry(state.mobile.clone());
    if heartbeat_interval_secs > 0 {
        config.default_heartbeat_interval = Duration::from_secs(heartbeat_interval_secs as u64);
    }

    // The worker refuses to run without a writable sandbox directory (every process task would
    // fail otherwise); say so here, where the app can show it, instead of from a thread that
    // exits unnoticed.
    let sandbox = match config.sandbox_base_dir.clone() {
        Some(dir) => SandboxConfig::new(dir),
        None => SandboxConfig::default(),
    };
    if let Err(e) = check_sandbox_usable(&sandbox) {
        error!(error = %e, "Android worker cannot start: task sandboxes cannot be created");
        *lock_unpoisoned(&state.status) = format!("ERROR: {e}");
        state.running.store(false, Ordering::SeqCst);
        return false;
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (power_events_tx, power_events_rx) = mpsc::channel::<SystemPowerEvent>(16);
    let worker_id = resolve_android_worker_id(&state, &config);
    config = config.with_worker_id(worker_id);

    logging::set_redacted_ticket(p2p_ticket.clone());
    state.ever_connected.store(false, Ordering::SeqCst);
    state.host_sleeping.store(false, Ordering::SeqCst);
    state
        .sleep_disconnect_observed
        .store(false, Ordering::SeqCst);
    *lock_unpoisoned(&state.control_handle) = None;
    *lock_unpoisoned(&state.evacuation_reason) = None;
    *lock_unpoisoned(&state.worker_id) = Some(worker_id);
    *lock_unpoisoned(&state.p2p_ticket) = p2p_ticket;
    *lock_unpoisoned(&state.power_events_tx) = Some(power_events_tx);
    *lock_unpoisoned(&state.shutdown_tx) = Some(shutdown_tx);
    *lock_unpoisoned(&state.status) = "STARTING".to_string();

    let my_generation = state.generation.fetch_add(1, Ordering::SeqCst) + 1;

    let state_clone = Arc::clone(&state);
    let handle = std::thread::Builder::new()
        .name("OxideWorker-Tokio".to_string())
        .spawn(move || {
            let self_exit_status: Option<String> = {
                let _worker_guard = WorkerThreadGuard::new();
                if *shutdown_rx.borrow() {
                    None
                } else {
                    match tokio::runtime::Builder::new_multi_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => {
                            let status_opt = rt.block_on(async {
                                if *shutdown_rx.borrow() {
                                    return None;
                                }
                                let mut init_shutdown_rx = shutdown_rx.clone();
                                let client_opt = tokio::select! {
                                    biased;
                                    _ = init_shutdown_rx.changed() => None,
                                    res = tokio::task::spawn_blocking(move || {
                                        build_android_worker_client(config, power_events_rx)
                                    }) => res.ok(),
                                };
                                let Some(mut client) = client_opt else {
                                    return (!*shutdown_rx.borrow())
                                        .then(|| "STOPPED".to_string());
                                };
                                if *shutdown_rx.borrow() {
                                    return None;
                                }
                                {
                                    let _lifecycle_guard = lock_unpoisoned(&state_clone.lifecycle);
                                    if state_clone.generation.load(Ordering::SeqCst) == my_generation
                                        && !state_clone.stopping.load(Ordering::SeqCst)
                                    {
                                        *lock_unpoisoned(&state_clone.control_handle) =
                                            Some(client.control_handle());
                                    }
                                }
                                info!(worker_id = %worker_id, "In-process Android worker starting run loop");
                                let stop_check_rx = shutdown_rx.clone();
                                let outcome = client.run(shutdown_rx).await;
                                if *stop_check_rx.borrow() {
                                    None
                                } else {
                                    Some(match outcome {
                                        Ok(()) => "STOPPED".to_string(),
                                        Err(e) => {
                                            error!(worker_id = %worker_id, error = %e, "Worker supervisor exited with error");
                                            format!("ERROR: {}", logging::redact_log_line(&e.to_string()))
                                        }
                                    })
                                }
                            });
                            rt.shutdown_background();
                            status_opt
                        }
                        Err(e) => {
                            error!("Failed to initialize Tokio runtime for Android worker: {}", e);
                            (!*shutdown_rx.borrow()).then(|| format!("ERROR: {e}"))
                        }
                    }
                }
            };

            if let Some(final_status) = self_exit_status {
                let _lifecycle_guard = lock_unpoisoned(&state_clone.lifecycle);
                if state_clone.generation.load(Ordering::SeqCst) == my_generation
                    && !state_clone.stopping.load(Ordering::SeqCst)
                {
                    *lock_unpoisoned(&state_clone.control_handle) = None;
                    *lock_unpoisoned(&state_clone.power_events_tx) = None;
                    state_clone.host_sleeping.store(false, Ordering::SeqCst);
                    state_clone
                        .sleep_disconnect_observed
                        .store(false, Ordering::SeqCst);
                    *lock_unpoisoned(&state_clone.status) = final_status;
                    state_clone.running.store(false, Ordering::SeqCst);
                }
            }
        });

    match handle {
        Ok(h) => {
            *lock_unpoisoned(&state.thread_handle) = Some(h);
            true
        }
        Err(e) => {
            error!("Failed to spawn native worker thread: {}", e);
            *lock_unpoisoned(&state.power_events_tx) = None;
            *lock_unpoisoned(&state.shutdown_tx) = None;
            state.host_sleeping.store(false, Ordering::SeqCst);
            state
                .sleep_disconnect_observed
                .store(false, Ordering::SeqCst);
            state.running.store(false, Ordering::SeqCst);
            *lock_unpoisoned(&state.status) = format!("SPAWN_ERROR: {}", e);
            false
        }
    }
}

/// Backward-compatible worker start implementation without P2P ticket parameter.
pub fn start_worker_legacy_impl(
    master_addr: String,
    worker_name: String,
    cores: i32,
    ram_mb: i64,
    simulate_gpu: bool,
    heartbeat_interval_secs: i64,
) -> bool {
    start_worker_impl(
        master_addr,
        None,
        worker_name,
        cores,
        ram_mb,
        simulate_gpu,
        heartbeat_interval_secs,
    )
}

/// Worker start implementation accepting an explicit cluster secret parameter.
#[allow(clippy::too_many_arguments)]
pub fn start_worker_with_secret_impl(
    master_addr: String,
    p2p_ticket: Option<String>,
    cluster_secret: Option<String>,
    worker_name: String,
    cores: i32,
    ram_mb: i64,
    simulate_gpu: bool,
    heartbeat_interval_secs: i64,
) -> bool {
    if let Some(ref sec) = cluster_secret {
        if !set_cluster_secret_impl(sec) {
            return false;
        }
    }
    start_worker_impl(
        master_addr,
        p2p_ticket,
        worker_name,
        cores,
        ram_mb,
        simulate_gpu,
        heartbeat_interval_secs,
    )
}

/// Core implementation for stopping the native worker client without blocking the calling thread.
///
/// Signals the worker's shutdown channel, marks the bridge as stopping (`stopping = true`,
/// status `STOPPING`), releases the running state, and spawns a detached thread to `join()` the
/// worker thread and set the final status (`STOPPED`) once the worker finishes draining.
pub fn stop_worker_impl() -> bool {
    let state = get_worker_state();
    let _lifecycle_guard = lock_unpoisoned(&state.lifecycle);
    let was_stopping = state.stopping.swap(true, Ordering::SeqCst);

    let handle_opt = lock_unpoisoned(&state.thread_handle).take();
    *lock_unpoisoned(&state.power_events_tx) = None;
    state.host_sleeping.store(false, Ordering::SeqCst);
    state
        .sleep_disconnect_observed
        .store(false, Ordering::SeqCst);
    let tx_opt = lock_unpoisoned(&state.shutdown_tx).take();
    if let Some(ref tx) = tx_opt {
        let _ = tx.send(true);
    }

    if handle_opt.is_some() {
        *lock_unpoisoned(&state.status) = "STOPPING".to_string();
    }

    let was_running = state
        .running
        .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok();

    if !was_running && handle_opt.is_none() {
        if !was_stopping {
            state.stopping.store(false, Ordering::SeqCst);
        }
        return true;
    }

    if let Some(h) = handle_opt {
        let state_clone = Arc::clone(&state);
        std::thread::spawn(move || {
            let _ = h.join();
            let _lifecycle_guard = lock_unpoisoned(&state_clone.lifecycle);
            *lock_unpoisoned(&state_clone.control_handle) = None;
            *lock_unpoisoned(&state_clone.power_events_tx) = None;
            state_clone.host_sleeping.store(false, Ordering::SeqCst);
            state_clone
                .sleep_disconnect_observed
                .store(false, Ordering::SeqCst);
            state_clone.ever_connected.store(false, Ordering::SeqCst);
            *lock_unpoisoned(&state_clone.status) = "STOPPED".to_string();
            state_clone.stopping.store(false, Ordering::SeqCst);
        });
    } else if !was_stopping {
        *lock_unpoisoned(&state.control_handle) = None;
        *lock_unpoisoned(&state.power_events_tx) = None;
        state.host_sleeping.store(false, Ordering::SeqCst);
        state
            .sleep_disconnect_observed
            .store(false, Ordering::SeqCst);
        state.ever_connected.store(false, Ordering::SeqCst);
        state.stopping.store(false, Ordering::SeqCst);
        *lock_unpoisoned(&state.status) = "STOPPED".to_string();
    }
    true
}

/// Core implementation for checking if the native worker is running.
pub fn is_running_impl() -> bool {
    let state = get_worker_state();
    state.running.load(Ordering::SeqCst)
}

/// Classifies a sanitized `last_error` string as a master refusal (`REFUSED`) vs transient
/// transport loss (`LOST`).
///
/// Matches exact [`rusty_grid_core::error::GridError`] display prefixes and master refusal
/// sentences rather than loose substrings (`"auth"`, `"secret"`, `"protocol"`), so a master
/// restarting mid-handshake (`"Protocol framing error: ..."`, `"Connection closed unexpectedly"`)
/// or announcing an in-progress handover (`"[oxs-moving v1]"`) is reported as `LOST`, not
/// `REFUSED`.
fn is_refusal_error(msg: &str) -> bool {
    let trimmed = msg.trim();
    if trimmed.contains("[oxs-moving v1]") {
        return false;
    }
    trimmed.starts_with("Authentication failed:")
        || trimmed.starts_with("Authentication required:")
        || trimmed.starts_with("Worker registration rejected:")
        || trimmed.starts_with("Registration rejected by master")
        || trimmed.contains("Incompatible protocol version ")
        || trimmed.contains("Invalid P2P ticket")
        || trimmed.contains("member has been revoked")
        || trimmed.contains("does not have the worker role")
}

/// Sanitizes a raw battery temperature received across JNI (`AND-4`, design 0128 AN2 (f)).
///
/// Unknown sentinels (`NaN`, `±inf`, legacy `-1.0`) and physically impossible readings outside
/// `[-50.0, 120.0]` map to `None` ("unknown"), never `-1.0`.
pub fn sanitize_jni_battery_temperature(raw: f32) -> Option<f32> {
    if !raw.is_finite() || raw == -1.0 || !(-50.0..=120.0).contains(&raw) {
        None
    } else {
        Some(raw)
    }
}

/// Formats an optional battery temperature for display, returning `"unknown"` when absent.
pub fn format_battery_temperature(temp: Option<f32>) -> String {
    match temp {
        Some(t) if t.is_finite() => format!("{t:.1} C"),
        _ => "unknown".to_string(),
    }
}

struct LiveStatusView {
    status: String,
    connection_state: &'static str,
    connected: bool,
    reason: Option<String>,
    active_tasks: usize,
    tasks_started: u64,
    link_kind: Option<String>,
}

fn derive_live_status(
    base_status: &str,
    is_running: bool,
    is_stopping: bool,
    host_sleeping: &AtomicBool,
    sleep_disconnect_observed: &AtomicBool,
    ever_connected: &AtomicBool,
    snapshot: Option<&ControlStatusSnapshot>,
) -> LiveStatusView {
    let active_tasks = snapshot.map_or(0, |s| s.active_tasks);
    let tasks_started = snapshot.map_or(0, |s| s.tasks_started);
    let link_kind = snapshot.and_then(|s| s.link_kind.map(|k| k.as_str().to_string()));

    if is_stopping {
        return LiveStatusView {
            status: "STOPPING".to_string(),
            connection_state: "stopping",
            connected: false,
            reason: None,
            active_tasks,
            tasks_started,
            link_kind,
        };
    }

    if !is_running {
        if let Some(err) = base_status
            .strip_prefix("ERROR: ")
            .or_else(|| base_status.strip_prefix("SPAWN_ERROR: "))
        {
            let clean = logging::redact_log_line(err);
            return LiveStatusView {
                status: logging::redact_log_line(base_status),
                connection_state: "refused",
                connected: false,
                reason: Some(clean),
                active_tasks: 0,
                tasks_started: 0,
                link_kind: None,
            };
        }
        return LiveStatusView {
            status: "STOPPED".to_string(),
            connection_state: "stopped",
            connected: false,
            reason: None,
            active_tasks: 0,
            tasks_started: 0,
            link_kind: None,
        };
    }

    if let Some(snap) = snapshot {
        if host_sleeping.load(Ordering::SeqCst) {
            if snap.connected == Some(true) {
                if sleep_disconnect_observed.load(Ordering::SeqCst) {
                    host_sleeping.store(false, Ordering::SeqCst);
                    sleep_disconnect_observed.store(false, Ordering::SeqCst);
                    ever_connected.store(true, Ordering::SeqCst);
                    return LiveStatusView {
                        status: "RUNNING".to_string(),
                        connection_state: "connected",
                        connected: true,
                        reason: None,
                        active_tasks,
                        tasks_started,
                        link_kind,
                    };
                }
                return LiveStatusView {
                    status: "SLEEPING".to_string(),
                    connection_state: "sleeping",
                    connected: false,
                    reason: Some(SYSTEM_SLEEP_DISCONNECT_REASON.to_string()),
                    active_tasks,
                    tasks_started,
                    link_kind: None,
                };
            }
            sleep_disconnect_observed.store(true, Ordering::SeqCst);
            return LiveStatusView {
                status: "SLEEPING".to_string(),
                connection_state: "sleeping",
                connected: false,
                reason: Some(SYSTEM_SLEEP_DISCONNECT_REASON.to_string()),
                active_tasks,
                tasks_started,
                link_kind: None,
            };
        }
        if snap.connected == Some(true) {
            ever_connected.store(true, Ordering::SeqCst);
            return LiveStatusView {
                status: "RUNNING".to_string(),
                connection_state: "connected",
                connected: true,
                reason: None,
                active_tasks,
                tasks_started,
                link_kind,
            };
        }
        if snap.last_error.as_deref() == Some(SYSTEM_SLEEP_DISCONNECT_REASON) {
            return LiveStatusView {
                status: "SLEEPING".to_string(),
                connection_state: "sleeping",
                connected: false,
                reason: Some(SYSTEM_SLEEP_DISCONNECT_REASON.to_string()),
                active_tasks,
                tasks_started,
                link_kind: None,
            };
        }
        if let Some(ref raw_err) = snap.last_error {
            let err = logging::redact_log_line(raw_err);
            if is_refusal_error(&err) {
                return LiveStatusView {
                    status: format!("REFUSED: {err}"),
                    connection_state: "refused",
                    connected: false,
                    reason: Some(err),
                    active_tasks,
                    tasks_started,
                    link_kind: None,
                };
            }
            return LiveStatusView {
                status: "LOST".to_string(),
                connection_state: "lost",
                connected: false,
                reason: Some(err),
                active_tasks,
                tasks_started,
                link_kind: None,
            };
        }
        if ever_connected.load(Ordering::SeqCst) {
            return LiveStatusView {
                status: "LOST".to_string(),
                connection_state: "lost",
                connected: false,
                reason: Some("Connection to master lost; reconnecting".to_string()),
                active_tasks,
                tasks_started,
                link_kind: None,
            };
        }
    } else if host_sleeping.load(Ordering::SeqCst) {
        return LiveStatusView {
            status: "SLEEPING".to_string(),
            connection_state: "sleeping",
            connected: false,
            reason: Some(SYSTEM_SLEEP_DISCONNECT_REASON.to_string()),
            active_tasks: 0,
            tasks_started: 0,
            link_kind: None,
        };
    }

    LiveStatusView {
        status: "STARTING".to_string(),
        connection_state: "starting",
        connected: false,
        reason: None,
        active_tasks,
        tasks_started,
        link_kind: None,
    }
}

/// Core implementation for querying detailed worker status JSON.
///
/// Reports `RUNNING` (`connection_state = "connected"`) only after the worker has registered with
/// the master (`AND-4`, design 0128 AN2 (d)).
pub fn get_worker_status_impl() -> String {
    let state = get_worker_state();
    let base_status = lock_unpoisoned(&state.status).clone();
    let worker_id_str = lock_unpoisoned(&state.worker_id)
        .map(|u| u.to_string())
        .unwrap_or_default();
    let is_running = state.running.load(Ordering::SeqCst);
    let is_stopping = state.stopping.load(Ordering::SeqCst);
    let p2p_ticket = lock_unpoisoned(&state.p2p_ticket).clone();
    let telemetry = lock_unpoisoned(&state.telemetry).clone();
    let snap = lock_unpoisoned(&state.control_handle)
        .clone()
        .map(|h| h.snapshot());
    let live = derive_live_status(
        &base_status,
        is_running,
        is_stopping,
        &state.host_sleeping,
        &state.sleep_disconnect_observed,
        &state.ever_connected,
        snap.as_ref(),
    );
    let temp_display = format_battery_temperature(telemetry.battery_temperature);

    serde_json::json!({
        "status": live.status,
        "connection_state": live.connection_state,
        "connected": live.connected,
        "reason": live.reason,
        "active_tasks": live.active_tasks,
        "tasks_started": live.tasks_started,
        "link_kind": live.link_kind,
        "running": is_running,
        "worker_id": worker_id_str,
        "p2p_ticket": p2p_ticket,
        "telemetry": {
            "battery_pct": telemetry.battery_pct,
            "battery_temperature": telemetry.battery_temperature,
            "battery_temperature_display": temp_display,
            "is_charging": telemetry.is_charging,
            "thermal_throttled": telemetry.thermal_throttled,
            "network_type": telemetry.network_type,
        },
    })
    .to_string()
}

/// Detailed mobile telemetry update supporting battery temperature and active network type.
pub fn update_telemetry_detailed_impl(
    battery_pct: i32,
    is_charging: bool,
    thermal_throttled: bool,
    battery_temperature: Option<f32>,
    network_type: Option<String>,
) -> bool {
    let state = get_worker_state();
    let pct = if (0..=100).contains(&battery_pct) {
        Some(battery_pct as u8)
    } else {
        None
    };
    let temp = battery_temperature.filter(|&t| !t.is_nan() && (-50.0..=120.0).contains(&t));
    let net = network_type.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("unknown")
            || trimmed.eq_ignore_ascii_case("none")
        {
            None
        } else {
            Some(trimmed.to_lowercase())
        }
    });

    let mut telem = lock_unpoisoned(&state.telemetry);
    telem.battery_pct = pct;
    telem.battery_temperature = temp;
    telem.is_charging = Some(is_charging);
    telem.thermal_throttled = thermal_throttled;
    telem.network_type = net.clone();
    // The worker's scheduling view of this device: without this the Master would keep the
    // registration-time snapshot for the whole run.
    let bat_tier = MobileLiveStatus::compute_battery_tier(pct, Some(is_charging));
    let therm_tier = MobileLiveStatus::compute_thermal_tier(temp, thermal_throttled);
    state.mobile.update(MobileLiveStatus {
        battery_pct: pct,
        is_charging: Some(is_charging),
        thermal_throttled,
        battery_temperature: temp,
        network_type: net,
        battery_tier: Some(bat_tier),
        thermal_tier: Some(therm_tier),
    });
    true
}

/// Updates the mobile telemetry state injected from the Android SDK.
/// Backward-compatible wrapper calling `update_telemetry_detailed_impl`.
pub fn update_telemetry_impl(battery_pct: i32, is_charging: bool, thermal_throttled: bool) -> bool {
    update_telemetry_detailed_impl(battery_pct, is_charging, thermal_throttled, None, None)
}

/// Sends `SystemPowerEvent::WillSleep` to the running in-process worker so it drains active
/// tasks, flushes checkpoints, sends `WorkerMessage::Disconnecting { reason: "system sleep" }`,
/// and pauses reconnection until [`notify_system_wake_impl`] is called (`AND-3`, design 0128 AN3).
///
/// Waits at most [`PRESLEEP_ACK_HARD_DEADLINE`] for the worker to finish draining and flushing
/// the disconnect frame so the Android `BroadcastReceiver` (`goAsync()`) can hold off suspension
/// until evacuation is on the wire.
fn send_will_sleep_to_running_worker(state: &WorkerState, reason: String) -> Option<bool> {
    *lock_unpoisoned(&state.evacuation_reason) = Some(reason);
    if !state.running.load(Ordering::SeqCst) {
        return None;
    }
    let tx = lock_unpoisoned(&state.power_events_tx).clone()?;
    state
        .sleep_disconnect_observed
        .store(false, Ordering::SeqCst);
    state.host_sleeping.store(true, Ordering::SeqCst);
    let (ack_guard, ack_waiter) = PowerAckGuard::pair();
    match tx.try_send(SystemPowerEvent::WillSleep {
        ack: Some(ack_guard),
    }) {
        Ok(()) => {
            let acked = ack_waiter.wait_timeout(PRESLEEP_ACK_HARD_DEADLINE);
            info!(
                acknowledged = acked,
                "Android pre-sleep drain via SystemPowerEvent::WillSleep completed"
            );
            Some(true)
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            state.host_sleeping.store(false, Ordering::SeqCst);
            state
                .sleep_disconnect_observed
                .store(false, Ordering::SeqCst);
            warn!("Android power event channel full while delivering WillSleep");
            Some(false)
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            state.host_sleeping.store(false, Ordering::SeqCst);
            state
                .sleep_disconnect_observed
                .store(false, Ordering::SeqCst);
            Some(false)
        }
    }
}

/// Notifies the running worker that Android entered device idle (Doze) mode (`AND-3`).
///
/// Uses the desktop PWR-2/PWR-3 [`SystemPowerEvent::WillSleep`] path rather than permanent
/// shutdown so the worker can reconnect with the same `worker_id` on [`notify_system_wake_impl`].
pub fn notify_system_sleep_impl() -> bool {
    let state = get_worker_state();
    send_will_sleep_to_running_worker(&state, SYSTEM_SLEEP_DISCONNECT_REASON.to_string())
        .unwrap_or(false)
}

/// Notifies the running worker that Android exited device idle (Doze) mode (`AND-3`).
///
/// Delivers [`SystemPowerEvent::DidWake`] on the shared PWR-2/PWR-3 channel so the sleeping worker
/// immediately reconnects and re-registers with the same `worker_id`. Duplicate non-idle notices
/// while already awake and connected are treated as clean no-ops.
pub fn notify_system_wake_impl() -> bool {
    let state = get_worker_state();
    let was_sleeping = state.host_sleeping.swap(false, Ordering::SeqCst);
    state
        .sleep_disconnect_observed
        .store(false, Ordering::SeqCst);
    *lock_unpoisoned(&state.evacuation_reason) = None;
    if !state.running.load(Ordering::SeqCst) {
        return false;
    }
    let Some(tx) = lock_unpoisoned(&state.power_events_tx).clone() else {
        return false;
    };
    let already_connected = lock_unpoisoned(&state.control_handle)
        .as_ref()
        .is_some_and(|h| h.snapshot().connected == Some(true));
    if !was_sleeping && already_connected {
        return true;
    }
    match tx.try_send(SystemPowerEvent::DidWake) {
        Ok(()) => {
            info!("Android wake notice delivered via SystemPowerEvent::DidWake");
            true
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!("Android power event channel full while delivering DidWake");
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Handles Android `PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED` (`AND-3`, design 0128 AN3).
///
/// `is_idle = true` evacuates active tasks via [`SystemPowerEvent::WillSleep`]
/// (`Disconnecting { reason: "system sleep" }`); `is_idle = false` wakes the worker via
/// [`SystemPowerEvent::DidWake`] so it re-registers with the same `worker_id`.
pub fn on_device_idle_mode_changed_impl(is_idle: bool) -> bool {
    if is_idle {
        notify_system_sleep_impl()
    } else {
        notify_system_wake_impl()
    }
}

/// Triggers reversible pre-sleep task evacuation via the PWR-2/PWR-3 [`SystemPowerEvent::WillSleep`]
/// path (`AND-3`). Never triggers permanent worker shutdown so [`notify_system_wake_impl`] can
/// reconnect the worker with the same `worker_id`.
pub fn trigger_fast_evacuation_impl(reason: &str) -> bool {
    let state = get_worker_state();
    let r = if reason.trim().is_empty() {
        SYSTEM_SLEEP_DISCONNECT_REASON.to_string()
    } else {
        reason.trim().to_string()
    };
    info!(reason = %r, "Triggering reversible pre-sleep evacuation via SystemPowerEvent::WillSleep");
    send_will_sleep_to_running_worker(&state, r).unwrap_or(true)
}

/// Retrieves the active evacuation reason, if any.
pub fn get_evacuation_reason_impl() -> Option<String> {
    let state = get_worker_state();
    let reason = lock_unpoisoned(&state.evacuation_reason).clone();
    reason
}

/// Retrieves the current cached mobile telemetry.
pub fn get_telemetry_impl() -> MobileTelemetry {
    let state = get_worker_state();
    let telem = lock_unpoisoned(&state.telemetry).clone();
    telem
}

/// Core implementation for probing the LAN via UDP discovery to locate an active Master.
pub fn discover_master_impl(timeout_ms: i64) -> String {
    let timeout = if timeout_ms > 0 {
        Duration::from_millis(timeout_ms as u64)
    } else {
        Duration::from_millis(2500)
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return serde_json::json!({
                "found": false,
                "error": format!("Failed to initialize Tokio runtime: {e}")
            })
            .to_string();
        }
    };

    let beacon_opt = rt.block_on(rusty_grid_core::discovery::discover_master(
        timeout,
        rusty_grid_core::DEFAULT_DISCOVERY_PORT,
    ));

    match beacon_opt {
        Some(beacon) => serde_json::json!({
            "found": true,
            "cluster_addr": beacon.cluster_addr,
            "web_ui_url": beacon.web_ui_url,
            "hostname": beacon.hostname,
            "worker_count": beacon.worker_count,
            "timestamp": beacon.timestamp,
        })
        .to_string(),
        None => serde_json::json!({
            "found": false
        })
        .to_string(),
    }
}

// ==============================================================================
// JNI helpers (jni 0.22: native methods receive an `EnvUnowned`, JNI calls need an `Env`)
// ==============================================================================

/// Runs `f` with the thread's `Env`. A JNI error is returned to the caller, who picks the
/// fallback; a Rust panic is not caught here, so it still stops at the `extern "system"`
/// boundary exactly as it did with `jni` 0.21.
fn with_jni_env<'local, T>(
    env: &mut EnvUnowned<'local>,
    f: impl FnOnce(&mut Env<'local>) -> jni::errors::Result<T>,
) -> jni::errors::Result<T> {
    match env.with_env_no_catch(f).into_outcome() {
        jni::Outcome::Ok(value) => Ok(value),
        jni::Outcome::Err(err) => Err(err),
        jni::Outcome::Panic(payload) => std::panic::resume_unwind(payload),
    }
}

/// Copies a Java string into a Rust `String`.
fn jstring_to_string<'local>(
    env: &mut EnvUnowned<'local>,
    value: &JString<'local>,
) -> jni::errors::Result<String> {
    with_jni_env(env, |env| value.try_to_string(env))
}

/// Builds a Java string and hands its raw reference to the JVM, or null when that fails.
fn string_to_jstring<'local>(env: &mut EnvUnowned<'local>, value: &str) -> jstring {
    match with_jni_env(env, |env| JString::from_str(env, value)) {
        Ok(s) => s.as_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

// ==============================================================================
// JNI Exported Functions: com.oxideswarm.worker.runner.OxideWorkerBridge
// ==============================================================================

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeStartWorker<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    master_addr: JString<'local>,
    p2p_ticket: JString<'local>,
    worker_name: JString<'local>,
    cores: jint,
    ram_mb: jlong,
    simulate_gpu: jboolean,
    heartbeat_interval_secs: jlong,
) -> jboolean {
    let master: String = match jstring_to_string(&mut env, &master_addr) {
        Ok(s) => s,
        Err(_) => return JNI_FALSE,
    };
    let ticket_str: Option<String> = match jstring_to_string(&mut env, &p2p_ticket) {
        Ok(s) => {
            let val: String = s;
            if val.trim().is_empty() {
                None
            } else {
                Some(val)
            }
        }
        Err(_) => None,
    };
    let name: String = jstring_to_string(&mut env, &worker_name).unwrap_or_default();
    if start_worker_impl(
        master,
        ticket_str,
        name,
        cores,
        ram_mb,
        simulate_gpu,
        heartbeat_interval_secs,
    ) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// Hands the app's writable sandbox directory to the worker; call it before `nativeStartWorker`.
// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeSetSandboxDir<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    sandbox_dir: JString<'local>,
) -> jboolean {
    let dir: String = match jstring_to_string(&mut env, &sandbox_dir) {
        Ok(s) => s,
        Err(_) => return JNI_FALSE,
    };
    if set_sandbox_dir_impl(dir) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// Hands the app's persistent worker identity file path to the worker; call it before
/// `nativeStartWorker` so restarts and reboots keep the same `worker_id`.
// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeSetWorkerIdFile<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    id_file_path: JString<'local>,
) -> jboolean {
    let path: String = match jstring_to_string(&mut env, &id_file_path) {
        Ok(s) => s,
        Err(_) => return JNI_FALSE,
    };
    if set_worker_id_file_impl(path) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// Sets the shared cluster secret before starting the worker.
// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeSetClusterSecret<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    cluster_secret: JString<'local>,
) -> jboolean {
    let secret_str: String = match jstring_to_string(&mut env, &cluster_secret) {
        Ok(s) => s,
        Err(_) => return JNI_FALSE,
    };
    if set_cluster_secret_impl(&secret_str) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeUpdateTelemetry<
    'local,
>(
    _env: EnvUnowned<'local>,
    _class: JClass<'local>,
    battery_pct: jint,
    is_charging: jboolean,
    thermal_throttled: jboolean,
) -> jboolean {
    if update_telemetry_impl(battery_pct, is_charging, thermal_throttled) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeUpdateTelemetryDetailed<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    battery_pct: jint,
    is_charging: jboolean,
    thermal_throttled: jboolean,
    battery_temperature: jfloat,
    network_type: JString<'local>,
) -> jboolean {
    let net_opt: Option<String> = match jstring_to_string(&mut env, &network_type) {
        Ok(s) => {
            let val: String = s;
            if val.trim().is_empty() {
                None
            } else {
                Some(val)
            }
        }
        Err(_) => None,
    };
    let temp_opt = sanitize_jni_battery_temperature(battery_temperature);

    if update_telemetry_detailed_impl(
        battery_pct,
        is_charging,
        thermal_throttled,
        temp_opt,
        net_opt,
    ) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeStopWorker<
    'local,
>(
    _env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jboolean {
    if stop_worker_impl() {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeIsRunning<
    'local,
>(
    _env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jboolean {
    if is_running_impl() {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeGetWorkerStatus<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let status = get_worker_status_impl();
    string_to_jstring(&mut env, &status)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeDiscoverMaster<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    timeout_ms: jlong,
) -> jstring {
    let status = discover_master_impl(timeout_ms);
    string_to_jstring(&mut env, &status)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeTriggerFastEvacuation<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    reason: JString<'local>,
) -> jboolean {
    let reason_str: String = match jstring_to_string(&mut env, &reason) {
        Ok(s) => s,
        Err(_) => SYSTEM_SLEEP_DISCONNECT_REASON.to_string(),
    };
    if trigger_fast_evacuation_impl(&reason_str) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// Forwards Android `PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED` into the worker's
/// `SystemPowerEvent` stream (`AND-3`, design 0128 AN3).
// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_worker_runner_OxideWorkerBridge_nativeOnDeviceIdleModeChanged<
    'local,
>(
    _env: EnvUnowned<'local>,
    _class: JClass<'local>,
    is_idle: jboolean,
) -> jboolean {
    if on_device_idle_mode_changed_impl(is_idle) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// ==============================================================================
// Unit Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn set_start_claim_hook_for_testing(hook: impl FnOnce() + Send + 'static) {
        *lock_unpoisoned(&START_CLAIM_HOOK) = Some(Box::new(hook));
    }

    /// Design 0021: when the app names no sandbox directory, the bridge's check creates the
    /// default private root with mode 700 itself, so the worker's own check accepts it. Without
    /// `ensure_private_root_blocking`, `create_dir_all` would leave the umask mode (755 under the
    /// usual 022) and the worker would refuse the root for good.
    #[cfg(unix)]
    #[test]
    fn test_bridge_check_creates_the_default_private_root_with_mode_700() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let sandbox = SandboxConfig::default_under(temp.path());
        check_sandbox_usable(&sandbox).expect("the bridge check passes");
        let root = sandbox.base_dir.parent().unwrap();
        let mode = std::fs::symlink_metadata(root)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o700, "root {} has mode {mode:o}", root.display());
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(sandbox.ensure_usable())
            .expect("the worker's own check accepts what the bridge created");
    }

    static TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
    const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

    fn wait_until_not_stopping() {
        let ws = get_worker_state();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while ws.stopping.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !ws.stopping.load(Ordering::SeqCst),
            "worker stayed STOPPING past 60s guard"
        );
    }

    fn reset_test_state() {
        *lock_unpoisoned(&START_CLAIM_HOOK) = None;
        stop_worker_impl();
        wait_until_not_stopping();
        reset_worker_thread_counts_for_testing();
        set_p2p_minimal_preset_for_testing(false);
        let ws = get_worker_state();
        *lock_unpoisoned(&ws.telemetry) = MobileTelemetry::default();
        ws.mobile.set(None);
        *lock_unpoisoned(&ws.worker_id) = None;
        *lock_unpoisoned(&ws.worker_id_file) = None;
        *lock_unpoisoned(&ws.control_handle) = None;
        *lock_unpoisoned(&ws.p2p_ticket) = None;
        *lock_unpoisoned(&ws.cluster_secret) = None;
        *lock_unpoisoned(&ws.sandbox_dir) = None;
        *lock_unpoisoned(&ws.evacuation_reason) = None;
        *lock_unpoisoned(&ws.power_events_tx) = None;
        *lock_unpoisoned(&ws.status) = "STOPPED".to_string();
        ws.running.store(false, Ordering::SeqCst);
        ws.stopping.store(false, Ordering::SeqCst);
        ws.host_sleeping.store(false, Ordering::SeqCst);
        ws.sleep_disconnect_observed.store(false, Ordering::SeqCst);
        ws.ever_connected.store(false, Ordering::SeqCst);
        logging::set_redacted_secret(None);
        logging::set_redacted_ticket(None);
    }

    #[test]
    fn test_jni_telemetry_reaches_the_handle_shared_with_the_worker() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let state = get_worker_state();
        assert!(
            state.mobile.live_status().is_none(),
            "nothing known before the app reports"
        );

        assert!(update_telemetry_detailed_impl(
            23,
            false,
            true,
            Some(41.5),
            None
        ));
        let live = state
            .mobile
            .live_status()
            .expect("the report must reach the worker's handle");
        assert_eq!(live.battery_pct, Some(23));
        assert_eq!(live.is_charging, Some(false));
        assert!(live.thermal_throttled);

        // Later reports replace it; an out-of-range percentage becomes "unknown", not a wrong number.
        assert!(update_telemetry_impl(150, true, false));
        let live = state.mobile.live_status().unwrap();
        assert_eq!(live.battery_pct, None);
        assert_eq!(live.is_charging, Some(true));
        assert!(!live.thermal_throttled);
        reset_test_state();
    }

    /// A fresh, empty directory under the platform temp dir (removed again by the caller).
    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oxide-bridge-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn status_text() -> String {
        let status: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
        status["status"].as_str().unwrap().to_string()
    }

    #[test]
    fn test_worker_start_refuses_an_unwritable_sandbox_dir_and_says_why() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        // What an app sees when nobody handed it a writable directory: the base cannot be created.
        let dir = scratch_dir("blocked");
        let blocker = dir.join("not-a-directory");
        std::fs::write(&blocker, b"x").unwrap();
        assert!(set_sandbox_dir_impl(
            blocker.join("sandboxes").display().to_string()
        ));

        assert!(
            !start_worker_impl(
                "127.0.0.1:59990".into(),
                None,
                "NoSandbox".into(),
                2,
                1024,
                false,
                5
            ),
            "a worker that cannot create task sandboxes must not pretend to have started"
        );
        assert!(!is_running_impl());
        let status = status_text();
        assert!(status.starts_with("ERROR: "), "{status}");
        assert!(status.contains("sandbox base directory"), "{status}");
        assert!(status.contains("not-a-directory"), "{status}");
        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_worker_start_uses_the_sandbox_dir_the_app_handed_over() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("handed-over");
        let sandboxes = dir.join("cache").join("sandboxes");
        assert!(set_sandbox_dir_impl(sandboxes.display().to_string()));

        assert!(start_worker_impl(
            "127.0.0.1:59991".into(),
            None,
            "WithSandbox".into(),
            2,
            1024,
            false,
            5
        ));
        assert!(
            sandboxes.is_dir(),
            "the worker must have prepared the directory it was given"
        );
        assert!(stop_worker_impl());
        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_worker_that_fails_after_starting_reports_the_reason_in_its_status() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        set_p2p_minimal_preset_for_testing(true);
        let dir = scratch_dir("bad-ticket");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        // `run()` refuses an unusable P2P ticket right away, on the worker's own thread.
        assert!(start_worker_impl(
            "127.0.0.1:59992".into(),
            Some("INVALID_P2P_TICKET_PAYLOAD_NOT_JSON".into()),
            "BadTicket".into(),
            2,
            1024,
            false,
            5,
        ));
        let mut status = status_text();
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        while !status.starts_with("ERROR: ") && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            status = status_text();
        }
        assert!(status.starts_with("ERROR: "), "{status}");
        assert!(status.contains("P2P ticket"), "{status}");
        assert!(!is_running_impl());
        assert!(stop_worker_impl());
        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_initial_worker_state() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let state = get_worker_state();
        let status = get_worker_status_impl();
        assert!(status.contains("status"));
        let running = is_running_impl();
        assert!(!running);
        assert!(!state.running.load(Ordering::SeqCst));
        reset_test_state();
    }

    #[test]
    fn test_worker_lifecycle_stop() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        assert!(stop_worker_impl());
        assert!(!is_running_impl());
        reset_test_state();
    }

    #[test]
    fn test_telemetry_injection_and_retrieval() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        assert!(update_telemetry_impl(85, true, false));
        let telem = get_telemetry_impl();
        assert_eq!(telem.battery_pct, Some(85));
        assert_eq!(telem.is_charging, Some(true));
        assert!(!telem.thermal_throttled);

        // Update with thermal throttling
        assert!(update_telemetry_impl(42, false, true));
        let telem2 = get_telemetry_impl();
        assert_eq!(telem2.battery_pct, Some(42));
        assert_eq!(telem2.is_charging, Some(false));
        assert!(telem2.thermal_throttled);

        // Invalid percentage (e.g. -1 or 120) should map to None
        assert!(update_telemetry_impl(-1, true, false));
        let telem3 = get_telemetry_impl();
        assert_eq!(telem3.battery_pct, None);
        reset_test_state();
    }

    #[test]
    fn test_detailed_telemetry() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        assert!(update_telemetry_detailed_impl(
            80,
            true,
            false,
            Some(38.5),
            Some("WIFI".to_string())
        ));
        let telem = get_telemetry_impl();
        assert_eq!(telem.battery_pct, Some(80));
        assert_eq!(telem.battery_temperature, Some(38.5));
        assert_eq!(telem.battery_temp_c(), Some(38.5));
        assert_eq!(telem.is_charging, Some(true));
        assert!(!telem.thermal_throttled);
        assert_eq!(telem.network_type.as_deref(), Some("wifi"));

        // Boundary tests: NaN or extreme temperatures
        assert!(update_telemetry_detailed_impl(
            50,
            false,
            true,
            Some(f32::NAN),
            Some("  CELLULAR  ".to_string())
        ));
        let telem2 = get_telemetry_impl();
        assert_eq!(telem2.battery_temperature, None);
        assert_eq!(telem2.network_type.as_deref(), Some("cellular"));
        reset_test_state();
    }

    #[test]
    fn test_discover_master_impl() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let res = discover_master_impl(50);
        assert!(res.contains("found"));
        reset_test_state();
    }

    #[test]
    fn test_bridge_cluster_secret_handling() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();

        // 1. Valid hex secret (64 hex characters / 32 bytes)
        let valid_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(set_cluster_secret_impl(valid_hex));
        {
            let state = get_worker_state();
            let sec = lock_unpoisoned(&state.cluster_secret);
            assert!(sec.is_some());
            assert_eq!(sec.as_ref().unwrap().to_hex(), valid_hex);
        }

        // 2. Clear secret with empty string
        assert!(set_cluster_secret_impl("   "));
        {
            let state = get_worker_state();
            assert!(lock_unpoisoned(&state.cluster_secret).is_none());
        }

        // 3. Valid secret file
        let dir = scratch_dir("secret-file");
        let secret_path = dir.join("test.secret");
        std::fs::write(&secret_path, format!("{valid_hex}\n")).unwrap();
        assert!(set_cluster_secret_impl(&secret_path.display().to_string()));
        {
            let state = get_worker_state();
            let sec = lock_unpoisoned(&state.cluster_secret);
            assert!(sec.is_some());
            assert_eq!(sec.as_ref().unwrap().to_hex(), valid_hex);
        }

        // 4. Invalid secret (neither valid hex nor existing file)
        assert!(!set_cluster_secret_impl("not_a_valid_hex_or_file_xyz_123"));
        let status = status_text();
        assert!(
            status.starts_with("ERROR: Invalid cluster secret:"),
            "{status}"
        );

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_stop_worker_returns_while_worker_drains() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("stop-nonblocking");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        let state = get_worker_state();
        let (drain_release_tx, drain_release_rx) = std::sync::mpsc::channel::<()>();
        let (worker_started_tx, worker_started_rx) = std::sync::mpsc::channel::<()>();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let drain_finished = Arc::new(AtomicBool::new(false));
        let drain_finished_worker = Arc::clone(&drain_finished);

        *lock_unpoisoned(&state.shutdown_tx) = Some(shutdown_tx);
        *lock_unpoisoned(&state.status) = "RUNNING".to_string();
        state.running.store(true, Ordering::SeqCst);

        // Simulate a worker thread that stays in shutdown drain until released (`120 s` max).
        let handle = std::thread::Builder::new()
            .name("OxideWorker-DrainSim".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let _ = worker_started_tx.send(());
                    let _ = shutdown_rx.changed().await;
                    let _ = drain_release_rx.recv_timeout(Duration::from_secs(120));
                    drain_finished_worker.store(true, Ordering::SeqCst);
                });
            })
            .unwrap();
        *lock_unpoisoned(&state.thread_handle) = Some(handle);
        worker_started_rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap();

        assert!(stop_worker_impl());
        assert!(
            !drain_finished.load(Ordering::SeqCst),
            "stop_worker_impl must return while worker drain is still blocked"
        );
        assert!(!is_running_impl());
        assert_eq!(status_text(), "STOPPING");

        // Starting while the previous worker is still draining is refused without blocking.
        assert!(
            !start_worker_impl(
                "127.0.0.1:59993".into(),
                None,
                "BlockedWhileStopping".into(),
                2,
                1024,
                false,
                5,
            ),
            "start_worker_impl must refuse to start while the previous worker is still stopping"
        );
        assert!(
            !drain_finished.load(Ordering::SeqCst),
            "start_worker_impl must refuse without waiting for drain completion"
        );
        assert_eq!(status_text(), "STOPPING");

        // Release the simulated drain and verify the join thread sets final status `STOPPED`.
        let _ = drain_release_tx.send(());
        wait_until_not_stopping();
        assert!(drain_finished.load(Ordering::SeqCst));
        assert_eq!(status_text(), "STOPPED");

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_concurrent_start_calls_start_only_one_worker() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("concurrent-start");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_clone = Arc::clone(&accepted);
        let accept_stop = Arc::new(AtomicBool::new(false));
        let accept_stop_clone = Arc::clone(&accept_stop);

        listener.set_nonblocking(true).unwrap();
        let accept_thread = std::thread::spawn(move || {
            let mut held_streams = Vec::new();
            while !accept_stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted_clone.fetch_add(1, Ordering::SeqCst);
                        // Hold the connection open during the window so the single worker does not
                        // immediately reconnect and increment the connection count a second time.
                        held_streams.push(stream);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut join_handles = Vec::new();
        for idx in 0..2 {
            let b = Arc::clone(&barrier);
            let master_addr = addr.clone();
            join_handles.push(std::thread::spawn(move || {
                b.wait();
                start_worker_impl(
                    master_addr,
                    None,
                    format!("ConcurrentWorker-{idx}"),
                    2,
                    1024,
                    false,
                    5,
                )
            }));
        }

        for h in join_handles {
            assert!(h.join().unwrap());
        }
        assert!(is_running_impl());

        // Wait for the started worker to connect to our listener (TEST-133: use a 30 s Instant
        // deadline so slow Windows CI runners have room for Tokio + host tool probes).
        let connect_deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        while accepted.load(Ordering::SeqCst) < 1 && std::time::Instant::now() < connect_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Give any hypothetical second worker thread time to connect as well.
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "Two concurrent start_worker_impl calls must spawn exactly one worker"
        );

        accept_stop.store(true, Ordering::SeqCst);
        let _ = accept_thread.join();
        assert!(stop_worker_impl());
        wait_until_not_stopping();
        assert_eq!(status_text(), "STOPPED");

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_stop_then_start_again_works() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("stop-then-start");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        assert!(start_worker_impl(
            "127.0.0.1:59994".into(),
            None,
            "FirstRun".into(),
            2,
            1024,
            false,
            5,
        ));
        assert!(is_running_impl());
        let first_id: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
        let first_worker_id = first_id["worker_id"].as_str().unwrap().to_string();
        assert!(!first_worker_id.is_empty());

        assert!(stop_worker_impl());
        assert!(!is_running_impl());

        assert!(start_worker_impl(
            "127.0.0.1:59994".into(),
            None,
            "SecondRun".into(),
            2,
            1024,
            false,
            5,
        ));
        assert!(is_running_impl());
        let second_id: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
        let second_worker_id = second_id["worker_id"].as_str().unwrap().to_string();
        assert!(!second_worker_id.is_empty());
        assert_ne!(first_worker_id, second_worker_id);

        assert!(stop_worker_impl());
        wait_until_not_stopping();
        assert_eq!(status_text(), "STOPPED");

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_interleaved_stop_start_at_most_one_worker_thread() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("interleave-stop-start");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let barrier2 = Arc::clone(&barrier);

        let h1 = std::thread::spawn(move || {
            for i in 0..200 {
                barrier.wait();
                if i % 2 == 0 {
                    start_worker_impl(
                        "127.0.0.1:59995".to_string(),
                        None,
                        format!("Interleave-T1-{i}"),
                        1,
                        512,
                        false,
                        5,
                    );
                } else {
                    stop_worker_impl();
                }
                assert!(
                    live_worker_threads_for_testing() <= 1,
                    "More than 1 worker thread detected in thread 1 at iteration {i}"
                );
            }
        });

        let h2 = std::thread::spawn(move || {
            for i in 0..200 {
                barrier2.wait();
                if i % 2 == 0 {
                    stop_worker_impl();
                } else {
                    start_worker_impl(
                        "127.0.0.1:59995".to_string(),
                        None,
                        format!("Interleave-T2-{i}"),
                        1,
                        512,
                        false,
                        5,
                    );
                }
                assert!(
                    live_worker_threads_for_testing() <= 1,
                    "More than 1 worker thread detected in thread 2 at iteration {i}"
                );
            }
        });

        h1.join().unwrap();
        h2.join().unwrap();

        assert!(stop_worker_impl());
        wait_until_not_stopping();

        assert_eq!(
            live_worker_threads_for_testing(),
            0,
            "Expected 0 live worker threads after stop"
        );
        assert!(
            max_live_worker_threads_for_testing() <= 1,
            "Max live worker threads exceeded 1: {}",
            max_live_worker_threads_for_testing()
        );

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cancelled_start_does_not_clobber_stop_status() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        set_p2p_minimal_preset_for_testing(true);
        let dir = scratch_dir("cancelled-start-aba");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        let (claimed_tx, claimed_rx) = std::sync::mpsc::channel::<()>();
        set_start_claim_hook_for_testing(move || {
            let _ = claimed_tx.send(());
            std::thread::sleep(Duration::from_millis(40));
        });

        // Start1 enters `start_worker_impl`, claims `running`, and fires the hook under the
        // lifecycle lock.
        let h_start1 = std::thread::spawn(|| {
            start_worker_impl(
                "127.0.0.1:59996".to_string(),
                Some("ticket-start1".to_string()),
                "Start1".to_string(),
                1,
                512,
                false,
                5,
            )
        });

        claimed_rx.recv_timeout(TEST_WAIT_TIMEOUT).unwrap();

        // While Start1 is inside the hook (holding the lifecycle lock), issue Stop followed by
        // Start2: because the lifecycle lock serializes all transitions, Stop waits for Start1 to
        // finish spawning, stops Start1's worker cleanly, and Start2 then starts a single replacement
        // worker without Start1 clobbering Start2's worker_id, ticket, or status.
        let h_stop_and_start2 = std::thread::spawn(|| {
            assert!(stop_worker_impl());
            wait_until_not_stopping();
            assert_eq!(status_text(), "STOPPED");
            let started = start_worker_impl(
                "127.0.0.1:59996".to_string(),
                Some("ticket-start2".to_string()),
                "Start2".to_string(),
                1,
                512,
                false,
                5,
            );
            assert!(started);
            let st: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            st["worker_id"].as_str().unwrap().to_string()
        });

        assert!(h_start1.join().unwrap());
        let start2_worker_id = h_stop_and_start2.join().unwrap();

        // Wait for Start2's worker thread to enter its runtime so status advances past `STARTING`.
        let status_deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        while status_text() == "STARTING" && std::time::Instant::now() < status_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        // Start2's worker may already have exited because its ticket is not parsable,
        // so check "never two" rather than "exactly one".
        assert!(
            live_worker_threads_for_testing() <= 1,
            "At most one worker thread may be live after Start1 -> Stop -> Start2"
        );
        assert!(
            max_live_worker_threads_for_testing() <= 1,
            "At most one worker thread may be live at any point (max={})",
            max_live_worker_threads_for_testing()
        );
        let final_json: serde_json::Value =
            serde_json::from_str(&get_worker_status_impl()).unwrap();
        assert_eq!(
            final_json["worker_id"].as_str().unwrap(),
            start2_worker_id,
            "Start2's worker_id must be preserved"
        );
        assert_eq!(
            final_json["p2p_ticket"].as_str().unwrap(),
            "ticket-start2",
            "Start2's p2p_ticket must not be overwritten by Start1"
        );
        let status = final_json["status"].as_str().unwrap();
        assert_ne!(
            status, "STARTING",
            "Status must not remain stuck at STARTING"
        );
        assert!(
            status == "RUNNING" || status.starts_with("ERROR: "),
            "Final status must be Start2's outcome (RUNNING or ERROR: ...), got: {status}"
        );

        assert!(stop_worker_impl());
        wait_until_not_stopping();
        assert_eq!(status_text(), "STOPPED");
        assert_eq!(live_worker_threads_for_testing(), 0);

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_self_exiting_worker_then_immediate_start_does_not_panic() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        set_p2p_minimal_preset_for_testing(true);
        let dir = scratch_dir("self-exiting-loop");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        for i in 0..50 {
            let started = start_worker_impl(
                "127.0.0.1:59997".to_string(),
                Some("INVALID_P2P_TICKET_PAYLOAD_NOT_JSON".to_string()),
                format!("SelfExit-{i}"),
                1,
                512,
                false,
                5,
            );
            assert!(started, "start_worker_impl must succeed on iteration {i}");
            // Wait until the worker self-exits (`running` becomes false after runtime and guard
            // drop), then immediately start the next iteration.
            let exit_deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
            while is_running_impl() && std::time::Instant::now() < exit_deadline {
                assert!(
                    live_worker_threads_for_testing() <= 1,
                    "At most one worker thread may be live during iteration {i}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                !is_running_impl(),
                "Self-exiting worker must clear running on iteration {i}"
            );
            assert!(
                live_worker_threads_for_testing() <= 1,
                "At most one live worker thread after self-exit on iteration {i}"
            );
        }

        assert!(
            max_live_worker_threads_for_testing() <= 1,
            "Max live worker threads exceeded 1 across 50 self-exit restarts: {}",
            max_live_worker_threads_for_testing()
        );
        assert_eq!(live_worker_threads_for_testing(), 0);

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an2_b_worker_id_persists_across_restarts_when_id_file_configured() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("persist-id");
        let id_file = dir.join("private").join("worker_id");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));
        assert!(set_worker_id_file_impl(id_file.display().to_string()));

        assert!(start_worker_impl(
            "127.0.0.1:59998".into(),
            None,
            "PersistWorker".into(),
            2,
            1024,
            false,
            5,
        ));
        let first_json: serde_json::Value =
            serde_json::from_str(&get_worker_status_impl()).unwrap();
        let first_id = first_json["worker_id"].as_str().unwrap().to_string();
        assert!(!first_id.is_empty());
        assert!(id_file.is_file(), "identity file must be written on disk");
        assert_eq!(std::fs::read_to_string(&id_file).unwrap().trim(), first_id);

        assert!(stop_worker_impl());
        wait_until_not_stopping();

        assert!(start_worker_impl(
            "127.0.0.1:59998".into(),
            None,
            "PersistWorker".into(),
            2,
            1024,
            false,
            5,
        ));
        let second_json: serde_json::Value =
            serde_json::from_str(&get_worker_status_impl()).unwrap();
        let second_id = second_json["worker_id"].as_str().unwrap().to_string();
        assert_eq!(
            first_id, second_id,
            "worker_id must persist across stop/start when worker_id_file is configured"
        );

        assert!(stop_worker_impl());
        wait_until_not_stopping();
        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an2_d_status_reports_starting_refused_connected_lost_and_stopped() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("live-status");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let secret = ClusterSecret::generate().unwrap();
        let wrong_secret = ClusterSecret::generate().unwrap();
        let master = rt
            .block_on(async {
                rusty_grid_master::server::MasterServer::spawn(
                    rusty_grid_master::server::ServerConfig::new("127.0.0.1:0".parse().unwrap())
                        .with_cluster_secret(secret.clone())
                        .with_handshake_timeout(2)
                        .with_discovery(false)
                        .with_web_ui(false),
                )
                .await
            })
            .expect("spawn master");
        let addr = master.server_addr().to_string();

        // 1. Wrong secret -> must report REFUSED (never RUNNING).
        assert!(set_cluster_secret_impl(&wrong_secret.to_hex()));
        assert!(start_worker_impl(
            addr.clone(),
            None,
            "StatusWorker".into(),
            2,
            1024,
            false,
            2,
        ));
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let refused_json = loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            assert_ne!(
                v["status"].as_str(),
                Some("RUNNING"),
                "unregistered worker with wrong secret must never report RUNNING: {v}"
            );
            if v["connection_state"].as_str() == Some("refused") {
                break v;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected refused status, last={v}"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(refused_json["connected"], serde_json::json!(false));
        assert!(
            refused_json["status"]
                .as_str()
                .unwrap()
                .starts_with("REFUSED: "),
            "{refused_json}"
        );
        assert!(refused_json["reason"].as_str().is_some(), "{refused_json}");
        assert!(stop_worker_impl());
        wait_until_not_stopping();

        // 2. Correct secret -> transitions to RUNNING / connected once registered.
        assert!(set_cluster_secret_impl(&secret.to_hex()));
        assert!(start_worker_impl(
            addr,
            None,
            "StatusWorker".into(),
            2,
            1024,
            false,
            2,
        ));
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let connected_json = loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if v["connection_state"].as_str() == Some("connected") {
                break v;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected connected status, last={v}"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(connected_json["status"], serde_json::json!("RUNNING"));
        assert_eq!(connected_json["connected"], serde_json::json!(true));

        // 3. Master shuts down -> transitions to LOST (not RUNNING).
        let _ = master.shutdown();
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let lost_json = loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if v["connection_state"].as_str() == Some("lost") {
                break v;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected lost status after master shutdown, last={v}"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(lost_json["status"], serde_json::json!("LOST"));
        assert_eq!(lost_json["connected"], serde_json::json!(false));

        // 4. Stop -> STOPPED.
        assert!(stop_worker_impl());
        wait_until_not_stopping();
        let stopped_json: serde_json::Value =
            serde_json::from_str(&get_worker_status_impl()).unwrap();
        assert_eq!(stopped_json["status"], serde_json::json!("STOPPED"));
        assert_eq!(
            stopped_json["connection_state"],
            serde_json::json!("stopped")
        );

        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an2_e_logcat_subscriber_routes_logs_and_redacts_secret_and_ticket() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let _ = get_worker_state(); // ensures init_android_logging() ran

        let secret_hex = "deadbeef0123456789abcdef01234567deadbeef0123456789abcdef01234567";
        let ticket = "{\"id\":\"secret_node_id_999\",\"addrs\":[{\"type\":\"relay\",\"url\":\"https://relay.example/\"}]}";
        assert!(set_cluster_secret_impl(secret_hex));
        logging::set_redacted_ticket(Some(ticket.to_string()));

        logging::enable_log_capture_for_testing();
        info!(
            secret = secret_hex,
            upper_secret = %secret_hex.to_ascii_uppercase(),
            ticket = ticket,
            "an2_log_marker connecting to master"
        );
        let lines = logging::take_captured_logs_for_testing();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("an2_log_marker connecting to master")),
            "expected tracing line to reach Android log writer, got: {lines:?}"
        );
        for line in &lines {
            assert!(
                !line.to_ascii_lowercase().contains(secret_hex),
                "cluster secret leaked into log line: {line}"
            );
            assert!(
                !line.contains("secret_node_id_999"),
                "P2P ticket leaked into log line: {line}"
            );
        }
        assert!(
            lines
                .iter()
                .any(|l| l.contains("[REDACTED_SECRET]") && l.contains("[REDACTED_TICKET]")),
            "expected redaction markers in captured logs: {lines:?}"
        );

        reset_test_state();
    }

    #[test]
    fn an2_f_unknown_temperature_sentinel_maps_to_none_and_unknown_display() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();

        assert_eq!(sanitize_jni_battery_temperature(f32::NAN), None);
        assert_eq!(sanitize_jni_battery_temperature(f32::INFINITY), None);
        assert_eq!(sanitize_jni_battery_temperature(f32::NEG_INFINITY), None);
        assert_eq!(sanitize_jni_battery_temperature(-1.0), None);
        assert_eq!(sanitize_jni_battery_temperature(-50.1), None);
        assert_eq!(sanitize_jni_battery_temperature(120.1), None);
        assert_eq!(sanitize_jni_battery_temperature(0.0), Some(0.0));
        assert_eq!(sanitize_jni_battery_temperature(36.5), Some(36.5));

        assert_eq!(format_battery_temperature(None), "unknown");
        assert_eq!(format_battery_temperature(Some(36.5)), "36.5 C");

        assert!(update_telemetry_detailed_impl(
            70,
            false,
            false,
            sanitize_jni_battery_temperature(-1.0),
            Some("wifi".into())
        ));
        let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
        assert!(v["telemetry"]["battery_temperature"].is_null(), "{v}");
        assert_eq!(
            v["telemetry"]["battery_temperature_display"],
            serde_json::json!("unknown")
        );

        assert!(update_telemetry_detailed_impl(
            70,
            false,
            false,
            sanitize_jni_battery_temperature(36.5),
            Some("wifi".into())
        ));
        let v2: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
        assert_eq!(
            v2["telemetry"]["battery_temperature"],
            serde_json::json!(36.5)
        );
        assert_eq!(
            v2["telemetry"]["battery_temperature_display"],
            serde_json::json!("36.5 C")
        );

        reset_test_state();
    }

    #[test]
    fn an2_d_is_refusal_error_matches_exact_refusals_not_handshake_drops() {
        use rusty_grid_core::error::GridError;
        use rusty_grid_core::protocol::format_incompatible_version_error;

        let incompat = format_incompatible_version_error("Master", 9);

        // Real master/config refusals produced by GridError -> REFUSED
        assert!(is_refusal_error(
            &GridError::AuthFailed("wrong cluster secret".into()).to_string()
        ));
        assert!(is_refusal_error(
            &GridError::AuthRequired("master requires a cluster secret".into()).to_string()
        ));
        assert!(is_refusal_error(
            &GridError::RegistrationRejected("member has been revoked".into()).to_string()
        ));
        assert!(is_refusal_error(
            &GridError::IncompatibleVersion(incompat.clone()).to_string()
        ));
        assert!(is_refusal_error(
            &GridError::HandshakeFailed(incompat.clone()).to_string()
        ));
        assert!(is_refusal_error(
            &GridError::HandshakeFailed(format!(
                "Transport error awaiting RegisterAck: {incompat}"
            ))
            .to_string()
        ));
        assert!(is_refusal_error(
            &GridError::Config("Invalid P2P ticket: missing node id".into()).to_string()
        ));

        // Transient transport/handshake drops or master handover -> LOST (NOT REFUSED)
        assert!(!is_refusal_error(
            &GridError::Framing("unexpected EOF".into()).to_string()
        ));
        assert!(!is_refusal_error(&GridError::ConnectionClosed.to_string()));
        assert!(!is_refusal_error(
            &GridError::HandshakeFailed("Connection closed unexpectedly".into()).to_string()
        ));
        assert!(!is_refusal_error(
            &GridError::HandshakeFailed(
                "Transport error awaiting RegisterAck: connection reset".into()
            )
            .to_string()
        ));
        assert!(!is_refusal_error(
            &GridError::RegistrationRejected(
                "The master is moving, trying again. [oxs-moving v1]".into()
            )
            .to_string()
        ));
        assert!(!is_refusal_error(
            &GridError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "connection refused",
            ))
            .to_string()
        ));
        assert!(!is_refusal_error(
            &GridError::ConnectionFailed("handshake timed out".into()).to_string()
        ));
    }

    struct ReleaseGateOnDrop(PathBuf);
    impl Drop for ReleaseGateOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"go");
        }
    }

    fn release_gated_command_spec(release_path: &std::path::Path) -> rusty_grid_core::TaskSpec {
        let path_str = release_path.to_string_lossy().into_owned();
        #[cfg(not(windows))]
        {
            rusty_grid_core::TaskSpec::command(
                "sh",
                vec![
                    "-c".into(),
                    "i=0; while [ ! -f \"$1\" ] && [ \"$i\" -lt 6000 ]; do sleep 0.02; i=$((i+1)); done".into(),
                    "_".into(),
                    path_str,
                ],
            )
        }
        #[cfg(windows)]
        {
            rusty_grid_core::TaskSpec::command(
                "python3",
                vec![
                    "-c".into(),
                    "import os, sys, time\nfor _ in range(6000):\n    if os.path.exists(sys.argv[1]): break\n    time.sleep(0.02)\n".into(),
                    path_str,
                ],
            )
        }
    }

    #[test]
    fn an3_device_idle_sleep_evacuates_task_without_failover_and_wakes_with_same_worker_id() {
        use rusty_grid_core::{Task, TaskRequirements};
        use rusty_grid_master::queue::TaskState;
        use rusty_grid_master::reaper::ReaperConfig;
        use rusty_grid_master::registry::WorkerStatus;
        use rusty_grid_master::scheduler::SchedulerConfig;
        use rusty_grid_master::server::{MasterServer, ServerConfig};

        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("an3-sleep-wake");
        let id_file = dir.join("private").join("worker_id");
        let release_file = dir.join("release.gate");
        let _release_guard = ReleaseGateOnDrop(release_file.clone());
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));
        assert!(set_worker_id_file_impl(id_file.display().to_string()));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let secret = ClusterSecret::generate().unwrap();
        let master = rt
            .block_on(async {
                MasterServer::spawn_with_config(
                    ServerConfig::new("127.0.0.1:0".parse().unwrap())
                        .with_cluster_secret(secret.clone())
                        .with_max_retries(1)
                        .with_max_failovers(1)
                        .with_discovery(false)
                        .with_web_ui(false),
                    SchedulerConfig::default().without_host_cpu_backpressure(),
                    ReaperConfig::new(Duration::from_secs(1), Duration::from_secs(120)),
                )
                .await
            })
            .expect("spawn master");
        let addr = master.server_addr().to_string();

        assert!(set_cluster_secret_impl(&secret.to_hex()));
        assert!(start_worker_impl(
            addr,
            None,
            "AndroidSleepWorker".into(),
            2,
            1024,
            false,
            2,
        ));

        // 1. Wait for registration and capture the initial worker_id and session_id.
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let initial_worker_id = loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if v["connection_state"].as_str() == Some("connected") {
                let id_str = v["worker_id"].as_str().unwrap().to_string();
                break Uuid::parse_str(&id_str).expect("valid worker uuid");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker failed to connect before sleep test; last={v}"
            );
            std::thread::sleep(Duration::from_millis(25));
        };

        let first_session_id = rt
            .block_on(async { master.registry().get_worker(initial_worker_id).await })
            .expect("registered worker entry")
            .session_id;
        assert_eq!(first_session_id, 1);

        // 2. Submit a release-gated task and wait until it is Running on the Android worker.
        let task_id = rt
            .block_on(async {
                let task = Task::new(
                    release_gated_command_spec(&release_file),
                    TaskRequirements::generic(1, 120).with_max_retries(1),
                );
                master.submit_task(task).await
            })
            .expect("submit task");

        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        loop {
            let info = rt
                .block_on(async { master.get_task_info(task_id).await })
                .expect("task info");
            if info.state == TaskState::Running
                && info.assigned_worker_id == Some(initial_worker_id)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "task never entered Running on Android worker; last={info:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        // 3. Deliver Android device idle (sleep) via the shared PWR-2/PWR-3 SystemPowerEvent path.
        assert!(on_device_idle_mode_changed_impl(true));
        assert!(
            is_running_impl(),
            "sleep evacuation must be reversible, not a permanent worker shutdown"
        );
        // Polling status immediately after sleep must report SLEEPING and never flicker back to RUNNING.
        let immediate_v: serde_json::Value =
            serde_json::from_str(&get_worker_status_impl()).unwrap();
        assert_eq!(
            immediate_v["connection_state"].as_str(),
            Some("sleeping"),
            "immediate status poll after WillSleep must stay sleeping: {immediate_v}"
        );

        // Verify bridge status reports SLEEPING and the master requeued the task without failover.
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let evacuated_info = loop {
            let info = rt
                .block_on(async { master.get_task_info(task_id).await })
                .expect("task info");
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if info.state == TaskState::Queued
                && info.evacuation_count == 1
                && v["connection_state"].as_str() == Some("sleeping")
            {
                break info;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected Queued requeued task + sleeping bridge state; task={info:?}, bridge={v}"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(evacuated_info.evacuation_count, 1);
        assert_eq!(
            evacuated_info.retry_count, 0,
            "pre-sleep evacuation must not charge retry_count"
        );
        assert_eq!(
            evacuated_info.failover_count, 0,
            "pre-sleep evacuation must not charge failover_count"
        );
        assert_eq!(evacuated_info.assigned_worker_id, None);

        // Release the task gate so once the worker wakes and picks up the requeued task it exits 0.
        std::fs::write(&release_file, b"go").expect("write release gate");

        // 4. Deliver Android device idle exit (wake) and verify same worker_id re-registers
        //    and finishes the requeued task with zero charged failovers.
        assert!(on_device_idle_mode_changed_impl(false));

        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let woke_json = loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if v["connection_state"].as_str() == Some("connected") {
                break v;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker failed to reconnect after wake; last={v}"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(woke_json["status"], serde_json::json!("RUNNING"));
        assert_eq!(
            woke_json["worker_id"].as_str(),
            Some(initial_worker_id.to_string().as_str()),
            "waking worker must keep the exact same worker_id"
        );

        let reconnected_entry = rt
            .block_on(async { master.registry().get_worker(initial_worker_id).await })
            .expect("worker re-registered with same id");
        assert_eq!(reconnected_entry.status, WorkerStatus::Connected);
        assert!(
            reconnected_entry.session_id > first_session_id,
            "expected new session after sleep/wake, got {}",
            reconnected_entry.session_id
        );

        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let final_info = loop {
            let info = rt
                .block_on(async { master.get_task_info(task_id).await })
                .expect("task info");
            if info.state == TaskState::Completed {
                break info;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "requeued task did not complete after wake; last={info:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(final_info.exit_code, Some(0));
        assert_eq!(final_info.assigned_worker_id, Some(initial_worker_id));
        assert_eq!(final_info.evacuation_count, 1);
        assert_eq!(final_info.retry_count, 0);
        assert_eq!(final_info.failover_count, 0);

        assert!(stop_worker_impl());
        wait_until_not_stopping();
        let _ = master.shutdown();
        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an3_trigger_fast_evacuation_uses_reversible_sleep_path_not_permanent_shutdown() {
        use rusty_grid_master::server::{MasterServer, ServerConfig};

        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let dir = scratch_dir("an3-trigger-reversible");
        assert!(set_sandbox_dir_impl(
            dir.join("sandboxes").display().to_string()
        ));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let secret = ClusterSecret::generate().unwrap();
        let master = rt
            .block_on(async {
                MasterServer::spawn(
                    ServerConfig::new("127.0.0.1:0".parse().unwrap())
                        .with_cluster_secret(secret.clone())
                        .with_discovery(false)
                        .with_web_ui(false),
                )
                .await
            })
            .expect("spawn master");
        let addr = master.server_addr().to_string();

        assert!(set_cluster_secret_impl(&secret.to_hex()));
        assert!(start_worker_impl(
            addr,
            None,
            "AndroidReversibleEvac".into(),
            2,
            1024,
            false,
            2,
        ));

        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let worker_id = loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if v["connection_state"].as_str() == Some("connected") {
                break v["worker_id"].as_str().unwrap().to_string();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected connected status; last={v}"
            );
            std::thread::sleep(Duration::from_millis(25));
        };

        assert!(trigger_fast_evacuation_impl("system sleep"));
        assert!(
            is_running_impl(),
            "trigger_fast_evacuation_impl must not permanently stop the worker"
        );
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if v["connection_state"].as_str() == Some("sleeping") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected sleeping status after trigger_fast_evacuation_impl; last={v}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(notify_system_wake_impl());
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        loop {
            let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
            if v["connection_state"].as_str() == Some("connected") {
                assert_eq!(v["worker_id"].as_str(), Some(worker_id.as_str()));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected worker to reconnect on wake after trigger_fast_evacuation_impl; last={v}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(stop_worker_impl());
        wait_until_not_stopping();
        let _ = master.shutdown();
        reset_test_state();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an3_android_worker_client_uses_24h_sleep_wait_safety_timeout() {
        let (_tx, rx) = mpsc::channel::<SystemPowerEvent>(4);
        let config = WorkerConfig::new("127.0.0.1:59991")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false)
            .with_os_keep_awake(false);
        let client = build_android_worker_client(config, rx);
        assert_eq!(
            client.sleep_wait_safety_timeout(),
            ANDROID_SLEEP_WAIT_SAFETY_TIMEOUT
        );
        assert_eq!(
            client.sleep_wait_safety_timeout(),
            Duration::from_secs(24 * 60 * 60)
        );
    }

    #[test]
    fn an3_will_sleep_channel_full_resets_host_sleeping_flags() {
        let _guard = lock_unpoisoned(&TEST_MUTEX);
        reset_test_state();
        let state = get_worker_state();

        let (tx, _rx) = mpsc::channel::<SystemPowerEvent>(1);
        tx.try_send(SystemPowerEvent::DidWake)
            .expect("fill 1-slot power event channel");
        *lock_unpoisoned(&state.power_events_tx) = Some(tx);
        state.running.store(true, Ordering::SeqCst);

        assert!(
            !on_device_idle_mode_changed_impl(true),
            "full power event channel must report delivery failure"
        );
        assert!(
            !state.host_sleeping.load(Ordering::SeqCst),
            "host_sleeping must reset on TrySendError::Full so status never sticks on SLEEPING"
        );
        assert!(
            !state.sleep_disconnect_observed.load(Ordering::SeqCst),
            "sleep_disconnect_observed must reset on TrySendError::Full"
        );
        let v: serde_json::Value = serde_json::from_str(&get_worker_status_impl()).unwrap();
        assert_ne!(v["connection_state"].as_str(), Some("sleeping"), "{v}");

        reset_test_state();
    }
}
