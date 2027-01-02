//! Shared master-handover state, refusal texts, parsers, and store-blocking header (design 0127).
//!
//! Used by both `HAND-2` (the `oxideswarm handover` commands and state-directory commit) and
//! `HAND-3` (the signpost listener, `master-epoch=<n>` announcements, and worker/client following)
//! without altering the wire protocol (`protocol.rs` stays at protocol 12).

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
#[cfg(not(windows))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::fs_safety::is_link_or_reparse;
use crate::protocol::PROTOCOL_VERSION_CURRENT;

/// File name of the handover state record inside `--state-dir` (design 0127 D5).
pub const HANDOVER_STATE_FILE: &str = "handover.json";

/// File name written inside `--state-dir` to ask a running master to stop cleanly for handover
/// (design 0127 D4).
pub const HANDOVER_REQUEST_FILE: &str = "handover.request";

/// Supported schema version for [`HandoverState`] (`handover.json`).
pub const HANDOVER_STATE_VERSION: u32 = 1;

/// Maximum byte size accepted when reading `handover.json`.
pub const MAX_HANDOVER_STATE_BYTES: u64 = 64 * 1024;

/// Maximum number of target addresses allowed in `moved_to` and `[oxs-moved v1 ...]` (design 0127 D6).
pub const MAX_MOVED_TO_ADDRS: usize = 4;

/// Maximum number of master redirects a worker or client may follow per minute (design 0127 D6).
pub const MAX_MOVES_PER_MINUTE: usize = 3;

/// Maximum allowed byte length of one `host:port` target address.
pub const MAX_TARGET_ADDR_BYTES: usize = 255;

/// Store format version written into `snapshot.bin` at commit time so every release refuses to
/// start a moved state directory as an active master (design 0127 D5).
pub const BLOCKING_STORE_FORMAT_VERSION: u32 = 0xFFFF_FFFF;

/// Magic bytes at the start of `snapshot.bin` (matching `rusty_grid_master::store::SNAPSHOT_MAGIC`).
pub const SNAPSHOT_MAGIC: &[u8; 8] = b"OXSWSNP1";

/// Length of a task-store file header in bytes (matching `rusty_grid_master::store::HEADER_LEN`).
pub const STORE_HEADER_LEN: usize = 24;

/// Prefix of the `RegisterAck` feature token announcing the master's handover epoch (design 0127 D5).
pub const MASTER_EPOCH_FEATURE_PREFIX: &str = "master-epoch=";

/// Prefix of the `RegisterAck` feature list (`master_features::PREFIX` in `protocol.rs`).
const REGISTER_FEATURES_PREFIX: &str = "features=";

/// Machine-readable trailing tag prefix for a committed move refusal (design 0127 D6).
pub const MOVED_TAG_PREFIX: &str = "[oxs-moved v1 ";

/// Machine-readable trailing tag for an in-progress move refusal (design 0127 D6).
pub const MOVING_TAG: &str = "[oxs-moving v1]";

/// Exact refusal text answered during steps 4 and 5 while the master is moving (design 0127 D6).
pub const MOVING_REFUSAL_TEXT: &str = "The master is moving, trying again. [oxs-moving v1]";

/// Domain-separation prefix for SPAKE2 handover labels so an invite code can never start a
/// handover (design 0127 D2).
pub const HANDOVER_PAIR_DOMAIN_PREFIX: &str = "oxs-handover-";

/// File name of the persisted signpost seen-workers table inside `--state-dir` (design 0127 D7).
pub const HANDOVER_SEEN_FILE: &str = "handover_seen.json";

/// Supported schema version for [`HandoverSeenWorkers`] (`handover_seen.json`).
pub const HANDOVER_SEEN_VERSION: u32 = 1;

/// Maximum worker IDs kept in `handover_seen.json` (oldest evicted first).
pub const MAX_HANDOVER_SEEN_WORKERS: usize = 4096;

/// Maximum byte size accepted when reading `handover_seen.json`.
pub const MAX_HANDOVER_SEEN_BYTES: u64 = 512 * 1024;
#[cfg(not(windows))]
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns the backup filename for a moved snapshot (`snapshot.moved-<epoch>.bin`, design 0127 D5).
pub fn moved_snapshot_filename(epoch: u64) -> String {
    format!("snapshot.moved-{epoch}.bin")
}

/// Returns the sibling staging path `<state_dir>.incoming-<epoch>` used during `handover take`
/// (design 0127 D3), or `None` if `state_dir` has no final path component.
pub fn incoming_state_dir_path(state_dir: &Path, epoch: u64) -> Option<PathBuf> {
    let name = state_dir.file_name()?.to_string_lossy();
    let incoming_name = format!("{name}.incoming-{epoch}");
    Some(match state_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(incoming_name),
        _ => PathBuf::from(incoming_name),
    })
}

/// Current UTC time as Unix epoch seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Lifecycle role recorded in `handover.json` (design 0127 D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HandoverRole {
    /// Normal active master state directory.
    Active,
    /// Staged or interrupted `handover take`; `oxideswarm master` refuses to start and names
    /// `handover take --finish`.
    Incoming,
    /// Committed move to another machine; `oxideswarm master` starts the signpost instead of an
    /// active master.
    Moved,
}

impl HandoverRole {
    /// Canonical lowercase name as written in `handover.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Incoming => "incoming",
            Self::Moved => "moved",
        }
    }
}

