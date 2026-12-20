//! 4-tier Hierarchical Configuration Engine for `rusty-grid`.
//!
//! Precedence order (highest to lowest):
//! 1. CLI Arguments & Flags
//! 2. Environment Variables (`RUSTY_GRID_*`)
//! 3. Configuration File (`--config <path>`, `RUSTY_GRID_CONFIG`, or `~/.oxideswarm/rusty-grid.toml`)
//! 4. Hardcoded System Defaults
//!
//! The cluster secret is the one exception to the `RUSTY_GRID_*` prefix: it follows
//! `ClusterSecret::resolve` (`--secret`, `--secret-file`, `OXIDESWARM_SECRET`,
//! `OXIDESWARM_SECRET_FILE`), then the `secret_file` / `secret` config keys (top level, or inside
//! the `[master]`, `[worker]`, `[submit]`, `[status]` section of the command, which wins), then
//! the default file `~/.oxideswarm/cluster.secret`. See `crate::secret_cmd`.

use rusty_grid_core::error::{GridError, GridResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where a [`ConfigFile`] was read from. Not part of the configuration: every two values compare
/// equal, so the same settings read from a TOML and a JSON file are still equal.
#[derive(Debug, Clone, Default)]
pub struct SourcePath(pub Option<PathBuf>);

impl PartialEq for SourcePath {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// Top-level configuration file schema supporting TOML and JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ConfigFile {
    /// The file this configuration was read from (not part of the file format). A worker with
    /// isolation keeps tasks from reading it: it may hold `secret =`.
    #[serde(skip)]
    pub source_path: SourcePath,
    /// Path of the cluster secret file used by every command (a section's own key wins).
    #[serde(default)]
    pub secret_file: Option<String>,
    /// Cluster secret as hex. Prefer `secret_file`: a secret inline in a config file is easy to
    /// leak through backups and version control.
    #[serde(default)]
    pub secret: Option<SecretText>,
    /// Optional custom iroh relay URL (`https://...`) used as a top-level fallback when a role
    /// section (`[master]`, `[worker]`, `[client]`, `[submit]`, `[status]`) does not set its own.
    #[serde(default)]
    pub relay_url: Option<String>,
    /// Optional pinned Master X25519 public key (64 hex chars) used as a top-level fallback for
    /// OXS-AUTH v3 when a role section (`[worker]`, `[submit]`, `[status]`) does not set its own.
    #[serde(default)]
    pub master_key: Option<String>,
    #[serde(default)]
    pub master: Option<MasterFileConfig>,
    #[serde(default)]
    pub worker: Option<WorkerFileConfig>,
    #[serde(default)]
    pub client: Option<ClientFileConfig>,
    #[serde(default)]
    pub submit: Option<SubmitFileConfig>,
    #[serde(default)]
    pub status: Option<StatusFileConfig>,
}

/// Client P2P configuration section (`[client]`), shared by client commands (`submit`, `status`,
/// `workers`, `workspaces`, `result`, `cancel`, `mapreduce`, `doctor`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ClientFileConfig {
    /// Custom iroh relay URL (`https://...`) for client P2P connections.
    pub relay_url: Option<String>,
    /// Pinned Master X25519 public key (64 hex chars) for OXS-AUTH v3 client connections.
    pub master_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MasterFileConfig {
    pub listen: Option<String>,
    pub port_file: Option<String>,
    pub heartbeat_timeout_secs: Option<u64>,
    pub reaper_interval_secs: Option<u64>,
    pub heartbeat_interval_secs: Option<u64>,
    pub max_queue_size: Option<usize>,
    pub default_retry_max: Option<u32>,
    pub scheduler_policy: Option<String>,
    pub max_host_cpu_pct: Option<f32>,
    pub preserve_gpu: Option<bool>,
    pub fail_unfulfillable_tasks: Option<bool>,
    pub speed_hold_factor: Option<f64>,
    pub p2p: Option<bool>,
    pub p2p_ticket_file: Option<String>,
    pub p2p_key_file: Option<String>,
    /// Custom iroh relay URL (`https://...`) for the master's P2P endpoint (`master --relay-url`).
    pub relay_url: Option<String>,
    pub wire_codec: Option<String>,
    pub dashboard_port: Option<u16>,
    /// UDP port of the master's discovery beacon (`master --discovery-port`; `0` turns it off).
    pub discovery_port: Option<u16>,
    pub dashboard_port_file: Option<String>,
    /// Finished tasks (with payload and output) the master keeps before evicting the oldest.
    pub max_retained_tasks: Option<usize>,
    /// Megabytes of finished-task payload and output the master keeps (default 256).
    pub max_retained_mb: Option<u64>,
    /// Megabytes of active (non-terminal) task payloads the master queue holds at once (default 256).
    pub max_active_mb: Option<u64>,
    /// Tasks of one `mapreduce` job in flight at once.
    pub mapreduce_parallelism: Option<usize>,
    /// Open connections the grid port accepts at once.
    pub max_connections: Option<usize>,
    /// Connections allowed to sit in the pre-authentication handshake at once.
    pub max_pending_handshakes: Option<usize>,
    /// Directory of the blob store of task input and output files (`master --blob-dir`).
    pub blob_dir: Option<String>,
    /// Megabytes the blob store may hold (`master --blob-store-mb`).
    pub blob_store_mb: Option<u64>,
    /// Directory of the durable task queue state (`master --state-dir`).
    pub state_dir: Option<String>,
    /// Seconds the master holds a disconnected session-resume worker's tasks (`master --session-resume-hold-secs`).
    pub session_resume_hold_secs: Option<u64>,
    /// Allow a master that is reachable beyond this machine to run without a cluster secret.
    pub insecure: Option<bool>,
    /// Authentication mode (`secret`, `members`, or `both`; `master --auth`).
    pub auth: Option<String>,
    pub secret_file: Option<String>,
    pub secret: Option<SecretText>,
    /// Maximum tasks placed in a single scheduling batch (`master --max-batch-size`).
    pub max_batch_size: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WorkerHardwareConfig {
    pub cores: Option<usize>,
    pub ram_mb: Option<u64>,
    pub gpu: Option<bool>,
    pub no_gpu: Option<bool>,
    pub simulate_gpu: Option<bool>,
    pub gpu_name: Option<String>,
    pub blender: Option<bool>,
    pub no_blender: Option<bool>,
    pub blender_path: Option<String>,
    pub blender_version: Option<String>,
    pub vram_mb: Option<u64>,
    pub cuda: Option<bool>,
    pub no_cuda: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WorkerFileConfig {
    pub master: Option<String>,
    pub p2p_ticket: Option<String>,
    /// Custom iroh relay URL (`https://...`) for the worker's P2P endpoint (`worker --relay-url`).
    pub relay_url: Option<String>,
    pub name: Option<String>,
    /// User tags the worker advertises (`worker --tag`).
    pub tags: Option<Vec<String>>,
    pub heartbeat_interval_secs: Option<u64>,
    /// Optional cap in seconds on how long the worker keeps running tasks alive across a disconnect (`worker --session-resume-grace-secs`).
    pub session_resume_grace_secs: Option<u64>,
    pub max_concurrency: Option<usize>,
    pub sandbox_base_dir: Option<String>,
    /// Task isolation level: `off`, `fs` or `fs+net` (`worker --isolation`).
    pub isolation: Option<String>,
    /// Extra read-only directories accessible to isolated tasks (`worker --isolation-read-dir`).
    pub isolation_read_dirs: Option<Vec<String>>,
    pub keep_sandboxes: Option<bool>,
    /// Megabytes of task input and output files the worker caches (`worker --blob-cache-mb`).
    pub blob_cache_mb: Option<u64>,
    /// Megabytes of output files one task may bring back (`worker --output-limit-mb`).
    pub output_limit_mb: Option<u64>,
    /// Enable persistent named workspaces on this worker (`worker --workspaces`).
    pub workspaces: Option<bool>,
    /// Root directory of the persistent workspace store (`worker --workspace-root`).
    pub workspace_root: Option<String>,
    /// Per-workspace disk quota in MiB (`worker --workspace-limit-mb`, default 20480).
    pub workspace_limit_mb: Option<u64>,
    /// Maximum number of workspaces kept on disk before LRU eviction (`worker --max-workspaces`, default 8).
    pub max_workspaces: Option<usize>,
    /// Leave out the standby portal on :8080 (`worker --no-portal`).
    pub no_portal: Option<bool>,
    pub cores: Option<usize>,
    pub ram_mb: Option<u64>,
    pub gpu: Option<bool>,
    pub no_gpu: Option<bool>,
    pub simulate_gpu: Option<bool>,
    pub gpu_name: Option<String>,
    pub blender: Option<bool>,
    pub no_blender: Option<bool>,
    pub blender_path: Option<String>,
    pub blender_version: Option<String>,
    pub vram_mb: Option<u64>,
    pub cuda: Option<bool>,
    pub no_cuda: Option<bool>,
    pub wire_codec: Option<String>,
    #[serde(default)]
    pub hardware: Option<WorkerHardwareConfig>,
    pub secret_file: Option<String>,
    pub secret: Option<SecretText>,
    /// Pinned Master X25519 public key (64 hex chars) for OXS-AUTH v3 (`--master-key`).
    pub master_key: Option<String>,
    /// Allow connecting to a remote / `auto` / P2P master without a cluster secret.
    pub insecure: Option<bool>,
    /// Hold new tasks when 30 s average host CPU % exceeds this threshold (`worker --local-max-cpu-pct`).
    #[serde(default)]
    pub local_max_cpu_pct: Option<u8>,
    /// Local weekly allowed execution hours (`worker --hours`).
    #[serde(default)]
    pub hours: Option<String>,
    /// Maximum summed task run time per local day in hours (`worker --max-task-hours-per-day`).
    #[serde(default)]
    pub max_task_hours_per_day: Option<f64>,
    /// Hold new tasks while operating on battery power (`worker --no-tasks-on-battery`).
    #[serde(default)]
    pub no_tasks_on_battery: Option<bool>,
    /// Hold new tasks while on a metered network connection (`worker --no-tasks-on-metered`).
    #[serde(default)]
    pub no_tasks_on_metered: Option<bool>,
    /// Refuse GPU tasks while still accepting CPU tasks (`worker --no-gpu-tasks`).
    #[serde(default)]
    pub no_gpu_tasks: Option<bool>,
    /// Also hand back running tasks when an automatic contributor limit holds (`worker --hold-ends-tasks`).
    #[serde(default)]
    pub hold_ends_tasks: Option<bool>,
    /// Prevent idle system sleep while a task is running on mains power (`worker --keep-awake` / `--no-keep-awake`, default `true`, `PWR-4` / `Q115`).
    #[serde(default)]
    pub keep_awake: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SubmitFileConfig {
    pub master: Option<String>,
    pub p2p_ticket: Option<String>,
    /// Custom iroh relay URL (`https://...`) for client P2P connections (`submit --relay-url`).
    pub relay_url: Option<String>,
    pub timeout_secs: Option<u64>,
    pub secret_file: Option<String>,
    pub secret: Option<SecretText>,
    /// Pinned Master X25519 public key (64 hex chars) for OXS-AUTH v3 (`--master-key`).
    pub master_key: Option<String>,
    /// Allow talking to a remote / `auto` master without a cluster secret.
    pub insecure: Option<bool>,
}

impl SubmitFileConfig {
    /// Returns `p2p_ticket` when non-empty, otherwise `master`.
    pub fn target_master(&self) -> Option<String> {
        self.p2p_ticket
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                self.master
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StatusFileConfig {
    pub master: Option<String>,
    pub p2p_ticket: Option<String>,
    /// Custom iroh relay URL (`https://...`) for client P2P connections (`status --relay-url`).
    pub relay_url: Option<String>,
    pub secret_file: Option<String>,
    pub secret: Option<SecretText>,
    /// Pinned Master X25519 public key (64 hex chars) for OXS-AUTH v3 (`--master-key`).
    pub master_key: Option<String>,
    /// Allow talking to a remote / `auto` master without a cluster secret.
    pub insecure: Option<bool>,
}

impl StatusFileConfig {
    /// Returns `p2p_ticket` when non-empty, otherwise `master`.
    pub fn target_master(&self) -> Option<String> {
        self.p2p_ticket
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                self.master
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
    }
}

/// Environment variables checked (in order) for a client command's target Master address or P2P
/// ticket (`OXIDESWARM_MASTER`, `RUSTY_GRID_MASTER_ADDR`, `RUSTY_GRID_MASTER`).
pub const CLIENT_MASTER_ENV_VARS: &[&str] = &[
    "OXIDESWARM_MASTER",
    "RUSTY_GRID_MASTER_ADDR",
    "RUSTY_GRID_MASTER",
];

/// A secret as typed by a human (`--secret`, the `secret` config key). It is a plain string, but
/// `Debug` never shows it, so the derived `Debug` of the argument and config structs that hold it
/// cannot leak it into logs.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretText(pub String);

impl SecretText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretText(<redacted>)")
    }
}

impl std::str::FromStr for SecretText {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_string()))
    }
}

/// The config-file section whose `secret` / `secret_file` keys apply to a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretSection {
    Master,
    Worker,
    /// `submit` and `mapreduce` (both read the `[submit]` section).
    Submit,
    /// `status` and `workers` (both read the `[status]` section).
    Status,
}

