//! Worker node agent for `rusty_grid`.
//!
//! Provides TCP client networking, hardware capability detection,
//! registration handshake, periodic heartbeat telemetry, and resilient backoff.

#![deny(unsafe_code)]

#[cfg(feature = "3d")]
pub mod autorig;
pub mod backoff;
// LV-4: cfg(windows)/cfg(unix) volume device identity and link-count syscalls to reject hard links/reparse points.
#[allow(unsafe_code)]
pub mod blob_cache;
pub mod blob_client;
pub mod client;
pub mod control;
pub mod cpu_simd;
#[cfg(feature = "3d")]
pub mod gen3d;
pub mod gpu;
pub mod gpu_memory;
pub mod heartbeat;
pub mod identity;
// LV-4: OS sandbox primitives (Windows AppContainer/ACLs/Desktop/CreateProcessW, Linux namespaces/seccomp, macOS sandbox_init).
#[allow(unsafe_code)]
pub mod isolation;
// LV-4: cfg(windows) INetworkCostManager COM and GetSystemPowerStatus queries for contributor limits (design 0113 D1).
#[allow(unsafe_code)]
pub mod limits;
pub mod power;
// LV-4: cfg(windows) Job Objects / snapshots and cfg(unix) setsid/killpg/proc_pidinfo process-tree supervision.
#[allow(unsafe_code)]
pub mod process_tree;
pub mod runner;
// LV-4: cfg(windows)/cfg(unix) symlink/reparse and file-identity checks for sandbox directories.
#[allow(unsafe_code)]
pub mod sandbox;
pub mod sim;
pub mod staging;
#[cfg(feature = "gpu-wgpu")]
pub mod wgpu_engine;
// LV-4: cfg(windows) HANDLE DACL/path verification syscalls for workspace-root protection.
#[allow(unsafe_code)]
pub mod workspace;

pub use backoff::{BackoffConfig, ExponentialBackoff};
pub use blob_cache::{BlobCache, CachePin, DEFAULT_BLOB_CACHE_MAX_BYTES};
pub use client::{
    compute_effective_resume_grace, MasterHandoverCallback, MasterHandoverEvent,
    StandbyTakeoverCallback, TakeoverDirective, WorkerClient, WorkerConfig, RESUME_SAFETY_MARGIN,
};
pub use control::{
    discover_control_worker_name, select_discovered_worker_name, worker_names_from_pipe_names,
    worker_names_from_socket_files, ControlEndpoint, ControlHandle, ControlLinkKind,
    ControlRequest, ControlResponse, ControlStatusSnapshot, LimitPersistHook, WorkerControlState,
    WorkerLimitsConfig,
};
#[cfg(unix)]
pub use control::{
    unix_socket_path_for_dir, validate_unix_socket_path_len, MAX_UNIX_SOCKET_PATH_BYTES,
};
pub use gpu::{GpuError, GpuNotice, NoticeLevel, WGPU_COMPILED};
pub use gpu_memory::{
    compute_effective_vram_mb, parse_nvidia_smi_memory_csv, select_nvidia_card_reading,
    GpuFreeMemoryProbe, GpuFreeMemoryProbeOutcome, GpuFreeMemorySample, GpuMemoryDecision,
    GpuMemoryMonitor, GpuMemoryTracker, NvidiaSmiGpuReading, SystemNvidiaSmiProbe,
    GPU_MEMORY_CHANGE_THRESHOLD_MB, GPU_MEMORY_MAX_CONSECUTIVE_FAILURES,
    GPU_MEMORY_MIN_REREGISTER_INTERVAL, GPU_MEMORY_POLL_INTERVAL, GPU_MEMORY_PROBE_TIMEOUT,
    GPU_MEMORY_SUSTAIN_DURATION,
};
pub use heartbeat::{HeartbeatHandle, HeartbeatTracker, MobileTelemetryHandle};
pub use isolation::{
    validate_extra_read_only_dirs, verify_isolation_support, verify_isolation_support_with_config,
    HostDirs, IsolationLevel, ISOLATION_READ_DIRS_ENV,
};
pub use limits::{
    classify_windows_nlm_cost, format_limit_rejection, parse_linux_nm_metered_output,
    parse_macos_path_flags, BatteryProbe, BatteryStatus, CpuAverager, DailyTaskBudget,
    HoldEvaluation, HostCpuProbe, HoursSchedule, LimitSample, LimitsEvaluator, LocalClock,
    MeteredNetworkProbe, MeteredStatus, SystemBatteryProbe, SystemHostCpuProbe, SystemLocalClock,
    SystemMeteredNetworkProbe, WorkerLimits, CPU_AVERAGE_WINDOW, LIMITS_EVAL_INTERVAL,
    NO_GPU_TASKS_REJECTION_MESSAGE, PAUSE_REJECTION_PREFIX,
};
pub use power::{
    classify_windows_power_source, KeepAwakeBackend, KeepAwakeController, NoopKeepAwakeBackend,
    PowerAckGuard, PowerAckWaiter, PowerSource, PowerSourceProbe, ResumeDeduplicator,
    SystemPowerEvent, SystemPowerMonitor, SystemPowerSourceProbe, PRESLEEP_ACK_HARD_DEADLINE,
    PRESLEEP_DRAIN_BUDGET, PRESLEEP_FLUSH_BUDGET, RESUME_DEDUP_WINDOW, SLEEP_WAIT_SAFETY_TIMEOUT,
    SYSTEM_SLEEP_DISCONNECT_REASON,
};
pub use process_tree::{terminate_all_task_process_trees, ProcessPriority};
pub use runner::{
    read_bounded_stream, RunnerConfig, TaskRunner, TaskRunnerError, DEFAULT_MAX_OUTPUT_BYTES,
    EXIT_CODE_CANCELLED, EXIT_CODE_GENERAL_ERROR, EXIT_CODE_INTERRUPTED, EXIT_CODE_SUCCESS,
    EXIT_CODE_TIMEOUT,
};
pub use sandbox::{sanitize_relative_path, Sandbox, SandboxConfig, SandboxError};
pub use sim::{
    FakeRunnerConfig, LinkLossAction, SimulatedLinkConfig, SimulatedLinkStream,
    SimulatedNetworkControl, SimulatedNetworkSnapshot,
};
pub use staging::{OutputLimits, DEFAULT_MAX_OUTPUT_FILES, DEFAULT_OUTPUT_LIMIT_BYTES};
pub use workspace::{
    WorkspaceLimits, WorkspaceStore, DEFAULT_MAX_WORKSPACES, DEFAULT_WORKSPACE_LIMIT_MB,
};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
