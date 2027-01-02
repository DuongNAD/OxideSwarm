//! Local same-user control channel and contributor pause/limits state (`design 0113` D2/D3).
//!
//! Each running worker listens on a private local endpoint (`control.sock` with mode `0600` inside
//! a `0700` directory on Unix, or `\\.\pipe\oxideswarm-<user>-<name>` on Windows) and accepts
//! bounded JSON-line commands (`status`, `pause`, `resume`, `limits get`, `limits set`). Peers are
//! verified to belong to the same OS user before any command runs.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Local, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, watch, Semaphore};
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Hard cap on a single JSON-line control request or response (8 KiB).
pub const MAX_CONTROL_LINE_BYTES: usize = 8 * 1024;

/// Maximum concurrent local control IPC connections handled simultaneously.
const MAX_CONCURRENT_CONTROL_CONNS: usize = 16;

/// Timeout for reading one JSON-line request on an accepted control connection.
const CONTROL_STREAM_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum supported horizon for a timed pause (`1` year) to prevent `Instant` addition overflow
/// across platforms (e.g. `i64` nanoseconds on macOS/Linux) when an IPC client supplies an extreme
/// `until_epoch_ms` value.
const MAX_PAUSE_DURATION: Duration = Duration::from_secs(365 * 24 * 3600);

/// Maximum locally-cleared remote pause order IDs remembered by a worker process so an order
/// lifted by local `worker resume` is never taken again on reconnect (design 0131 D4).
const MAX_CLEARED_REMOTE_ORDER_IDS: usize = 256;

/// Default pause rejection prefix understood by D3 masters (as well as 0.4.x masters via
/// `"rejected by worker"`).
pub const PAUSE_REJECTION_PREFIX: &str = "Task rejected by worker: paused: ";

/// Rejection error/stderr text emitted when `--no-gpu-tasks` is enabled on this worker.
pub const NO_GPU_TASKS_REJECTION_MESSAGE: &str = "Task rejected by worker: no gpu tasks";

fn default_keep_awake() -> bool {
    true
}

/// Contributor-configurable worker limits (`design 0113` D1/D2, `design 0121` D5 `PWR-4`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkerLimitsConfig {
    #[serde(default)]
    pub local_max_cpu_pct: Option<u8>,
    #[serde(default)]
    pub hours: Option<String>,
    #[serde(default)]
    pub max_task_hours_per_day: Option<f64>,
    #[serde(default)]
    pub no_tasks_on_battery: Option<bool>,
    #[serde(default)]
    pub no_tasks_on_metered: Option<bool>,
    #[serde(default)]
    pub no_gpu_tasks: bool,
    #[serde(default)]
    pub hold_ends_tasks: bool,
    /// Prevent idle system sleep while at least one task is running on mains power (`PWR-4`,
    /// `Q115`, default `true`). Never holds on battery and never blocks lid-close or user sleep.
    #[serde(default = "default_keep_awake")]
    pub keep_awake: bool,
}

impl Default for WorkerLimitsConfig {
    fn default() -> Self {
        Self {
            local_max_cpu_pct: None,
            hours: None,
            max_task_hours_per_day: None,
            no_tasks_on_battery: None,
            no_tasks_on_metered: None,
            no_gpu_tasks: false,
            hold_ends_tasks: false,
            keep_awake: true,
        }
    }
}

impl WorkerLimitsConfig {
    /// Parses a `key=value` update and applies it to a cloned copy after validation.
    pub fn apply_kv(&mut self, key: &str, raw_value: &str) -> Result<String, String> {
        let norm_key = normalize_limit_key(key);
        let val = raw_value.trim();
        match norm_key.as_str() {
            "local_max_cpu_pct" => {
                let parsed = if is_clear_token(val) {
                    None
                } else {
                    let pct: u8 = val.parse().map_err(|_| {
                        format!("invalid local_max_cpu_pct '{val}' (expected 1..=100 or none)")
                    })?;
                    if !(1..=100).contains(&pct) {
                        return Err(format!(
                            "local_max_cpu_pct must be between 1 and 100 (got {pct})"
                        ));
                    }
                    Some(pct)
                };
                self.local_max_cpu_pct = parsed;
            }
            "hours" => {
                let parsed = if is_clear_token(val) {
                    None
                } else {
                    validate_hours_window(val)?;
                    Some(val.to_string())
                };
                self.hours = parsed;
            }
            "max_task_hours_per_day" => {
                let parsed = if is_clear_token(val) {
                    None
                } else {
                    let hrs: f64 = val.parse().map_err(|_| {
                        format!(
                            "invalid max_task_hours_per_day '{val}' (expected number >= 0 or none)"
                        )
                    })?;
                    if !hrs.is_finite() || hrs <= 0.0 || hrs > 24.0 {
                        return Err(format!(
                            "max_task_hours_per_day must be in (0, 24] (got {hrs})"
                        ));
                    }
                    Some(hrs)
                };
                self.max_task_hours_per_day = parsed;
            }
            "no_tasks_on_battery" => {
                self.no_tasks_on_battery = if is_clear_token(val) {
                    None
                } else {
                    Some(parse_bool_flag(val, "no_tasks_on_battery")?)
                };
            }
            "no_tasks_on_metered" => {
                self.no_tasks_on_metered = if is_clear_token(val) {
                    None
                } else {
                    Some(parse_bool_flag(val, "no_tasks_on_metered")?)
                };
            }
            "no_gpu_tasks" => {
                self.no_gpu_tasks = parse_bool_flag(val, "no_gpu_tasks")?;
            }
            "hold_ends_tasks" => {
                self.hold_ends_tasks = parse_bool_flag(val, "hold_ends_tasks")?;
            }
            "keep_awake" => {
                self.keep_awake = parse_bool_flag(val, "keep_awake")?;
            }
            _ => {
                return Err(format!(
                    "unknown worker limit key '{key}' (expected one of: local_max_cpu_pct, hours, max_task_hours_per_day, no_tasks_on_battery, no_tasks_on_metered, no_gpu_tasks, hold_ends_tasks, keep_awake)"
                ));
            }
        }
        Ok(norm_key)
    }
}

fn normalize_limit_key(key: &str) -> String {
    key.trim().to_ascii_lowercase().replace('-', "_")
}

fn is_clear_token(val: &str) -> bool {
    matches!(
        val.to_ascii_lowercase().as_str(),
        "none" | "unset" | "null" | ""
    )
}

fn parse_bool_flag(val: &str, key: &str) -> Result<bool, String> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("invalid boolean '{val}' for {key}")),
    }
}

/// Accepts the design 0113 D1 schedule: `;`-separated entries, each an optional day range
/// (`mon`, `mon-fri`, wrapping allowed) followed by `HH:MM-HH:MM` (`24:00` allowed as the end,
/// overnight ranges allowed). A bare `HH:MM-HH:MM` applies every day.
fn validate_hours_window(val: &str) -> Result<(), String> {
    crate::limits::HoursSchedule::parse(val).map(|_| ())
}

/// High-level local operational state reported by `oxideswarm worker status`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerControlState {
    Running,
    Held,
    Paused,
}

impl WorkerControlState {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkerControlState::Running => "running",
            WorkerControlState::Held => "held",
            WorkerControlState::Paused => "paused",
        }
    }
}

/// Transport link kind over which the worker is currently connected (`TRAY-1`, `design 0112` D1.2).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ControlLinkKind {
    Direct,
    Relay,
    Tcp,
}

impl ControlLinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ControlLinkKind::Direct => "direct",
            ControlLinkKind::Relay => "relay",
            ControlLinkKind::Tcp => "tcp",
        }
    }
}

/// Snapshot returned by `status`, `pause`, `resume`, and `limits set`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlStatusSnapshot {
    pub worker_id: Uuid,
    pub worker_name: String,
    pub state: WorkerControlState,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub paused_until_epoch_ms: Option<u64>,
    pub no_gpu_tasks: bool,
    pub active_tasks: usize,
    pub limits: WorkerLimitsConfig,
    pub config_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_kind: Option<ControlLinkKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_url: Option<String>,
    #[serde(default)]
    pub tasks_started: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_server_error: Option<String>,
}

/// Control request sent over the worker's local socket or named pipe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlRequest {
    Status,
    Pause {
        until_epoch_ms: Option<u64>,
        reason: Option<String>,
    },
    Resume,
    LimitsGet,
    LimitsSet {
        key: String,
        value: String,
    },
}

/// Control response returned by the worker over its local endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlResponse {
    Status {
        snapshot: ControlStatusSnapshot,
    },
    Ok {
        message: String,
        snapshot: ControlStatusSnapshot,
    },
    Limits {
        limits: WorkerLimitsConfig,
        config_path: Option<String>,
    },
    Error {
        message: String,
    },
}

/// Local IPC endpoint where a running worker listens for same-user control commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlEndpoint {
    #[cfg(unix)]
    UnixSocket(PathBuf),
    #[cfg(windows)]
    NamedPipe(String),
}

impl ControlEndpoint {
    /// Human-readable description for logs and CLI output.
    pub fn display_target(&self) -> String {
        match self {
            #[cfg(unix)]
            ControlEndpoint::UnixSocket(p) => p.display().to_string(),
            #[cfg(windows)]
            ControlEndpoint::NamedPipe(name) => name.clone(),
        }
    }

    /// Validates OS-specific endpoint constraints (Unix `SUN_LEN - 1` byte limit).
    pub fn validate(&self) -> Result<(), String> {
        #[cfg(unix)]
        {
            match self {
                ControlEndpoint::UnixSocket(path) => validate_unix_socket_path_len(path),
            }
        }
        #[cfg(windows)]
        {
            match self {
                ControlEndpoint::NamedPipe(name) => validate_windows_pipe_name(name),
            }
        }
    }

    /// Resolves the control endpoint for `worker_name`, using `explicit_socket` when provided.
    pub fn resolve(explicit_socket: Option<&Path>, worker_name: Option<&str>) -> Option<Self> {
        #[cfg(unix)]
        {
            if let Some(path) = explicit_socket {
                return Some(ControlEndpoint::UnixSocket(path.to_path_buf()));
            }
            default_unix_socket_path(worker_name).map(ControlEndpoint::UnixSocket)
        }
        #[cfg(windows)]
        {
            if let Some(path) = explicit_socket {
                return Some(ControlEndpoint::NamedPipe(
                    path.to_string_lossy().into_owned(),
                ));
            }
            Some(ControlEndpoint::NamedPipe(default_windows_pipe_name(
                worker_name,
            )))
        }
    }
}

/// Maximum Unix domain socket path byte length supported by `sockaddr_un.sun_path` minus NUL.
#[cfg(unix)]
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = if cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)) {
    103
} else {
    107
};

#[cfg(unix)]
fn unix_path_byte_len(path: &Path) -> usize {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().len()
}

/// Validates that `path` fits inside `sockaddr_un.sun_path` on this Unix platform.
#[cfg(unix)]
pub fn validate_unix_socket_path_len(path: &Path) -> Result<(), String> {
    let len = unix_path_byte_len(path);
    if len > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(format!(
            "control socket path '{}' is {len} bytes, exceeding this OS's Unix domain socket path limit of {MAX_UNIX_SOCKET_PATH_BYTES} bytes (SUN_LEN - 1); pass a shorter path via --control-socket or RUSTY_GRID_CONTROL_SOCKET, or unset it to use the automatic short fallback under /tmp/oxs-<uid>/",
            path.display()
        ));
    }
    Ok(())
}

/// Sanitizes a worker or user segment for use in a socket filename or Windows pipe name.
pub fn sanitize_endpoint_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == '_');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(unix)]
fn unix_socket_filename(worker_name: Option<&str>) -> String {
    match worker_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => format!("{}.control.sock", sanitize_endpoint_segment(name)),
        None => "control.sock".to_string(),
    }
}

#[cfg(unix)]
fn unix_fallback_root_for_uid(uid: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/oxs-{uid}"))
}

#[cfg(unix)]
fn unix_fallback_dir_for(preferred_dir: &Path, uid: u32) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let hash = rusty_grid_core::blob::BlobId::of(preferred_dir.as_os_str().as_bytes()).to_hex();
    unix_fallback_root_for_uid(uid).join(&hash[..16])
}

/// Chooses the Unix control socket path inside `preferred_dir`, falling back deterministically to
/// `/tmp/oxs-<uid>/...` when the preferred path would exceed `MAX_UNIX_SOCKET_PATH_BYTES`.
#[cfg(unix)]
pub fn unix_socket_path_for_dir(preferred_dir: &Path, worker_name: Option<&str>) -> PathBuf {
    unix_socket_path_for_dir_with_uid(preferred_dir, worker_name, crate::sandbox::current_euid())
}

#[cfg(unix)]
pub(crate) fn unix_socket_path_for_dir_with_uid(
    preferred_dir: &Path,
    worker_name: Option<&str>,
    uid: u32,
) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let file = unix_socket_filename(worker_name);
    let preferred = preferred_dir.join(&file);
    if unix_path_byte_len(&preferred) <= MAX_UNIX_SOCKET_PATH_BYTES {
        return preferred;
    }
    let by_dir = unix_fallback_dir_for(preferred_dir, uid).join(&file);
    if unix_path_byte_len(&by_dir) <= MAX_UNIX_SOCKET_PATH_BYTES {
        return by_dir;
    }
    let full_hex = rusty_grid_core::blob::BlobId::of(preferred.as_os_str().as_bytes()).to_hex();
    unix_fallback_root_for_uid(uid).join(format!("{}.sock", &full_hex[..32]))
}

#[cfg(unix)]
pub(crate) fn default_unix_socket_dir_with(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    oxideswarm_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_runtime_dir.filter(|v| !v.is_empty()) {
        Some(PathBuf::from(xdg).join("oxideswarm"))
    } else if let Some(ox_home) = oxideswarm_home.filter(|v| !v.is_empty()) {
        Some(PathBuf::from(ox_home))
    } else {
        let home = home.filter(|v| !v.is_empty())?;
        Some(PathBuf::from(home).join(".oxideswarm"))
    }
}