impl fmt::Display for HandoverRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Persisted handover metadata stored in `<state_dir>/handover.json` (design 0127 D5).
///
/// Absence of `handover.json` is equivalent to [`HandoverState::default_active`] (`epoch = 0`,
/// `role = HandoverRole::Active`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverState {
    /// Schema version (must be [`HANDOVER_STATE_VERSION`]).
    pub version: u32,
    /// Monotonic handover epoch (`0` before any handover; incremented on each move).
    pub epoch: u64,
    /// Current role of this state directory.
    pub role: HandoverRole,
    /// Target `host:port` addresses of the new master (`1..=4` when `role == Moved`, empty
    /// otherwise).
    #[serde(default)]
    pub moved_to: Vec<String>,
    /// Unix timestamp in seconds when this state was written (`0` for synthesized default).
    #[serde(default)]
    pub at: u64,
}

/// Parsed payload of a committed-move refusal tag `[oxs-moved v1 epoch=<N> to=<ADDRS>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedNotice {
    /// Target master epoch (`>= 1`).
    pub epoch: u64,
    /// Non-empty list of unique validated `host:port` addresses (`1..=4`).
    pub to: Vec<String>,
}

/// Machine-readable handover signal parsed from a signpost or master refusal string (design 0127 D6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoverNotice {
    /// The master is mid-handover (steps 4-5): retry without expiring the resume window.
    Moving,
    /// The master committed a move to a new address at a higher epoch.
    Moved(MovedNotice),
}

/// Errors produced when validating, reading, writing, or formatting handover state and notices.
#[derive(Debug, thiserror::Error)]
pub enum HandoverError {
    #[error("unsupported handover.json version {0} (expected {HANDOVER_STATE_VERSION})")]
    UnsupportedVersion(u32),
    #[error("moved handover state requires epoch >= 1, got {0}")]
    InvalidEpoch(u64),
    #[error("moved handover state requires at least one target address")]
    EmptyMovedTo,
    #[error("too many handover target addresses ({count}; maximum is {max})")]
    TooManyAddresses { count: usize, max: usize },
    #[error("invalid handover target address '{addr}': {reason}")]
    InvalidAddress { addr: String, reason: &'static str },
    #[error("duplicate handover target address '{0}'")]
    DuplicateAddress(String),
    #[error("handover role '{0}' must not carry moved_to addresses")]
    UnexpectedMovedToForRole(HandoverRole),
    #[error("refusing to access symlink or reparse point: {}", .0.display())]
    UnsafePath(PathBuf),
    #[error("{} exceeds maximum handover.json size of {max} bytes", .path.display())]
    FileTooLarge { path: PathBuf, max: u64 },
    #[error("invalid handover.json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("failed to {op} {}: {source}", .path.display())]
    Io {
        path: PathBuf,
        op: &'static str,
        #[source]
        source: io::Error,
    },
}

impl HandoverState {
    /// Synthesized state when `handover.json` does not exist yet (`epoch = 0`, `role = active`).
    pub fn default_active() -> Self {
        Self {
            version: HANDOVER_STATE_VERSION,
            epoch: 0,
            role: HandoverRole::Active,
            moved_to: Vec::new(),
            at: 0,
        }
    }

    /// Constructs a validated `active` state record.
    pub fn active(epoch: u64, at: u64) -> Self {
        Self {
            version: HANDOVER_STATE_VERSION,
            epoch,
            role: HandoverRole::Active,
            moved_to: Vec::new(),
            at,
        }
    }

    /// Constructs a validated `incoming` state record.
    pub fn incoming(epoch: u64, at: u64) -> Self {
        Self {
            version: HANDOVER_STATE_VERSION,
            epoch,
            role: HandoverRole::Incoming,
            moved_to: Vec::new(),
            at,
        }
    }

    /// Constructs and validates a `moved` state record (`epoch >= 1`, `1..=4` unique valid
    /// `host:port` addresses).
    pub fn moved(epoch: u64, moved_to: Vec<String>, at: u64) -> Result<Self, HandoverError> {
        let state = Self {
            version: HANDOVER_STATE_VERSION,
            epoch,
            role: HandoverRole::Moved,
            moved_to,
            at,
        };
        state.validate()?;
        Ok(state)
    }

    /// Validates schema version, role invariants, epoch, and target addresses.
    pub fn validate(&self) -> Result<(), HandoverError> {
        if self.version != HANDOVER_STATE_VERSION {
            return Err(HandoverError::UnsupportedVersion(self.version));
        }
        match self.role {
            HandoverRole::Moved => {
                if self.epoch == 0 {
                    return Err(HandoverError::InvalidEpoch(self.epoch));
                }
                validate_target_addr_list(&self.moved_to)?;
            }
            HandoverRole::Active | HandoverRole::Incoming => {
                if !self.moved_to.is_empty() {
                    return Err(HandoverError::UnexpectedMovedToForRole(self.role));
                }
            }
        }
        Ok(())
    }

    /// Loads `<state_dir>/handover.json`, returning [`HandoverState::default_active`] when the
    /// file does not exist.
    pub fn load(state_dir: &Path) -> Result<Self, HandoverError> {
        reject_link_if_present(state_dir)?;
        Self::load_file(&state_dir.join(HANDOVER_STATE_FILE))
    }