impl ConfigFile {
    /// The `(secret, secret_file)` config keys that apply to `section`: the section's own keys
    /// win over the top-level ones, per key. Empty strings count as unset.
    pub fn secret_keys(&self, section: SecretSection) -> (Option<String>, Option<String>) {
        let (sec_value, sec_file) = match section {
            SecretSection::Master => self
                .master
                .as_ref()
                .map(|m| (m.secret.clone(), m.secret_file.clone())),
            SecretSection::Worker => self
                .worker
                .as_ref()
                .map(|w| (w.secret.clone(), w.secret_file.clone())),
            SecretSection::Submit => self
                .submit
                .as_ref()
                .map(|s| (s.secret.clone(), s.secret_file.clone())),
            SecretSection::Status => self
                .status
                .as_ref()
                .map(|s| (s.secret.clone(), s.secret_file.clone())),
        }
        .unwrap_or_default();
        let non_empty = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
        let text = |v: Option<SecretText>| v.map(|t| t.0);
        (
            non_empty(text(sec_value)).or_else(|| non_empty(text(self.secret.clone()))),
            non_empty(sec_file).or_else(|| non_empty(self.secret_file.clone())),
        )
    }

    /// Resolves the `[master]` section's `relay_url` (falling back to top-level `relay_url`).
    pub fn master_relay_url(&self) -> Option<String> {
        let non_empty = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        non_empty(self.master.as_ref().and_then(|m| m.relay_url.as_deref()))
            .or_else(|| non_empty(self.relay_url.as_deref()))
    }