/// Default Unix control socket path (`$XDG_RUNTIME_DIR/oxideswarm/...`, `$OXIDESWARM_HOME/...`,
/// or `$HOME/.oxideswarm/...`, per `design 0113` D2.4), falling back to `/tmp/oxs-<uid>/...`
/// when the preferred path exceeds `MAX_UNIX_SOCKET_PATH_BYTES`.
#[cfg(unix)]
pub fn default_unix_socket_path(worker_name: Option<&str>) -> Option<PathBuf> {
    default_unix_socket_path_with(
        worker_name,
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        std::env::var_os("OXIDESWARM_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

#[cfg(unix)]
pub(crate) fn default_unix_socket_path_with(
    worker_name: Option<&str>,
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    oxideswarm_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let dir = default_unix_socket_dir_with(xdg_runtime_dir, oxideswarm_home, home)?;
    Some(unix_socket_path_for_dir(&dir, worker_name))
}

/// Maximum Windows named pipe name length in UTF-16 code units enforced by Win32 `CreateNamedPipeW`.
#[cfg(windows)]
pub const MAX_WINDOWS_PIPE_NAME_CHARS: usize = 256;

/// Validates a Windows local named pipe endpoint (`\\.\pipe\<name>`, no control characters,
/// non-empty pipe leaf, `<= 256` UTF-16 code units).
#[cfg(windows)]
pub fn validate_windows_pipe_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Windows control pipe name cannot be empty".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("Windows control pipe name cannot contain control characters".to_string());
    }
    const PREFIX: &str = r"\\.\pipe\";
    let Some(head) = name.as_bytes().get(..PREFIX.len()) else {
        return Err(format!(
            "Windows control pipe name '{name}' must start with '{PREFIX}' and include a non-empty pipe name"
        ));
    };
    if name.len() <= PREFIX.len() || !head.eq_ignore_ascii_case(PREFIX.as_bytes()) {
        return Err(format!(
            "Windows control pipe name '{name}' must start with '{PREFIX}' and include a non-empty pipe name"
        ));
    }
    let leaf = &name[PREFIX.len()..];
    if leaf.trim().is_empty() || leaf.contains('/') || leaf.contains('\\') {
        return Err(format!(
            "Windows control pipe leaf '{leaf}' cannot be empty or contain path separators"
        ));
    }
    let utf16_len = name.encode_utf16().count();
    if utf16_len > MAX_WINDOWS_PIPE_NAME_CHARS {
        return Err(format!(
            "Windows control pipe name '{name}' is {utf16_len} UTF-16 code units, exceeding the {MAX_WINDOWS_PIPE_NAME_CHARS} character Windows limit"
        ));
    }
    Ok(())
}

/// Default Windows named pipe path (`\\.\pipe\oxideswarm-<user>-<worker-name>`), deterministically
/// hashed if the sanitized name would exceed [`MAX_WINDOWS_PIPE_NAME_CHARS`].
#[cfg(windows)]
pub fn default_windows_pipe_name(worker_name: Option<&str>) -> String {
    let user = std::env::var("USERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "user".to_string());
    let worker = worker_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let candidate = format!(
        r"\\.\pipe\oxideswarm-{}-{}",
        sanitize_endpoint_segment(&user),
        sanitize_endpoint_segment(worker)
    );
    if candidate.encode_utf16().count() <= MAX_WINDOWS_PIPE_NAME_CHARS {
        return candidate;
    }
    let hash = rusty_grid_core::blob::BlobId::of(candidate.as_bytes()).to_hex();
    format!(r"\\.\pipe\oxideswarm-{}", &hash[..32])
}

/// Stands for the unnamed worker's default endpoint (`control.sock`, or the `default` pipe) in the
/// discovery candidates; no sanitized worker name can contain a parenthesis.
pub const UNNAMED_WORKER_MARKER: &str = "(unnamed)";

/// Picks the worker name out of the control endpoints found next to each other: none -> `Ok(None)`,
/// exactly one -> `Ok(Some(name))`, several -> an error that lists the names and asks for `--name`.
/// Pure so it can be tested on any OS (design 0113 D2.4, launcher-started workers).
pub fn select_discovered_worker_name(names: &[String]) -> Result<Option<String>, String> {
    // `Ok(None)` also means "the unnamed default endpoint is the only candidate".
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    sorted.dedup();
    match sorted.as_slice() {
        [] => Ok(None),
        [one] if one.as_str() == UNNAMED_WORKER_MARKER => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => Err(format!(
            "several workers have a control endpoint here ({}); pass --name <worker> or --control-socket",
            many.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Worker names behind `<name>.control.sock` entries of a directory listing.
pub fn worker_names_from_socket_files<'a>(files: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    files
        .into_iter()
        .filter_map(|f| {
            if f == "control.sock" {
                Some(UNNAMED_WORKER_MARKER)
            } else {
                f.strip_suffix(".control.sock")
            }
        })
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect()
}

/// Worker names behind `oxideswarm-<user>-<name>` pipe names (`prefix` = `oxideswarm-<user>-`).
pub fn worker_names_from_pipe_names<'a>(
    pipes: impl IntoIterator<Item = &'a str>,
    prefix: &str,
) -> Vec<String> {
    pipes
        .into_iter()
        .filter_map(|f| f.strip_prefix(prefix))
        .filter(|n| !n.is_empty())
        .map(|n| {
            if n == "default" {
                UNNAMED_WORKER_MARKER.to_string()
            } else {
                n.to_string()
            }
        })
        .collect()
}

#[cfg(unix)]
pub(crate) fn discover_control_worker_name_in_dir(
    preferred_dir: &Path,
    uid: u32,
) -> Result<Option<String>, String> {
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(preferred_dir) {
        files.extend(
            rd.filter_map(Result::ok)
                .filter_map(|e| e.file_name().into_string().ok()),
        );
    }
    let fallback_dir = unix_fallback_dir_for(preferred_dir, uid);
    if std::fs::symlink_metadata(&fallback_dir).is_ok()
        && unix_ipc::verify_existing_private_fallback_chain(&fallback_dir, uid).is_ok()
    {
        if let Ok(rd) = std::fs::read_dir(&fallback_dir) {
            files.extend(
                rd.filter_map(Result::ok)
                    .filter_map(|e| e.file_name().into_string().ok()),
            );
        }
    }
    select_discovered_worker_name(&worker_names_from_socket_files(
        files.iter().map(String::as_str),
    ))
}

/// Looks in the default control directory (Unix) or the user's named pipes (Windows) for the one
/// worker a bare `worker pause` should talk to. `Ok(None)` when nothing is found.
pub fn discover_control_worker_name() -> Result<Option<String>, String> {
    #[cfg(unix)]
    {
        let Some(dir) = default_unix_socket_dir_with(
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
            std::env::var_os("OXIDESWARM_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        ) else {
            return Ok(None);
        };
        discover_control_worker_name_in_dir(&dir, crate::sandbox::current_euid())
    }
    #[cfg(windows)]
    {
        const PIPE_DIR: &str = r"\\.\pipe\";
        let full = default_windows_pipe_name(Some("x"));
        let prefix = full
            .strip_prefix(PIPE_DIR)
            .and_then(|r| r.strip_suffix('x'))
            .unwrap_or_default()
            .to_string();
        let Ok(rd) = std::fs::read_dir(PIPE_DIR) else {
            return Ok(None);
        };
        let pipes: Vec<String> = rd
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        select_discovered_worker_name(&worker_names_from_pipe_names(
            pipes.iter().map(String::as_str),
            &prefix,
        ))
    }
}

/// Asynchronous state transition events emitted by [`ControlHandle`] to the active worker session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlEvent {
    PauseHandBack {
        reason: String,
    },
    HoldAnnounce {
        reason: String,
    },
    ResumeReconnect,
    LimitsUpdated,
    /// Emitted when local `worker resume` or remote timed expiry clears an active remote pause
    /// order so the session informs the Master (`WorkerMessage::PauseState { paused: false }`).
    RemotePauseCleared {
        order_id: u64,
    },
}

/// Assignment eligibility outcome checked in `WorkerClient` right before running an `AssignTask`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignmentDecision {
    Allow,
    RejectPaused(String),
    RejectNoGpuTasks,
}

/// Callback type invoked when contributor limits are persisted to disk.
pub type LimitPersistFn =
    Arc<dyn Fn(&WorkerLimitsConfig) -> Result<Option<PathBuf>, String> + Send + Sync>;

/// Hook invoked by `limits set` to persist updated `[worker]` settings into the config file.
#[derive(Clone)]
pub struct LimitPersistHook(pub LimitPersistFn);

impl std::fmt::Debug for LimitPersistHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LimitPersistHook(..)")
    }
}

fn record_cleared_remote_order(queue: &mut VecDeque<u64>, order_id: u64) {
    if queue.contains(&order_id) {
        return;
    }
    if queue.len() >= MAX_CLEARED_REMOTE_ORDER_IDS {
        queue.pop_front();
    }
    queue.push_back(order_id);
}

fn sanitize_single_line_opt(raw: Option<String>, max_chars: usize) -> Option<String> {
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
    Some(cleaned.chars().take(max_chars).collect())
}

#[derive(Debug)]
struct ControlStateInner {
    paused: bool,
    pause_reason: Option<String>,
    paused_until: Option<tokio::time::Instant>,
    paused_until_epoch_ms: Option<u64>,
    remote_paused: bool,
    remote_order_id: Option<u64>,
    remote_pause_reason: Option<String>,
    remote_paused_until: Option<tokio::time::Instant>,
    remote_paused_until_epoch_ms: Option<u64>,
    cleared_remote_order_ids: VecDeque<u64>,
    held: bool,
    hold_reason: Option<String>,
    hold_detail: Option<String>,
    hold_hand_back_running: bool,
    limits: WorkerLimitsConfig,
    connected: bool,
    link_kind: Option<ControlLinkKind>,
    last_error: Option<String>,
    master_addr: Option<String>,
    dashboard_url: Option<String>,
}

/// Thread-safe handle shared between the worker execution engine and the local control server.
pub struct ControlHandle {
    worker_id: Uuid,
    worker_name: String,
    active_tasks: Arc<AtomicUsize>,
    tasks_started: AtomicU64,
    config_path: Mutex<Option<PathBuf>>,
    persist_hook: Option<LimitPersistHook>,
    control_server_error: Mutex<Option<String>>,
    limit_update_lock: Mutex<()>,
    inner: Mutex<ControlStateInner>,
    event_tx: broadcast::Sender<ControlEvent>,
    next_rejection_seq: AtomicU64,
    session_pause_rejection_gen: AtomicU64,
    session_gpu_pause_rejection_gen: AtomicU64,
}

impl std::fmt::Debug for ControlHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlHandle")
            .field("worker_id", &self.worker_id)
            .field("worker_name", &self.worker_name)
            .finish()
    }
}