    /// Loads a `handover.json` file at `path`, returning [`HandoverState::default_active`] when
    /// the file does not exist.
    pub fn load_file(path: &Path) -> Result<Self, HandoverError> {
        reject_link_if_present(path)?;
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = match opts.open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default_active()),
            Err(e) => {
                return Err(HandoverError::Io {
                    path: path.to_path_buf(),
                    op: "open",
                    source: e,
                });
            }
        };
        let meta = file.metadata().map_err(|source| HandoverError::Io {
            path: path.to_path_buf(),
            op: "inspect",
            source,
        })?;
        if !meta.is_file() || is_link_or_reparse(&meta) {
            return Err(HandoverError::UnsafePath(path.to_path_buf()));
        }
        let mut bytes = Vec::new();
        file.take(MAX_HANDOVER_STATE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| HandoverError::Io {
                path: path.to_path_buf(),
                op: "read",
                source,
            })?;
        if (bytes.len() as u64) > MAX_HANDOVER_STATE_BYTES {
            return Err(HandoverError::FileTooLarge {
                path: path.to_path_buf(),
                max: MAX_HANDOVER_STATE_BYTES,
            });
        }
        let state: Self = serde_json::from_slice(&bytes)?;
        state.validate()?;
        Ok(state)
    }

    /// Atomically writes and syncs `<state_dir>/handover.json` with private permissions (mode
    /// `0600` on Unix, protected DACL on Windows).
    pub fn save(&self, state_dir: &Path) -> Result<(), HandoverError> {
        reject_link_if_present(state_dir)?;
        self.save_file(&state_dir.join(HANDOVER_STATE_FILE))
    }

    /// Atomically writes and syncs `handover.json` at `path` with private permissions.
    ///
    /// On Unix, writes a mode-`0600` temp file in the parent directory, calls `sync_all()` on the
    /// file, renames it over `path`, and opens + calls `sync_all()` on the parent directory (a
    /// failed directory sync is returned as an error because `role: moved` is the handover commit
    /// point).
    ///
    /// On Windows, delegates to [`crate::private_file::write_private_replace_durable`], which
    /// writes a protected-DACL temp file, calls `sync_all()` (`FlushFileBuffers`), closes it,
    /// replaces `path` via `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` so
    /// the rename is flushed to disk before returning, and then reopens `path` (refusing reparse
    /// points) and calls `sync_all()` again, returning every error.
    pub fn save_file(&self, path: &Path) -> Result<(), HandoverError> {
        self.validate()?;
        let mut data = serde_json::to_vec_pretty(self)?;
        data.push(b'\n');
        write_private_atomic_bytes(path, &data)
    }
}

/// Persisted table of workers that have contacted the handover signpost, stored in
/// `<state_dir>/handover_seen.json` so `oxideswarm handover status` can inspect it from another
/// process (design 0127 D7).
///
/// JSON schema (`version = 1`):
/// ```json
/// {
///   "version": 1,
///   "seen_workers": {
///     "<worker-uuid>": 1798900000
///   }
/// }
/// ```
/// Entries map each worker UUID to its last-seen UTC Unix timestamp in seconds and are capped at
/// [`MAX_HANDOVER_SEEN_WORKERS`] (4,096), evicting the oldest entries first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverSeenWorkers {
    pub version: u32,
    #[serde(default)]
    pub seen_workers: BTreeMap<Uuid, u64>,
}

impl Default for HandoverSeenWorkers {
    fn default() -> Self {
        Self {
            version: HANDOVER_SEEN_VERSION,
            seen_workers: BTreeMap::new(),
        }
    }
}

impl HandoverSeenWorkers {
    /// Creates an empty `version = 1` seen-workers table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a worker contact timestamp and enforces the [`MAX_HANDOVER_SEEN_WORKERS`] cap,
    /// evicting the oldest entries first.
    pub fn record(&mut self, worker_id: Uuid, seen_at_unix_secs: u64) {
        if worker_id.is_nil() {
            return;
        }
        self.seen_workers.insert(worker_id, seen_at_unix_secs);
        self.enforce_cap();
    }

    /// Trims the table down to at most [`MAX_HANDOVER_SEEN_WORKERS`] entries by removing the
    /// smallest `(timestamp, uuid)` pairs first.
    pub fn enforce_cap(&mut self) {
        while self.seen_workers.len() > MAX_HANDOVER_SEEN_WORKERS {
            let Some((&oldest_id, _)) = self.seen_workers.iter().min_by_key(|(&id, &ts)| (ts, id))
            else {
                break;
            };
            self.seen_workers.remove(&oldest_id);
        }
    }

    /// Loads `<state_dir>/handover_seen.json`, returning an empty table if the file is absent.
    pub fn load(state_dir: &Path) -> Result<Self, HandoverError> {
        let path = state_dir.join(HANDOVER_SEEN_FILE);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(source) => {
                return Err(HandoverError::Io {
                    path,
                    op: "stat",
                    source,
                });
            }
        };
        if is_link_or_reparse(&meta) {
            return Err(HandoverError::UnsafePath(path));
        }
        if meta.len() > MAX_HANDOVER_SEEN_BYTES {
            return Err(HandoverError::FileTooLarge {
                path,
                max: MAX_HANDOVER_SEEN_BYTES,
            });
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(&path).map_err(|source| HandoverError::Io {
            path: path.clone(),
            op: "open",
            source,
        })?;
        let mut bytes = Vec::new();
        file.take(MAX_HANDOVER_SEEN_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| HandoverError::Io {
                path: path.clone(),
                op: "read",
                source,
            })?;
        if bytes.len() as u64 > MAX_HANDOVER_SEEN_BYTES {
            return Err(HandoverError::FileTooLarge {
                path,
                max: MAX_HANDOVER_SEEN_BYTES,
            });
        }
        let mut table: Self = serde_json::from_slice(&bytes)?;
        if table.version != HANDOVER_SEEN_VERSION {
            return Err(HandoverError::UnsupportedVersion(table.version));
        }
        table.seen_workers.retain(|id, _| !id.is_nil());
        table.enforce_cap();
        Ok(table)
    }