    /// Resolves the `[worker]` section's `relay_url` (falling back to top-level `relay_url`).
    pub fn worker_relay_url(&self) -> Option<String> {
        let non_empty = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        non_empty(self.worker.as_ref().and_then(|w| w.relay_url.as_deref()))
            .or_else(|| non_empty(self.relay_url.as_deref()))
    }

    /// Resolves `relay_url` for `submit` / `mapreduce`: `[submit]` > `[client]` > top-level `relay_url`.
    pub fn submit_relay_url(&self) -> Option<String> {
        let non_empty = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        non_empty(self.submit.as_ref().and_then(|s| s.relay_url.as_deref()))
            .or_else(|| non_empty(self.client.as_ref().and_then(|c| c.relay_url.as_deref())))
            .or_else(|| non_empty(self.relay_url.as_deref()))
    }

    /// Resolves `relay_url` for `status` / `workers` / `workspaces` / `result` / `cancel` / `doctor`:
    /// `[status]` > `[client]` > `[submit]` > top-level `relay_url`.
    pub fn status_relay_url(&self) -> Option<String> {
        let non_empty = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        non_empty(self.status.as_ref().and_then(|s| s.relay_url.as_deref()))
            .or_else(|| non_empty(self.client.as_ref().and_then(|c| c.relay_url.as_deref())))
            .or_else(|| non_empty(self.submit.as_ref().and_then(|s| s.relay_url.as_deref())))
            .or_else(|| non_empty(self.relay_url.as_deref()))
    }

    /// Resolves the pinned `master_key` (64 hex chars) for `section`: the section's own key wins
    /// over `[client]` (for client commands) and top-level `master_key`. Empty strings count as unset.
    pub fn master_key(&self, section: SecretSection) -> Option<String> {
        let non_empty = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        match section {
            SecretSection::Master => None,
            SecretSection::Worker => {
                non_empty(self.worker.as_ref().and_then(|w| w.master_key.as_deref()))
                    .or_else(|| non_empty(self.master_key.as_deref()))
            }
            SecretSection::Submit => {
                non_empty(self.submit.as_ref().and_then(|s| s.master_key.as_deref()))
                    .or_else(|| {
                        non_empty(self.client.as_ref().and_then(|c| c.master_key.as_deref()))
                    })
                    .or_else(|| non_empty(self.master_key.as_deref()))
            }
            SecretSection::Status => {
                non_empty(self.status.as_ref().and_then(|s| s.master_key.as_deref()))
                    .or_else(|| {
                        non_empty(self.client.as_ref().and_then(|c| c.master_key.as_deref()))
                    })
                    .or_else(|| {
                        non_empty(self.submit.as_ref().and_then(|s| s.master_key.as_deref()))
                    })
                    .or_else(|| non_empty(self.master_key.as_deref()))
            }
        }
    }
}