impl ControlHandle {
    /// Creates a new [`ControlHandle`] with initial limits and optional persistence hook.
    pub fn new(
        worker_id: Uuid,
        worker_name: impl Into<String>,
        active_tasks: Arc<AtomicUsize>,
        limits: WorkerLimitsConfig,
        config_path: Option<PathBuf>,
        persist_hook: Option<LimitPersistHook>,
    ) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(32);
        Arc::new(Self {
            worker_id,
            worker_name: worker_name.into(),
            active_tasks,
            tasks_started: AtomicU64::new(0),
            config_path: Mutex::new(config_path),
            persist_hook,
            control_server_error: Mutex::new(None),
            limit_update_lock: Mutex::new(()),
            inner: Mutex::new(ControlStateInner {
                paused: false,
                pause_reason: None,
                paused_until: None,
                paused_until_epoch_ms: None,
                remote_paused: false,
                remote_order_id: None,
                remote_pause_reason: None,
                remote_paused_until: None,
                remote_paused_until_epoch_ms: None,
                cleared_remote_order_ids: VecDeque::new(),
                held: false,
                hold_reason: None,
                hold_detail: None,
                hold_hand_back_running: false,
                limits,
                connected: false,
                link_kind: None,
                last_error: None,
                master_addr: None,
                dashboard_url: None,
            }),
            event_tx,
            next_rejection_seq: AtomicU64::new(1),
            session_pause_rejection_gen: AtomicU64::new(0),
            session_gpu_pause_rejection_gen: AtomicU64::new(0),
        })
    }

    /// Records that a connected master session is active (`TRAY-1`, clears prior error).
    pub fn set_connected(
        &self,
        link_kind: ControlLinkKind,
        master_addr: Option<String>,
        dashboard_url: Option<String>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.connected = true;
        inner.link_kind = Some(link_kind);
        inner.last_error = None;
        inner.master_addr = sanitize_single_line_opt(master_addr, 256);
        inner.dashboard_url = sanitize_single_line_opt(dashboard_url, 512);
    }

    /// Records that the worker is disconnected, optionally recording a bounded single-line error.
    pub fn set_disconnected(&self, last_error: Option<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.connected = false;
        inner.link_kind = None;
        inner.last_error = sanitize_single_line_opt(last_error, 256);
    }

    /// Increments the monotonic count of started task attempts on this worker.
    pub fn record_task_started(&self) -> u64 {
        self.tasks_started.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Records or clears a startup/runtime error from the local control server listener.
    pub fn set_control_server_error(&self, err: Option<String>) {
        *self
            .control_server_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = err;
    }

    /// Returns any recorded control server failure message.
    pub fn control_server_error(&self) -> Option<String> {
        self.control_server_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the active hand-back reason if the worker is currently paused (locally or
    /// remotely) or held with running task hand-back when a session starts or restarts.
    pub fn active_pause_handback_reason(&self) -> Option<String> {
        let _ = self.check_pause_expiry();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.paused {
            Some(
                inner
                    .pause_reason
                    .clone()
                    .unwrap_or_else(|| "contributor paused worker".to_string()),
            )
        } else if inner.remote_paused {
            Some(
                inner
                    .remote_pause_reason
                    .clone()
                    .unwrap_or_else(|| "paused remotely by owner".to_string()),
            )
        } else if inner.held && inner.hold_hand_back_running {
            Some(
                inner
                    .hold_reason
                    .clone()
                    .unwrap_or_else(|| "local contributor limit active".to_string()),
            )
        } else {
            None
        }
    }

    /// Returns the active manual pause, remote pause, or automatic hold reason, regardless of
    /// whether running tasks are handed back (`BUG-44`, design 0131 D4).
    pub fn active_pause_or_hold_reason(&self) -> Option<String> {
        let _ = self.check_pause_expiry();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.paused {
            Some(
                inner
                    .pause_reason
                    .clone()
                    .unwrap_or_else(|| "contributor paused worker".to_string()),
            )
        } else if inner.remote_paused {
            Some(
                inner
                    .remote_pause_reason
                    .clone()
                    .unwrap_or_else(|| "paused remotely by owner".to_string()),
            )
        } else if inner.held {
            Some(
                inner
                    .hold_reason
                    .clone()
                    .unwrap_or_else(|| "local contributor limit active".to_string()),
            )
        } else {
            None
        }
    }

    /// Subscribes to pause/resume transitions for the active session loop.
    pub fn subscribe(&self) -> broadcast::Receiver<ControlEvent> {
        self.event_tx.subscribe()
    }

    /// Records that the current master session received a full-worker pause or hold refusal.
    pub fn mark_session_pause_rejection(&self) {
        let gen_id = self.next_rejection_seq.fetch_add(1, Ordering::AcqRel);
        self.session_pause_rejection_gen
            .store(gen_id, Ordering::Release);
    }

    /// Records that the current master session received a `--no-gpu-tasks` refusal.
    pub fn mark_session_gpu_pause_rejection(&self) {
        let gen_id = self.next_rejection_seq.fetch_add(1, Ordering::AcqRel);
        self.session_gpu_pause_rejection_gen
            .store(gen_id, Ordering::Release);
    }

    /// Captures the current full-pause and GPU-pause rejection generations before sending a result.
    pub fn pause_rejection_snapshot(&self) -> (u64, u64) {
        (
            self.session_pause_rejection_gen.load(Ordering::Acquire),
            self.session_gpu_pause_rejection_gen.load(Ordering::Acquire),
        )
    }

    /// Clears holdback tracking when a completed task result resets Master's hold-back timer.
    pub fn clear_session_pause_rejection_on_completed_result(
        &self,
        snapshot: (u64, u64),
        task_requires_gpu: bool,
    ) {
        if snapshot.0 != 0 {
            let _ = self.session_pause_rejection_gen.compare_exchange(
                snapshot.0,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        if task_requires_gpu && snapshot.1 != 0 {
            let _ = self.session_gpu_pause_rejection_gen.compare_exchange(
                snapshot.1,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    /// Resets the per-session pause refusal tracker when a fresh master session connects.
    pub fn clear_session_pause_rejection(&self) {
        self.session_pause_rejection_gen.store(0, Ordering::Release);
        self.session_gpu_pause_rejection_gen
            .store(0, Ordering::Release);
    }

    /// Returns and clears whether the current session sent a full-worker pause refusal.
    pub fn take_session_pause_rejection(&self) -> bool {
        self.session_pause_rejection_gen.swap(0, Ordering::AcqRel) != 0
    }

    /// Returns and clears whether the current session should reconnect now that local holds cleared.
    pub fn take_session_reconnect_needed(&self) -> bool {
        if self.is_paused_or_held() {
            return false;
        }
        let full = self.session_pause_rejection_gen.swap(0, Ordering::AcqRel) != 0;
        let gpu = !self.no_gpu_tasks()
            && self
                .session_gpu_pause_rejection_gen
                .swap(0, Ordering::AcqRel)
                != 0;
        full || gpu
    }

    /// Formats the worker's `Task rejected by worker: paused: <reason>` message.
    pub fn format_pause_rejection(reason: &str) -> String {
        let trimmed = reason.trim();
        let why = if trimmed.is_empty() {
            "contributor paused worker"
        } else {
            trimmed
        };
        format!("{PAUSE_REJECTION_PREFIX}{why}")
    }

    /// Returns the current control snapshot (auto-resuming if a timed pause expired).
    pub fn snapshot(&self) -> ControlStatusSnapshot {
        let _ = self.check_pause_expiry();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.build_snapshot(&inner)
    }

    fn build_snapshot(&self, inner: &ControlStateInner) -> ControlStatusSnapshot {
        let (state, reason, detail, until_ms) = if inner.paused {
            (
                WorkerControlState::Paused,
                inner
                    .pause_reason
                    .clone()
                    .or_else(|| Some("contributor paused worker".to_string())),
                None,
                inner.paused_until_epoch_ms,
            )
        } else if inner.remote_paused {
            (
                WorkerControlState::Paused,
                inner
                    .remote_pause_reason
                    .clone()
                    .or_else(|| Some("paused remotely by owner".to_string())),
                None,
                inner.remote_paused_until_epoch_ms,
            )
        } else if inner.held {
            (
                WorkerControlState::Held,
                inner
                    .hold_reason
                    .clone()
                    .or_else(|| Some("local contributor limit active".to_string())),
                inner.hold_detail.clone(),
                None,
            )
        } else {
            (WorkerControlState::Running, None, None, None)
        };
        let config_path = self
            .config_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.display().to_string());
        let control_server_error = self
            .control_server_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        ControlStatusSnapshot {
            worker_id: self.worker_id,
            worker_name: self.worker_name.clone(),
            state,
            reason,
            detail,
            paused_until_epoch_ms: until_ms,
            no_gpu_tasks: inner.limits.no_gpu_tasks,
            active_tasks: self.active_tasks.load(Ordering::Acquire),
            limits: inner.limits.clone(),
            config_path,
            connected: Some(inner.connected),
            link_kind: inner.link_kind,
            last_error: inner.last_error.clone(),
            master_addr: inner.master_addr.clone(),
            dashboard_url: inner.dashboard_url.clone(),
            tasks_started: self.tasks_started.load(Ordering::Acquire),
            control_server_error,
        }
    }

    /// Pauses the worker immediately and requests hand-back of running tasks within 5 seconds.
    pub fn pause(
        &self,
        until_epoch_ms: Option<u64>,
        reason: Option<String>,
    ) -> Result<ControlStatusSnapshot, String> {
        let until_instant = if let Some(target_ms) = until_epoch_ms {
            let now_ms = current_epoch_ms();
            if target_ms <= now_ms {
                return Err("--until timestamp is already in the past".to_string());
            }
            let delta = Duration::from_millis(target_ms - now_ms);
            if delta > MAX_PAUSE_DURATION {
                return Err("--until timestamp is too far in the future".to_string());
            }
            let deadline = tokio::time::Instant::now()
                .checked_add(delta)
                .ok_or_else(|| "--until timestamp is too far in the future".to_string())?;
            Some(deadline)
        } else {
            None
        };
        let why = sanitize_single_line_opt(reason, 256)
            .unwrap_or_else(|| "contributor paused worker".to_string());
        let snapshot = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.paused = true;
            inner.pause_reason = Some(why.clone());
            inner.paused_until = until_instant;
            inner.paused_until_epoch_ms = until_epoch_ms;
            self.build_snapshot(&inner)
        };
        let _ = self
            .event_tx
            .send(ControlEvent::PauseHandBack { reason: why });
        Ok(snapshot)
    }

    /// Clears BOTH local pause and any remote pause order ("the person at the machine has the last
    /// word", design 0131 D4), records any cleared remote `order_id` so it is never re-applied,
    /// notifies the Master that the remote order is gone, and asks the active session to reconnect
    /// if held back.
    pub fn resume(&self) -> ControlStatusSnapshot {
        let (was_any_paused, cleared_order_id, still_held, snapshot) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let was_any_paused = inner.paused || inner.remote_paused;
            inner.paused = false;
            inner.pause_reason = None;
            inner.paused_until = None;
            inner.paused_until_epoch_ms = None;
            let cleared_order_id = if inner.remote_paused {
                let oid = inner.remote_order_id.take();
                inner.remote_paused = false;
                inner.remote_pause_reason = None;
                inner.remote_paused_until = None;
                inner.remote_paused_until_epoch_ms = None;
                if let Some(id) = oid {
                    record_cleared_remote_order(&mut inner.cleared_remote_order_ids, id);
                }
                oid
            } else {
                None
            };
            (
                was_any_paused,
                cleared_order_id,
                inner.held,
                self.build_snapshot(&inner),
            )
        };
        if let Some(order_id) = cleared_order_id {
            let _ = self
                .event_tx
                .send(ControlEvent::RemotePauseCleared { order_id });
        }
        if !still_held
            && (was_any_paused || self.session_pause_rejection_gen.load(Ordering::Acquire) != 0)
        {
            let _ = self.event_tx.send(ControlEvent::ResumeReconnect);
        }
        snapshot
    }

    /// Applies a `MasterMessage::SetPause` directive (design 0131 D4), keeping remote pause
    /// state separate from local pause and local limits.
    ///
    /// Returns the `paused` boolean to send in `WorkerMessage::PauseState`:
    /// - On `pause == true`: returns `false` if `order_id` was previously cleared locally or has
    ///   already expired; otherwise enables remote pause, triggers `PauseHandBack`, and returns
    ///   `true`.
    /// - On `pause == false`: lifts ONLY the remote pause order (leaving local pause and local
    ///   limits untouched), emits `ResumeReconnect` if neither local pause nor local limits hold
    ///   the worker, and returns whether the worker remains paused locally (`inner.paused`).
    pub fn apply_remote_pause(
        &self,
        order_id: u64,
        pause: bool,
        until_epoch_ms: Option<u64>,
        reason: Option<String>,
    ) -> bool {
        let _ = self.check_pause_expiry();
        if pause {
            let mut handback_reason: Option<String> = None;
            let result = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.cleared_remote_order_ids.contains(&order_id) {
                    false
                } else {
                    let until_instant = if let Some(target_ms) = until_epoch_ms {
                        let now_ms = current_epoch_ms();
                        if target_ms <= now_ms {
                            if inner.remote_order_id == Some(order_id) {
                                inner.remote_paused = false;
                                inner.remote_order_id = None;
                                inner.remote_pause_reason = None;
                                inner.remote_paused_until = None;
                                inner.remote_paused_until_epoch_ms = None;
                            }
                            return false;
                        }
                        let delta =
                            Duration::from_millis(target_ms - now_ms).min(MAX_PAUSE_DURATION);
                        tokio::time::Instant::now().checked_add(delta)
                    } else {
                        None
                    };
                    let why = sanitize_single_line_opt(reason, 256)
                        .unwrap_or_else(|| "paused remotely by owner".to_string());
                    inner.remote_paused = true;
                    inner.remote_order_id = Some(order_id);
                    inner.remote_pause_reason = Some(why.clone());
                    inner.remote_paused_until = until_instant;
                    inner.remote_paused_until_epoch_ms = until_epoch_ms;
                    handback_reason = Some(why);
                    true
                }
            };
            if let Some(why) = handback_reason {
                let _ = self
                    .event_tx
                    .send(ControlEvent::PauseHandBack { reason: why });
            }
            result
        } else {
            let (was_remote_paused, still_paused_locally, still_held) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cur) = inner.remote_order_id {
                    if order_id < cur {
                        return inner.remote_paused || inner.paused;
                    }
                }
                let was_remote = inner.remote_paused;
                inner.remote_paused = false;
                inner.remote_order_id = None;
                inner.remote_pause_reason = None;
                inner.remote_paused_until = None;
                inner.remote_paused_until_epoch_ms = None;
                (was_remote, inner.paused, inner.held)
            };
            if !still_paused_locally
                && !still_held
                && (was_remote_paused
                    || self.session_pause_rejection_gen.load(Ordering::Acquire) != 0)
            {
                let _ = self.event_tx.send(ControlEvent::ResumeReconnect);
            }
            still_paused_locally || still_held
        }
    }

    /// Returns the active remote pause `order_id` currently held in memory (after checking
    /// expiry), so a reconnecting worker can reconcile with the Master if the pause was lifted
    /// while offline.
    pub fn active_remote_pause_order_id(&self) -> Option<u64> {
        let _ = self.check_pause_expiry();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.remote_paused {
            inner.remote_order_id
        } else {
            None
        }
    }

    /// Returns `true` when the worker currently holds a local manual pause.
    pub fn is_locally_paused(&self) -> bool {
        let _ = self.check_pause_expiry();
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).paused
    }

    /// Returns `true` when the worker currently holds an active remote pause order.
    pub fn is_remotely_paused(&self) -> bool {
        let _ = self.check_pause_expiry();
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_paused
    }

    /// Sets or clears automatic hold state (for D1 limit enforcement; `NET-9b`).
    pub fn set_held(&self, held: bool, reason: Option<String>, hand_back_running: bool) {
        self.set_held_with_detail(held, reason, None, hand_back_running);
    }

    /// Sets or clears automatic hold state alongside a local-only explanation string.
    pub fn set_held_with_detail(
        &self,
        held: bool,
        reason: Option<String>,
        detail: Option<String>,
        hand_back_running: bool,
    ) {
        let mut trigger_handback = None;
        let mut trigger_hold_announce = None;
        let mut trigger_resume = false;
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let was_held = inner.held;
            let was_hand_back = inner.hold_hand_back_running;
            inner.held = held;
            inner.hold_hand_back_running = held && hand_back_running;
            inner.hold_reason = if held {
                Some(
                    sanitize_single_line_opt(reason, 256)
                        .unwrap_or_else(|| "local contributor limit active".to_string()),
                )
            } else {
                None
            };
            inner.hold_detail = if held {
                sanitize_single_line_opt(detail, 256)
            } else {
                None
            };
            if held && !inner.paused && !inner.remote_paused {
                if inner.hold_hand_back_running && !was_hand_back {
                    trigger_handback = inner.hold_reason.clone();
                } else if !was_held {
                    trigger_hold_announce = inner.hold_reason.clone();
                }
            } else if !held && was_held && !inner.paused && !inner.remote_paused {
                trigger_resume = true;
            }
        }
        if let Some(why) = trigger_handback {
            let _ = self
                .event_tx
                .send(ControlEvent::PauseHandBack { reason: why });
        } else if let Some(why) = trigger_hold_announce {
            let _ = self
                .event_tx
                .send(ControlEvent::HoldAnnounce { reason: why });
        } else if trigger_resume {
            let _ = self.event_tx.send(ControlEvent::ResumeReconnect);
        }
    }

    /// Returns `true` when local manual pause, remote pause, or an automatic contributor limit
    /// hold is active.
    pub fn is_paused_or_held(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.paused || inner.remote_paused || inner.held
    }

    /// Returns a cloned snapshot of the current contributor limits configuration.
    pub fn limits(&self) -> WorkerLimitsConfig {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .limits
            .clone()
    }

    /// Checks whether a timed local or remote pause has expired; clears each independently and
    /// emits `RemotePauseCleared` / `ResumeReconnect` when appropriate.
    pub fn check_pause_expiry(&self) -> Option<ControlStatusSnapshot> {
        let now = tokio::time::Instant::now();
        let (changed, expired_remote_order, should_reconnect, snapshot) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            let mut expired_remote_order = None;
            if inner.paused && inner.paused_until.is_some_and(|d| now >= d) {
                inner.paused = false;
                inner.pause_reason = None;
                inner.paused_until = None;
                inner.paused_until_epoch_ms = None;
                changed = true;
            }
            if inner.remote_paused && inner.remote_paused_until.is_some_and(|d| now >= d) {
                let oid = inner.remote_order_id.take();
                inner.remote_paused = false;
                inner.remote_pause_reason = None;
                inner.remote_paused_until = None;
                inner.remote_paused_until_epoch_ms = None;
                expired_remote_order = oid;
                changed = true;
            }
            if !changed {
                return None;
            }
            let should_reconnect = !inner.paused && !inner.remote_paused && !inner.held;
            (
                changed,
                expired_remote_order,
                should_reconnect,
                self.build_snapshot(&inner),
            )
        };
        if let Some(order_id) = expired_remote_order {
            let _ = self
                .event_tx
                .send(ControlEvent::RemotePauseCleared { order_id });
        }
        if changed && should_reconnect {
            let _ = self.event_tx.send(ControlEvent::ResumeReconnect);
        }
        Some(snapshot)
    }

    /// Checks whether a new task assignment may begin execution on this worker.
    pub fn check_assignment(&self, requires_gpu: bool) -> AssignmentDecision {
        let _ = self.check_pause_expiry();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.paused {
            return AssignmentDecision::RejectPaused(
                inner
                    .pause_reason
                    .clone()
                    .unwrap_or_else(|| "contributor paused worker".to_string()),
            );
        }
        if inner.remote_paused {
            return AssignmentDecision::RejectPaused(
                inner
                    .remote_pause_reason
                    .clone()
                    .unwrap_or_else(|| "paused remotely by owner".to_string()),
            );
        }
        if inner.held {
            return AssignmentDecision::RejectPaused(
                inner
                    .hold_reason
                    .clone()
                    .unwrap_or_else(|| "local contributor limit active".to_string()),
            );
        }
        if requires_gpu && inner.limits.no_gpu_tasks {
            return AssignmentDecision::RejectNoGpuTasks;
        }
        AssignmentDecision::Allow
    }

    /// Returns the active GPU task rejection preference.
    pub fn no_gpu_tasks(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .limits
            .no_gpu_tasks
    }

    /// Updates a single limit key, persists via the hook (if set), and commits atomically.
    pub fn set_limit(&self, key: &str, value: &str) -> Result<ControlStatusSnapshot, String> {
        let _serialize = self
            .limit_update_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut candidate = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.limits.clone()
        };
        let norm_key = candidate.apply_kv(key, value)?;
        let gpu_toggled_off = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            norm_key == "no_gpu_tasks" && inner.limits.no_gpu_tasks && !candidate.no_gpu_tasks
        };
        if let Some(ref hook) = self.persist_hook {
            if let Some(saved_path) = (hook.0)(&candidate)? {
                *self.config_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(saved_path);
            }
        }
        let snapshot = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.limits = candidate;
            self.build_snapshot(&inner)
        };
        let _ = self.event_tx.send(ControlEvent::LimitsUpdated);
        if gpu_toggled_off {
            let _ = self.event_tx.send(ControlEvent::ResumeReconnect);
        }
        Ok(snapshot)
    }

    /// Dispatches a parsed [`ControlRequest`] synchronously and produces a [`ControlResponse`].
    pub fn handle_request(&self, req: ControlRequest) -> ControlResponse {
        match req {
            ControlRequest::Status => ControlResponse::Status {
                snapshot: self.snapshot(),
            },
            ControlRequest::Pause {
                until_epoch_ms,
                reason,
            } => match self.pause(until_epoch_ms, reason) {
                Ok(snapshot) => ControlResponse::Ok {
                    message: match snapshot.paused_until_epoch_ms {
                        Some(ms) => format!("Worker paused until epoch ms {ms}"),
                        None => "Worker paused".to_string(),
                    },
                    snapshot,
                },
                Err(message) => ControlResponse::Error { message },
            },
            ControlRequest::Resume => {
                let snapshot = self.resume();
                ControlResponse::Ok {
                    message: "Worker resumed".to_string(),
                    snapshot,
                }
            }
            ControlRequest::LimitsGet => {
                let snap = self.snapshot();
                ControlResponse::Limits {
                    limits: snap.limits,
                    config_path: snap.config_path,
                }
            }
            ControlRequest::LimitsSet { key, value } => match self.set_limit(&key, &value) {
                Ok(snapshot) => ControlResponse::Ok {
                    message: format!("Updated limit '{key}'"),
                    snapshot,
                },
                Err(message) => ControlResponse::Error { message },
            },
        }
    }
}