    /// Atomically saves `<state_dir>/handover_seen.json` as a private (`0600`) file.
    pub fn save(&self, state_dir: &Path) -> Result<(), HandoverError> {
        let mut normalized = self.clone();
        normalized.version = HANDOVER_SEEN_VERSION;
        normalized.seen_workers.retain(|id, _| !id.is_nil());
        normalized.enforce_cap();
        let path = state_dir.join(HANDOVER_SEEN_FILE);
        let mut data = serde_json::to_vec_pretty(&normalized)?;
        data.push(b'\n');
        write_private_atomic_bytes(&path, &data)
    }
}

/// Ensures `<state_dir>/snapshot.bin` starts with the `0xFFFF_FFFF` blocking header when
/// `handover.json` is already `role: moved` (closes the D5 crash-recovery window between commit
/// steps 2 and 3). Returns `Ok(true)` if the blocking header was written, `Ok(false)` if it was
/// already in place.
pub fn ensure_blocking_snapshot_header(
    state_dir: &Path,
    epoch: u64,
) -> Result<bool, HandoverError> {
    let snapshot_path = state_dir.join("snapshot.bin");
    reject_link_if_present(state_dir)?;
    reject_link_if_present(&snapshot_path)?;

    let mut existing_head = [0u8; STORE_HEADER_LEN];
    let mut has_existing = false;
    match fs::File::open(&snapshot_path) {
        Ok(mut f) => {
            has_existing = true;
            if f.read_exact(&mut existing_head).is_ok()
                && is_blocking_snapshot_header(&existing_head)
            {
                return Ok(false);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(HandoverError::Io {
                path: snapshot_path,
                op: "open",
                source,
            });
        }
    }

    if has_existing {
        let backup_path = state_dir.join(moved_snapshot_filename(epoch));
        reject_link_if_present(&backup_path)?;
        if !backup_path.exists() {
            fs::rename(&snapshot_path, &backup_path).map_err(|source| HandoverError::Io {
                path: backup_path,
                op: "backup snapshot",
                source,
            })?;
        }
    }

    let header = blocking_snapshot_header(epoch);
    write_private_atomic_bytes(&snapshot_path, &header)?;
    Ok(true)
}

fn write_private_atomic_bytes(path: &Path, data: &[u8]) -> Result<(), HandoverError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    reject_link_if_present(parent)?;
    reject_link_if_present(path)?;

    #[cfg(windows)]
    {
        crate::private_file::write_private_replace_durable(path, data).map_err(|source| {
            HandoverError::Io {
                path: path.to_path_buf(),
                op: "write",
                source,
            }
        })?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        write_private_atomic_unix(path, parent, data)
    }
}

fn reject_link_if_present(path: &Path) -> Result<(), HandoverError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_link_or_reparse(&meta) => Err(HandoverError::UnsafePath(path.to_path_buf())),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(HandoverError::Io {
            path: path.to_path_buf(),
            op: "stat",
            source,
        }),
    }
}

#[cfg(not(windows))]
fn write_private_atomic_unix(path: &Path, parent: &Path, data: &[u8]) -> Result<(), HandoverError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let base_name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| HANDOVER_STATE_FILE.into());
    let tmp = parent.join(format!(".{base_name}.tmp.{}.{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp);

    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let mut file = opts.open(&tmp).map_err(|source| HandoverError::Io {
        path: tmp.clone(),
        op: "create",
        source,
    })?;
    let write_res = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|source| HandoverError::Io {
            path: tmp.clone(),
            op: "write",
            source,
        });
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = reject_link_if_present(parent).and_then(|()| reject_link_if_present(path)) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(source) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(HandoverError::Io {
            path: path.to_path_buf(),
            op: "install",
            source,
        });
    }
    // Sync the parent directory so the rename survives a power loss. For `role: moved` this is
    // the handover commit point, so a failed directory open or sync must fail the commit.
    let mut dir_opts = OpenOptions::new();
    dir_opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let dir_file = dir_opts.open(parent).map_err(|source| HandoverError::Io {
        path: parent.to_path_buf(),
        op: "open parent directory",
        source,
    })?;
    dir_file.sync_all().map_err(|source| HandoverError::Io {
        path: parent.to_path_buf(),
        op: "sync parent directory",
        source,
    })?;
    Ok(())
}

/// Builds the 24-byte blocking `snapshot.bin` header written at handover commit time so every
/// OxideSwarm release refuses to open the moved state directory as an active master
/// (`store_format_version = 0xFFFF_FFFF`, design 0127 D5).
pub fn blocking_snapshot_header(generation: u64) -> [u8; STORE_HEADER_LEN] {
    let mut h = [0u8; STORE_HEADER_LEN];
    h[..8].copy_from_slice(SNAPSHOT_MAGIC);
    h[8..12].copy_from_slice(&BLOCKING_STORE_FORMAT_VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&PROTOCOL_VERSION_CURRENT.to_le_bytes());
    h[16..24].copy_from_slice(&generation.to_le_bytes());
    h
}