/// Returns the platform-specific default OxideSwarm directory:
/// Unix / macOS: ~/.oxideswarm
/// Windows: %USERPROFILE%\.oxideswarm
pub fn default_oxideswarm_dir() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("OXIDESWARM_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(custom));
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .map(|h| h.join(".oxideswarm"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .map(|h| h.join(".oxideswarm"))
    }
}

const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;

#[cfg(windows)]
const WINDOWS_FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

fn normalize_path_for_lstat(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_normal_or_parent = false;
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir if has_normal_or_parent => {}
            std::path::Component::Normal(_) | std::path::Component::ParentDir => {
                has_normal_or_parent = true;
                out.push(comp);
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn ensure_config_dir_not_link(dir: &Path) -> GridResult<()> {
    let normalized = normalize_path_for_lstat(dir);
    match std::fs::symlink_metadata(&normalized) {
        Ok(meta) => {
            if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
                return Err(GridError::Config(format!(
                    "Refusing symbolic link or reparse-point configuration directory: {}",
                    dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(GridError::Config(format!(
                    "Configuration directory '{}' is not a directory",
                    dir.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(GridError::Config(format!(
            "Failed to inspect configuration directory '{}': {e}",
            dir.display()
        ))),
    }
}

fn read_config_file_bounded(path: &Path) -> GridResult<String> {
    use std::io::Read;

    let normalized = normalize_path_for_lstat(path);
    match std::fs::symlink_metadata(&normalized) {
        Ok(meta) => {
            if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
                return Err(GridError::Config(format!(
                    "Refusing symbolic link or reparse-point configuration file: {}",
                    path.display()
                )));
            }
            if !meta.is_file() {
                return Err(GridError::Config(format!(
                    "Configuration path '{}' is not a regular file",
                    path.display()
                )));
            }
            if meta.len() > MAX_CONFIG_FILE_BYTES {
                return Err(GridError::Config(format!(
                    "Configuration file '{}' ({} bytes) exceeds {} byte limit",
                    path.display(),
                    meta.len(),
                    MAX_CONFIG_FILE_BYTES
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(GridError::Config(format!(
                "Configuration file not found at: {}",
                path.display()
            )));
        }
        Err(e) => {
            return Err(GridError::Config(format!(
                "Failed to inspect configuration file '{}': {e}",
                path.display()
            )));
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(WINDOWS_FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(GridError::Config(format!(
                "Configuration file not found at: {}",
                path.display()
            )));
        }
        Err(e) => {
            return Err(GridError::Config(format!(
                "Failed to read configuration file '{}': {e}",
                path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|e| {
        GridError::Config(format!(
            "Failed to inspect configuration file '{}': {e}",
            path.display()
        ))
    })?;
    if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) || !meta.is_file() {
        return Err(GridError::Config(format!(
            "Configuration path '{}' is not a regular file",
            path.display()
        )));
    }
    let mut bytes =
        Vec::with_capacity(usize::try_from(meta.len().min(MAX_CONFIG_FILE_BYTES)).unwrap_or(0));
    file.take(MAX_CONFIG_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| {
            GridError::Config(format!(
                "Failed to read configuration file '{}': {e}",
                path.display()
            ))
        })?;
    if (bytes.len() as u64) > MAX_CONFIG_FILE_BYTES {
        return Err(GridError::Config(format!(
            "Configuration file '{}' exceeds {} byte limit",
            path.display(),
            MAX_CONFIG_FILE_BYTES
        )));
    }
    String::from_utf8(bytes).map_err(|e| {
        GridError::Config(format!(
            "Failed to read configuration file '{}': invalid UTF-8 ({e})",
            path.display()
        ))
    })
}

/// Attempts to load configuration file from `--config`, `RUSTY_GRID_CONFIG`, or
/// `~/.oxideswarm/rusty-grid.toml` (or `$OXIDESWARM_HOME/rusty-grid.toml`).
///
/// Working-directory `./rusty-grid.toml` and `./rusty-grid.json` files are never auto-loaded;
/// when one is present, a one-line notice is printed to `stderr` instructing the user to pass
/// `--config <PATH>` or set `RUSTY_GRID_CONFIG`.
pub fn load_config_file(explicit_path: Option<&Path>) -> GridResult<Option<ConfigFile>> {
    let env_config = std::env::var_os("RUSTY_GRID_CONFIG");
    let oxideswarm_dir = default_oxideswarm_dir();
    load_config_file_with(
        explicit_path,
        env_config.as_deref(),
        Path::new("."),
        oxideswarm_dir.as_deref(),
    )
}

pub(crate) fn load_config_file_with(
    explicit_path: Option<&Path>,
    env_config: Option<&std::ffi::OsStr>,
    working_dir: &Path,
    oxideswarm_dir: Option<&Path>,
) -> GridResult<Option<ConfigFile>> {
    let is_auto_user_config =
        explicit_path.is_none() && env_config.filter(|v| !v.is_empty()).is_none();
    if is_auto_user_config {
        if let Some(dir) = oxideswarm_dir {
            ensure_config_dir_not_link(dir)?;
        }
    }

    let (path_to_load, skipped_cwd_candidate) =
        resolve_config_file_selection(explicit_path, env_config, working_dir, oxideswarm_dir);
    if let Some(candidate) = skipped_cwd_candidate {
        eprintln!(
            "Skipping config file ./{candidate} in the working directory (pass --config <PATH> or RUSTY_GRID_CONFIG to load it)."
        );
    }

    let path = match path_to_load {
        Some(p) => p,
        None => return Ok(None),
    };

    let content = read_config_file_bounded(&path)?;

    let is_json = path.extension().and_then(|s| s.to_str()) == Some("json");
    if is_json {
        let parsed: ConfigFile = serde_json::from_str(&content).map_err(|e| {
            GridError::Config(format!(
                "Failed to parse JSON configuration file '{}': {e}",
                path.display()
            ))
        })?;
        Ok(Some(ConfigFile {
            source_path: SourcePath(Some(path)),
            ..parsed
        }))
    } else {
        // Try TOML first, then fallback to JSON
        match toml::from_str::<ConfigFile>(&content) {
            Ok(parsed) => Ok(Some(ConfigFile {
                source_path: SourcePath(Some(path)),
                ..parsed
            })),
            Err(toml_err) => match serde_json::from_str::<ConfigFile>(&content) {
                Ok(parsed) => Ok(Some(ConfigFile {
                    source_path: SourcePath(Some(path)),
                    ..parsed
                })),
                Err(_) => Err(GridError::Config(format!(
                    "Failed to parse configuration file '{}': {toml_err}",
                    path.display()
                ))),
            },
        }
    }
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    let a_meta = match std::fs::symlink_metadata(a) {
        Ok(m) if !rusty_grid_core::fs_safety::is_link_or_reparse(&m) => m,
        _ => return false,
    };
    let b_meta = match std::fs::symlink_metadata(b) {
        Ok(m) if !rusty_grid_core::fs_safety::is_link_or_reparse(&m) => m,
        _ => return false,
    };
    if !a_meta.is_file() || !b_meta.is_file() {
        return false;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Resolves which configuration file path to load (if any) and which working-directory candidate
/// (`"rusty-grid.toml"` or `"rusty-grid.json"`) was skipped.
pub(crate) fn resolve_config_file_selection(
    explicit_path: Option<&Path>,
    env_config: Option<&std::ffi::OsStr>,
    working_dir: &Path,
    oxideswarm_dir: Option<&Path>,
) -> (Option<PathBuf>, Option<&'static str>) {
    if let Some(p) = explicit_path {
        (Some(p.to_path_buf()), None)
    } else if let Some(env_path) = env_config.filter(|v| !v.is_empty()) {
        (Some(PathBuf::from(env_path)), None)
    } else {
        let user_config = oxideswarm_dir
            .map(|d| d.join("rusty-grid.toml"))
            .filter(|user_config| std::fs::symlink_metadata(user_config).is_ok());
        let mut skipped = None;
        for candidate in ["rusty-grid.toml", "rusty-grid.json"] {
            let candidate_path = working_dir.join(candidate);
            if std::fs::symlink_metadata(&candidate_path).is_ok() {
                let same_as_loaded = user_config
                    .as_deref()
                    .is_some_and(|loaded| is_same_file(&candidate_path, loaded));
                if same_as_loaded {
                    continue;
                }
                skipped = Some(candidate);
                break;
            }
        }
        (user_config, skipped)
    }
}

/// Generic precedence resolver across CLI > Environment Variables > Config File > Default.
pub fn resolve_field<T: Clone>(
    cli_val: Option<T>,
    env_names: &[&str],
    file_val: Option<T>,
    default_val: T,
    parse_env: impl Fn(&str) -> Option<T>,
) -> T {
    if let Some(v) = cli_val {
        return v;
    }
    for env_name in env_names {
        if let Ok(val_str) = std::env::var(env_name) {
            if let Some(v) = parse_env(&val_str) {
                return v;
            }
        }
    }
    if let Some(v) = file_val {
        return v;
    }
    default_val
}

/// Resolves an optional field (no default value) across CLI > Env > Config.
pub fn resolve_opt_field<T: Clone>(
    cli_val: Option<T>,
    env_names: &[&str],
    file_val: Option<T>,
    parse_env: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    if let Some(v) = cli_val {
        return Some(v);
    }
    for env_name in env_names {
        if let Ok(val_str) = std::env::var(env_name) {
            if let Some(v) = parse_env(&val_str) {
                return Some(v);
            }
        }
    }
    file_val
}

pub fn resolve_string(
    cli: Option<String>,
    env_names: &[&str],
    file_val: Option<String>,
    default: &str,
) -> String {
    resolve_field(cli, env_names, file_val, default.to_string(), |s| {
        Some(s.trim().to_string())
    })
}

pub fn resolve_opt_string(
    cli: Option<String>,
    env_names: &[&str],
    file_val: Option<String>,
) -> Option<String> {
    resolve_opt_field(cli, env_names, file_val, |s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

pub fn resolve_u64(
    cli: Option<u64>,
    env_names: &[&str],
    file_val: Option<u64>,
    default: u64,
) -> u64 {
    resolve_field(cli, env_names, file_val, default, |s| s.trim().parse().ok())
}

pub fn resolve_u32(
    cli: Option<u32>,
    env_names: &[&str],
    file_val: Option<u32>,
    default: u32,
) -> u32 {
    resolve_field(cli, env_names, file_val, default, |s| s.trim().parse().ok())
}

pub fn resolve_opt_u32(cli: Option<u32>, env_names: &[&str], file_val: Option<u32>) -> Option<u32> {
    resolve_opt_field(cli, env_names, file_val, |s| s.trim().parse().ok())
}

pub fn resolve_usize(
    cli: Option<usize>,
    env_names: &[&str],
    file_val: Option<usize>,
    default: usize,
) -> usize {
    resolve_field(cli, env_names, file_val, default, |s| s.trim().parse().ok())
}

pub fn resolve_opt_usize(
    cli: Option<usize>,
    env_names: &[&str],
    file_val: Option<usize>,
) -> Option<usize> {
    resolve_opt_field(cli, env_names, file_val, |s| s.trim().parse().ok())
}

pub fn resolve_opt_u64(cli: Option<u64>, env_names: &[&str], file_val: Option<u64>) -> Option<u64> {
    resolve_opt_field(cli, env_names, file_val, |s| s.trim().parse().ok())
}

pub fn resolve_opt_u16(cli: Option<u16>, env_names: &[&str], file_val: Option<u16>) -> Option<u16> {
    resolve_opt_field(cli, env_names, file_val, |s| s.trim().parse().ok())
}

pub fn resolve_f32(
    cli: Option<f32>,
    env_names: &[&str],
    file_val: Option<f32>,
    default: f32,
) -> f32 {
    resolve_field(cli, env_names, file_val, default, |s| s.trim().parse().ok())
}

pub fn resolve_bool(
    cli: Option<bool>,
    env_names: &[&str],
    file_val: Option<bool>,
    default: bool,
) -> bool {
    resolve_field(cli, env_names, file_val, default, |s| {
        match s.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        }
    })
}

/// CLI overrides for contributor resource limits (`design 0113` D1, NET-9b).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkerLimitsCliOverrides {
    pub local_max_cpu_pct: Option<u8>,
    pub hours: Option<String>,
    pub max_task_hours_per_day: Option<f64>,
    pub no_tasks_on_battery: Option<bool>,
    pub no_tasks_on_metered: Option<bool>,
    pub no_gpu_tasks: Option<bool>,
    pub hold_ends_tasks: Option<bool>,
    pub keep_awake: Option<bool>,
}

fn parse_env_bool_strict(raw: &str, name: &str) -> GridResult<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(GridError::Config(format!(
            "invalid boolean '{raw}' for {name}"
        ))),
    }
}

fn resolve_opt_with_env<T, F>(
    cli_val: Option<T>,
    env_name: &str,
    file_val: Option<T>,
    env_get: &impl Fn(&str) -> Option<String>,
    parse: F,
) -> GridResult<Option<T>>
where
    F: FnOnce(&str) -> GridResult<T>,
{
    if let Some(v) = cli_val {
        return Ok(Some(v));
    }
    if let Some(raw) = env_get(env_name) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return parse(trimmed).map(Some);
        }
    }
    Ok(file_val)
}

fn resolve_bool_with_env_default(
    cli_val: Option<bool>,
    env_name: &str,
    file_val: Option<bool>,
    default_val: bool,
    env_get: &impl Fn(&str) -> Option<String>,
) -> GridResult<bool> {
    if let Some(v) = cli_val {
        return Ok(v);
    }
    if let Some(raw) = env_get(env_name) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return parse_env_bool_strict(trimmed, env_name);
        }
    }
    Ok(file_val.unwrap_or(default_val))
}

fn resolve_bool_with_env(
    cli_val: Option<bool>,
    env_name: &str,
    file_val: Option<bool>,
    env_get: &impl Fn(&str) -> Option<String>,
) -> GridResult<bool> {
    resolve_bool_with_env_default(cli_val, env_name, file_val, false, env_get)
}

/// Resolves and validates `[worker]` D1 contributor limits across CLI > `RUSTY_GRID_*` env >
/// `[worker]` config file > defaults (`design 0113` D1).
pub fn resolve_worker_limits_from(
    cli: &WorkerLimitsCliOverrides,
    file_cfg: Option<&WorkerFileConfig>,
    env_get: impl Fn(&str) -> Option<String>,
) -> GridResult<rusty_grid_worker::WorkerLimits> {
    let local_max_cpu_pct = resolve_opt_with_env(
        cli.local_max_cpu_pct,
        "RUSTY_GRID_LOCAL_MAX_CPU_PCT",
        file_cfg.and_then(|w| w.local_max_cpu_pct),
        &env_get,
        |s| {
            s.parse::<u8>().map_err(|_| {
                GridError::Config(format!(
                    "invalid integer '{s}' for RUSTY_GRID_LOCAL_MAX_CPU_PCT"
                ))
            })
        },
    )?;

    let hours = resolve_opt_with_env(
        cli.hours.clone(),
        "RUSTY_GRID_HOURS",
        file_cfg
            .and_then(|w| w.hours.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        &env_get,
        |s| Ok(s.to_string()),
    )?;

    let max_task_hours_per_day = resolve_opt_with_env(
        cli.max_task_hours_per_day,
        "RUSTY_GRID_MAX_TASK_HOURS_PER_DAY",
        file_cfg.and_then(|w| w.max_task_hours_per_day),
        &env_get,
        |s| {
            s.parse::<f64>().map_err(|_| {
                GridError::Config(format!(
                    "invalid number '{s}' for RUSTY_GRID_MAX_TASK_HOURS_PER_DAY"
                ))
            })
        },
    )?;

    let no_tasks_on_battery = resolve_bool_with_env(
        cli.no_tasks_on_battery,
        "RUSTY_GRID_NO_TASKS_ON_BATTERY",
        file_cfg.and_then(|w| w.no_tasks_on_battery),
        &env_get,
    )?;

    let no_tasks_on_metered = resolve_bool_with_env(
        cli.no_tasks_on_metered,
        "RUSTY_GRID_NO_TASKS_ON_METERED",
        file_cfg.and_then(|w| w.no_tasks_on_metered),
        &env_get,
    )?;

    let no_gpu_tasks = resolve_bool_with_env(
        cli.no_gpu_tasks,
        "RUSTY_GRID_NO_GPU_TASKS",
        file_cfg.and_then(|w| w.no_gpu_tasks),
        &env_get,
    )?;

    let hold_ends_tasks = resolve_bool_with_env(
        cli.hold_ends_tasks,
        "RUSTY_GRID_HOLD_ENDS_TASKS",
        file_cfg.and_then(|w| w.hold_ends_tasks),
        &env_get,
    )?;

    let keep_awake = resolve_bool_with_env_default(
        cli.keep_awake,
        "RUSTY_GRID_KEEP_AWAKE",
        file_cfg.and_then(|w| w.keep_awake),
        true,
        &env_get,
    )?;

    let limits = rusty_grid_worker::WorkerLimits {
        local_max_cpu_pct,
        hours,
        max_task_hours_per_day,
        no_tasks_on_battery,
        no_tasks_on_metered,
        no_gpu_tasks,
        hold_ends_tasks,
        keep_awake,
    };
    limits.validate().map_err(GridError::Config)?;
    Ok(limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_4_tier_precedence_resolution() {
        let env_key = "RUSTY_GRID_TEST_VAR_PRECEDENCE";
        std::env::remove_var(env_key);

        // Tier 4: Default value applies when nothing else set
        let res1 = resolve_string(None, &[env_key], None, "default_val");
        assert_eq!(res1, "default_val");

        // Tier 3: Config file overrides Default
        let res2 = resolve_string(
            None,
            &[env_key],
            Some("config_val".to_string()),
            "default_val",
        );
        assert_eq!(res2, "config_val");

        // Tier 2: Environment variable overrides Config file
        std::env::set_var(env_key, "env_val");
        let res3 = resolve_string(
            None,
            &[env_key],
            Some("config_val".to_string()),
            "default_val",
        );
        assert_eq!(res3, "env_val");

        // Tier 1: CLI flag overrides Environment variable
        let res4 = resolve_string(
            Some("cli_val".to_string()),
            &[env_key],
            Some("config_val".to_string()),
            "default_val",
        );
        assert_eq!(res4, "cli_val");

        std::env::remove_var(env_key);
    }

    #[test]
    fn test_parse_toml_and_json_config() {
        let toml_str = r#"
[master]
listen = "127.0.0.1:9090"
port_file = "/tmp/port.txt"
heartbeat_interval_secs = 5
state_dir = "/var/lib/oxideswarm/master-state"
session_resume_hold_secs = 45

[worker]
master = "127.0.0.1:9090"
cores = 4
simulate_gpu = true
session_resume_grace_secs = 15

[worker.hardware]
cores = 8
gpu_name = "Mock RTX"
"#;
        let parsed_toml: ConfigFile = toml::from_str(toml_str).expect("parse toml");
        let master = parsed_toml.master.unwrap();
        assert_eq!(master.listen.as_deref(), Some("127.0.0.1:9090"));
        assert_eq!(master.heartbeat_interval_secs, Some(5));
        assert_eq!(
            master.state_dir.as_deref(),
            Some("/var/lib/oxideswarm/master-state")
        );
        assert_eq!(master.session_resume_hold_secs, Some(45));

        let worker = parsed_toml.worker.unwrap();
        assert_eq!(worker.simulate_gpu, Some(true));
        assert_eq!(worker.session_resume_grace_secs, Some(15));
        assert_eq!(
            worker.hardware.unwrap().gpu_name.as_deref(),
            Some("Mock RTX")
        );

        let json_str = r#"{
  "master": {
    "listen": "0.0.0.0:8888",
    "preserve_gpu": false,
    "fail_unfulfillable_tasks": true,
    "dashboard_port": 8080,
    "dashboard_port_file": "dashboard.port"
  }
}"#;
        let parsed_json: ConfigFile = serde_json::from_str(json_str).expect("parse json");
        assert_eq!(
            parsed_json.master.as_ref().unwrap().preserve_gpu,
            Some(false)
        );
        assert_eq!(
            parsed_json
                .master
                .as_ref()
                .unwrap()
                .fail_unfulfillable_tasks,
            Some(true)
        );
        assert_eq!(
            parsed_json.master.as_ref().unwrap().dashboard_port,
            Some(8080)
        );
        assert_eq!(
            parsed_json
                .master
                .as_ref()
                .unwrap()
                .dashboard_port_file
                .as_deref(),
            Some("dashboard.port")
        );
    }

    #[test]
    fn test_secret_keys_parse_from_toml_and_sections_override_top_level() {
        let parsed: ConfigFile = toml::from_str(
            r#"
secret_file = "/etc/oxideswarm/cluster.secret"
secret = "00000000000000000000000000000000"

[master]
insecure = true
secret_file = "/srv/master.secret"

[worker]
secret = "11111111111111111111111111111111"

[status]
master = "10.0.0.5:8088"
"#,
        )
        .expect("parse toml");
        assert_eq!(parsed.master.as_ref().unwrap().insecure, Some(true));

        let value = |v: &str| Some(v.to_string());
        // Per key: the section's own entry wins, otherwise the top-level one applies.
        assert_eq!(
            parsed.secret_keys(SecretSection::Master),
            (
                value("00000000000000000000000000000000"),
                value("/srv/master.secret")
            )
        );
        assert_eq!(
            parsed.secret_keys(SecretSection::Worker),
            (
                value("11111111111111111111111111111111"),
                value("/etc/oxideswarm/cluster.secret")
            )
        );
        // Sections without secret keys, or missing entirely, fall back to the top level.
        for section in [SecretSection::Status, SecretSection::Submit] {
            assert_eq!(
                parsed.secret_keys(section),
                (
                    value("00000000000000000000000000000000"),
                    value("/etc/oxideswarm/cluster.secret")
                )
            );
        }
        assert_eq!(
            ConfigFile::default().secret_keys(SecretSection::Master),
            (None, None)
        );
    }

    #[test]
    fn test_empty_secret_keys_count_as_unset() {
        let config = ConfigFile {
            secret: Some(SecretText("  ".into())),
            secret_file: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(config.secret_keys(SecretSection::Worker), (None, None));
    }

    #[test]
    fn test_worker_section_reads_isolation() {
        let config: ConfigFile = toml::from_str("[worker]\nisolation = \"fs+net\"\n").unwrap();
        assert_eq!(
            config.worker.and_then(|w| w.isolation).as_deref(),
            Some("fs+net")
        );
    }

    #[test]
    fn test_resolve_opt_u16_cli_precedence() {
        let env_key = "TEST_DASHBOARD_PORT_CLI_PREC";
        std::env::set_var(env_key, "8081");
        let res = resolve_opt_u16(Some(8080), &[env_key], Some(8082));
        std::env::remove_var(env_key);
        assert_eq!(res, Some(8080));
    }

    #[test]
    fn test_resolve_opt_u16_env_precedence() {
        let env_key = "TEST_DASHBOARD_PORT_ENV_PREC";
        std::env::set_var(env_key, "8081");
        let res = resolve_opt_u16(None, &[env_key], Some(8082));
        std::env::remove_var(env_key);
        assert_eq!(res, Some(8081));
    }

    #[test]
    fn test_resolve_opt_u16_oxide_swarm_env_fallback() {
        let env_rusty = "RUSTY_GRID_DASH_TEST";
        let env_oxide = "OXIDE_SWARM_DASH_TEST";
        std::env::remove_var(env_rusty);
        std::env::set_var(env_oxide, "8083");
        let res = resolve_opt_u16(None, &[env_rusty, env_oxide], Some(8082));
        std::env::remove_var(env_oxide);
        assert_eq!(res, Some(8083));
    }

    #[test]
    fn test_resolve_opt_u16_file_fallback() {
        let env_key = "TEST_DASHBOARD_PORT_FILE_PREC";
        std::env::remove_var(env_key);
        let res = resolve_opt_u16(None, &[env_key], Some(8082));
        assert_eq!(res, Some(8082));
    }

    #[test]
    fn test_resolve_opt_u16_none_default() {
        let env_key = "TEST_DASHBOARD_PORT_NONE_PREC";
        std::env::remove_var(env_key);
        let res = resolve_opt_u16(None, &[env_key], None);
        assert_eq!(res, None);
    }

    #[test]
    fn test_relay_url_parses_across_master_worker_client_sections() {
        let parsed: ConfigFile = toml::from_str(
            r#"
relay_url = "https://top.relay.example.com"

[master]
relay_url = "https://master.relay.example.com"

[worker]
relay_url = "https://worker.relay.example.com"

[client]
relay_url = "https://client.relay.example.com"

[submit]
relay_url = "https://submit.relay.example.com"

[status]
relay_url = "https://status.relay.example.com"
"#,
        )
        .expect("parse toml");

        assert_eq!(
            parsed.master_relay_url().as_deref(),
            Some("https://master.relay.example.com")
        );
        assert_eq!(
            parsed.worker_relay_url().as_deref(),
            Some("https://worker.relay.example.com")
        );
        assert_eq!(
            parsed.submit_relay_url().as_deref(),
            Some("https://submit.relay.example.com")
        );
        assert_eq!(
            parsed.status_relay_url().as_deref(),
            Some("https://status.relay.example.com")
        );

        let client_fallback: ConfigFile = toml::from_str(
            r#"
[client]
relay_url = "https://client.relay.example.com:8443"
"#,
        )
        .expect("parse client section");
        assert_eq!(
            client_fallback.submit_relay_url().as_deref(),
            Some("https://client.relay.example.com:8443")
        );
        assert_eq!(
            client_fallback.status_relay_url().as_deref(),
            Some("https://client.relay.example.com:8443")
        );
    }

    #[test]
    fn test_resolve_config_file_selection_skips_working_directory_files() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let ox_home = tempfile::tempdir().expect("temp oxideswarm_dir");

        let cwd_toml = cwd.path().join("rusty-grid.toml");
        std::fs::write(&cwd_toml, "[worker]\nmaster = \"127.0.0.1:1\"\n").expect("write cwd toml");

        // 1. Bare invocation skips ./rusty-grid.toml in the working directory and reports it.
        let (path_to_load, skipped) =
            resolve_config_file_selection(None, None, cwd.path(), Some(ox_home.path()));
        assert_eq!(path_to_load, None);
        assert_eq!(skipped, Some("rusty-grid.toml"));

        // 2. When ~/.oxideswarm/rusty-grid.toml exists, it is selected while ./rusty-grid.toml is skipped.
        let home_toml = ox_home.path().join("rusty-grid.toml");
        std::fs::write(&home_toml, "[worker]\nmaster = \"127.0.0.1:9000\"\n")
            .expect("write home toml");
        let (path_to_load, skipped) =
            resolve_config_file_selection(None, None, cwd.path(), Some(ox_home.path()));
        assert_eq!(path_to_load.as_deref(), Some(home_toml.as_path()));
        assert_eq!(skipped, Some("rusty-grid.toml"));

        // 3. Explicit --config loads ./rusty-grid.toml with no skip notice.
        let (path_to_load, skipped) =
            resolve_config_file_selection(Some(&cwd_toml), None, cwd.path(), Some(ox_home.path()));
        assert_eq!(path_to_load.as_deref(), Some(cwd_toml.as_path()));
        assert_eq!(skipped, None);
        let loaded = load_config_file(Some(&cwd_toml))
            .expect("load explicit cwd toml")
            .expect("config present");
        assert_eq!(
            loaded.worker.and_then(|w| w.master).as_deref(),
            Some("127.0.0.1:1")
        );

        // 4. RUSTY_GRID_CONFIG loads the file with no skip notice.
        let (path_to_load, skipped) = resolve_config_file_selection(
            None,
            Some(cwd_toml.as_os_str()),
            cwd.path(),
            Some(ox_home.path()),
        );
        assert_eq!(path_to_load.as_deref(), Some(cwd_toml.as_path()));
        assert_eq!(skipped, None);

        // 5. ./rusty-grid.json in the working directory is skipped too.
        std::fs::remove_file(&cwd_toml).expect("remove cwd toml");
        let cwd_json = cwd.path().join("rusty-grid.json");
        std::fs::write(&cwd_json, r#"{"worker":{"master":"127.0.0.1:1"}}"#)
            .expect("write cwd json");
        let (path_to_load, skipped) =
            resolve_config_file_selection(None, None, cwd.path(), Some(ox_home.path()));
        assert_eq!(path_to_load.as_deref(), Some(home_toml.as_path()));
        assert_eq!(skipped, Some("rusty-grid.json"));

        // 6. When working directory IS ~/.oxideswarm, rusty-grid.toml is the user config (no skip notice),
        //    but an extra rusty-grid.json in ~/.oxideswarm is reported as skipped.
        let (path_to_load, skipped) =
            resolve_config_file_selection(None, None, ox_home.path(), Some(ox_home.path()));
        assert_eq!(path_to_load.as_deref(), Some(home_toml.as_path()));
        assert_eq!(skipped, None);

        let home_json = ox_home.path().join("rusty-grid.json");
        std::fs::write(&home_json, "{}").expect("write home json");
        let (path_to_load, skipped) =
            resolve_config_file_selection(None, None, ox_home.path(), Some(ox_home.path()));
        assert_eq!(path_to_load.as_deref(), Some(home_toml.as_path()));
        assert_eq!(skipped, Some("rusty-grid.json"));
    }

    #[test]
    fn test_worker_config_parses_isolation_read_dirs_from_toml() {
        let parsed: ConfigFile = toml::from_str(
            r#"
[worker]
isolation = "fs"
isolation_read_dirs = ["/opt/cuda", "/opt/pyenv/versions/3.11.8"]
"#,
        )
        .expect("parse toml");

        let worker = parsed.worker.expect("worker section");
        assert_eq!(worker.isolation.as_deref(), Some("fs"));
        assert_eq!(
            worker.isolation_read_dirs,
            Some(vec![
                "/opt/cuda".to_string(),
                "/opt/pyenv/versions/3.11.8".to_string(),
            ])
        );
    }

    #[test]
    fn test_worker_limits_toml_json_and_4_tier_precedence() {
        let parsed_toml: ConfigFile = toml::from_str(
            r#"
[worker]
local_max_cpu_pct = 75
hours = "mon-fri 18:00-08:00; sat-sun 00:00-24:00"
max_task_hours_per_day = 4.5
no_tasks_on_battery = true
no_tasks_on_metered = true
no_gpu_tasks = false
hold_ends_tasks = true
"#,
        )
        .expect("parse limits toml");
        let w = parsed_toml.worker.as_ref().unwrap();
        assert_eq!(w.local_max_cpu_pct, Some(75));
        assert_eq!(
            w.hours.as_deref(),
            Some("mon-fri 18:00-08:00; sat-sun 00:00-24:00")
        );
        assert_eq!(w.max_task_hours_per_day, Some(4.5));
        assert_eq!(w.no_tasks_on_battery, Some(true));
        assert_eq!(w.no_tasks_on_metered, Some(true));
        assert_eq!(w.no_gpu_tasks, Some(false));
        assert_eq!(w.hold_ends_tasks, Some(true));

        let parsed_json: ConfigFile =
            serde_json::from_str(r#"{"worker":{"local_max_cpu_pct":60,"no_gpu_tasks":true}}"#)
                .expect("parse limits json");
        assert_eq!(
            parsed_json.worker.as_ref().unwrap().local_max_cpu_pct,
            Some(60)
        );
        assert_eq!(
            parsed_json.worker.as_ref().unwrap().no_gpu_tasks,
            Some(true)
        );

        // 4-tier resolution: CLI > env > config > default
        let env_map = std::collections::HashMap::from([
            ("RUSTY_GRID_LOCAL_MAX_CPU_PCT", "60".to_string()),
            ("RUSTY_GRID_NO_TASKS_ON_BATTERY", "false".to_string()),
            ("RUSTY_GRID_NO_GPU_TASKS", "1".to_string()),
        ]);
        let cli = WorkerLimitsCliOverrides {
            local_max_cpu_pct: Some(55),
            ..Default::default()
        };
        let resolved =
            resolve_worker_limits_from(&cli, Some(w), |k| env_map.get(k).cloned()).unwrap();
        assert_eq!(resolved.local_max_cpu_pct, Some(55)); // CLI wins over env (60) and file (75)
        assert!(!resolved.no_tasks_on_battery); // env (false) wins over file (true)
        assert!(resolved.no_tasks_on_metered); // file (true) wins over default (false)
        assert!(resolved.no_gpu_tasks); // env (1) wins over file (false)
        assert!(resolved.hold_ends_tasks); // file (true) wins over default (false)
        assert!(resolved.keep_awake); // defaults to true (Q115) when omitted from file/env/CLI
        assert_eq!(resolved.max_task_hours_per_day, Some(4.5));

        // keep_awake 4-tier precedence: CLI > env > file > default (true)
        let file_ka_off = WorkerFileConfig {
            keep_awake: Some(false),
            ..Default::default()
        };
        let resolved_file_off = resolve_worker_limits_from(
            &WorkerLimitsCliOverrides::default(),
            Some(&file_ka_off),
            |_| None,
        )
        .unwrap();
        assert!(!resolved_file_off.keep_awake);
        let resolved_env_on = resolve_worker_limits_from(
            &WorkerLimitsCliOverrides::default(),
            Some(&file_ka_off),
            |k| (k == "RUSTY_GRID_KEEP_AWAKE").then(|| "true".to_string()),
        )
        .unwrap();
        assert!(resolved_env_on.keep_awake);
        let resolved_cli_off = resolve_worker_limits_from(
            &WorkerLimitsCliOverrides {
                keep_awake: Some(false),
                ..Default::default()
            },
            Some(&file_ka_off),
            |k| (k == "RUSTY_GRID_KEEP_AWAKE").then(|| "true".to_string()),
        )
        .unwrap();
        assert!(!resolved_cli_off.keep_awake);

        // Invalid values rejected upfront.
        let bad_cli = WorkerLimitsCliOverrides {
            local_max_cpu_pct: Some(0),
            ..Default::default()
        };
        assert!(resolve_worker_limits_from(&bad_cli, None, |_| None).is_err());

        let bad_hours = WorkerLimitsCliOverrides {
            hours: Some("funday 09:00-17:00".into()),
            ..Default::default()
        };
        assert!(resolve_worker_limits_from(&bad_hours, None, |_| None).is_err());
    }

    #[test]
    fn bug96_load_config_file_rejects_oversized_and_empty_env() {
        let dir = tempfile::tempdir().expect("tempdir");
        let oversized = dir.path().join("oversized.toml");
        // Valid TOML comments exceeding 1 MiB must be rejected before unbounded allocation/parsing.
        let mut payload = String::with_capacity(1024 * 1024 + 64);
        while payload.len() <= 1024 * 1024 {
            payload.push_str("# padding line for bug96 size limit test\n");
        }
        std::fs::write(&oversized, &payload).expect("write oversized toml");
        let err = load_config_file(Some(&oversized))
            .expect_err("oversized config file must be rejected")
            .to_string();
        assert!(
            err.contains("exceeds") || err.contains("limit"),
            "unexpected oversized error: {err}"
        );

        let (selected, skipped) = resolve_config_file_selection(
            None,
            Some(std::ffi::OsStr::new("")),
            dir.path(),
            Some(dir.path()),
        );
        assert_eq!(selected, None, "empty RUSTY_GRID_CONFIG must be ignored");
        assert_eq!(skipped, None);

        let err = load_config_file(Some(dir.path()))
            .expect_err("directory config path must be rejected")
            .to_string();
        assert!(
            err.contains("not a regular file"),
            "unexpected directory error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bug96_load_config_file_rejects_symlinks_dangling_links_dirs_and_fifos() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("real.toml");
        std::fs::write(&target, "[worker]\nmaster = \"127.0.0.1:9000\"\n").expect("write target");

        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&target, &link).expect("create file symlink");
        let err = load_config_file(Some(&link))
            .expect_err("symlinked config file must be rejected")
            .to_string();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected symlink error: {err}"
        );

        // Trailing separator on a symlink must still be rejected as a symlink.
        let link_trailing = PathBuf::from(format!("{}/", link.display()));
        let err = load_config_file(Some(&link_trailing))
            .expect_err("trailing-sep symlinked config file must be rejected")
            .to_string();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected trailing-sep symlink error: {err}"
        );

        let dangling = dir.path().join("dangling.toml");
        std::os::unix::fs::symlink(dir.path().join("missing.toml"), &dangling)
            .expect("create dangling symlink");
        let err = load_config_file(Some(&dangling))
            .expect_err("dangling symlink config file must be rejected")
            .to_string();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "dangling symlink must not be masked as not found: {err}"
        );

        // Auto-discovered dangling symlink under OXIDESWARM_HOME must be selected and rejected.
        let ox_home = tempfile::tempdir().expect("tempdir ox_home");
        let home_link = ox_home.path().join("rusty-grid.toml");
        std::os::unix::fs::symlink(ox_home.path().join("missing.toml"), &home_link)
            .expect("create dangling home link");
        let (selected, _) =
            resolve_config_file_selection(None, None, dir.path(), Some(ox_home.path()));
        assert_eq!(
            selected.as_deref(),
            Some(home_link.as_path()),
            "dangling auto-discovered config link must be surfaced for fail-closed rejection"
        );
        let err = load_config_file_with(None, None, dir.path(), Some(ox_home.path()))
            .expect_err("auto-discovered dangling symlink must fail closed")
            .to_string();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected auto-discovered dangling symlink error: {err}"
        );

        // Symlinked OXIDESWARM_HOME directory (including with trailing slash) must be rejected.
        let real_home = tempfile::tempdir().expect("tempdir real_home");
        std::fs::write(
            real_home.path().join("rusty-grid.toml"),
            "[worker]\nmaster = \"127.0.0.1:9001\"\n",
        )
        .expect("write real home config");
        let linked_home = dir.path().join("linked_home");
        std::os::unix::fs::symlink(real_home.path(), &linked_home).expect("symlink home dir");
        let linked_home_trailing = PathBuf::from(format!("{}/", linked_home.display()));
        let err = load_config_file_with(None, None, dir.path(), Some(&linked_home_trailing))
            .expect_err("symlinked auto-config dir must be rejected")
            .to_string();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected symlinked dir error: {err}"
        );

        // Working-directory symlink pointing at user config must still trigger the skip notice.
        let cwd = tempfile::tempdir().expect("tempdir cwd");
        let cwd_link = cwd.path().join("rusty-grid.toml");
        std::os::unix::fs::symlink(real_home.path().join("rusty-grid.toml"), &cwd_link)
            .expect("symlink cwd config");
        let (selected, skipped) =
            resolve_config_file_selection(None, None, cwd.path(), Some(real_home.path()));
        assert_eq!(
            selected.as_deref(),
            Some(real_home.path().join("rusty-grid.toml").as_path())
        );
        assert_eq!(
            skipped,
            Some("rusty-grid.toml"),
            "working-directory symlink must not suppress the skip notice"
        );

        // Unix FIFO must be rejected immediately without blocking.
        let fifo = dir.path().join("config.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status:?}");
        let err = load_config_file(Some(&fifo))
            .expect_err("FIFO config path must be rejected without blocking")
            .to_string();
        assert!(
            err.contains("not a regular file"),
            "unexpected FIFO error: {err}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn bug96_load_config_file_rejects_windows_reparse_point_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real_home = dir.path().join("real_home");
        std::fs::create_dir(&real_home).expect("create real_home");
        std::fs::write(
            real_home.join("rusty-grid.toml"),
            "[worker]\nmaster = \"127.0.0.1:9001\"\n",
        )
        .expect("write real home config");
        let junction = dir.path().join("home_junction");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&real_home)
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J failed: {status:?}");

        let err = load_config_file_with(None, None, dir.path(), Some(&junction))
            .expect_err("reparse-point auto-config dir must be rejected")
            .to_string();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected reparse-point dir error: {err}"
        );
    }
}