/// Parses `--until` specs: relative durations (`30s`, `5m`, `2h`, `1d`), `HH:MM`, or RFC3339.
pub fn parse_pause_until(spec: &str, now_utc: DateTime<Utc>) -> Result<u64, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("--until value cannot be empty".to_string());
    }
    if let Some(secs) = parse_relative_duration_secs(trimmed)? {
        let secs_i64 =
            i64::try_from(secs).map_err(|_| "pause deadline out of range".to_string())?;
        let delta = chrono::TimeDelta::try_seconds(secs_i64)
            .ok_or_else(|| "pause deadline out of range".to_string())?;
        let target = now_utc
            .checked_add_signed(delta)
            .ok_or_else(|| "pause deadline out of range".to_string())?;
        return u64::try_from(target.timestamp_millis())
            .map_err(|_| "pause deadline out of range".to_string());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let ms = dt.timestamp_millis();
        if ms <= now_utc.timestamp_millis() {
            return Err("--until timestamp is already in the past".to_string());
        }
        return u64::try_from(ms).map_err(|_| "pause deadline out of range".to_string());
    }
    if let Ok(time) = NaiveTime::parse_from_str(trimmed, "%H:%M") {
        let local_now = Local::now();
        let today = local_now.date_naive();
        let candidate_naive = today.and_time(time);
        let mut target_local = Local
            .from_local_datetime(&candidate_naive)
            .single()
            .or_else(|| Local.from_local_datetime(&candidate_naive).earliest())
            .ok_or_else(|| format!("ambiguous local time for '{trimmed}'"))?;
        if target_local <= local_now {
            let tomorrow = today
                .succ_opt()
                .ok_or_else(|| "calendar overflow computing tomorrow".to_string())?
                .and_time(time);
            target_local = Local
                .from_local_datetime(&tomorrow)
                .single()
                .or_else(|| Local.from_local_datetime(&tomorrow).earliest())
                .ok_or_else(|| format!("ambiguous local time for '{trimmed}'"))?;
        }
        return u64::try_from(target_local.with_timezone(&Utc).timestamp_millis())
            .map_err(|_| "pause deadline out of range".to_string());
    }
    Err(format!(
        "could not parse --until '{spec}' (use e.g. '2h', '30m', '18:00', or RFC3339 timestamp)"
    ))
}

fn parse_relative_duration_secs(raw: &str) -> Result<Option<u64>, String> {
    let Some(last) = raw.chars().last() else {
        return Ok(None);
    };
    let mult = match last {
        's' | 'S' => 1u64,
        'm' | 'M' => 60u64,
        'h' | 'H' => 3600u64,
        'd' | 'D' => 86_400u64,
        _ => return Ok(None),
    };
    let num_part = raw[..raw.len() - last.len_utf8()].trim();
    if num_part.is_empty() || !num_part.chars().all(|c| c.is_ascii_digit()) {
        return Ok(None);
    }
    let val: u64 = num_part
        .parse()
        .map_err(|_| format!("invalid duration '{raw}'"))?;
    if val == 0 {
        return Err("--until duration must be greater than zero".to_string());
    }
    val.checked_mul(mult)
        .map(Some)
        .ok_or_else(|| format!("duration overflow '{raw}'"))
}

fn current_epoch_ms() -> u64 {
    u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0)
}

async fn process_control_stream<S>(stream: S, handle: Arc<ControlHandle>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut limited = BufReader::new(tokio::io::AsyncReadExt::take(
        reader,
        (MAX_CONTROL_LINE_BYTES + 1) as u64,
    ));
    let mut line = String::new();
    let resp = match tokio::time::timeout(CONTROL_STREAM_IO_TIMEOUT, limited.read_line(&mut line))
        .await
    {
        Err(_) => {
            debug!("Timed out reading local control stream");
            return;
        }
        Ok(Ok(0)) => return,
        Ok(Ok(n)) if n > MAX_CONTROL_LINE_BYTES || !line.ends_with('\n') => {
            ControlResponse::Error {
                message: format!("control request exceeded {MAX_CONTROL_LINE_BYTES} byte limit"),
            }
        }
        Ok(Ok(_)) => match serde_json::from_str::<ControlRequest>(line.trim()) {
            Ok(req) => handle.handle_request(req),
            Err(e) => ControlResponse::Error {
                message: format!("invalid control request: {e}"),
            },
        },
        Ok(Err(e)) => {
            debug!(error = %e, "Failed reading local control stream");
            return;
        }
    };
    if let Ok(mut encoded) = serde_json::to_string(&resp) {
        encoded.push('\n');
        let _ = tokio::time::timeout(CONTROL_STREAM_IO_TIMEOUT, async {
            let _ = writer.write_all(encoded.as_bytes()).await;
            let _ = writer.flush().await;
        })
        .await;
    }
}

#[cfg(unix)]
mod unix_ipc {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use tokio::net::{UnixListener, UnixStream};

    struct SocketCleanup(PathBuf);
    impl Drop for SocketCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let fallback_root = unix_fallback_root_for_uid(crate::sandbox::current_euid());
            if let Some(parent) = self.0.parent() {
                if parent.parent() == Some(fallback_root.as_path()) {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        }
    }

    pub(super) fn verify_peer_uid(expected_uid: u32, actual_uid: u32) -> Result<(), String> {
        if actual_uid != expected_uid {
            return Err(format!(
                "control socket peer uid {actual_uid} does not match expected uid {expected_uid}"
            ));
        }
        Ok(())
    }

    pub(super) async fn current_process_uid() -> Result<u32, String> {
        let (a, _b) = UnixStream::pair().map_err(|e| format!("unix socketpair failed: {e}"))?;
        let cred = a
            .peer_cred()
            .map_err(|e| format!("peer_cred query failed: {e}"))?;
        Ok(cred.uid())
    }

    fn is_default_oxideswarm_socket_dir(dir: &Path) -> bool {
        let mut candidates = Vec::new();
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(xdg).join("oxideswarm"));
        }
        if let Some(ox_home) = std::env::var_os("OXIDESWARM_HOME").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(ox_home));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(home).join(".oxideswarm"));
        }
        candidates.into_iter().any(|c| c == dir)
    }

    pub(super) fn ensure_private_fallback_dir(root: &Path, my_uid: u32) -> Result<(), String> {
        let parent = root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                format!(
                    "control socket fallback directory {} has no parent directory",
                    root.display()
                )
            })?;
        let parent_meta = std::fs::metadata(parent).map_err(|e| {
            format!(
                "cannot stat control socket fallback parent {}: {e}",
                parent.display()
            )
        })?;
        if let Some(reason) = crate::sandbox::parent_refusal(&parent_meta, my_uid) {
            return Err(format!(
                "unsafe control socket fallback parent {}: {reason}",
                parent.display()
            ));
        }
        match std::fs::DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(format!(
                    "failed to create control socket fallback directory {}: {e}",
                    root.display()
                ));
            }
        }
        let meta = std::fs::symlink_metadata(root).map_err(|e| {
            format!(
                "cannot stat control socket fallback directory {}: {e}",
                root.display()
            )
        })?;
        if let Some(reason) = crate::sandbox::root_refusal(&meta, my_uid) {
            return Err(format!(
                "unsafe control socket fallback directory {}: {reason}",
                root.display()
            ));
        }
        Ok(())
    }

    pub(super) fn verify_existing_private_fallback_chain(
        dir: &Path,
        my_uid: u32,
    ) -> Result<(), String> {
        let fallback_root = unix_fallback_root_for_uid(my_uid);
        let tmp_parent = fallback_root
            .parent()
            .ok_or_else(|| "control socket fallback root has no parent directory".to_string())?;
        let tmp_meta = std::fs::metadata(tmp_parent).map_err(|e| {
            format!(
                "cannot stat control socket fallback parent {}: {e}",
                tmp_parent.display()
            )
        })?;
        if let Some(reason) = crate::sandbox::parent_refusal(&tmp_meta, my_uid) {
            return Err(format!(
                "unsafe control socket fallback parent {}: {reason}",
                tmp_parent.display()
            ));
        }
        let root_meta = std::fs::symlink_metadata(&fallback_root).map_err(|e| {
            format!(
                "cannot stat control socket fallback directory {}: {e}",
                fallback_root.display()
            )
        })?;
        if let Some(reason) = crate::sandbox::root_refusal(&root_meta, my_uid) {
            return Err(format!(
                "unsafe control socket fallback directory {}: {reason}",
                fallback_root.display()
            ));
        }
        if dir != fallback_root {
            let dir_meta = std::fs::symlink_metadata(dir).map_err(|e| {
                format!(
                    "cannot stat control socket fallback directory {}: {e}",
                    dir.display()
                )
            })?;
            if let Some(reason) = crate::sandbox::root_refusal(&dir_meta, my_uid) {
                return Err(format!(
                    "unsafe control socket fallback directory {}: {reason}",
                    dir.display()
                ));
            }
        }
        Ok(())
    }

    pub(super) fn ensure_private_socket_dir(dir: &Path, my_uid: u32) -> Result<(), String> {
        let fallback_root = unix_fallback_root_for_uid(my_uid);
        if dir == fallback_root {
            return ensure_private_fallback_dir(dir, my_uid);
        }
        if dir.parent() == Some(fallback_root.as_path()) {
            ensure_private_fallback_dir(&fallback_root, my_uid)?;
            return ensure_private_fallback_dir(dir, my_uid);
        }

        if let Ok(meta) = std::fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlinked control socket directory {}",
                    dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "control socket parent {} is not a directory",
                    dir.display()
                ));
            }
            if meta.uid() != my_uid {
                return Err(format!(
                    "control socket directory {} is owned by uid {}, expected {my_uid}",
                    dir.display(),
                    meta.uid()
                ));
            }
            let mode = meta.mode() & 0o777;
            if (mode & 0o077) != 0 {
                if is_default_oxideswarm_socket_dir(dir) {
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(
                        |e| format!("failed to set mode 0700 on {}: {e}", dir.display()),
                    )?;
                } else {
                    return Err(format!(
                        "control socket directory {} has mode {:04o}; expected 0700 (refusing to chmod custom parent directory)",
                        dir.display(),
                        mode
                    ));
                }
            }
            return Ok(());
        }
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create control socket dir {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("failed to set mode 0700 on {}: {e}", dir.display()))?;
        let meta = std::fs::symlink_metadata(dir)
            .map_err(|e| format!("stat control dir {}: {e}", dir.display()))?;
        if meta.file_type().is_symlink() || meta.uid() != my_uid {
            return Err(format!("unsafe control socket directory {}", dir.display()));
        }
        Ok(())
    }

    pub(super) async fn run_unix_server(
        sock_path: PathBuf,
        handle: Arc<ControlHandle>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), String> {
        validate_unix_socket_path_len(&sock_path)?;
        let my_uid = current_process_uid().await?;
        let parent = sock_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                format!(
                    "control socket {} has no parent directory",
                    sock_path.display()
                )
            })?;
        ensure_private_socket_dir(parent, my_uid)?;

        if let Ok(meta) = std::fs::symlink_metadata(&sock_path) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlink at control socket path {}",
                    sock_path.display()
                ));
            }
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "control socket path {} exists and is not a socket",
                    sock_path.display()
                ));
            }
            if meta.uid() != my_uid {
                return Err(format!(
                    "control socket {} is owned by uid {}, expected {my_uid}",
                    sock_path.display(),
                    meta.uid()
                ));
            }
            match tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(&sock_path))
                .await
            {
                Ok(Ok(_)) => {
                    return Err(format!(
                        "another worker is already listening on {}",
                        sock_path.display()
                    ));
                }
                Ok(Err(_)) | Err(_) => {
                    std::fs::remove_file(&sock_path).map_err(|e| {
                        format!("failed to remove stale socket {}: {e}", sock_path.display())
                    })?;
                }
            }
        }

        let listener = UnixListener::bind(&sock_path)
            .map_err(|e| format!("failed to bind control socket {}: {e}", sock_path.display()))?;
        let _cleanup = SocketCleanup(sock_path.clone());
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to set mode 0600 on {}: {e}", sock_path.display()))?;
        info!(path = %sock_path.display(), "Worker local control socket listening (mode 0600)");

        let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONTROL_CONNS));
        loop {
            tokio::select! {
                res = listener.accept() => {
                    match res {
                        Ok((stream, _addr)) => {
                            let peer_ok = stream
                                .peer_cred()
                                .is_ok_and(|c| verify_peer_uid(my_uid, c.uid()).is_ok());
                            if !peer_ok {
                                warn!("Rejected worker control connection from mismatched UID");
                                continue;
                            }
                            let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                                debug!("Dropping excess concurrent worker control connection");
                                continue;
                            };
                            let h = Arc::clone(&handle);
                            tokio::spawn(async move {
                                let _permit = permit;
                                process_control_stream(stream, h).await;
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, "Worker control socket accept error");
                        }
                    }
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn send_unix_request(
        sock_path: &Path,
        req: &ControlRequest,
    ) -> Result<ControlResponse, String> {
        validate_unix_socket_path_len(sock_path)?;
        let my_uid = current_process_uid().await?;
        let fallback_root = unix_fallback_root_for_uid(my_uid);
        if let Some(parent) = sock_path.parent() {
            if parent == fallback_root || parent.parent() == Some(fallback_root.as_path()) {
                verify_existing_private_fallback_chain(parent, my_uid)?;
            }
        }
        let meta = std::fs::symlink_metadata(sock_path).map_err(|e| {
            format!(
                "cannot stat worker control socket {}: {e}",
                sock_path.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlinked worker control socket {}",
                sock_path.display()
            ));
        }
        if !meta.file_type().is_socket() {
            return Err(format!(
                "{} is not a Unix domain socket",
                sock_path.display()
            ));
        }
        if meta.uid() != my_uid {
            return Err(format!(
                "worker control socket {} is owned by uid {}, expected {my_uid}",
                sock_path.display(),
                meta.uid()
            ));
        }

        let stream = tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(sock_path))
            .await
            .map_err(|_| format!("timed out connecting to {}", sock_path.display()))?
            .map_err(|e| format!("failed to connect to {}: {e}", sock_path.display()))?;
        let peer_cred = stream
            .peer_cred()
            .map_err(|e| format!("cannot verify control server peer_cred: {e}"))?;
        verify_peer_uid(my_uid, peer_cred.uid())?;

        let mut payload = serde_json::to_string(req)
            .map_err(|e| format!("failed to serialize control request: {e}"))?;
        payload.push('\n');
        let (reader, mut writer) = tokio::io::split(stream);
        tokio::time::timeout(
            CONTROL_STREAM_IO_TIMEOUT,
            writer.write_all(payload.as_bytes()),
        )
        .await
        .map_err(|_| "timed out writing worker control request".to_string())?
        .map_err(|e| format!("failed writing control request: {e}"))?;
        tokio::time::timeout(CONTROL_STREAM_IO_TIMEOUT, writer.flush())
            .await
            .map_err(|_| "timed out flushing worker control request".to_string())?
            .map_err(|e| format!("failed flushing control request: {e}"))?;

        let mut limited = BufReader::new(tokio::io::AsyncReadExt::take(
            reader,
            (MAX_CONTROL_LINE_BYTES + 1) as u64,
        ));
        let mut resp_line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), limited.read_line(&mut resp_line))
            .await
            .map_err(|_| "timed out waiting for worker control response".to_string())?
            .map_err(|e| format!("failed reading worker control response: {e}"))?;
        if read == 0 {
            return Err("worker control server closed connection without responding".to_string());
        }
        if read > MAX_CONTROL_LINE_BYTES {
            return Err("worker control response exceeded size limit".to_string());
        }
        serde_json::from_str::<ControlResponse>(resp_line.trim())
            .map_err(|e| format!("invalid worker control response: {e}"))
    }
}