/// Returns `true` when `bytes` begins with a blocking handover snapshot header
/// (`OXSWSNP1` + `0xFFFF_FFFF`).
pub fn is_blocking_snapshot_header(bytes: &[u8]) -> bool {
    if bytes.len() < STORE_HEADER_LEN || &bytes[..8] != SNAPSHOT_MAGIC {
        return false;
    }
    let format = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    format == BLOCKING_STORE_FORMAT_VERSION
}

/// Formats the `master-epoch=<epoch>` token announced in `RegisterAck.message` (design 0127 D5).
pub fn master_epoch_feature(epoch: u64) -> String {
    format!("{MASTER_EPOCH_FEATURE_PREFIX}{epoch}")
}

/// Parses `master-epoch=<epoch>` from a `RegisterAck.message` feature list (`features=...`),
/// returning `None` if absent or malformed.
pub fn parse_master_epoch(message: Option<&str>) -> Option<u64> {
    let list = message?.trim().strip_prefix(REGISTER_FEATURES_PREFIX)?;
    let raw = list
        .split(',')
        .find_map(|tok| tok.trim().strip_prefix(MASTER_EPOCH_FEATURE_PREFIX))?;
    parse_strict_u64(raw)
}

/// Validates one handover target address (`host:port` or `[ipv6]:port`).
///
/// Rejects whitespace, control characters, delimiters (`,`, `;`), empty host, port `0`,
/// unspecified wildcard IPs (`0.0.0.0`, `::`), and malformed hostnames or IPv6 literals.
pub fn validate_target_addr(addr: &str) -> Result<(), HandoverError> {
    if addr.is_empty() {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "address is empty",
        });
    }
    if addr.len() > MAX_TARGET_ADDR_BYTES {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "address exceeds 255 bytes",
        });
    }
    if addr
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || b == b',' || b == b';')
    {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "address contains forbidden whitespace, control, or delimiter characters",
        });
    }

    if let Ok(sock) = SocketAddr::from_str(addr) {
        if sock.port() == 0 {
            return Err(HandoverError::InvalidAddress {
                addr: addr.to_string(),
                reason: "port must be non-zero",
            });
        }
        if sock.ip().is_unspecified() {
            return Err(HandoverError::InvalidAddress {
                addr: addr.to_string(),
                reason: "unspecified wildcard address cannot be dialed",
            });
        }
        return Ok(());
    }

    if addr.starts_with('[') || addr.contains('[') || addr.contains(']') {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "invalid bracketed IPv6 host:port",
        });
    }

    let Some((host, port_str)) = addr.rsplit_once(':') else {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "missing :port",
        });
    };
    if host.contains(':') {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "unbracketed IPv6 address or extra ':'",
        });
    }
    let Some(port) = parse_strict_u16(port_str).filter(|&p| p != 0) else {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "invalid or zero port",
        });
    };
    let _ = port;
    if !is_valid_hostname(host) {
        return Err(HandoverError::InvalidAddress {
            addr: addr.to_string(),
            reason: "invalid host name",
        });
    }
    Ok(())
}

fn validate_target_addr_list(addrs: &[String]) -> Result<(), HandoverError> {
    if addrs.is_empty() {
        return Err(HandoverError::EmptyMovedTo);
    }
    if addrs.len() > MAX_MOVED_TO_ADDRS {
        return Err(HandoverError::TooManyAddresses {
            count: addrs.len(),
            max: MAX_MOVED_TO_ADDRS,
        });
    }
    let mut seen = HashSet::with_capacity(addrs.len());
    for addr in addrs {
        validate_target_addr(addr)?;
        if !seen.insert(addr.as_str()) {
            return Err(HandoverError::DuplicateAddress(addr.clone()));
        }
    }
    Ok(())
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return false;
    }
    let mut last_label = "";
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        last_label = label;
    }
    // Reject all-numeric final labels (e.g. malformed dotted-quad `999.999.999.999` that failed
    // `SocketAddr::from_str`); valid IPv4 addresses already succeeded via `SocketAddr`.
    !last_label.bytes().all(|b| b.is_ascii_digit())
}

fn parse_strict_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn parse_strict_u16(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok()
}

/// Formats the committed-move refusal text answered by the signpost (design 0127 D6):
///
/// `This master moved to <PRIMARY>. Start this machine with --master <PRIMARY>. [oxs-moved v1 epoch=<N> to=<ADDRS>]`
pub fn format_moved_refusal(epoch: u64, addrs: &[String]) -> Result<String, HandoverError> {
    if epoch == 0 {
        return Err(HandoverError::InvalidEpoch(epoch));
    }
    validate_target_addr_list(addrs)?;
    let primary = &addrs[0];
    let joined = addrs.join(",");
    Ok(format!(
        "This master moved to {primary}. Start this machine with --master {primary}. \
         {MOVED_TAG_PREFIX}epoch={epoch} to={joined}]"
    ))
}

/// Returns the in-progress move refusal text answered during steps 4 and 5 (design 0127 D6).
pub const fn format_moving_refusal() -> &'static str {
    MOVING_REFUSAL_TEXT
}

/// Parses a trailing `[oxs-moving v1]` or `[oxs-moved v1 epoch=<N> to=<ADDRS>]` handover notice
/// from a master or signpost refusal message (design 0127 D6).
///
/// Strict validation rules:
/// - The tag must appear at the end of `message` (ignoring trailing ASCII whitespace) and start
///   at the beginning of the string or after ASCII whitespace.
/// - `[oxs-moved v1 ...]` must contain exactly `epoch=<N>` (`N >= 1`, ASCII digits only) and
///   `to=<ADDRS>` (`1..=4` unique valid `host:port` addresses separated by `,`), with no extra or
///   duplicate keys.
pub fn parse_handover_notice(message: &str) -> Option<HandoverNotice> {
    let trimmed = message.trim_end_matches(|c: char| c.is_ascii_whitespace());
    if let Some(prefix) = trimmed.strip_suffix(MOVING_TAG) {
        if prefix.is_empty() || prefix.ends_with(|c: char| c.is_ascii_whitespace()) {
            return Some(HandoverNotice::Moving);
        }
        return None;
    }

    if !trimmed.ends_with(']') {
        return None;
    }
    let tag_start = trimmed.rfind(MOVED_TAG_PREFIX)?;
    if tag_start > 0 && !trimmed[..tag_start].ends_with(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let inner = &trimmed[tag_start + MOVED_TAG_PREFIX.len()..trimmed.len() - 1];
    let mut epoch: Option<u64> = None;
    let mut to: Option<Vec<String>> = None;

    for token in inner.split(' ') {
        if token.is_empty() {
            return None;
        }
        let (key, val) = token.split_once('=')?;
        match key {
            "epoch" => {
                if epoch.is_some() {
                    return None;
                }
                let parsed = parse_strict_u64(val)?;
                if parsed == 0 {
                    return None;
                }
                epoch = Some(parsed);
            }
            "to" => {
                if to.is_some() || val.is_empty() {
                    return None;
                }
                let addrs: Vec<String> = val.split(',').map(str::to_string).collect();
                validate_target_addr_list(&addrs).ok()?;
                to = Some(addrs);
            }
            _ => return None,
        }
    }

    Some(HandoverNotice::Moved(MovedNotice {
        epoch: epoch?,
        to: to?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_missing_handover_file_is_active_epoch_zero() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = HandoverState::load(dir.path()).expect("load missing");
        assert_eq!(state, HandoverState::default_active());
        assert_eq!(state.version, 1);
        assert_eq!(state.epoch, 0);
        assert_eq!(state.role, HandoverRole::Active);
        assert!(state.moved_to.is_empty());
        assert_eq!(state.at, 0);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: fsync on a directory is not supported")]
    fn handover_state_round_trips_all_roles_and_atomic_save() {
        let dir = tempfile::tempdir().expect("tempdir");

        let incoming = HandoverState::incoming(2, 1_798_900_000);
        incoming.save(dir.path()).expect("save incoming");
        let raw = fs::read_to_string(dir.path().join(HANDOVER_STATE_FILE)).expect("read json");
        assert!(raw.contains("\"role\": \"incoming\""), "raw={raw}");
        assert_eq!(
            HandoverState::load(dir.path()).expect("load incoming"),
            incoming
        );

        let moved = HandoverState::moved(
            3,
            vec!["192.0.2.10:8088".into(), "[::1]:8088".into()],
            1_798_900_010,
        )
        .expect("moved state");
        moved.save(dir.path()).expect("save moved");
        assert_eq!(HandoverState::load(dir.path()).expect("load moved"), moved);

        let active = HandoverState::active(3, 1_798_900_020);
        active.save(dir.path()).expect("save active");
        assert_eq!(
            HandoverState::load(dir.path()).expect("load active"),
            active
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(HANDOVER_STATE_FILE))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "handover.json must be mode 0600");
        }
    }

    #[test]
    fn handover_state_validation_rejects_invalid_combinations() {
        let bad_ver = HandoverState {
            version: 2,
            ..HandoverState::default_active()
        };
        assert!(matches!(
            bad_ver.validate(),
            Err(HandoverError::UnsupportedVersion(2))
        ));

        let moved_epoch_zero = HandoverState {
            version: 1,
            epoch: 0,
            role: HandoverRole::Moved,
            moved_to: vec!["192.0.2.10:8088".into()],
            at: 1,
        };
        assert!(matches!(
            moved_epoch_zero.validate(),
            Err(HandoverError::InvalidEpoch(0))
        ));

        let moved_empty = HandoverState::moved(1, vec![], 1);
        assert!(matches!(moved_empty, Err(HandoverError::EmptyMovedTo)));

        let moved_five = HandoverState::moved(
            1,
            vec![
                "192.0.2.1:8088".into(),
                "192.0.2.2:8088".into(),
                "192.0.2.3:8088".into(),
                "192.0.2.4:8088".into(),
                "192.0.2.5:8088".into(),
            ],
            1,
        );
        assert!(matches!(
            moved_five,
            Err(HandoverError::TooManyAddresses { count: 5, max: 4 })
        ));

        let active_with_addrs = HandoverState {
            version: 1,
            epoch: 1,
            role: HandoverRole::Active,
            moved_to: vec!["192.0.2.10:8088".into()],
            at: 1,
        };
        assert!(matches!(
            active_with_addrs.validate(),
            Err(HandoverError::UnexpectedMovedToForRole(
                HandoverRole::Active
            ))
        ));

        let dup = HandoverState::moved(
            1,
            vec!["192.0.2.10:8088".into(), "192.0.2.10:8088".into()],
            1,
        );
        assert!(matches!(dup, Err(HandoverError::DuplicateAddress(_))));
    }

    #[test]
    fn load_rejects_oversized_file_and_corrupt_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(HANDOVER_STATE_FILE);

        fs::write(&path, vec![b' '; (MAX_HANDOVER_STATE_BYTES + 1) as usize]).expect("write big");
        assert!(matches!(
            HandoverState::load(dir.path()),
            Err(HandoverError::FileTooLarge { .. })
        ));

        fs::write(&path, b"{not json").expect("write bad json");
        assert!(matches!(
            HandoverState::load(dir.path()),
            Err(HandoverError::Json(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn load_and_save_refuse_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real.json");
        fs::write(
            &real,
            r#"{"version":1,"epoch":0,"role":"active","moved_to":[],"at":0}"#,
        )
        .expect("write real");
        let link = dir.path().join(HANDOVER_STATE_FILE);
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        assert!(matches!(
            HandoverState::load(dir.path()),
            Err(HandoverError::UnsafePath(_))
        ));
        assert!(matches!(
            HandoverState::active(1, 10).save(dir.path()),
            Err(HandoverError::UnsafePath(_))
        ));
    }

    #[test]
    fn moved_refusal_matches_design_0127_d6_verbatim_and_round_trips() {
        let text = format_moved_refusal(3, &["192.0.2.10:8088".into()]).expect("format");
        assert_eq!(
            text,
            "This master moved to 192.0.2.10:8088. Start this machine with --master 192.0.2.10:8088. [oxs-moved v1 epoch=3 to=192.0.2.10:8088]"
        );
        assert_eq!(
            parse_handover_notice(&text),
            Some(HandoverNotice::Moved(MovedNotice {
                epoch: 3,
                to: vec!["192.0.2.10:8088".into()],
            }))
        );

        // Wrapped by an outer error message (e.g., RegistrationRejected).
        let wrapped = format!("Registration rejected: {text}");
        assert_eq!(
            parse_handover_notice(&wrapped),
            Some(HandoverNotice::Moved(MovedNotice {
                epoch: 3,
                to: vec!["192.0.2.10:8088".into()],
            }))
        );

        // Multi-address including IPv6 bracketed literal and hostname.
        let multi = vec![
            "192.0.2.10:8088".to_string(),
            "[2001:db8::1]:8088".to_string(),
            "master.lan:8088".to_string(),
            "[::1]:18088".to_string(),
        ];
        let text_multi = format_moved_refusal(42, &multi).expect("format multi");
        assert!(text_multi.starts_with(
            "This master moved to 192.0.2.10:8088. Start this machine with --master 192.0.2.10:8088. "
        ));
        assert_eq!(
            parse_handover_notice(&text_multi),
            Some(HandoverNotice::Moved(MovedNotice {
                epoch: 42,
                to: multi,
            }))
        );
    }

    #[test]
    fn moving_refusal_matches_design_0127_d6_verbatim_and_round_trips() {
        let text = format_moving_refusal();
        assert_eq!(text, "The master is moving, trying again. [oxs-moving v1]");
        assert_eq!(parse_handover_notice(text), Some(HandoverNotice::Moving));
        assert_eq!(
            parse_handover_notice(&format!("Registration rejected: {text}\n")),
            Some(HandoverNotice::Moving)
        );
    }

    #[test]
    fn parser_rejects_malformed_injected_and_out_of_bounds_notices() {
        let bad_cases = [
            "",
            "ordinary error",
            // Trailing text after tag
            "The master is moving, trying again. [oxs-moving v1] trailing",
            "Moved [oxs-moved v1 epoch=1 to=192.0.2.10:8088] extra",
            // Missing space before tag
            "error[oxs-moving v1]",
            "error[oxs-moved v1 epoch=1 to=192.0.2.10:8088]",
            // Wrong version
            "[oxs-moving v2]",
            "[oxs-moved v2 epoch=1 to=192.0.2.10:8088]",
            // Epoch 0, signed, overflow, non-numeric
            "[oxs-moved v1 epoch=0 to=192.0.2.10:8088]",
            "[oxs-moved v1 epoch=+1 to=192.0.2.10:8088]",
            "[oxs-moved v1 epoch=99999999999999999999999 to=192.0.2.10:8088]",
            "[oxs-moved v1 epoch=abc to=192.0.2.10:8088]",
            // Missing / duplicate / unknown fields
            "[oxs-moved v1 epoch=1]",
            "[oxs-moved v1 to=192.0.2.10:8088]",
            "[oxs-moved v1 epoch=1 epoch=2 to=192.0.2.10:8088]",
            "[oxs-moved v1 epoch=1 to=192.0.2.10:8088 foo=bar]",
            "[oxs-moved v1 epoch=1  to=192.0.2.10:8088]",
            // Invalid addresses: 0, 5, duplicate, wildcard, port 0, control/space, unbracketed IPv6, bogus quad
            "[oxs-moved v1 epoch=1 to=]",
            "[oxs-moved v1 epoch=1 to=192.0.2.1:8088,192.0.2.2:8088,192.0.2.3:8088,192.0.2.4:8088,192.0.2.5:8088]",
            "[oxs-moved v1 epoch=1 to=192.0.2.1:8088,192.0.2.1:8088]",
            "[oxs-moved v1 epoch=1 to=0.0.0.0:8088]",
            "[oxs-moved v1 epoch=1 to=[::]:8088]",
            "[oxs-moved v1 epoch=1 to=192.0.2.1:0]",
            "[oxs-moved v1 epoch=1 to=192.0.2.1:8088;evil]",
            "[oxs-moved v1 epoch=1 to=::1:8088]",
            "[oxs-moved v1 epoch=1 to=999.999.999.999:8088]",
            "[oxs-moved v1 epoch=1 to=192.0.2.1:8088\n]",
            "[oxs-moved v1 epoch=1 to=-bad.lan:8088]",
            "[oxs-moved v1 epoch=1 to=no-port]",
            // Unclosed bracket or trailing bracketed noise
            "[oxs-moved v1 epoch=1 to=192.0.2.10:8088",
            "[oxs-moved v1 epoch=1 to=192.0.2.10:8088] [junk]",
            "[oxs-moved v1 epoch=1 to=192.0.2.10:8088] [foo=bar]",
        ];
        for case in bad_cases {
            assert_eq!(
                parse_handover_notice(case),
                None,
                "expected None for malformed input: {case:?}"
            );
        }
    }

    #[test]
    fn blocking_snapshot_header_encodes_exact_24_byte_layout() {
        let header = blocking_snapshot_header(7);
        assert_eq!(header.len(), STORE_HEADER_LEN);
        assert_eq!(&header[..8], SNAPSHOT_MAGIC);
        assert_eq!(
            u32::from_le_bytes(header[8..12].try_into().unwrap()),
            BLOCKING_STORE_FORMAT_VERSION
        );
        assert_eq!(
            u32::from_le_bytes(header[12..16].try_into().unwrap()),
            PROTOCOL_VERSION_CURRENT
        );
        assert_eq!(u64::from_le_bytes(header[16..24].try_into().unwrap()), 7);
        assert!(is_blocking_snapshot_header(&header));

        let mut normal = header;
        normal[8..12].copy_from_slice(&6u32.to_le_bytes());
        assert!(!is_blocking_snapshot_header(&normal));
        assert!(!is_blocking_snapshot_header(&header[..23]));
    }

    #[test]
    fn master_epoch_feature_round_trips_and_rejects_malformed() {
        assert_eq!(master_epoch_feature(0), "master-epoch=0");
        assert_eq!(master_epoch_feature(5), "master-epoch=5");

        let msg = "features=mobile-telemetry,blobs,session-resume=30,master-epoch=5";
        assert_eq!(parse_master_epoch(Some(msg)), Some(5));
        assert_eq!(parse_master_epoch(Some("features=master-epoch=0")), Some(0));
        assert_eq!(parse_master_epoch(Some("features=mobile-telemetry")), None);
        assert_eq!(parse_master_epoch(Some("master-epoch=5")), None);
        assert_eq!(parse_master_epoch(Some("features=master-epoch=+5")), None);
        assert_eq!(parse_master_epoch(Some("features=master-epoch=bad")), None);
        assert_eq!(parse_master_epoch(None), None);
    }

    #[test]
    fn path_helpers_match_design_0127_conventions() {
        assert_eq!(moved_snapshot_filename(3), "snapshot.moved-3.bin");
        assert_eq!(
            incoming_state_dir_path(Path::new("/var/lib/oxs/state"), 4),
            Some(PathBuf::from("/var/lib/oxs/state.incoming-4"))
        );
        assert_eq!(
            incoming_state_dir_path(Path::new("state"), 1),
            Some(PathBuf::from("state.incoming-1"))
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: fsync on a directory is not supported")]
    fn seen_workers_round_trips_and_evicts_oldest_above_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(HandoverSeenWorkers::load(dir.path())
            .expect("missing")
            .seen_workers
            .is_empty());

        let mut table = HandoverSeenWorkers::new();
        let oldest = Uuid::from_u128(1);
        let newest = Uuid::from_u128(5000);
        table.record(oldest, 10);
        for i in 2..=(MAX_HANDOVER_SEEN_WORKERS as u128 + 2) {
            table.record(Uuid::from_u128(i), 100 + i as u64);
        }
        table.record(newest, 99_999);
        assert_eq!(table.seen_workers.len(), MAX_HANDOVER_SEEN_WORKERS);
        assert!(
            !table.seen_workers.contains_key(&oldest),
            "oldest entry must be evicted once cap is exceeded"
        );
        assert_eq!(table.seen_workers.get(&newest), Some(&99_999));

        table.save(dir.path()).expect("save seen workers");
        let loaded = HandoverSeenWorkers::load(dir.path()).expect("reload seen workers");
        assert_eq!(loaded, table);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: fsync on a directory is not supported")]
    fn ensure_blocking_snapshot_header_recovers_missing_or_unblocked_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let snap = dir.path().join("snapshot.bin");
        let mut live_snap = vec![0u8; 48];
        live_snap[..8].copy_from_slice(SNAPSHOT_MAGIC);
        live_snap[8..12].copy_from_slice(&6u32.to_le_bytes());
        fs::write(&snap, &live_snap).expect("write live snapshot");

        assert!(ensure_blocking_snapshot_header(dir.path(), 2).expect("recover"));
        let replaced = fs::read(&snap).expect("read replaced");
        assert!(is_blocking_snapshot_header(&replaced));
        assert_eq!(
            fs::read(dir.path().join(moved_snapshot_filename(2))).expect("backup exists"),
            live_snap
        );
        // Second call is a no-op once the blocking header is present.
        assert!(!ensure_blocking_snapshot_header(dir.path(), 2).expect("idempotent"));
    }
}