#[cfg(windows)]
// LV-4: cfg(windows) named-pipe same-user DACL restricting access to owner (`OW`) and client-side
// verification that the connected pipe server runs under the caller's own user SID.
#[allow(unsafe_code)]
mod windows_ipc {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetLengthSid, GetTokenInformation, IsValidSid, TokenUser, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub(super) const WIN_ERROR_PIPE_BUSY: i32 = 231;

    struct LocalSdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for LocalSdGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
                unsafe {
                    LocalFree(self.0 as HLOCAL);
                }
            }
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned Win32 kernel handle opened by `OpenProcess` or `OpenProcessToken`.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) fn process_user_sid(process_handle: HANDLE) -> Result<Vec<u8>, String> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: `process_handle` is a valid process handle and `&mut token` receives an owned token handle.
        if unsafe { OpenProcessToken(process_handle, TOKEN_QUERY, &mut token) } == 0 {
            return Err(format!(
                "OpenProcessToken failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let _token_guard = HandleGuard(token);

        let mut needed: u32 = 0;
        // SAFETY: `token` is valid; null/0 performs the documented Win32 length probe for `TokenUser`.
        unsafe {
            let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(format!(
                "GetTokenInformation size probe failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let words = (needed as usize)
            .div_ceil(std::mem::size_of::<usize>())
            .max(1);
        let mut aligned = vec![0usize; words];
        let buf_len = (words * std::mem::size_of::<usize>()) as u32;
        // SAFETY: `aligned` provides `buf_len` writable `usize`-aligned bytes for `TOKEN_USER` + SID.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                aligned.as_mut_ptr().cast(),
                buf_len,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(format!(
                "GetTokenInformation(TokenUser) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `GetTokenInformation` succeeded on a `usize`-aligned buffer at least `size_of::<TOKEN_USER>()` large.
        let token_user = unsafe { &*(aligned.as_ptr() as *const TOKEN_USER) };
        let psid = token_user.User.Sid;
        // SAFETY: checking pointer nullness before reading validated SID structure.
        if psid.is_null() || unsafe { IsValidSid(psid) } == 0 {
            return Err("process token returned an invalid Windows SID".to_string());
        }
        // SAFETY: `IsValidSid(psid)` succeeded above.
        let len = unsafe { GetLengthSid(psid) } as usize;
        // SAFETY: `psid` is a valid SID allocation inside `aligned` of length `len`.
        let slice = unsafe { std::slice::from_raw_parts(psid as *const u8, len) };
        Ok(slice.to_vec())
    }

    pub(super) fn verify_sids_equal(expected_sid: &[u8], server_sid: &[u8]) -> Result<(), String> {
        fn aligned_sid_buf(bytes: &[u8]) -> Result<Vec<u32>, String> {
            if bytes.is_empty() {
                return Err("invalid Windows SID encountered during pipe owner check".to_string());
            }
            let words = bytes.len().div_ceil(std::mem::size_of::<u32>());
            let mut aligned = vec![0u32; words];
            // SAFETY: `aligned` is newly allocated with `words * 4 >= bytes.len()` writable bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    aligned.as_mut_ptr().cast(),
                    bytes.len(),
                );
            }
            let psid = aligned.as_mut_ptr().cast();
            // SAFETY: `psid` is 4-byte aligned and holds all `bytes.len()` bytes; `IsValidSid`
            // validates the header before `GetLengthSid` inspects the subauthority count.
            let valid =
                unsafe { IsValidSid(psid) != 0 && GetLengthSid(psid) as usize == bytes.len() };
            if !valid {
                return Err("invalid Windows SID encountered during pipe owner check".to_string());
            }
            Ok(aligned)
        }

        let mut expected_aligned = aligned_sid_buf(expected_sid)?;
        let mut server_aligned = aligned_sid_buf(server_sid)?;
        // SAFETY: both aligned buffers passed `IsValidSid` and exact length verification above.
        let equal = unsafe {
            EqualSid(
                expected_aligned.as_mut_ptr().cast(),
                server_aligned.as_mut_ptr().cast(),
            )
        };
        if equal == 0 {
            return Err(
                "named-pipe server SID does not match caller user SID (refusing impostor pipe)"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub(super) fn verify_pipe_server_same_user(
        client: &NamedPipeClient,
        pipe_name: &str,
    ) -> Result<(), String> {
        let mut server_pid: u32 = 0;
        let handle = client.as_raw_handle() as HANDLE;
        // SAFETY: `handle` is an open connected named-pipe handle and `&mut server_pid` receives the PID.
        let ok = unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) };
        if ok == 0 || server_pid == 0 {
            return Err(format!(
                "cannot verify owner of control pipe {pipe_name}: GetNamedPipeServerProcessId failed ({})",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle (no closing needed).
        let caller_sid = process_user_sid(unsafe { GetCurrentProcess() })?;
        // SAFETY: `server_pid` is non-zero and closed immediately via `HandleGuard`.
        let server_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
        if server_proc.is_null() {
            return Err(format!(
                "refusing control pipe {pipe_name}: cannot query server pid {server_pid} ({})",
                std::io::Error::last_os_error()
            ));
        }
        let _proc_guard = HandleGuard(server_proc);
        let server_sid = process_user_sid(server_proc).map_err(|e| {
            format!(
                "refusing control pipe {pipe_name}: server pid {server_pid} SID check failed ({e})"
            )
        })?;
        verify_sids_equal(&caller_sid, &server_sid)
    }

    pub(super) fn create_private_pipe_server(
        pipe_name: &str,
        first: bool,
    ) -> Result<NamedPipeServer, String> {
        // Owner (`OW`) gets Generic All under a Protected DACL (`D:P`).
        let sddl: Vec<u16> = "D:P(A;;GA;;;OW)\0".encode_utf16().collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated UTF-16 and `sd` receives the allocated descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(format!(
                "failed to build named-pipe DACL: {}",
                std::io::Error::last_os_error()
            ));
        }
        let _guard = LocalSdGuard(sd);
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first)
            .pipe_mode(PipeMode::Byte)
            .reject_remote_clients(true);
        // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` + `sd` for the duration of this call.
        unsafe {
            opts.create_with_security_attributes_raw(
                pipe_name,
                (&mut sa as *mut SECURITY_ATTRIBUTES).cast(),
            )
        }
        .map_err(|e| format!("failed to create named pipe {pipe_name}: {e}"))
    }

    pub(super) async fn next_pipe_server(
        pipe_name: &str,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> Result<Option<NamedPipeServer>, String> {
        let mut backoff = Duration::from_millis(50);
        for attempt in 1..=8u8 {
            match create_private_pipe_server(pipe_name, false) {
                Ok(srv) => return Ok(Some(srv)),
                Err(e) => {
                    warn!(attempt, error = %e, "Failed creating next named-pipe instance; retrying");
                    if attempt == 8 {
                        return Err(e);
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                return Ok(None);
                            }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_millis(500));
                }
            }
        }
        unreachable!()
    }

    pub(super) async fn run_windows_server(
        pipe_name: String,
        handle: Arc<ControlHandle>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), String> {
        validate_windows_pipe_name(&pipe_name)?;
        let mut server = create_private_pipe_server(&pipe_name, true)?;
        info!(pipe = %pipe_name, "Worker local named-pipe control server listening");
        let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONTROL_CONNS));
        loop {
            tokio::select! {
                res = server.connect() => {
                    match res {
                        Ok(()) => {
                            let connected = server;
                            let Some(next) = next_pipe_server(&pipe_name, &mut shutdown_rx).await? else {
                                break;
                            };
                            server = next;
                            let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                                debug!("Dropping excess concurrent named-pipe control connection");
                                continue;
                            };
                            let h = Arc::clone(&handle);
                            tokio::spawn(async move {
                                let _permit = permit;
                                process_control_stream(connected, h).await;
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, "Named-pipe control accept error; recycling pipe instance");
                            let _ = server.disconnect();
                            let Some(next) = next_pipe_server(&pipe_name, &mut shutdown_rx).await? else {
                                break;
                            };
                            server = next;
                        }
                    }
                }
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn send_windows_request(
        pipe_name: &str,
        req: &ControlRequest,
    ) -> Result<ControlResponse, String> {
        validate_windows_pipe_name(pipe_name)?;
        let busy_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let client = loop {
            match ClientOptions::new().open(pipe_name) {
                Ok(c) => break c,
                Err(e)
                    if e.raw_os_error() == Some(WIN_ERROR_PIPE_BUSY)
                        && tokio::time::Instant::now() < busy_deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => {
                    return Err(format!("failed to open control pipe {pipe_name}: {e}"));
                }
            }
        };
        verify_pipe_server_same_user(&client, pipe_name)?;
        let mut payload = serde_json::to_string(req)
            .map_err(|e| format!("failed to serialize control request: {e}"))?;
        payload.push('\n');
        let (reader, mut writer) = tokio::io::split(client);
        tokio::time::timeout(
            CONTROL_STREAM_IO_TIMEOUT,
            writer.write_all(payload.as_bytes()),
        )
        .await
        .map_err(|_| "timed out writing worker control request".to_string())?
        .map_err(|e| format!("failed writing control request: {e}"))?;
        tokio::time::timeout(CONTROL_STREAM_IO_TIMEOUT, writer.flush())
            .await
            .map_err(|_| "timed out flushing worker control request".to_string())?
            .map_err(|e| format!("failed flushing control request: {e}"))?;
        let mut limited = BufReader::new(tokio::io::AsyncReadExt::take(
            reader,
            (MAX_CONTROL_LINE_BYTES + 1) as u64,
        ));
        let mut resp_line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), limited.read_line(&mut resp_line))
            .await
            .map_err(|_| "timed out waiting for worker control response".to_string())?
            .map_err(|e| format!("failed reading worker control response: {e}"))?;
        if read == 0 {
            return Err("worker control server closed connection without responding".to_string());
        }
        if read > MAX_CONTROL_LINE_BYTES {
            return Err("worker control response exceeded size limit".to_string());
        }
        serde_json::from_str::<ControlResponse>(resp_line.trim())
            .map_err(|e| format!("invalid worker control response: {e}"))
    }
}

/// Runs the local worker control server until `shutdown_rx` becomes `true`.
pub async fn serve_control_endpoint(
    endpoint: ControlEndpoint,
    handle: Arc<ControlHandle>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    match endpoint {
        #[cfg(unix)]
        ControlEndpoint::UnixSocket(path) => {
            unix_ipc::run_unix_server(path, handle, shutdown_rx).await
        }
        #[cfg(windows)]
        ControlEndpoint::NamedPipe(name) => {
            windows_ipc::run_windows_server(name, handle, shutdown_rx).await
        }
    }
}

/// Sends one control request to a running worker over its local endpoint.
pub async fn send_control_request(
    endpoint: &ControlEndpoint,
    req: &ControlRequest,
) -> Result<ControlResponse, String> {
    match endpoint {
        #[cfg(unix)]
        ControlEndpoint::UnixSocket(path) => unix_ipc::send_unix_request(path, req).await,
        #[cfg(windows)]
        ControlEndpoint::NamedPipe(name) => windows_ipc::send_windows_request(name, req).await,
    }
}

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// Parses and dispatches an untrusted JSON `ControlRequest` against an isolated in-memory
    /// `ControlHandle` (no disk persistence, no socket), and exercises `ControlResponse` JSON
    /// parsing and `parse_pause_until` against a fixed reference UTC timestamp.
    pub fn fuzz_control_parsers(raw: &[u8]) {
        if let Ok(text) = std::str::from_utf8(raw) {
            let trimmed = text.trim();
            if let Ok(req) = serde_json::from_str::<ControlRequest>(trimmed) {
                let handle = ControlHandle::new(
                    Uuid::nil(),
                    "fuzz-worker",
                    Arc::new(AtomicUsize::new(0)),
                    WorkerLimitsConfig::default(),
                    None,
                    None,
                );
                let resp = handle.handle_request(req);
                if let Ok(encoded) = serde_json::to_string(&resp) {
                    let _ = serde_json::from_str::<ControlResponse>(&encoded);
                }
            }
            let _ = serde_json::from_str::<ControlResponse>(trimmed);
            let fixed_now =
                DateTime::<Utc>::from_timestamp(1_765_600_000, 0).unwrap_or_else(Utc::now);
            let _ = parse_pause_until(trimmed, fixed_now);
        }
    }

    /// Exercises `process_control_stream` over an in-memory `tokio::io::duplex` stream without
    /// waiting on network timeouts (the writer half is closed immediately after sending `raw`).
    pub async fn fuzz_control_stream(raw: &[u8]) {
        let cap = (MAX_CONTROL_LINE_BYTES + 512).max(raw.len().saturating_add(64));
        let (mut client, server) = tokio::io::duplex(cap.min(MAX_CONTROL_LINE_BYTES * 2));
        let handle = ControlHandle::new(
            Uuid::nil(),
            "fuzz-worker",
            Arc::new(AtomicUsize::new(0)),
            WorkerLimitsConfig::default(),
            None,
            None,
        );
        let bounded = &raw[..raw.len().min(MAX_CONTROL_LINE_BYTES + 128)];
        let write_fut = async move {
            let _ = client.write_all(bounded).await;
            let _ = client.shutdown().await;
            let mut reply = Vec::new();
            let _ = tokio::io::AsyncReadExt::take(client, (MAX_CONTROL_LINE_BYTES + 1024) as u64)
                .read_to_end(&mut reply)
                .await;
        };
        let _ = tokio::join!(process_control_stream(server, handle), write_fut);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hours_window_accepts_the_design_format_and_rejects_garbage() {
        for ok in [
            "18:00-08:00",
            "mon-fri 18:00-08:00; sat-sun 00:00-24:00",
            "mon-fri 18:00-08:00;sat-sun 00:00-24:00",
            "sat 09:00-17:30",
            "Mon 00:00-24:00",
        ] {
            assert!(validate_hours_window(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ";",
            "18:00",
            "mon-fri",
            "funday 18:00-08:00",
            "mon-fri 25:00-08:00",
            "mon-fri 18:00-24:01",
            "mon-xyz 18:00-08:00",
            "18:00-08:00 mon",
            // NET-9b's parser (limits.rs, test t1_hours_schedule_parses_...) pins a trailing
            // semicolon as an error; `limits set hours` now agrees with it.
            "mon-fri 18:00-08:00;sat-sun 00:00-24:00;",
        ] {
            assert!(validate_hours_window(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn discovery_selects_zero_one_or_many_workers() {
        let socks = ["a.control.sock", "notes.txt", ".control.sock"];
        let names = worker_names_from_socket_files(socks);
        assert_eq!(names, vec!["a".to_string()]);
        // The unnamed default endpoint alone: use the default endpoint (no name).
        let only_unnamed = worker_names_from_socket_files(["control.sock", "notes.txt"]);
        assert_eq!(select_discovered_worker_name(&only_unnamed), Ok(None));
        // Unnamed next to a named worker is ambiguous and both are listed.
        let mixed = worker_names_from_socket_files(["control.sock", "a.control.sock"]);
        let err = select_discovered_worker_name(&mixed).expect_err("ambiguous");
        assert!(err.contains("(unnamed), a"), "{err}");
        let mixed_pipes = worker_names_from_pipe_names(
            ["oxideswarm-bob-default", "oxideswarm-bob-w1"],
            "oxideswarm-bob-",
        );
        assert!(select_discovered_worker_name(&mixed_pipes).is_err());
        assert_eq!(select_discovered_worker_name(&[]), Ok(None));
        assert_eq!(
            select_discovered_worker_name(&names),
            Ok(Some("a".to_string()))
        );
        let two = worker_names_from_socket_files(["b.control.sock", "a.control.sock"]);
        let err = select_discovered_worker_name(&two).expect_err("ambiguous");
        assert!(err.contains("a, b"), "{err}");
        assert!(err.contains("--name"), "{err}");
        let pipes = worker_names_from_pipe_names(
            ["oxideswarm-bob-w1", "oxideswarm-eve-w2", "other"],
            "oxideswarm-bob-",
        );
        assert_eq!(pipes, vec!["w1".to_string()]);
    }

    use super::*;

    fn test_handle(
        limits: WorkerLimitsConfig,
        hook: Option<LimitPersistHook>,
    ) -> Arc<ControlHandle> {
        ControlHandle::new(
            Uuid::new_v4(),
            "test-worker",
            Arc::new(AtomicUsize::new(0)),
            limits,
            None,
            hook,
        )
    }

    #[test]
    fn control_handle_pause_resume_and_gpu_only_gate() {
        let initial = WorkerLimitsConfig {
            no_gpu_tasks: true,
            ..Default::default()
        };
        let handle = test_handle(initial, None);
        let mut rx = handle.subscribe();

        assert_eq!(handle.check_assignment(false), AssignmentDecision::Allow);
        assert_eq!(
            handle.check_assignment(true),
            AssignmentDecision::RejectNoGpuTasks
        );

        let snap = handle.pause(None, Some("gaming".into())).unwrap();
        assert_eq!(snap.state, WorkerControlState::Paused);
        assert_eq!(snap.reason.as_deref(), Some("gaming"));
        assert_eq!(
            handle.check_assignment(false),
            AssignmentDecision::RejectPaused("gaming".into())
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::PauseHandBack {
                reason: "gaming".into()
            }
        );

        let resumed = handle.resume();
        assert_eq!(resumed.state, WorkerControlState::Running);
        assert_eq!(rx.try_recv().unwrap(), ControlEvent::ResumeReconnect);
        assert_eq!(handle.check_assignment(false), AssignmentDecision::Allow);
        assert_eq!(
            handle.check_assignment(true),
            AssignmentDecision::RejectNoGpuTasks
        );
    }

    #[test]
    fn limits_set_validates_and_rolls_back_on_persist_error() {
        let hook = LimitPersistHook(Arc::new(|_| Err("disk full".to_string())));
        let handle = test_handle(WorkerLimitsConfig::default(), Some(hook));
        let err = handle.set_limit("no_gpu_tasks", "true").unwrap_err();
        assert!(err.contains("disk full"));
        assert!(
            !handle.no_gpu_tasks(),
            "state must roll back on persist error"
        );

        let ok_handle = test_handle(WorkerLimitsConfig::default(), None);
        assert!(ok_handle.set_limit("local-max-cpu-pct", "150").is_err());
        ok_handle.set_limit("local-max-cpu-pct", "50").unwrap();
        assert_eq!(ok_handle.snapshot().limits.local_max_cpu_pct, Some(50));
        ok_handle.set_limit("no_gpu_tasks", "true").unwrap();
        assert!(ok_handle.no_gpu_tasks());
        ok_handle.set_limit("hours", "18:00-08:00").unwrap();
        assert_eq!(
            ok_handle.snapshot().limits.hours.as_deref(),
            Some("18:00-08:00")
        );
    }

    #[test]
    fn parse_pause_until_handles_relative_and_past() {
        let now = Utc::now();
        let ms = parse_pause_until("2h", now).unwrap();
        let diff_ms = ms as i64 - now.timestamp_millis();
        assert!(
            (7_199_000..=7_201_000).contains(&diff_ms),
            "unexpected diff: {diff_ms}"
        );
        assert!(parse_pause_until("0m", now).is_err());
        assert!(parse_pause_until("2020-01-01T00:00:00Z", now).is_err());
        assert!(parse_pause_until("not-a-time", now).is_err());
    }

    #[test]
    fn parse_pause_until_rejects_overflowing_relative_durations_without_panicking() {
        let now = Utc::now();
        for spec in [
            "9223372036854775808s",
            "10000000000000000s",
            "10000000000000s",
        ] {
            let err = parse_pause_until(spec, now)
                .expect_err(&format!("expected out-of-range error for {spec}"));
            assert!(err.contains("out of range"), "spec={spec} err={err}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_control_socket_round_trip_and_security_checks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sock_dir = dir.path().join("priv");
        let sock = unix_socket_path_for_dir(&sock_dir, Some("worker"));
        let actual_sock_dir = sock.parent().unwrap().to_path_buf();
        let handle = test_handle(WorkerLimitsConfig::default(), None);

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_handle = Arc::clone(&handle);
        let server_sock = sock.clone();
        let srv = tokio::spawn(async move {
            serve_control_endpoint(
                ControlEndpoint::UnixSocket(server_sock),
                server_handle,
                shutdown_rx,
            )
            .await
        });

        // Wait briefly for listener creation (bounded synchronization, not timing assertion).
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sock.exists(), "socket must exist");
        let dir_mode = std::fs::metadata(&actual_sock_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        let ep = ControlEndpoint::UnixSocket(sock.clone());
        let resp = send_control_request(&ep, &ControlRequest::Status)
            .await
            .unwrap();
        match resp {
            ControlResponse::Status { snapshot } => {
                assert_eq!(snapshot.state, WorkerControlState::Running);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        let resp = send_control_request(
            &ep,
            &ControlRequest::Pause {
                until_epoch_ms: None,
                reason: Some("call".into()),
            },
        )
        .await
        .unwrap();
        match resp {
            ControlResponse::Ok { snapshot, .. } => {
                assert_eq!(snapshot.state, WorkerControlState::Paused);
                assert_eq!(snapshot.reason.as_deref(), Some("call"));
            }
            other => panic!("unexpected response: {other:?}"),
        }

        let resp = send_control_request(
            &ep,
            &ControlRequest::LimitsSet {
                key: "no-gpu-tasks".into(),
                value: "true".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(resp, ControlResponse::Ok { .. }));
        assert!(handle.no_gpu_tasks());

        let resp = send_control_request(&ep, &ControlRequest::Resume)
            .await
            .unwrap();
        match resp {
            ControlResponse::Ok { snapshot, .. } => {
                assert_eq!(snapshot.state, WorkerControlState::Running);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        // Symlink refusal check.
        let link = actual_sock_dir.join("evil.link.sock");
        std::os::unix::fs::symlink(&sock, &link).unwrap();
        let err = send_control_request(
            &ControlEndpoint::UnixSocket(link.clone()),
            &ControlRequest::Status,
        )
        .await
        .unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
        let _ = std::fs::remove_file(&link);

        let _ = shutdown_tx.send(true);
        srv.await.unwrap().unwrap();
        assert!(!sock.exists(), "socket must be removed cleanly on shutdown");
    }

    #[test]
    fn resume_while_held_skips_reconnect_and_limits_set_emits_updated() {
        let handle = ControlHandle::new(
            Uuid::new_v4(),
            "held-box",
            Arc::new(AtomicUsize::new(0)),
            WorkerLimitsConfig::default(),
            None,
            None,
        );
        let mut rx = handle.subscribe();
        handle.set_held_with_detail(
            true,
            Some("on battery".into()),
            Some("running on battery power".into()),
            false,
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::HoldAnnounce {
                reason: "on battery".into()
            }
        );
        handle.mark_session_pause_rejection();
        let paused = handle.pause(None, Some("break".into())).unwrap();
        assert_eq!(paused.state, WorkerControlState::Paused);
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::PauseHandBack {
                reason: "break".into()
            }
        );

        // Manual resume while held keeps Held state and must not emit ResumeReconnect.
        let resumed = handle.resume();
        assert_eq!(resumed.state, WorkerControlState::Held);
        assert_eq!(resumed.reason.as_deref(), Some("on battery"));
        assert_eq!(resumed.detail.as_deref(), Some("running on battery power"));
        assert!(rx.try_recv().is_err());

        // `limits set` emits LimitsUpdated and supports D1 weekday schedule syntax.
        handle
            .set_limit("hours", "mon-fri 22:00-07:00; sat-sun 00:00-24:00")
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), ControlEvent::LimitsUpdated);
        assert_eq!(
            handle.limits().hours.as_deref(),
            Some("mon-fri 22:00-07:00; sat-sun 00:00-24:00")
        );
        assert!(handle.set_limit("hours", "10:00-10:00").is_err());
    }

    #[test]
    fn session_pause_rejection_clears_on_completed_result_and_respects_gpu_separation() {
        let handle = ControlHandle::new(
            Uuid::new_v4(),
            "race-box",
            Arc::new(AtomicUsize::new(0)),
            WorkerLimitsConfig::default(),
            None,
            None,
        );

        // 1. Full pause rejection + completed CPU result CAS clears it cleanly.
        handle.mark_session_pause_rejection();
        let snap = handle.pause_rejection_snapshot();
        handle.clear_session_pause_rejection_on_completed_result(snap, false);
        assert!(!handle.take_session_reconnect_needed());

        // 2. Stale snapshot CAS must NOT clear a newer pause rejection.
        handle.mark_session_pause_rejection();
        let stale = handle.pause_rejection_snapshot();
        handle.mark_session_pause_rejection();
        handle.clear_session_pause_rejection_on_completed_result(stale, false);
        assert!(handle.take_session_reconnect_needed());
        assert!(!handle.take_session_reconnect_needed());

        // 3. GPU-only rejection stays separate from CPU completions and gates reconnect on !no_gpu_tasks.
        handle.set_limit("no_gpu_tasks", "true").unwrap();
        handle.mark_session_gpu_pause_rejection();
        let gpu_snap = handle.pause_rejection_snapshot();
        handle.clear_session_pause_rejection_on_completed_result(gpu_snap, false);
        assert!(!handle.take_session_reconnect_needed()); // still no_gpu_tasks=true
        handle.set_limit("no_gpu_tasks", "false").unwrap();
        assert!(handle.take_session_reconnect_needed()); // reconnect clears gpu gen

        // Re-mark GPU rejection and clear via GPU result.
        handle.mark_session_gpu_pause_rejection();
        let gpu_snap2 = handle.pause_rejection_snapshot();
        handle.clear_session_pause_rejection_on_completed_result(gpu_snap2, true);
        assert!(!handle.take_session_reconnect_needed());
    }

    #[test]
    fn limits_set_and_get_hold_ends_tasks_round_trip() {
        let handle = test_handle(WorkerLimitsConfig::default(), None);

        match handle.handle_request(ControlRequest::LimitsGet) {
            ControlResponse::Limits { limits, .. } => assert!(!limits.hold_ends_tasks),
            other => panic!("expected LimitsGet response, got {other:?}"),
        }

        let set_true = handle.handle_request(ControlRequest::LimitsSet {
            key: "hold_ends_tasks".into(),
            value: "true".into(),
        });
        assert!(
            matches!(set_true, ControlResponse::Ok { .. }),
            "expected Ok setting hold_ends_tasks=true, got {set_true:?}"
        );
        match handle.handle_request(ControlRequest::LimitsGet) {
            ControlResponse::Limits { limits, .. } => assert!(limits.hold_ends_tasks),
            other => panic!("expected LimitsGet after setting true, got {other:?}"),
        }

        let set_false = handle.handle_request(ControlRequest::LimitsSet {
            key: "hold-ends-tasks".into(),
            value: "false".into(),
        });
        assert!(
            matches!(set_false, ControlResponse::Ok { .. }),
            "expected Ok setting hold-ends-tasks=false, got {set_false:?}"
        );
        match handle.handle_request(ControlRequest::LimitsGet) {
            ControlResponse::Limits { limits, .. } => assert!(!limits.hold_ends_tasks),
            other => panic!("expected LimitsGet after setting false, got {other:?}"),
        }
    }

    #[test]
    fn limits_set_and_get_keep_awake_defaults_true_and_round_trips() {
        let handle = test_handle(WorkerLimitsConfig::default(), None);

        match handle.handle_request(ControlRequest::LimitsGet) {
            ControlResponse::Limits { limits, .. } => assert!(limits.keep_awake),
            other => panic!("expected LimitsGet response, got {other:?}"),
        }

        let set_false = handle.handle_request(ControlRequest::LimitsSet {
            key: "keep-awake".into(),
            value: "false".into(),
        });
        assert!(
            matches!(set_false, ControlResponse::Ok { ref snapshot, .. } if !snapshot.limits.keep_awake),
            "expected Ok setting keep-awake=false, got {set_false:?}"
        );
        match handle.handle_request(ControlRequest::LimitsGet) {
            ControlResponse::Limits { limits, .. } => assert!(!limits.keep_awake),
            other => panic!("expected LimitsGet after setting false, got {other:?}"),
        }

        let set_true = handle.handle_request(ControlRequest::LimitsSet {
            key: "keep_awake".into(),
            value: "true".into(),
        });
        assert!(
            matches!(set_true, ControlResponse::Ok { ref snapshot, .. } if snapshot.limits.keep_awake),
            "expected Ok setting keep_awake=true, got {set_true:?}"
        );
        match handle.handle_request(ControlRequest::LimitsGet) {
            ControlResponse::Limits { limits, .. } => assert!(limits.keep_awake),
            other => panic!("expected LimitsGet after setting true, got {other:?}"),
        }

        // Older persisted JSON missing `keep_awake` defaults to true (Q115).
        let legacy: WorkerLimitsConfig = serde_json::from_str("{}").unwrap();
        assert!(legacy.keep_awake);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_control_checks_reject_broad_custom_dir_wrong_uid_and_slow_clients() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let broad = dir.path().join("broad-home");
        std::fs::create_dir(&broad).unwrap();
        std::fs::set_permissions(&broad, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = unix_ipc::ensure_private_socket_dir(
            &broad,
            unix_ipc::current_process_uid().await.unwrap(),
        )
        .unwrap_err();
        assert!(err.contains("refusing to chmod"), "unexpected error: {err}");
        let mode_after = std::fs::metadata(&broad).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode_after, 0o755,
            "broad custom directory must not be chmodded"
        );

        // Cross-user rejection checks (helper + real root-owned /tmp dir when non-root).
        let uid = unix_ipc::current_process_uid().await.unwrap();
        let err_uid = unix_ipc::verify_peer_uid(uid, uid.saturating_add(1)).unwrap_err();
        assert!(err_uid.contains("does not match expected uid"));
        if uid != 0 && std::path::Path::new("/tmp").exists() {
            let err_root = unix_ipc::ensure_private_socket_dir(Path::new("/tmp"), uid).unwrap_err();
            assert!(
                err_root.contains("owned by uid") || err_root.contains("symlink"),
                "unexpected /tmp ownership error: {err_root}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_unix_socket_path_honours_xdg_then_oxideswarm_home_then_home() {
        use std::ffi::OsStr;

        assert_eq!(
            default_unix_socket_path_with(
                Some("box1"),
                Some(OsStr::new("/run/user/1000")),
                Some(OsStr::new("/custom/ox")),
                Some(OsStr::new("/home/alice")),
            ),
            Some(PathBuf::from("/run/user/1000/oxideswarm/box1.control.sock"))
        );
        assert_eq!(
            default_unix_socket_path_with(
                Some("box1"),
                Some(OsStr::new("")),
                Some(OsStr::new("/custom/ox")),
                Some(OsStr::new("/home/alice")),
            ),
            Some(PathBuf::from("/custom/ox/box1.control.sock"))
        );
        assert_eq!(
            default_unix_socket_path_with(
                None,
                Some(OsStr::new("")),
                None,
                Some(OsStr::new("/home/alice")),
            ),
            Some(PathBuf::from("/home/alice/.oxideswarm/control.sock"))
        );
        assert_eq!(default_unix_socket_path_with(None, None, None, None), None);
    }

    #[test]
    fn control_status_snapshot_tray1_fields_and_legacy_compat() {
        let wid = Uuid::new_v4();
        // Legacy worker JSON without TRAY-1 optional fields must still deserialize cleanly.
        let legacy_json = serde_json::json!({
            "worker_id": wid,
            "worker_name": "legacy-box",
            "state": "running",
            "reason": null,
            "paused_until_epoch_ms": null,
            "no_gpu_tasks": false,
            "active_tasks": 0,
            "limits": WorkerLimitsConfig::default(),
            "config_path": null
        });
        let legacy: ControlStatusSnapshot =
            serde_json::from_value(legacy_json).expect("legacy ControlStatusSnapshot");
        assert_eq!(legacy.worker_name, "legacy-box");
        assert_eq!(legacy.connected, None);
        assert_eq!(legacy.link_kind, None);
        assert_eq!(legacy.last_error, None);
        assert_eq!(legacy.master_addr, None);
        assert_eq!(legacy.dashboard_url, None);
        assert_eq!(legacy.tasks_started, 0);

        let handle = test_handle(WorkerLimitsConfig::default(), None);
        let snap0 = handle.snapshot();
        assert_eq!(snap0.connected, Some(false));
        assert_eq!(snap0.link_kind, None);
        assert_eq!(snap0.tasks_started, 0);

        for (kind, expected_str) in [
            (ControlLinkKind::Direct, "direct"),
            (ControlLinkKind::Relay, "relay"),
            (ControlLinkKind::Tcp, "tcp"),
        ] {
            handle.set_connected(
                kind,
                Some("127.0.0.1:8088".into()),
                Some("http://127.0.0.1:8080".into()),
            );
            let val = serde_json::to_value(handle.handle_request(ControlRequest::Status))
                .expect("serialize status");
            assert_eq!(val["snapshot"]["connected"], true);
            assert_eq!(val["snapshot"]["link_kind"], expected_str);
            assert_eq!(val["snapshot"]["master_addr"], "127.0.0.1:8088");
            assert_eq!(val["snapshot"]["dashboard_url"], "http://127.0.0.1:8080");
            assert!(val["snapshot"].get("last_error").is_none());
        }

        assert_eq!(handle.record_task_started(), 1);
        assert_eq!(handle.record_task_started(), 2);
        handle.set_disconnected(Some("connection\nreset\tby\x07peer".into()));
        let after_disc = handle.snapshot();
        assert_eq!(after_disc.connected, Some(false));
        assert_eq!(after_disc.link_kind, None);
        assert_eq!(
            after_disc.last_error.as_deref(),
            Some("connection reset by peer")
        );
        assert_eq!(after_disc.tasks_started, 2);

        // Next connect clears last_error.
        handle.set_connected(ControlLinkKind::Direct, Some("iroh://peer".into()), None);
        let reconnected = handle.snapshot();
        assert_eq!(reconnected.connected, Some(true));
        assert_eq!(reconnected.link_kind, Some(ControlLinkKind::Direct));
        assert_eq!(reconnected.last_error, None);
        assert_eq!(reconnected.tasks_started, 2);
    }

    #[cfg(windows)]
    #[tokio::test]
    // LV-4: cfg(windows) named-pipe test invokes `GetCurrentProcess` for SID self-verification.
    #[allow(unsafe_code)]
    async fn windows_named_pipe_round_trip_owner_check_and_early_disconnect_recovery() {
        use tokio::net::windows::named_pipe::ClientOptions;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        // Caller SID matches itself; an altered SID (flipped authority byte) is refused.
        // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle.
        let my_sid = windows_ipc::process_user_sid(unsafe { GetCurrentProcess() }).unwrap();
        windows_ipc::verify_sids_equal(&my_sid, &my_sid).unwrap();
        let mut fake_sid = my_sid.clone();
        if let Some(last) = fake_sid.last_mut() {
            *last ^= 0xFF;
        }
        assert!(windows_ipc::verify_sids_equal(&my_sid, &fake_sid).is_err());

        let pipe_name = format!(r"\\.\pipe\oxideswarm-test-{}", Uuid::new_v4());
        let handle = test_handle(WorkerLimitsConfig::default(), None);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let srv_handle = Arc::clone(&handle);
        let srv_pipe = pipe_name.clone();
        let srv = tokio::spawn(async move {
            serve_control_endpoint(
                ControlEndpoint::NamedPipe(srv_pipe),
                srv_handle,
                shutdown_rx,
            )
            .await
        });

        let ep = ControlEndpoint::NamedPipe(pipe_name.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let status_resp = loop {
            match send_control_request(&ep, &ControlRequest::Status).await {
                Ok(r) => break r,
                Err(_) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("pipe server did not become ready: {e}"),
            }
        };
        assert!(matches!(status_resp, ControlResponse::Status { .. }));

        // Second `first_pipe_instance` on the same pipe name must fail visibly.
        assert!(windows_ipc::create_private_pipe_server(&pipe_name, true).is_err());

        // A client opening and closing BEFORE `connect().await` triggers Win32 `ERROR_NO_DATA` (232),
        // which `mio`/`tokio` maps to `Ok(())`; verify `connect().await` + `process_control_stream`
        // exits cleanly without hanging or panicking and `next_pipe_server` creates a healthy replacement.
        {
            let recycle_pipe = format!(r"\\.\pipe\oxideswarm-recycle-{}", Uuid::new_v4());
            let srv_inst = windows_ipc::create_private_pipe_server(&recycle_pipe, true).unwrap();
            let c = ClientOptions::new().open(&recycle_pipe).unwrap();
            drop(c);
            match srv_inst.connect().await {
                Ok(()) => {
                    process_control_stream(srv_inst, Arc::clone(&handle)).await;
                }
                Err(_) => {
                    let _ = srv_inst.disconnect();
                }
            }
            let (_, mut rx_recycle) = watch::channel(false);
            let recycled = windows_ipc::next_pipe_server(&recycle_pipe, &mut rx_recycle)
                .await
                .unwrap()
                .expect("recycled pipe instance created");
            drop(recycled);
        }
        for _ in 0..3 {
            let open_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let early = loop {
                match ClientOptions::new().open(&pipe_name) {
                    Ok(c) => break c,
                    Err(e)
                        if e.raw_os_error() == Some(windows_ipc::WIN_ERROR_PIPE_BUSY)
                            && tokio::time::Instant::now() < open_deadline =>
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(e) => panic!("open early: {e}"),
                }
            };
            drop(early);
        }
        let resp = send_control_request(
            &ep,
            &ControlRequest::Pause {
                until_epoch_ms: None,
                reason: Some("win-test".into()),
            },
        )
        .await
        .expect("pipe server must stay healthy after early client disconnects");
        assert!(matches!(resp, ControlResponse::Ok { .. }));
        let resp = send_control_request(&ep, &ControlRequest::Resume)
            .await
            .unwrap();
        assert!(matches!(resp, ControlResponse::Ok { .. }));

        let _ = shutdown_tx.send(true);
        srv.await.unwrap().unwrap();
    }

    #[test]
    fn set_held_hands_back_when_hold_hand_back_running_flips_false_to_true() {
        let handle = test_handle(WorkerLimitsConfig::default(), None);
        let mut rx = handle.subscribe();

        // 1. CPU hold starts (`hand_back_running = false`) -> emits `HoldAnnounce`, not `PauseHandBack`.
        handle.set_held_with_detail(
            true,
            Some("host cpu above limit".into()),
            Some("cpu high".into()),
            false,
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::HoldAnnounce {
                reason: "host cpu above limit".into()
            }
        );
        assert_eq!(
            handle.active_pause_or_hold_reason().as_deref(),
            Some("host cpu above limit")
        );

        // 2. While still held, reason transitions to battery with `--hold-ends-tasks` (`true`) ->
        //    MUST emit `ControlEvent::PauseHandBack`.
        handle.set_held_with_detail(
            true,
            Some("on battery".into()),
            Some("running on battery".into()),
            true,
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::PauseHandBack {
                reason: "on battery".into()
            }
        );

        // 3. Repeated tick with `hand_back_running = true` must NOT re-emit PauseHandBack.
        handle.set_held_with_detail(
            true,
            Some("on battery".into()),
            Some("running on battery".into()),
            true,
        );
        assert!(rx.try_recv().is_err());

        // 4. Clearing hold emits ResumeReconnect, then holding with `hand_back_running = false`
        //    emits `HoldAnnounce` and flipping `limits set hold_ends_tasks true` emits PauseHandBack.
        handle.set_held_with_detail(false, None, None, false);
        assert_eq!(rx.try_recv().unwrap(), ControlEvent::ResumeReconnect);
        assert!(handle.active_pause_or_hold_reason().is_none());

        handle.set_held_with_detail(true, Some("on battery".into()), None, false);
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::HoldAnnounce {
                reason: "on battery".into()
            }
        );
        handle.set_held_with_detail(true, Some("on battery".into()), None, true);
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::PauseHandBack {
                reason: "on battery".into()
            }
        );
    }

    #[test]
    fn hours_validation_agrees_with_the_limits_parser() {
        for text in [
            "mon-fri 18:00-08:00; sat-sun 00:00-24:00",
            "mon-fri 18:00-08:00;sat-sun 00:00-24:00;",
            "22:00-06:00",
            "fri-mon 09:00-17:00",
            "funday 10:00-12:00",
            "25:00-26:00",
            "",
        ] {
            assert_eq!(
                validate_hours_window(text).is_ok(),
                crate::limits::HoursSchedule::parse(text).is_ok(),
                "control and limits disagree on {text:?}"
            );
        }
        let d1 = "mon-fri 18:00-08:00; sat-sun 00:00-24:00";
        assert!(validate_hours_window(d1).is_ok());
        assert!(crate::limits::HoursSchedule::parse(d1).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_control_socket_falls_back_when_preferred_dir_exceeds_sun_len() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let mut long_dir = tmp
            .path()
            .join("ox-long-ctrl-0123456789abcdef0123456789abcdef");
        while long_dir.as_os_str().as_bytes().len() < 86 {
            long_dir = long_dir.join("0123456789abcdef");
        }
        std::fs::create_dir_all(&long_dir).unwrap();

        let uid = crate::sandbox::current_euid();
        let fallback_root = unix_fallback_root_for_uid(uid);
        let resolved = default_unix_socket_path_with(
            Some("worker-long-dir"),
            None,
            Some(long_dir.as_os_str()),
            None,
        )
        .expect("resolved path");
        assert!(
            resolved.starts_with(&fallback_root),
            "expected fallback under {}, got {}",
            fallback_root.display(),
            resolved.display()
        );
        assert!(
            unix_path_byte_len(&resolved) <= MAX_UNIX_SOCKET_PATH_BYTES,
            "fallback path {} exceeded limit",
            resolved.display()
        );

        let handle = test_handle(WorkerLimitsConfig::default(), None);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let srv_sock = resolved.clone();
        let srv_handle = Arc::clone(&handle);
        let srv = tokio::spawn(async move {
            serve_control_endpoint(
                ControlEndpoint::UnixSocket(srv_sock),
                srv_handle,
                shutdown_rx,
            )
            .await
        });

        for _ in 0..50 {
            if resolved.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(resolved.exists(), "fallback socket must exist");
        let parent_dir = resolved.parent().unwrap();
        assert_eq!(
            std::fs::metadata(&fallback_root)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(parent_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&resolved).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let ep = ControlEndpoint::UnixSocket(resolved.clone());
        assert!(matches!(
            send_control_request(&ep, &ControlRequest::Status)
                .await
                .unwrap(),
            ControlResponse::Status { .. }
        ));
        assert!(matches!(
            send_control_request(
                &ep,
                &ControlRequest::Pause {
                    until_epoch_ms: None,
                    reason: Some("sun-len".into()),
                }
            )
            .await
            .unwrap(),
            ControlResponse::Ok { .. }
        ));
        assert!(matches!(
            send_control_request(&ep, &ControlRequest::Resume)
                .await
                .unwrap(),
            ControlResponse::Ok { .. }
        ));
        assert_eq!(
            discover_control_worker_name_in_dir(&long_dir, uid).unwrap(),
            Some("worker-long-dir".to_string())
        );

        let _ = shutdown_tx.send(true);
        srv.await.unwrap().unwrap();
        assert!(!resolved.exists(), "fallback socket must clean up");
        assert!(
            !parent_dir.exists(),
            "empty fallback hash dir must clean up"
        );

        // An 85-char worker name exceeds SUN_LEN even in the per-dir fallback and hashes under /tmp/oxs-<uid>/.
        let long_name = "w".repeat(85);
        let hashed = unix_socket_path_for_dir_with_uid(&long_dir, Some(&long_name), uid);
        assert_eq!(hashed.parent(), Some(fallback_root.as_path()));
        assert!(
            unix_path_byte_len(&hashed) <= 57,
            "hashed socket {} unexpectedly long ({} bytes)",
            hashed.display(),
            unix_path_byte_len(&hashed)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_control_socket_explicit_overlong_path_reports_limit_clearly() {
        let overlong = PathBuf::from(format!("/tmp/{}.sock", "a".repeat(110)));
        assert_eq!(unix_path_byte_len(&overlong), 120);
        let limit_str = MAX_UNIX_SOCKET_PATH_BYTES.to_string();

        let (_, shutdown_rx) = watch::channel(false);
        let srv_err = serve_control_endpoint(
            ControlEndpoint::UnixSocket(overlong.clone()),
            test_handle(WorkerLimitsConfig::default(), None),
            shutdown_rx,
        )
        .await
        .unwrap_err();
        assert!(
            srv_err.contains("120")
                && srv_err.contains(&limit_str)
                && srv_err.contains("SUN_LEN")
                && !srv_err.contains("os error 63"),
            "unexpected server limit error: {srv_err}"
        );

        let cli_err = send_control_request(
            &ControlEndpoint::UnixSocket(overlong),
            &ControlRequest::Status,
        )
        .await
        .unwrap_err();
        assert!(
            cli_err.contains("120")
                && cli_err.contains(&limit_str)
                && cli_err.contains("SUN_LEN")
                && !cli_err.contains("os error 63"),
            "unexpected client limit error: {cli_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_fallback_dir_enforces_sandbox_owner_and_mode_checks() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let uid = crate::sandbox::current_euid();

        // (a) World-writable parent without sticky bit (0o777) -> refused (`sticky bit`).
        let open_parent = tmp.path().join("open-parent");
        std::fs::create_dir(&open_parent).unwrap();
        std::fs::set_permissions(&open_parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err_parent =
            unix_ipc::ensure_private_fallback_dir(&open_parent.join("oxs"), uid).unwrap_err();
        assert!(
            err_parent.contains("sticky bit"),
            "unexpected: {err_parent}"
        );

        // (b) Symlink at target -> refused (`symbolic link`).
        let priv_parent = tmp.path().join("priv-parent");
        std::fs::create_dir(&priv_parent).unwrap();
        std::fs::set_permissions(&priv_parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let link_target = priv_parent.join("symlink-oxs");
        std::os::unix::fs::symlink(&real_dir, &link_target).unwrap();
        let err_link = unix_ipc::ensure_private_fallback_dir(&link_target, uid).unwrap_err();
        assert!(err_link.contains("symbolic link"), "unexpected: {err_link}");

        // (c) Regular file at target -> refused (`not a directory`).
        let file_target = priv_parent.join("file-oxs");
        std::fs::write(&file_target, b"x").unwrap();
        let err_file = unix_ipc::ensure_private_fallback_dir(&file_target, uid).unwrap_err();
        assert!(
            err_file.contains("not a directory"),
            "unexpected: {err_file}"
        );

        // (d) Pre-existing 0o755 dir at target -> refused (`700`) without chmodding it.
        let broad_target = priv_parent.join("broad-oxs");
        std::fs::create_dir(&broad_target).unwrap();
        std::fs::set_permissions(&broad_target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err_mode = unix_ipc::ensure_private_fallback_dir(&broad_target, uid).unwrap_err();
        assert!(err_mode.contains("700"), "unexpected: {err_mode}");
        assert_eq!(
            std::fs::symlink_metadata(&broad_target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "existing broad directory must never be chmodded"
        );

        // (e) Missing dir under a private (0o700) parent -> created with mode 0o700 and succeeds.
        let clean_target = priv_parent.join("clean-oxs");
        unix_ipc::ensure_private_fallback_dir(&clean_target, uid).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&clean_target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn pause_with_u64_max_until_returns_error_and_sanitizes_control_chars_in_reason() {
        let handle = test_handle(WorkerLimitsConfig::default(), None);
        let err = handle
            .pause(Some(u64::MAX), Some("too far".into()))
            .expect_err("u64::MAX until_epoch_ms must return Err instead of panicking");
        assert!(
            err.contains("future") || err.contains("range"),
            "unexpected error: {err}"
        );

        let snap = handle
            .pause(None, Some("line1\nline2\x1b[31mred".into()))
            .expect("pause without until");
        let reason = snap.reason.as_deref().unwrap_or("");
        assert!(
            !reason.chars().any(char::is_control),
            "pause reason must not retain control chars: {reason:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_control_endpoint_validates_prefix_control_chars_and_length() {
        for bad in [
            "",
            "not-a-pipe",
            "ééééé",
            r"\\.\pipe\",
            "\\\\.\\pipe\\bad\0name",
            "\\\\.\\pipe\\bad\nname",
            &format!(r"\\.\pipe\{}", "a".repeat(300)),
        ] {
            assert!(
                ControlEndpoint::NamedPipe(bad.to_string())
                    .validate()
                    .is_err(),
                "invalid Windows pipe {bad:?} must be rejected"
            );
        }

        assert!(
            ControlEndpoint::NamedPipe(r"\\.\pipe\café".to_string())
                .validate()
                .is_ok(),
            "valid non-ASCII leaf after ASCII prefix must be accepted"
        );

        let long_worker = "w".repeat(300);
        let auto_pipe = default_windows_pipe_name(Some(&long_worker));
        assert!(
            auto_pipe.encode_utf16().count() <= 256,
            "default_windows_pipe_name must stay <= 256 UTF-16 code units: len={}",
            auto_pipe.encode_utf16().count()
        );
        assert!(ControlEndpoint::NamedPipe(auto_pipe).validate().is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_path_len_exact_boundary_and_private_dir_and_fallback_chain_checks() {
        use std::os::unix::fs::PermissionsExt;

        // Exact MAX_UNIX_SOCKET_PATH_BYTES must pass; +1 byte must fail (`>` vs `>=`).
        let prefix = "/tmp/";
        let exact = PathBuf::from(format!(
            "{prefix}{}",
            "a".repeat(MAX_UNIX_SOCKET_PATH_BYTES - prefix.len())
        ));
        assert_eq!(unix_path_byte_len(&exact), MAX_UNIX_SOCKET_PATH_BYTES);
        assert!(
            validate_unix_socket_path_len(&exact).is_ok(),
            "exact MAX_UNIX_SOCKET_PATH_BYTES must be accepted"
        );
        let too_long = PathBuf::from(format!("{}b", exact.display()));
        assert_eq!(
            unix_path_byte_len(&too_long),
            MAX_UNIX_SOCKET_PATH_BYTES + 1
        );
        assert!(validate_unix_socket_path_len(&too_long).is_err());

        let uid = unix_ipc::current_process_uid().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();

        // Existing custom 0700 directory must pass `ensure_private_socket_dir` (`& 0o777` and
        // `& 0o077` bitmask checks must not turn into `|` or `^`).
        let custom_dir = tmp.path().join("custom-0700");
        std::fs::create_dir(&custom_dir).unwrap();
        std::fs::set_permissions(&custom_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        unix_ipc::ensure_private_socket_dir(&custom_dir, uid)
            .expect("existing 0700 custom dir must be accepted");

        // Non-AlreadyExists create failure in `ensure_private_fallback_dir` (read-only 0500 parent)
        // must fail at create rather than falling through as AlreadyExists.
        if uid != 0 {
            let ro_parent = tmp.path().join("ro-parent");
            std::fs::create_dir(&ro_parent).unwrap();
            std::fs::set_permissions(&ro_parent, std::fs::Permissions::from_mode(0o500)).unwrap();
            let err =
                unix_ipc::ensure_private_fallback_dir(&ro_parent.join("child"), uid).unwrap_err();
            std::fs::set_permissions(&ro_parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                err.contains("failed to create control socket fallback directory"),
                "expected create failure error, got: {err}"
            );
        }

        // `verify_existing_private_fallback_chain` must accept the fallback root itself and
        // reject a missing child directory under it (`!=` must not become `==`, nor return Ok(())).
        let fallback_root = unix_fallback_root_for_uid(uid);
        unix_ipc::ensure_private_fallback_dir(&fallback_root, uid).unwrap();
        unix_ipc::verify_existing_private_fallback_chain(&fallback_root, uid)
            .expect("valid fallback_root must pass chain check");
        let missing_child = fallback_root.join(format!("ox-missing-{}", uuid::Uuid::new_v4()));
        let err_missing =
            unix_ipc::verify_existing_private_fallback_chain(&missing_child, uid).unwrap_err();
        assert!(
            err_missing.contains("cannot stat control socket fallback directory"),
            "expected missing fallback child error, got: {err_missing}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_server_file_vs_stale_socket_and_client_fallback_and_response_size_bounds() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let uid = unix_ipc::current_process_uid().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir_0700 = tmp.path().join("d700");
        std::fs::create_dir(&dir_0700).unwrap();
        std::fs::set_permissions(&dir_0700, std::fs::Permissions::from_mode(0o700)).unwrap();

        // 1. Existing regular file at socket path must be refused by `run_unix_server`.
        let reg_file = dir_0700.join("not-a-sock.sock");
        std::fs::write(&reg_file, b"plain-file").unwrap();
        let (_, rx1) = watch::channel(false);
        let err_reg = unix_ipc::run_unix_server(
            reg_file.clone(),
            test_handle(WorkerLimitsConfig::default(), None),
            rx1,
        )
        .await
        .unwrap_err();
        assert!(
            err_reg.contains("exists and is not a socket"),
            "expected non-socket refusal, got: {err_reg}"
        );

        // 2. Stale Unix socket must be unlinked and replaced cleanly (`!is_socket()` must not invert).
        let stale_sock = dir_0700.join("stale.sock");
        {
            let _bound = std::os::unix::net::UnixListener::bind(&stale_sock).unwrap();
        }
        assert!(stale_sock.exists());
        let (tx2, rx2) = watch::channel(false);
        let srv_path = stale_sock.clone();
        let srv = tokio::spawn(async move {
            unix_ipc::run_unix_server(
                srv_path,
                test_handle(WorkerLimitsConfig::default(), None),
                rx2,
            )
            .await
        });
        let mut status_ok = false;
        for _ in 0..50 {
            if let Ok(ControlResponse::Status { .. }) =
                unix_ipc::send_unix_request(&stale_sock, &ControlRequest::Status).await
            {
                status_ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            status_ok,
            "server must replace stale socket and serve Status"
        );
        let _ = tx2.send(true);
        srv.await.unwrap().unwrap();

        // 3. Client fallback chain check must fire for paths nested under `/tmp/oxs-<uid>/<child>/`,
        //    and must NOT treat a custom 0755 directory as a fallback dir (`||` and `==` checks).
        let fallback_root = unix_fallback_root_for_uid(uid);
        unix_ipc::ensure_private_fallback_dir(&fallback_root, uid).unwrap();
        let missing_fb_sock = fallback_root
            .join(format!("ox-missing-{}", uuid::Uuid::new_v4()))
            .join("ctl.sock");
        let err_fb = unix_ipc::send_unix_request(&missing_fb_sock, &ControlRequest::Status)
            .await
            .unwrap_err();
        assert!(
            err_fb.contains("cannot stat control socket fallback directory"),
            "expected fallback chain error, got: {err_fb}"
        );

        // 4. Mock server in a 0755 dir tests both non-fallback dir acceptance AND exact
        //    MAX_CONTROL_LINE_BYTES vs MAX_CONTROL_LINE_BYTES + 1 response cap enforcement.
        let dir_0755 = tmp.path().join("d755");
        std::fs::create_dir(&dir_0755).unwrap();
        std::fs::set_permissions(&dir_0755, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mock_sock = dir_0755.join("mock.sock");
        let listener = UnixListener::bind(&mock_sock).unwrap();

        let base_len = serde_json::to_string(&ControlResponse::Error {
            message: String::new(),
        })
        .unwrap()
        .len()
            + 1;
        let exact_line = format!(
            "{}\n",
            serde_json::to_string(&ControlResponse::Error {
                message: "x".repeat(MAX_CONTROL_LINE_BYTES - base_len),
            })
            .unwrap()
        );
        assert_eq!(exact_line.len(), MAX_CONTROL_LINE_BYTES);
        let oversize_line = format!("{}\n", "a".repeat(MAX_CONTROL_LINE_BYTES + 1));

        let exact_clone = exact_line.clone();
        let mock_srv = tokio::spawn(async move {
            for response_bytes in [exact_clone.into_bytes(), oversize_line.into_bytes()] {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                let mut br = BufReader::new(r);
                let mut req_line = String::new();
                let _ = br.read_line(&mut req_line).await.unwrap();
                w.write_all(&response_bytes).await.unwrap();
                w.flush().await.unwrap();
            }
        });

        let ok_resp = unix_ipc::send_unix_request(&mock_sock, &ControlRequest::Status)
            .await
            .expect("exact MAX_CONTROL_LINE_BYTES response in custom 0755 dir must succeed");
        assert!(matches!(ok_resp, ControlResponse::Error { .. }));

        let err_oversize = unix_ipc::send_unix_request(&mock_sock, &ControlRequest::Status)
            .await
            .unwrap_err();
        assert!(
            err_oversize.contains("exceeded size limit"),
            "expected response size limit error, got: {err_oversize}"
        );
        mock_srv.await.unwrap();
    }

    #[tokio::test]
    async fn ma3_control_stream_and_pause_parser_error_paths() {
        let now = Utc::now();
        // 1. parse_pause_until rejects empty, zero durations, bad clock, unknown units, bad RFC3339.
        for bad in [
            "",
            "   ",
            "0s",
            "0m",
            "0h",
            "0d",
            "25:99",
            "10w",
            "not-a-time",
        ] {
            assert!(
                parse_pause_until(bad, now).is_err(),
                "parse_pause_until({bad:?}) must be rejected"
            );
        }

        // Helper driving process_control_stream over an in-memory duplex pair.
        async fn exchange_control(payload: &[u8]) -> String {
            use tokio::io::AsyncReadExt;
            let (mut client, server) = tokio::io::duplex(MAX_CONTROL_LINE_BYTES * 2);
            let handle = test_handle(WorkerLimitsConfig::default(), None);
            let srv = tokio::spawn(process_control_stream(server, handle));
            if !payload.is_empty() {
                client.write_all(payload).await.unwrap();
            }
            client.shutdown().await.unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).await.unwrap();
            srv.await.unwrap();
            reply
        }

        // 2. Clean EOF (0 bytes) closes silently without emitting an error frame.
        assert!(exchange_control(b"").await.is_empty());

        // 3. Oversized request line (> MAX_CONTROL_LINE_BYTES) returns byte-limit error.
        let huge = format!("{}\n", "x".repeat(MAX_CONTROL_LINE_BYTES + 16));
        let huge_resp: ControlResponse =
            serde_json::from_str(exchange_control(huge.as_bytes()).await.trim()).unwrap();
        assert!(
            matches!(huge_resp, ControlResponse::Error { ref message } if message.contains("byte limit")),
            "expected byte limit error, got: {huge_resp:?}"
        );

        // 4. Request line terminated by EOF without trailing '\n' returns byte-limit/framing error.
        let no_nl = exchange_control(br#"{"cmd":"status"}"#).await;
        let no_nl_resp: ControlResponse = serde_json::from_str(no_nl.trim()).unwrap();
        assert!(
            matches!(no_nl_resp, ControlResponse::Error { ref message } if message.contains("byte limit")),
            "expected framing error without newline, got: {no_nl_resp:?}"
        );

        // 5. Malformed JSON line returns invalid control request error.
        let bad_json = exchange_control(b"{not-json}\n").await;
        let bad_json_resp: ControlResponse = serde_json::from_str(bad_json.trim()).unwrap();
        assert!(
            matches!(bad_json_resp, ControlResponse::Error { ref message } if message.contains("invalid control request")),
            "expected invalid control request error, got: {bad_json_resp:?}"
        );

        // 6. Unknown LimitsSet key returns ControlResponse::Error.
        let bad_limit = format!(
            "{}\n",
            serde_json::to_string(&ControlRequest::LimitsSet {
                key: "nonexistent_limit_key".to_string(),
                value: "42".to_string(),
            })
            .unwrap()
        );
        let bad_limit_resp: ControlResponse =
            serde_json::from_str(exchange_control(bad_limit.as_bytes()).await.trim()).unwrap();
        assert!(
            matches!(bad_limit_resp, ControlResponse::Error { .. }),
            "expected error for unknown limit key, got: {bad_limit_resp:?}"
        );
    }

    #[test]
    fn p13d_resume_while_held_notifies_master_without_reconnecting() {
        let handle = test_handle(WorkerLimitsConfig::default(), None);
        let mut rx = handle.subscribe();

        // 1. Place the worker under a local hold (e.g. battery) and a remote pause order.
        handle.set_held_with_detail(true, Some("on battery".into()), None, false);
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::HoldAnnounce {
                reason: "on battery".into()
            }
        );
        assert!(handle.apply_remote_pause(77, true, None, Some("remote maintenance".into())));
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::PauseHandBack {
                reason: "remote maintenance".into()
            }
        );
        assert!(handle.is_remotely_paused());

        // 2. Local resume while still held MUST clear the remote pause and emit
        //    RemotePauseCleared so the Master can lift the remote order, WITHOUT emitting
        //    ResumeReconnect while the local hold remains active.
        let snap = handle.resume();
        assert_eq!(snap.state, WorkerControlState::Held);
        assert!(!handle.is_locally_paused());
        assert!(!handle.is_remotely_paused());
        assert_eq!(
            rx.try_recv().unwrap(),
            ControlEvent::RemotePauseCleared { order_id: 77 }
        );
        assert!(
            rx.try_recv().is_err(),
            "ResumeReconnect must not fire while worker is still held"
        );
    }
}
