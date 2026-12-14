//! Sandbox directory management, path traversal isolation, and POSIX permissions.

use std::path::{Component, Path, PathBuf};
use tracing::{debug, warn};

use rusty_grid_core::task::{
    StagedFile, TaskId, MAX_AGGREGATE_STAGED_BYTES, MAX_STAGED_FILE_BYTES,
};

/// Windows reserved DOS device names that cannot be created or accessed as files.
pub const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Normalizes a relative path string into a canonical forward-slash separated path,
/// enforcing strict isolation boundaries:
/// - Rejects path traversal (`..`)
/// - Rejects absolute paths (`/`, `\`, drive letters `C:`)
/// - Rejects colons / alternate data streams (`:`)
/// - Rejects null bytes (`\0`)
/// - Rejects Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`)
/// - Normalizes Windows backslashes `\` to `/`
pub fn normalize_relative_path_str(raw: &str) -> Result<String, SandboxError> {
    let trimmed_raw = raw.trim();
    if trimmed_raw.is_empty() {
        return Err(SandboxError::PathTraversal {
            task_id: TaskId::default(),
            path: raw.to_string(),
            reason: "Empty path is prohibited".to_string(),
        });
    }

    if raw.contains('\0') {
        return Err(SandboxError::PathTraversal {
            task_id: TaskId::default(),
            path: raw.to_string(),
            reason: "Path contains illegal null byte".to_string(),
        });
    }

    // Prohibit leading slashes (absolute paths on Unix or Windows UNC)
    if trimmed_raw.starts_with('/') || trimmed_raw.starts_with('\\') {
        return Err(SandboxError::PathTraversal {
            task_id: TaskId::default(),
            path: raw.to_string(),
            reason: "Absolute paths with leading slash are prohibited".to_string(),
        });
    }

    // Prohibit Windows drive letters, alternate data streams (ADS), or colons
    if raw.contains(':') {
        return Err(SandboxError::PathTraversal {
            task_id: TaskId::default(),
            path: raw.to_string(),
            reason: "Colons and drive prefixes are prohibited in relative paths".to_string(),
        });
    }

    // Normalize backslashes to forward slashes
    let normalized = trimmed_raw.replace('\\', "/");

    let mut segments = Vec::new();
    for segment in normalized.split('/') {
        let seg_trimmed = segment.trim();
        if seg_trimmed.is_empty() || seg_trimmed == "." {
            continue;
        }
        if seg_trimmed == ".." {
            return Err(SandboxError::PathTraversal {
                task_id: TaskId::default(),
                path: raw.to_string(),
                reason: "Path traversal '..' component detected".to_string(),
            });
        }

        // Check for segments consisting solely of dots and/or spaces (e.g. "...", "....")
        let cleaned = seg_trimmed.trim_end_matches([' ', '.']);
        if cleaned.is_empty() {
            return Err(SandboxError::PathTraversal {
                task_id: TaskId::default(),
                path: raw.to_string(),
                reason: format!(
                    "Illegal path component '{seg_trimmed}' consisting only of dots/spaces"
                ),
            });
        }

        // Check for Windows reserved DOS device names:
        // Strip trailing spaces and dots which Windows Win32 API strips
        let stem = cleaned
            .split('.')
            .next()
            .unwrap_or(cleaned)
            .trim_end_matches([' ', '.'])
            .to_ascii_uppercase();
        if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
            return Err(SandboxError::PathTraversal {
                task_id: TaskId::default(),
                path: raw.to_string(),
                reason: format!("Windows reserved device name '{seg_trimmed}' is prohibited"),
            });
        }

        segments.push(seg_trimmed);
    }

    if segments.is_empty() {
        return Err(SandboxError::PathTraversal {
            task_id: TaskId::default(),
            path: raw.to_string(),
            reason: "Path resolves to empty root".to_string(),
        });
    }

    Ok(segments.join("/"))
}

/// Validates that a requested path does not escape the sandbox root directory.
pub fn sanitize_relative_path(base_dir: &Path, rel_path: &Path) -> Result<PathBuf, SandboxError> {
    if rel_path.is_absolute() {
        return Err(SandboxError::PathTraversal {
            task_id: TaskId::default(),
            path: rel_path.display().to_string(),
            reason: "Absolute paths are prohibited in sandbox".to_string(),
        });
    }

    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SandboxError::PathTraversal {
                    task_id: TaskId::default(),
                    path: rel_path.display().to_string(),
                    reason: "Path traversal '..' component detected".to_string(),
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(SandboxError::PathTraversal {
                    task_id: TaskId::default(),
                    path: rel_path.display().to_string(),
                    reason: "Root or drive prefix detected in relative path".to_string(),
                });
            }
        }
    }

    let raw_str = rel_path
        .to_str()
        .ok_or_else(|| SandboxError::PathTraversal {
            task_id: TaskId::default(),
            path: rel_path.display().to_string(),
            reason: "Path contains non-UTF-8 characters".to_string(),
        })?;

    let normalized = normalize_relative_path_str(raw_str)?;
    Ok(base_dir.join(normalized))
}

/// Environment variable that names the sandbox base directory itself (task sandboxes are created
/// directly inside it).
pub const SANDBOX_BASE_DIR_ENV: &str = "RUSTY_GRID_SANDBOX_BASE_DIR";

/// Configuration options for worker sandbox environment.
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Base directory where per-task sandbox folders are placed.
    pub base_dir: PathBuf,
    /// If true, sandbox directories are preserved after task completion for debugging.
    pub keep_sandboxes: bool,
    /// The `<temp>/rusty_grid-<euid>` directory that holds the default base on Unix and must stay
    /// private to this user (design 0021). `None` for a directory the operator named on Unix; on
    /// Windows `checked_private_root` uses `base_dir` itself.
    #[cfg_attr(windows, allow(dead_code))]
    private_root: Option<PathBuf>,
}

/// Where task sandboxes go when nothing names a directory explicitly, in order of precedence:
///
/// 1. `RUSTY_GRID_SANDBOX_BASE_DIR` (used as the base directory itself),
/// 2. `<TMPDIR>/<root>/sandboxes`,
/// 3. `<platform temp dir>/<root>/sandboxes`,
///
/// where `<root>` is `rusty_grid-<euid>` on Unix (one per user, see design 0021) and `rusty_grid`
/// on other systems. An explicit directory (`SandboxConfig::new`,
/// `WorkerConfig::with_sandbox_base_dir`, the `--sandbox-base-dir` flag) outranks all three. `env`
/// looks a variable up and `platform_temp` is the platform's temp dir; both are parameters so the
/// order can be tested without touching the process environment. Empty variables count as unset.
pub fn resolve_default_base_dir(
    env: impl Fn(&str) -> Option<String>,
    platform_temp: PathBuf,
) -> PathBuf {
    default_base(env, platform_temp).0
}

/// Name of the directory inside the temp dir that holds the default base. On Unix it carries the
/// effective user id, so the users of one host never share it.
fn default_root_name() -> String {
    #[cfg(unix)]
    {
        format!("rusty_grid-{}", current_euid())
    }
    #[cfg(not(unix))]
    {
        "rusty_grid".to_string()
    }
}

/// [`resolve_default_base_dir`] plus the private root to check: `<temp>/rusty_grid-<euid>` on
/// Unix, `None` on other systems and when `RUSTY_GRID_SANDBOX_BASE_DIR` names the base.
fn default_base(
    env: impl Fn(&str) -> Option<String>,
    platform_temp: PathBuf,
) -> (PathBuf, Option<PathBuf>) {
    let non_empty = |name: &str| env(name).filter(|v| !v.trim().is_empty());
    if let Some(dir) = non_empty(SANDBOX_BASE_DIR_ENV) {
        return (PathBuf::from(dir), None);
    }
    let temp = non_empty("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or(platform_temp);
    let root = temp.join(default_root_name());
    (root.join("sandboxes"), cfg!(unix).then_some(root))
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self::from_env(|name| std::env::var(name).ok(), std::env::temp_dir())
    }
}

impl SandboxConfig {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
            keep_sandboxes: false,
            private_root: None,
        }
    }

    /// The default configuration as if `TMPDIR` named `temp_dir`: base
    /// `<temp_dir>/rusty_grid-<euid>/sandboxes` on Unix, with its private root (design 0021). For
    /// callers and tests that choose the temp dir themselves.
    pub fn default_under(temp_dir: impl Into<PathBuf>) -> Self {
        Self::from_env(|_| None, temp_dir.into())
    }

    /// The default configuration for an environment lookup and a platform temp dir (see
    /// [`resolve_default_base_dir`]); parameters so tests need not touch the process environment.
    pub(crate) fn from_env(env: impl Fn(&str) -> Option<String>, platform_temp: PathBuf) -> Self {
        let (base_dir, private_root) = default_base(env, platform_temp);
        Self {
            base_dir,
            keep_sandboxes: false,
            private_root,
        }
    }

    pub fn with_keep_sandboxes(mut self, keep: bool) -> Self {
        self.keep_sandboxes = keep;
        self
    }

    /// Checks that task sandboxes can actually be created: creates the base directory if needed
    /// and writes (then removes) a probe file in it. Call it when the worker starts, so a base
    /// directory the process may not write to (on Android the default `/data/local/tmp` is closed
    /// to apps) is one clear error instead of a failure of every process task.
    ///
    /// For the default base on Unix it first creates the private root (`<temp>/rusty_grid-<euid>`,
    /// mode 700) and refuses one another local user could change (`SandboxError::BaseDirUnsafe`,
    /// design 0021). On Windows `ensure_private_root` checks or privately creates `base_dir`
    /// itself.
    ///
    /// Also removes legacy `<base_dir>/cache/objects` and `<base_dir>/cache/tmp` directories left
    /// behind by older worker builds, logging a warning if removal fails and leaving
    /// `<base_dir>/cache/blobs` untouched.
    pub async fn ensure_usable(&self) -> Result<(), SandboxError> {
        self.ensure_private_root().await?;
        let base_dir = self.base_dir.clone();
        tokio::task::spawn_blocking(move || ensure_base_dir_usable_sync(&base_dir))
            .await
            .unwrap_or_else(|e| {
                Err(SandboxError::BaseDirUnusable {
                    path: self.base_dir.clone(),
                    source: std::io::Error::other(e.to_string()),
                })
            })?;
        self.remove_legacy_staging_cache().await;
        if !self.keep_sandboxes {
            self.sweep_leftover_sandboxes().await;
        }
        Ok(())
    }

    /// Creates and checks the private root of the default base on Unix while `base_dir` lies
    /// inside it (doing nothing for an explicit directory on Unix), and on Windows creates or
    /// checks `base_dir` itself (see `ensure_private_dir`). Emits a one-time warning per path when
    /// an existing Windows directory has foreign read-only grants.
    pub async fn ensure_private_root(&self) -> Result<(), SandboxError> {
        let Some(root) = self.checked_private_root().map(Path::to_path_buf) else {
            return Ok(());
        };
        let path = root.clone();
        tokio::task::spawn_blocking(move || ensure_private_dir(&root))
            .await
            .unwrap_or_else(|e| {
                Err(SandboxError::BaseDirUnusable {
                    path,
                    source: std::io::Error::other(e.to_string()),
                })
            })
    }

    /// Per-task re-check of `ensure_private_root` (`Sandbox::create`, task assignment, input
    /// fetch): enforces all refusals and privately recreates a deleted root while keeping
    /// read-only ACL warnings silent (design 0021).
    pub async fn ensure_private_root_recheck(&self) -> Result<(), SandboxError> {
        let Some(root) = self.checked_private_root().map(Path::to_path_buf) else {
            return Ok(());
        };
        let path = root.clone();
        tokio::task::spawn_blocking(move || ensure_private_dir_recheck(&root))
            .await
            .unwrap_or_else(|e| {
                Err(SandboxError::BaseDirUnusable {
                    path,
                    source: std::io::Error::other(e.to_string()),
                })
            })
    }

    /// `ensure_private_root` without a runtime, for a caller that must answer synchronously (such
    /// as the Android bridge's start check).
    pub fn ensure_private_root_blocking(&self) -> Result<(), SandboxError> {
        match self.checked_private_root() {
            Some(root) => ensure_private_dir(root),
            None => Ok(()),
        }
    }

    /// Silent re-check variant of `ensure_private_root_blocking` (for lazy blob-cache opening).
    pub fn ensure_private_root_recheck_blocking(&self) -> Result<(), SandboxError> {
        match self.checked_private_root() {
            Some(root) => ensure_private_dir_recheck(root),
            None => Ok(()),
        }
    }

    fn checked_private_root(&self) -> Option<&Path> {
        #[cfg(windows)]
        {
            Some(&self.base_dir)
        }
        #[cfg(not(windows))]
        {
            self.private_root
                .as_deref()
                .filter(|root| self.base_dir.starts_with(root))
        }
    }

    /// Removes legacy `<base_dir>/cache/objects` and `<base_dir>/cache/tmp` directories left
    /// behind by older worker builds.
    ///
    /// Refuses to remove anything unless `<base_dir>` and `<base_dir>/cache` are real directories
    /// (not symbolic links or reparse points, and owned by a trusted account), and deletes only
    /// the direct `objects` and `tmp` subdirectories of `<base_dir>/cache` without following
    /// links. Logs a warning on failure and leaves `<base_dir>/cache/blobs` alone.
    pub async fn remove_legacy_staging_cache(&self) {
        let base_dir = self.base_dir.clone();
        let _ =
            tokio::task::spawn_blocking(move || remove_legacy_staging_cache_sync(&base_dir)).await;
    }

    /// Sweeps unlocked leftover `<base_dir>/<uuid>` task sandbox directories and orphan
    /// `<base_dir>/.locks/<uuid>.lock` files left behind by crashed worker processes or earlier
    /// `--keep-sandboxes` runs (design 0044 D5).
    ///
    /// Lock files live in `<base_dir>/.locks/<task_id>.lock` outside the task-writable directory
    /// `<base_dir>/<task_id>/`, so a running task that deletes everything inside its own sandbox
    /// still holds its advisory lock and is never swept by a second worker sharing `base_dir`.
    pub async fn sweep_leftover_sandboxes(&self) {
        let base_dir = self.base_dir.clone();
        let _ = tokio::task::spawn_blocking(move || sweep_leftover_sandboxes_sync(&base_dir)).await;
    }
}

fn normalize_lstat_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        if matches!(comp, std::path::Component::CurDir) && !out.as_os_str().is_empty() {
            continue;
        }
        out.push(comp);
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn ensure_base_dir_usable_sync(base_dir: &Path) -> Result<(), SandboxError> {
    use std::io::Write as _;
    let unusable = |source: std::io::Error| SandboxError::BaseDirUnusable {
        path: base_dir.to_path_buf(),
        source,
    };
    let normalized = normalize_lstat_path(base_dir);
    match std::fs::symlink_metadata(&normalized) {
        Ok(meta) => {
            if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
                return Err(SandboxError::BaseDirUnsafe {
                    path: base_dir.to_path_buf(),
                    reason: "it is a symbolic link or reparse point".to_string(),
                    remedy: "Point --sandbox-base-dir at a real directory, not a symbolic link or junction"
                        .to_string(),
                });
            }
            if !meta.is_dir() {
                return Err(unusable(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "sandbox base path exists and is not a directory",
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(not(windows))]
            std::fs::create_dir_all(&normalized).map_err(unusable)?;
            let meta = std::fs::symlink_metadata(&normalized).map_err(unusable)?;
            if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
                return Err(SandboxError::BaseDirUnsafe {
                    path: base_dir.to_path_buf(),
                    reason: "it is a symbolic link or reparse point".to_string(),
                    remedy: "Point --sandbox-base-dir at a real directory, not a symbolic link or junction"
                        .to_string(),
                });
            }
            if !meta.is_dir() {
                return Err(unusable(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "sandbox base path is not a directory",
                )));
            }
        }
        Err(e) => return Err(unusable(e)),
    }

    let probe = normalized.join(format!(
        ".write_probe_{}_{}",
        std::process::id(),
        TaskId::new()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_res = opts.open(&probe).and_then(|mut f| f.write_all(b"probe"));
    let _ = std::fs::remove_file(&probe);
    write_res.map_err(unusable)?;
    Ok(())
}

fn remove_legacy_staging_cache_sync(base_dir: &Path) {
    let base_dir_norm = normalize_lstat_path(base_dir);
    let base_dir = base_dir_norm.as_path();
    match std::fs::symlink_metadata(base_dir) {
        Ok(meta) if is_real_owned_dir(base_dir, &meta) => {}
        Ok(meta) => {
            warn!(
                path = %base_dir.display(),
                is_symlink = meta.file_type().is_symlink(),
                is_dir = meta.file_type().is_dir(),
                "Skipping legacy staging cache cleanup: sandbox base is not a real directory owned by the current user"
            );
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warn!(
                path = %base_dir.display(),
                error = %e,
                "Failed to inspect sandbox base directory for legacy staging cache cleanup"
            );
            return;
        }
    }

    let cache_dir = base_dir.join("cache");
    match std::fs::symlink_metadata(&cache_dir) {
        Ok(meta) if is_real_owned_dir(&cache_dir, &meta) => {}
        Ok(meta) => {
            warn!(
                path = %cache_dir.display(),
                is_symlink = meta.file_type().is_symlink(),
                is_dir = meta.file_type().is_dir(),
                "Skipping legacy staging cache cleanup: cache path is not a real directory owned by the current user"
            );
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warn!(
                path = %cache_dir.display(),
                error = %e,
                "Failed to inspect legacy staging cache directory"
            );
            return;
        }
    }

    for name in ["objects", "tmp"] {
        let path = cache_dir.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if is_real_owned_dir(&path, &meta) => {
                if let Err(e) = std::fs::remove_dir_all(&path) {
                    warn!(
                        path = %path.display(),
                        error = %e,
                        "Failed to remove legacy staging cache directory"
                    );
                } else {
                    debug!(
                        path = %path.display(),
                        "Removed legacy staging cache directory"
                    );
                }
            }
            Ok(meta) => {
                warn!(
                    path = %path.display(),
                    is_symlink = meta.file_type().is_symlink(),
                    is_dir = meta.file_type().is_dir(),
                    "Skipping legacy staging cache child: not a real directory owned by the current user"
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(
                    path = %path.display(),
                    error = %e,
                    "Failed to inspect legacy staging cache child"
                );
            }
        }
    }
}

fn sweep_leftover_sandboxes_sync(base_dir: &Path) {
    let base_dir_norm = normalize_lstat_path(base_dir);
    let base_dir = base_dir_norm.as_path();
    match std::fs::symlink_metadata(base_dir) {
        Ok(meta) if is_real_owned_dir(base_dir, &meta) => {}
        Ok(meta) => {
            warn!(
                path = %base_dir.display(),
                is_symlink = meta.file_type().is_symlink(),
                is_dir = meta.file_type().is_dir(),
                "Skipping leftover sandbox sweep: sandbox base is not a real directory owned by the current user"
            );
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warn!(
                path = %base_dir.display(),
                error = %e,
                "Failed to inspect sandbox base directory for leftover sandbox sweep"
            );
            return;
        }
    }

    crate::blob_cache::sweep_dead_owner_tmp(&base_dir.join("cache").join("blobs"));

    let mut swept_sandboxes: usize = 0;

    let dir_entries = match std::fs::read_dir(base_dir) {
        Ok(rd) => rd,
        Err(e) => {
            warn!(
                path = %base_dir.display(),
                error = %e,
                "Failed to read sandbox base directory during leftover sandbox sweep"
            );
            return;
        }
    };

    for entry in dir_entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Ok(uuid) = uuid::Uuid::parse_str(name_str) else {
            continue;
        };

        let entry_path = entry.path();
        match std::fs::symlink_metadata(&entry_path) {
            Ok(meta) if is_real_owned_dir(&entry_path, &meta) => {}
            _ => continue,
        }

        let task_id = TaskId::from_uuid(uuid);
        match open_and_try_lock_task(base_dir, task_id) {
            Ok(Some((lock_path, lock_file))) => {
                if let Err(e) = std::fs::remove_dir_all(&entry_path) {
                    warn!(
                        task_id = %task_id,
                        path = %entry_path.display(),
                        error = %e,
                        "Failed to remove leftover task sandbox directory"
                    );
                } else {
                    swept_sandboxes += 1;
                }
                let _ = std::fs::remove_file(&lock_path);
                release_task_lock(lock_file);
            }
            Ok(None) => {
                // Held by a live worker / Sandbox; leave the sandbox directory untouched.
            }
            Err(e) => {
                warn!(
                    task_id = %task_id,
                    path = %entry_path.display(),
                    error = %e,
                    "Skipping leftover sandbox directory: failed to inspect or lock .locks entry"
                );
            }
        }
    }

    let locks_dir = base_dir.join(".locks");
    match std::fs::symlink_metadata(&locks_dir) {
        Ok(meta) if is_real_owned_dir(&locks_dir, &meta) => {}
        Ok(meta) => {
            warn!(
                path = %locks_dir.display(),
                is_symlink = meta.file_type().is_symlink(),
                is_dir = meta.file_type().is_dir(),
                "Skipping orphan lock sweep: .locks path is not a real directory owned by the current user"
            );
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if swept_sandboxes > 0 {
                tracing::info!(
                    swept_sandboxes,
                    base_dir = %base_dir.display(),
                    "Swept leftover task sandboxes at worker startup"
                );
            }
            return;
        }
        Err(e) => {
            warn!(
                path = %locks_dir.display(),
                error = %e,
                "Failed to inspect .locks directory during leftover sandbox sweep"
            );
            return;
        }
    }

    if let Ok(lock_entries) = std::fs::read_dir(&locks_dir) {
        for entry in lock_entries.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let Some(stem) = name_str.strip_suffix(".lock") else {
                continue;
            };
            let Ok(uuid) = uuid::Uuid::parse_str(stem) else {
                continue;
            };

            let sandbox_dir = base_dir.join(uuid.to_string());
            match std::fs::symlink_metadata(&sandbox_dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => continue,
            }

            let lock_path = entry.path();
            match std::fs::symlink_metadata(&lock_path) {
                Ok(meta) if is_real_owned_file(&lock_path, &meta) => {}
                _ => continue,
            }

            if let Ok(Some((locked_path, lock_file))) =
                open_and_try_lock_task(base_dir, TaskId::from_uuid(uuid))
            {
                // Re-check that the sandbox directory was not created concurrently before
                // unlinking the orphan lock file.
                if matches!(
                    std::fs::symlink_metadata(&sandbox_dir),
                    Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
                ) {
                    let _ = std::fs::remove_file(&locked_path);
                }
                release_task_lock(lock_file);
            }
        }
    }

    if swept_sandboxes > 0 {
        tracing::info!(
            swept_sandboxes,
            base_dir = %base_dir.display(),
            "Swept leftover task sandboxes at worker startup"
        );
    }
}

/// Errors occurring during sandbox setup, isolation, file I/O, or cleanup.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("I/O error during sandbox operation for task {task_id}: {source}")]
    Io {
        task_id: TaskId,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "Path traversal security violation in task {task_id}: illegal path '{path}': {reason}"
    )]
    PathTraversal {
        task_id: TaskId,
        path: String,
        reason: String,
    },

    #[error("Permission error for task {task_id} on '{path}': {source}")]
    Permission {
        task_id: TaskId,
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("Sandbox directory already exists for task {task_id}: {path}")]
    AlreadyExists { task_id: TaskId, path: PathBuf },

    #[error(
        "The sandbox base directory '{}' is not writable: {source}. Task sandboxes cannot be \
         created there; point the worker at a writable directory with --sandbox-base-dir, \
         RUSTY_GRID_SANDBOX_BASE_DIR or TMPDIR (on Android: the app's cache directory)",
        path.display()
    )]
    BaseDirUnusable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "Task sandboxes cannot use '{}' safely: {reason}, so another local user could swap task \
         files there. {remedy}, or point the worker at a private directory with \
         --sandbox-base-dir or RUSTY_GRID_SANDBOX_BASE_DIR",
        path.display()
    )]
    BaseDirUnsafe {
        path: PathBuf,
        reason: String,
        remedy: String,
    },
}

impl SandboxError {
    /// True when the failure is about the sandbox base itself (missing, not writable, not
    /// private), which says nothing about the task: another worker may run it (design 0090).
    pub fn is_base_failure(&self) -> bool {
        matches!(
            self,
            SandboxError::BaseDirUnusable { .. } | SandboxError::BaseDirUnsafe { .. }
        )
    }

    /// True when `Sandbox::create` failed in a way that is about the worker's pre-start
    /// infrastructure rather than the task: base directory refusals, an I/O error making the
    /// lock or task directory, an existing/locked sandbox directory (`AlreadyExists`), or a
    /// permission error before the task process starts (`BUG-53`).
    pub fn is_create_refusal(&self) -> bool {
        self.is_base_failure()
            || matches!(
                self,
                SandboxError::Io { .. }
                    | SandboxError::AlreadyExists { .. }
                    | SandboxError::Permission { .. }
            )
    }
}

/// Effective user id of the worker process.
#[cfg(unix)]
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid()` is thread-safe and has no preconditions.
    unsafe { libc::geteuid() }
}

/// Creates `root` with mode 700 if it is missing and refuses it, as
/// `SandboxError::BaseDirUnsafe`, when another local user could change what is inside it
/// (design 0021): see `parent_refusal` and `root_refusal`. The mode of an existing `root` is never
/// changed, because another user may already have put links into one that was open.
///
/// On Windows `root` and every ancestor up to its volume root are checked without following
/// reparse points:
/// - missing intermediate ancestors and `root` itself are created with the protected owner-only
///   DACL of SEC-9 (current user, `SYSTEM` and `Administrators`) and verified after creation;
/// - any reparse point (junction, symbolic link, mount point, OneDrive/Cloud Files placeholder,
///   NTFS dedup, WOF), non-directory, volume without `FILE_PERSISTENT_ACLS` (`FAT`, `exFAT`),
///   ancestor that another account can rename/delete/re-permission, directory owned outside
///   `{current user, SYSTEM, Administrators}`, or existing directory granting write-class rights
///   to any foreign SID is refused with `SandboxError::BaseDirUnsafe` (including when another
///   creator wins the `ERROR_ALREADY_EXISTS` race);
/// - an existing real directory on a persistent-ACL volume owned by `{current user, SYSTEM,
///   Administrators}` with foreign read-only grants logs a `WARN` at most once per path per
///   process with a locale-independent `icacls` command (including `/remove:g` for each offender),
///   and logs a `WARN` once when the DACL cannot be read.
pub(crate) fn ensure_private_dir(root: &Path) -> Result<(), SandboxError> {
    ensure_private_dir_inner(root, true)
}

/// Silent re-check variant of [`ensure_private_dir`] for per-task checks (`Sandbox::create`,
/// `WorkspaceStore::acquire`, task assignment, input fetch, `.locks`, and lazy blob-cache open):
/// enforces every refusal and privately recreates a deleted root without repeating read-only ACL
/// warnings.
pub(crate) fn ensure_private_dir_recheck(root: &Path) -> Result<(), SandboxError> {
    ensure_private_dir_inner(root, false)
}

fn ensure_private_dir_inner(root: &Path, emit_warnings: bool) -> Result<(), SandboxError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = emit_warnings;

        let unusable = |source: std::io::Error| SandboxError::BaseDirUnusable {
            path: root.to_path_buf(),
            source,
        };
        let euid = current_euid();

        let root_norm = normalize_lstat_path(root);
        if let Some(parent) = root_norm.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(unusable)?;
            let meta = std::fs::metadata(parent).map_err(unusable)?;
            if let Some(reason) = parent_refusal(&meta, euid) {
                return Err(SandboxError::BaseDirUnsafe {
                    path: parent.to_path_buf(),
                    reason,
                    remedy: "Set TMPDIR to a directory only this user can write, or add the \
                             sticky bit to this one"
                        .to_string(),
                });
            }
        }
        match std::fs::DirBuilder::new().mode(0o700).create(&root_norm) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(unusable(e)),
        }
        let meta = std::fs::symlink_metadata(&root_norm).map_err(unusable)?;
        match root_refusal(&meta, euid) {
            Some(reason) => Err(SandboxError::BaseDirUnsafe {
                path: root.to_path_buf(),
                reason,
                remedy: "Remove it (this may need its owner or root)".to_string(),
            }),
            None => Ok(()),
        }
    }
    #[cfg(windows)]
    {
        use rusty_grid_core::private_file::{
            create_or_open_private_dir_all, current_user_sid, inspect_dir_security_no_follow,
        };
        ensure_private_dir_windows_with(
            root,
            emit_warnings,
            current_user_sid,
            create_or_open_private_dir_all,
            inspect_dir_security_no_follow,
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (root, emit_warnings);
        Ok(())
    }
}

#[cfg(windows)]
fn check_windows_ancestor(
    root: &Path,
    anc: &Path,
    is_drive_root: bool,
    snap: rusty_grid_core::private_file::DirSecuritySnapshot,
    user_sid: &str,
) -> Result<(), SandboxError> {
    use rusty_grid_core::private_file::{
        ancestor_unsafe_grants, icacls_private_dir_command_for_aces, is_trusted_ancestor_owner_sid,
        sid_is_resolvable, sid_label, ANCESTOR_RENAME_MASK, DRIVE_ROOT_UNSAFE_MASK,
    };

    let remove_remedy = "Remove it (this may need its owner or an Administrator)".to_string();

    if !is_drive_root && snap.is_reparse_point {
        return Err(SandboxError::BaseDirUnsafe {
            path: anc.to_path_buf(),
            reason: "an ancestor on the path to it is a link or reparse point".to_string(),
            remedy: remove_remedy,
        });
    }
    if !snap.is_dir {
        return Err(SandboxError::BaseDirUnusable {
            path: anc.to_path_buf(),
            source: std::io::Error::from_raw_os_error(267), // ERROR_DIRECTORY
        });
    }
    let persistent_acls = snap
        .persistent_acls
        .map_err(|source| SandboxError::BaseDirUnusable {
            path: root.to_path_buf(),
            source,
        })?;
    if !persistent_acls {
        return Err(SandboxError::BaseDirUnsafe {
            path: root.to_path_buf(),
            reason: "its volume does not support persistent ACLs (such as FAT or exFAT)"
                .to_string(),
            remedy: "Place the directory on an NTFS volume".to_string(),
        });
    }

    match &snap.owner_sid {
        Ok(owner) if is_trusted_ancestor_owner_sid(owner, user_sid) => {}
        Ok(owner) => {
            return Err(SandboxError::BaseDirUnsafe {
                path: anc.to_path_buf(),
                reason: format!(
                    "ancestor directory '{}' belongs to {owner}, not to {user_sid}, SYSTEM, \
                     Administrators or TrustedInstaller",
                    anc.display()
                ),
                remedy:
                    "Choose a directory directly under the drive root (such as C:\\OxideSwarm) or \
                     under %LOCALAPPDATA%"
                        .to_string(),
            });
        }
        Err(e) => {
            return Err(SandboxError::BaseDirUnsafe {
                path: anc.to_path_buf(),
                reason: format!(
                    "the owner of ancestor directory '{}' could not be verified ({e})",
                    anc.display()
                ),
                remedy:
                    "Choose a directory directly under the drive root (such as C:\\OxideSwarm) or \
                     under %LOCALAPPDATA%"
                        .to_string(),
            });
        }
    }

    let mask = if is_drive_root {
        DRIVE_ROOT_UNSAFE_MASK
    } else {
        ANCESTOR_RENAME_MASK
    };
    match snap.dacl {
        Ok((aces, _)) => {
            let offenders = ancestor_unsafe_grants(&aces, user_sid, mask);
            if !offenders.is_empty() {
                let who: Vec<String> = offenders.iter().map(|s| sid_label(s)).collect();
                let (reason, remedy) = if is_drive_root {
                    (
                        format!(
                            "another account ({}) can delete or re-permission folders at the root \
                             of '{}'",
                            who.join(", "),
                            anc.display()
                        ),
                        "Place the directory on an NTFS volume whose root cannot be modified by \
                         unprivileged accounts"
                            .to_string(),
                    )
                } else {
                    (
                        format!(
                            "another account ({}) can rename, delete or re-permission ancestor \
                             directory '{}'",
                            who.join(", "),
                            anc.display()
                        ),
                        format!(
                            "To make the ancestor private run: {}",
                            icacls_private_dir_command_for_aces(
                                anc,
                                &aces,
                                &offenders,
                                user_sid,
                                sid_is_resolvable
                            )
                        ),
                    )
                };
                return Err(SandboxError::BaseDirUnsafe {
                    path: anc.to_path_buf(),
                    reason,
                    remedy,
                });
            }
        }
        Err(e) => {
            return Err(SandboxError::BaseDirUnsafe {
                path: anc.to_path_buf(),
                reason: format!(
                    "could not read the DACL of ancestor directory '{}' ({e})",
                    anc.display()
                ),
                remedy:
                    "Choose a directory directly under the drive root (such as C:\\OxideSwarm) or \
                     under %LOCALAPPDATA%"
                        .to_string(),
            });
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn ensure_private_dir_windows_with(
    root: &Path,
    emit_warnings: bool,
    current_sid: impl FnOnce() -> std::io::Result<String>,
    create_or_open: impl FnOnce(
        &Path,
    )
        -> std::io::Result<rusty_grid_core::private_file::PrivateDirOutcome>,
    mut inspect: impl FnMut(
        &Path,
    ) -> std::io::Result<rusty_grid_core::private_file::DirSecuritySnapshot>,
) -> Result<(), SandboxError> {
    use rusty_grid_core::private_file::{
        claim_warning_for_path, dir_open_grants, dir_read_grants, dir_write_grants,
        icacls_private_dir_command_for_aces, is_trusted_owner_sid, open_dir_acl_warning_for_aces,
        sid_is_resolvable, sid_label, PrivateDirOutcome,
    };

    let unusable = |source: std::io::Error| SandboxError::BaseDirUnusable {
        path: root.to_path_buf(),
        source,
    };
    let remove_remedy = "Remove it (this may need its owner or an Administrator)".to_string();

    let user_sid = current_sid().map_err(unusable)?;
    let abs = std::path::absolute(root).map_err(unusable)?;
    let mut ancestors: Vec<PathBuf> = abs
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect();
    ancestors.reverse();

    // Check existing ancestors top-down before creating anything inside them.
    for anc in &ancestors {
        match inspect(anc) {
            Ok(anc_snap) => {
                check_windows_ancestor(root, anc, anc.parent().is_none(), anc_snap, &user_sid)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(source) => {
                return Err(SandboxError::BaseDirUnusable {
                    path: anc.clone(),
                    source,
                });
            }
        }
    }

    let outcome = create_or_open(root).map_err(unusable)?;

    // Re-check all ancestors (including any intermediate directories just created).
    for anc in &ancestors {
        let anc_snap = inspect(anc).map_err(|source| SandboxError::BaseDirUnusable {
            path: anc.clone(),
            source,
        })?;
        check_windows_ancestor(root, anc, anc.parent().is_none(), anc_snap, &user_sid)?;
    }

    let snap = inspect(root).map_err(unusable)?;

    if snap.is_reparse_point {
        return Err(SandboxError::BaseDirUnsafe {
            path: root.to_path_buf(),
            reason: "it is a link or reparse point".to_string(),
            remedy: remove_remedy,
        });
    }
    if !snap.is_dir {
        return Err(SandboxError::BaseDirUnsafe {
            path: root.to_path_buf(),
            reason: "it is not a directory".to_string(),
            remedy: remove_remedy,
        });
    }
    let persistent_acls = snap.persistent_acls.map_err(unusable)?;
    if !persistent_acls {
        return Err(SandboxError::BaseDirUnsafe {
            path: root.to_path_buf(),
            reason: "its volume does not support persistent ACLs (such as FAT or exFAT)"
                .to_string(),
            remedy: "Place the directory on an NTFS volume".to_string(),
        });
    }

    match &snap.owner_sid {
        Ok(owner) if is_trusted_owner_sid(owner, &user_sid) => {}
        Ok(owner) => {
            return Err(SandboxError::BaseDirUnsafe {
                path: root.to_path_buf(),
                reason: format!(
                    "it belongs to {owner}, not to {user_sid}, SYSTEM or Administrators"
                ),
                remedy: remove_remedy,
            });
        }
        Err(e) => {
            return Err(SandboxError::BaseDirUnsafe {
                path: root.to_path_buf(),
                reason: format!("its owner could not be verified ({e})"),
                remedy: remove_remedy,
            });
        }
    }

    match outcome {
        PrivateDirOutcome::Created => match snap.dacl {
            Ok((aces, true)) if dir_open_grants(&aces, &user_sid).is_empty() => Ok(()),
            Ok((aces, protected)) => {
                let offenders = dir_open_grants(&aces, &user_sid);
                Err(SandboxError::BaseDirUnsafe {
                    path: root.to_path_buf(),
                    reason: format!(
                        "the filesystem dropped or widened the private DACL on creation \
                         (protected={protected}, extra_grants={offenders:?})"
                    ),
                    remedy: "Place the directory on an NTFS volume that preserves security \
                             descriptors"
                        .to_string(),
                })
            }
            Err(e) => Err(SandboxError::BaseDirUnsafe {
                path: root.to_path_buf(),
                reason: format!(
                    "the DACL could not be verified after creating the directory ({e})"
                ),
                remedy: "Place the directory on an NTFS volume that preserves security \
                         descriptors"
                    .to_string(),
            }),
        },
        PrivateDirOutcome::Existing => {
            match snap.dacl {
                Ok((aces, _)) => {
                    let write_offenders = dir_write_grants(&aces, &user_sid);
                    if !write_offenders.is_empty() {
                        let who: Vec<String> =
                            write_offenders.iter().map(|s| sid_label(s)).collect();
                        let all_offenders = dir_open_grants(&aces, &user_sid);
                        let cmd = icacls_private_dir_command_for_aces(
                            root,
                            &aces,
                            &all_offenders,
                            &user_sid,
                            sid_is_resolvable,
                        );
                        return Err(SandboxError::BaseDirUnsafe {
                            path: root.to_path_buf(),
                            reason: format!(
                                "its DACL grants write access to other accounts ({})",
                                who.join(", ")
                            ),
                            remedy: format!("To make it private run: {cmd}"),
                        });
                    }
                    let read_offenders = dir_read_grants(&aces, &user_sid);
                    if emit_warnings && !read_offenders.is_empty() && claim_warning_for_path(root) {
                        if let Some(msg) = open_dir_acl_warning_for_aces(
                            root,
                            &aces,
                            &read_offenders,
                            &user_sid,
                            sid_is_resolvable,
                        ) {
                            tracing::warn!("{msg}");
                        }
                    }
                }
                Err(e) => {
                    if emit_warnings && claim_warning_for_path(root) {
                        tracing::warn!(
                            path = %root.display(),
                            error = %e,
                            "could not read the DACL of task directory '{}'",
                            root.display()
                        );
                    }
                }
            }
            Ok(())
        }
    }
}

/// Why the temp dir that holds the private root (`meta` following links) is unsafe for the user
/// `euid`: it belongs to a user other than root or `euid`, or group or others may write it without
/// the sticky bit. Either way another user could rename the root away and put their own in its
/// place.
#[cfg(unix)]
pub(crate) fn parent_refusal(meta: &std::fs::Metadata, euid: u32) -> Option<String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if meta.uid() != 0 && meta.uid() != euid {
        return Some(format!(
            "it holds the private sandbox root but belongs to user {}",
            meta.uid()
        ));
    }
    let mode = meta.permissions().mode();
    if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        return Some(format!(
            "it holds the private sandbox root, but its mode is {:o}: writable by other users, \
             without the sticky bit",
            mode & 0o7777
        ));
    }
    None
}

/// Why the private root (`meta` from `symlink_metadata`) is unsafe for the user `euid`: it is a
/// symbolic link, is not a directory, belongs to another user, or has a group or other permission
/// bit.
#[cfg(unix)]
pub(crate) fn root_refusal(meta: &std::fs::Metadata, euid: u32) -> Option<String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if meta.file_type().is_symlink() {
        return Some("it is a symbolic link".to_string());
    }
    if !meta.is_dir() {
        return Some("it is not a directory".to_string());
    }
    if meta.uid() != euid {
        return Some(format!(
            "it belongs to user {}, not to user {euid} that runs this worker",
            meta.uid()
        ));
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Some(format!(
            "its mode is {mode:o}: other users can enter it (it must be 700)"
        ));
    }
    None
}

#[cfg(unix)]
pub fn set_permissions(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub fn set_permissions(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn is_real_owned_dir(path: &Path, meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x0400 != 0 {
            return false;
        }
        if !rusty_grid_core::private_file::is_path_trusted_owner_no_follow(path) {
            return false;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        if meta.uid() != current_euid() {
            return false;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    true
}

pub(crate) fn is_real_owned_file(path: &Path, meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x0400 != 0 {
            return false;
        }
        if !rusty_grid_core::private_file::is_path_trusted_owner_no_follow(path) {
            return false;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        if meta.uid() != current_euid() {
            return false;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    true
}

pub(crate) fn is_real_owned_open_file(file: &std::fs::File, meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x0400 != 0 {
            return false;
        }
        if !rusty_grid_core::private_file::is_handle_trusted_owner(file) {
            return false;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        if meta.uid() != current_euid() {
            return false;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
    }
    true
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinnedEntryKind {
    Dir,
    File,
    Symlink,
    Other,
}

#[cfg(unix)]
#[derive(Debug, Clone)]
pub(crate) struct PinnedDirEntry {
    pub(crate) name: std::ffi::OsString,
    pub(crate) kind: PinnedEntryKind,
}

/// Directory-descriptor-pinned handle for symlink-race-free traversal on Unix (`openat` /
/// `fdopendir` / `fstatat`).
#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct PinnedDir {
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
fn clear_errno() {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    // SAFETY: `__error()` returns a valid thread-local pointer to `errno` on Darwin/BSD.
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(any(target_os = "linux", target_os = "emscripten"))]
    // SAFETY: `__errno_location()` returns a valid thread-local pointer to `errno` on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
    #[cfg(target_os = "android")]
    // SAFETY: `__errno()` returns a valid thread-local pointer to `errno` on Android Bionic.
    unsafe {
        *libc::__errno() = 0;
    }
}

#[cfg(unix)]
fn fstat_raw(fd: std::os::fd::RawFd) -> std::io::Result<libc::stat> {
    // SAFETY: `libc::stat` is plain-old-data (all integer fields); `fstat` initializes it on 0.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open descriptor and `st` points to stack memory of size `libc::stat`.
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(unix)]
fn verify_owned_dir_stat(st: &libc::stat) -> std::io::Result<()> {
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a directory",
        ));
    }
    if st.st_uid != current_euid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory is not owned by the current user",
        ));
    }
    Ok(())
}

#[cfg(unix)]
impl PinnedDir {
    /// Opens `path` directly with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and verifies
    /// via `fstat` that it is a real directory owned by the current effective UID.
    pub(crate) fn open_root_nofollow(path: &Path) -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL")
        })?;
        let raw_fd = loop {
            // SAFETY: `c_path` is a valid NUL-terminated string; flags specify read-only,
            // directory-only, no final-symlink follow, and close-on-exec.
            let fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                break fd;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("symbolic link or non-directory: {err}"),
                ));
            }
            return Err(err);
        };
        // SAFETY: `open` succeeded and returned a newly allocated, unowned file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let st = fstat_raw(fd.as_raw_fd())?;
        verify_owned_dir_stat(&st)?;
        Ok(Self { fd })
    }

    /// Returns `(st_dev, st_ino)` for this pinned directory descriptor.
    pub(crate) fn dev_ino(&self) -> std::io::Result<(u64, u64)> {
        use std::os::fd::AsRawFd;
        let st = fstat_raw(self.fd.as_raw_fd())?;
        Ok((st.st_dev as u64, st.st_ino as u64))
    }

    /// Enumerates direct child entries of this pinned directory without path re-resolution.
    // Used by the sandbox tests; production walks go through `read_entries_limited`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read_entries(&self) -> std::io::Result<Vec<PinnedDirEntry>> {
        self.read_entries_limited(usize::MAX)
    }

    /// Like [`Self::read_entries`], but fails with `ErrorKind::OutOfMemory` as soon as the
    /// directory holds more than `max` entries, so a huge directory is never read in full.
    pub(crate) fn read_entries_limited(&self, max: usize) -> std::io::Result<Vec<PinnedDirEntry>> {
        use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
        use std::os::unix::ffi::OsStringExt;

        struct DirGuard(*mut libc::DIR);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                // SAFETY: `self.0` is a valid non-null `DIR*` obtained from `fdopendir`.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }

        let dup_raw = loop {
            // SAFETY: `self.fd` is an open directory descriptor; `F_DUPFD_CLOEXEC` creates a
            // separate close-on-exec descriptor so `fdopendir`/`closedir` cannot close `self.fd`.
            let rc = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if rc >= 0 {
                break rc;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        };
        // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returned a fresh owned file descriptor.
        let dup_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };
        // SAFETY: `dup_fd` is a valid open directory descriptor; if `fdopendir` returns null,
        // `dup_fd` remains owned and is closed on drop.
        let dir_ptr = unsafe { libc::fdopendir(dup_fd.as_raw_fd()) };
        if dir_ptr.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // Ownership of `dup_raw` transferred to `dir_ptr` (`closedir` will close it).
        let _ = dup_fd.into_raw_fd();
        let dir = DirGuard(dir_ptr);

        let mut entries = Vec::new();
        loop {
            clear_errno();
            // SAFETY: `dir.0` is a valid open `DIR*` stream exclusively borrowed by this loop.
            let ent = unsafe { libc::readdir(dir.0) };
            if ent.is_null() {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 {
                    return Err(err);
                }
                break;
            }
            // SAFETY: `ent` is non-null from `readdir` and `d_name` is NUL-terminated.
            let c_name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let name_bytes = c_name.to_bytes();
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }

            // SAFETY: `libc::stat` is plain-old-data; `fstatat` initializes it on 0.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            loop {
                // SAFETY: `self.fd` is an open dirfd, `c_name` is NUL-terminated, and
                // `AT_SYMLINK_NOFOLLOW` inspects the entry itself without following symlinks.
                let rc = unsafe {
                    libc::fstatat(
                        self.fd.as_raw_fd(),
                        c_name.as_ptr(),
                        &mut st,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if rc == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
            if entries.len() >= max {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::OutOfMemory,
                    format!("directory holds more than {max} entries"),
                ));
            }
            let kind = match st.st_mode & libc::S_IFMT {
                libc::S_IFLNK => PinnedEntryKind::Symlink,
                libc::S_IFDIR => PinnedEntryKind::Dir,
                libc::S_IFREG => PinnedEntryKind::File,
                _ => PinnedEntryKind::Other,
            };
            entries.push(PinnedDirEntry {
                name: std::ffi::OsString::from_vec(name_bytes.to_vec()),
                kind,
            });
        }
        Ok(entries)
    }

    /// Opens a direct child directory using `openat(self.fd, name, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
    /// and verifies ownership via `fstat`.
    pub(crate) fn open_dir_nofollow(&self, name: &std::ffi::OsStr) -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let c_name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "entry name contains NUL")
        })?;
        let raw_fd = loop {
            // SAFETY: `self.fd` is an open directory fd and `c_name` is a valid NUL-terminated name.
            let fd = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                break fd;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("symbolic link or non-directory: {err}"),
                ));
            }
            return Err(err);
        };
        // SAFETY: `openat` succeeded and returned a newly allocated, unowned file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let st = fstat_raw(fd.as_raw_fd())?;
        verify_owned_dir_stat(&st)?;
        Ok(Self { fd })
    }

    /// Opens a direct child regular file using `openat(self.fd, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)`
    /// and verifies via `fstat` (`file.metadata()`) that it is a regular file owned by the current user.
    pub(crate) fn open_file_nofollow(
        &self,
        name: &std::ffi::OsStr,
    ) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let c_name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "entry name contains NUL")
        })?;
        let raw_fd = loop {
            // SAFETY: `self.fd` is an open directory fd and `c_name` is a valid NUL-terminated name;
            // `O_NOFOLLOW | O_NONBLOCK` prevents following leaf symlinks or blocking on FIFOs.
            let fd = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                break fd;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "symbolic links are not sent",
                ));
            }
            return Err(err);
        };
        // SAFETY: `openat` succeeded and returned a newly allocated, unowned file descriptor.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(raw_fd) });
        let meta = file.metadata()?;
        if !is_real_owned_open_file(&file, &meta) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file owned by the current user",
            ));
        }
        Ok((file, meta))
    }
}

fn ensure_locks_dir(base_dir: &Path) -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    ensure_private_dir_recheck(base_dir).map_err(|e| match e {
        SandboxError::BaseDirUnusable { source, .. } => source,
        other => std::io::Error::new(std::io::ErrorKind::PermissionDenied, other.to_string()),
    })?;
    #[cfg(not(windows))]
    std::fs::create_dir_all(base_dir)?;
    let base_meta = std::fs::symlink_metadata(base_dir)?;
    if !is_real_owned_dir(base_dir, &base_meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "sandbox base directory is a symbolic link or not owned by the current user",
        ));
    }

    let locks_dir = base_dir.join(".locks");
    #[cfg(windows)]
    ensure_private_dir_recheck(&locks_dir).map_err(|e| match e {
        SandboxError::BaseDirUnusable { source, .. } => source,
        other => std::io::Error::new(std::io::ErrorKind::PermissionDenied, other.to_string()),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(&locks_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        match std::fs::create_dir(&locks_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }

    let locks_meta = std::fs::symlink_metadata(&locks_dir)?;
    if !is_real_owned_dir(&locks_dir, &locks_meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "sandbox .locks directory is a symbolic link or not owned by the current user",
        ));
    }
    let _ = set_permissions(&locks_dir, 0o700);
    Ok(locks_dir)
}

fn open_and_try_lock_task(
    base_dir: &Path,
    task_id: TaskId,
) -> std::io::Result<Option<(PathBuf, std::fs::File)>> {
    open_and_try_lock_task_with(base_dir, task_id, &mut || {})
}

/// `open_and_try_lock_task` with a hook that runs after each open and before the lock attempt
/// (the window of TEST-23; tests use it to play the other side of the race).
fn open_and_try_lock_task_with(
    base_dir: &Path,
    task_id: TaskId,
    after_open: &mut dyn FnMut(),
) -> std::io::Result<Option<(PathBuf, std::fs::File)>> {
    let locks_dir = ensure_locks_dir(base_dir)?;
    let lock_path = locks_dir.join(format!("{task_id}.lock"));

    if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
        if !is_real_owned_file(&lock_path, &meta) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "sandbox lock path is a symbolic link or not a regular file owned by the current user",
            ));
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: never follow a symbolic link or reparse point at lock_path.
        opts.custom_flags(0x0020_0000);
    }

    // A lock holder (the sweep of orphan locks, `Sandbox::destroy`) unlinks the lock file while it
    // holds the lock. A second opener that opened the same file just before the unlink would then
    // win the lock on a file that no longer has a name, and a later `try_lock` of the same task
    // id would create a fresh file and also win: two owners. So after taking the lock the file
    // must still be the one at `lock_path`; otherwise open again (TEST-23).
    loop {
        let file = opts.open(&lock_path)?;
        let file_meta = file.metadata()?;
        if !is_real_owned_open_file(&file, &file_meta) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "opened sandbox lock descriptor is not a regular file owned by the current user",
            ));
        }

        after_open();
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        if lock_file_is_still_named(&lock_path, &file, &file_meta) {
            return Ok(Some((lock_path, file)));
        }
        release_task_lock(file);
    }
}

/// Explicitly unlocks a task lock file before closing it (TEST-58).
///
/// On Unix, `flock` locks belong to the open file description rather than the
/// descriptor itself: a concurrent `fork()` (for example another task spawning its
/// process-tree lifeline supervisor) duplicates the descriptor until `exec`/`close`,
/// so `close` alone leaves the lock held. Calling `unlock()` (`LOCK_UN`) releases
/// the lock immediately regardless of inherited descriptors.
fn release_task_lock(lock_file: std::fs::File) {
    let _ = lock_file.unlock();
    drop(lock_file);
}

/// True when `lock_path` still names the file that `file` (already locked) refers to.
pub(crate) fn lock_file_is_still_named(
    lock_path: &Path,
    file: &std::fs::File,
    file_meta: &std::fs::Metadata,
) -> bool {
    let _ = file;
    let Ok(now) = std::fs::symlink_metadata(lock_path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        now.dev() == file_meta.dev() && now.ino() == file_meta.ino()
    }
    #[cfg(not(unix))]
    {
        // Windows: a file opened by the standard library can be unlinked while open; the path
        // existing again as a regular file is the best identity available without extra APIs.
        let _ = file_meta;
        now.file_type().is_file()
    }
}

/// An isolated sandbox environment for executing a single task.
pub struct Sandbox {
    task_id: TaskId,
    path: PathBuf,
    lock_path: PathBuf,
    lock_file: Option<std::fs::File>,
    keep_sandboxes: bool,
    destroyed: bool,
}

impl Sandbox {
    /// Creates and initializes a private directory `<base_dir>/<task_id>` with 0o700 permissions,
    /// acquiring `<base_dir>/.locks/<task_id>.lock` before creating `<base_dir>/<task_id>`
    /// (design 0044 D5).
    ///
    /// For the default base on Unix and every base on Windows, the private root is re-checked
    /// silently first, because a temp cleaner or another user may have removed or replaced it
    /// since start-up (design 0021).
    pub async fn create(config: &SandboxConfig, task_id: TaskId) -> Result<Self, SandboxError> {
        config.ensure_private_root_recheck().await?;
        let path = config.base_dir.join(task_id.to_string());
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Err(SandboxError::AlreadyExists {
                task_id,
                path: path.clone(),
            });
        }

        let base_dir = config.base_dir.clone();
        let lock_res =
            tokio::task::spawn_blocking(move || open_and_try_lock_task(&base_dir, task_id))
                .await
                .map_err(|e| SandboxError::Io {
                    task_id,
                    source: std::io::Error::other(e.to_string()),
                })?;
        let (lock_path, lock_file) =
            match lock_res.map_err(|e| SandboxError::Io { task_id, source: e })? {
                Some(pair) => pair,
                None => {
                    return Err(SandboxError::AlreadyExists {
                        task_id,
                        path: path.clone(),
                    });
                }
            };

        if let Err(e) = tokio::fs::create_dir_all(&path).await {
            let _ = tokio::fs::remove_file(&lock_path).await;
            release_task_lock(lock_file);
            return Err(SandboxError::Io { task_id, source: e });
        }

        if let Err(e) = set_permissions(&path, 0o700) {
            warn!(task_id = %task_id, error = %e, "Failed to set 0o700 permissions on sandbox directory");
        }

        debug!(task_id = %task_id, path = %path.display(), "Sandbox initialized");

        Ok(Self {
            task_id,
            path,
            lock_path,
            lock_file: Some(lock_file),
            keep_sandboxes: config.keep_sandboxes,
            destroyed: false,
        })
    }

    /// Absolute filesystem path to the sandbox root.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// TaskId associated with this sandbox.
    pub fn task_id(&self) -> TaskId {
        self.task_id
    }

    /// Writes raw content into the sandbox with path sanitization and 0o600 permissions.
    pub async fn write_file(
        &self,
        rel_path: impl AsRef<Path>,
        content: &[u8],
    ) -> Result<PathBuf, SandboxError> {
        let rel = rel_path.as_ref();
        let target = sanitize_relative_path(&self.path, rel).map_err(|mut err| {
            if let SandboxError::PathTraversal {
                ref mut task_id, ..
            } = err
            {
                *task_id = self.task_id;
            }
            err
        })?;

        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| SandboxError::Io {
                    task_id: self.task_id,
                    source: e,
                })?;
            let _ = set_permissions(parent, 0o700);
        }

        tokio::fs::write(&target, content)
            .await
            .map_err(|e| SandboxError::Io {
                task_id: self.task_id,
                source: e,
            })?;

        if let Err(e) = set_permissions(&target, 0o600) {
            warn!(task_id = %self.task_id, path = %target.display(), error = %e, "Failed to set 0o600 permissions");
        }

        Ok(target)
    }

    /// Writes an executable script with 0o700 permissions.
    pub async fn write_script(&self, name: &str, content: &str) -> Result<PathBuf, SandboxError> {
        let target = self.write_file(name, content.as_bytes()).await?;
        if let Err(e) = set_permissions(&target, 0o700) {
            warn!(task_id = %self.task_id, path = %target.display(), error = %e, "Failed to set 0o700 permissions on script");
        }
        Ok(target)
    }

    /// Materializes staged files directly into the sandbox directory.
    ///
    /// Each sandbox receives its own independent file (`nlink == 1`) written from `staged.data`
    /// so in-place edits or permission changes by a task never affect subsequent tasks.
    pub async fn stage_files(&self, staged_files: &[StagedFile]) -> Result<(), SandboxError> {
        let mut total_bytes: u64 = 0;
        for staged in staged_files {
            if staged.size > MAX_STAGED_FILE_BYTES as u64 {
                return Err(SandboxError::PathTraversal {
                    task_id: self.task_id,
                    path: staged.path.clone(),
                    reason: format!("Staged file size {} exceeds limit of 32 MiB", staged.size),
                });
            }
            total_bytes = total_bytes.saturating_add(staged.size);
            if total_bytes > MAX_AGGREGATE_STAGED_BYTES as u64 {
                return Err(SandboxError::PathTraversal {
                    task_id: self.task_id,
                    path: staged.path.clone(),
                    reason: "Aggregate staged file size exceeds 32 MiB".to_string(),
                });
            }
            if !staged.verify_checksum() {
                return Err(SandboxError::PathTraversal {
                    task_id: self.task_id,
                    path: staged.path.clone(),
                    reason: "Checksum verification failed for staged file".to_string(),
                });
            }
        }

        for staged in staged_files {
            let rel_path = normalize_relative_path_str(&staged.path).map_err(|mut err| {
                if let SandboxError::PathTraversal {
                    ref mut task_id, ..
                } = err
                {
                    *task_id = self.task_id;
                }
                err
            })?;

            let target = self.path.join(&rel_path);
            if let Some(parent) = target.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| SandboxError::Io {
                        task_id: self.task_id,
                        source: e,
                    })?;
            }

            tokio::fs::write(&target, staged.data.as_bytes())
                .await
                .map_err(|e| SandboxError::Io {
                    task_id: self.task_id,
                    source: e,
                })?;

            // Apply executable permissions
            let mode = if staged.executable { 0o755 } else { 0o644 };
            if let Err(e) = set_permissions(&target, mode) {
                warn!(task_id = %self.task_id, path = %target.display(), error = %e, "Failed to set staged file permissions");
            }
        }

        Ok(())
    }

    /// Explicit asynchronous cleanup of the sandbox directory.
    pub async fn destroy(&mut self) -> Result<(), SandboxError> {
        if self.destroyed {
            return Ok(());
        }
        self.destroyed = true;

        if self.keep_sandboxes {
            if let Some(lock_file) = self.lock_file.take() {
                release_task_lock(lock_file);
            }
            debug!(task_id = %self.task_id, path = %self.path.display(), "Sandbox retained per keep_sandboxes config");
            return Ok(());
        }

        if tokio::fs::try_exists(&self.path).await.unwrap_or(false) {
            tokio::fs::remove_dir_all(&self.path)
                .await
                .map_err(|e| SandboxError::Io {
                    task_id: self.task_id,
                    source: e,
                })?;
        }
        let _ = tokio::fs::remove_file(&self.lock_path).await;
        if let Some(lock_file) = self.lock_file.take() {
            release_task_lock(lock_file);
        }
        debug!(task_id = %self.task_id, "Sandbox destroyed");
        Ok(())
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if !self.destroyed && !self.keep_sandboxes {
            if self.path.exists() {
                let _ = std::fs::remove_dir_all(&self.path);
            }
            let _ = std::fs::remove_file(&self.lock_path);
        }
        if let Some(lock_file) = self.lock_file.take() {
            release_task_lock(lock_file);
        }
    }
}

/// Environment variable that forces tests creating Windows symbolic links to
/// fail rather than skip when the process lacks `SeCreateSymbolicLinkPrivilege`
/// (`ERROR_PRIVILEGE_NOT_HELD`, OS error `1314`) and Developer Mode is off.
#[cfg(test)]
pub(crate) const REQUIRE_SYMLINKS_ENV: &str = "RUSTY_GRID_REQUIRE_SYMLINKS";

#[cfg(test)]
const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

#[cfg(test)]
fn require_symlinks_from_env() -> bool {
    std::env::var_os(REQUIRE_SYMLINKS_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
}

#[cfg(test)]
fn handle_test_symlink_result(
    res: std::io::Result<()>,
    original: &Path,
    link: &Path,
    require_symlinks: bool,
) -> bool {
    match res {
        Ok(()) => true,
        Err(err)
            if cfg!(windows)
                && err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD)
                && !require_symlinks =>
        {
            eprintln!(
                "skipping symlink test ({} -> {}): Windows symlink creation returned ERROR_PRIVILEGE_NOT_HELD (1314); set {REQUIRE_SYMLINKS_ENV}=1 to fail instead",
                link.display(),
                original.display(),
            );
            false
        }
        Err(err) => panic!(
            "failed to create test symlink {} -> {}: {err}",
            link.display(),
            original.display()
        ),
    }
}

/// Creates a directory symbolic link (`link` -> `original`) for a test.
///
/// Returns `true` when the link was created. On Windows, if symlink creation
/// returns `ERROR_PRIVILEGE_NOT_HELD` (`1314`) and `RUSTY_GRID_REQUIRE_SYMLINKS=1`
/// is not set, prints why to stderr and returns `false` so the caller can skip
/// cleanly. Panics on any other error or when `RUSTY_GRID_REQUIRE_SYMLINKS=1` is set.
#[cfg(test)]
pub(crate) fn try_create_test_symlink_dir(original: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let res = std::os::unix::fs::symlink(original, link);
    #[cfg(windows)]
    let res = std::os::windows::fs::symlink_dir(original, link);
    handle_test_symlink_result(res, original, link, require_symlinks_from_env())
}

/// Creates a file symbolic link (`link` -> `original`) for a test.
///
/// Returns `true` when the link was created. On Windows, if symlink creation
/// returns `ERROR_PRIVILEGE_NOT_HELD` (`1314`) and `RUSTY_GRID_REQUIRE_SYMLINKS=1`
/// is not set, prints why to stderr and returns `false` so the caller can skip
/// cleanly. Panics on any other error or when `RUSTY_GRID_REQUIRE_SYMLINKS=1` is set.
#[cfg(test)]
pub(crate) fn try_create_test_symlink_file(original: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let res = std::os::unix::fs::symlink(original, link);
    #[cfg(windows)]
    let res = std::os::windows::fs::symlink_file(original, link);
    handle_test_symlink_result(res, original, link, require_symlinks_from_env())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TEST-23, deterministic: the opener has the lock file open, a sweeper then takes the lock,
    /// unlinks the file and lets go, and only now the opener tries to lock. It must not keep a
    /// lock on the unnamed file: a later opener would create a new file, take that lock too, and
    /// sweep the sandbox of a live task.
    #[test]
    fn test_task_lock_taken_on_an_unlinked_file_is_not_kept() {
        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("sandboxes");
        SandboxConfig::new(&base_dir)
            .ensure_private_root_blocking()
            .unwrap();
        let task_id = TaskId::new();

        let mut raced = false;
        let owner = open_and_try_lock_task_with(&base_dir, task_id, &mut || {
            if !raced {
                raced = true;
                let (sweeper_path, sweeper_file) = open_and_try_lock_task(&base_dir, task_id)
                    .unwrap()
                    .expect("the sweeper takes the lock first");
                std::fs::remove_file(&sweeper_path).unwrap();
                release_task_lock(sweeper_file);
            }
        })
        .unwrap()
        .expect("the opener gets the lock");

        assert!(owner.0.exists(), "the owner's lock file must have a name");
        assert!(
            open_and_try_lock_task(&base_dir, task_id)
                .unwrap()
                .is_none(),
            "a second opener must see the lock as held"
        );
        release_task_lock(owner.1);
    }

    #[tokio::test]
    async fn test_sandbox_creation_and_permissions() {
        let temp_dir = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        let config = SandboxConfig::new(&temp_dir);
        let task_id = TaskId::new();

        let mut sandbox = Sandbox::create(&config, task_id).await.unwrap();
        assert!(sandbox.path().exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(sandbox.path()).unwrap();
            let mode = metadata.permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        sandbox.destroy().await.unwrap();
        assert!(!sandbox.path().exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_sandbox_path_traversal_rejection() {
        let temp_dir = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        let config = SandboxConfig::new(&temp_dir);
        let task_id = TaskId::new();
        let mut sandbox = Sandbox::create(&config, task_id).await.unwrap();

        // 1. Absolute path
        let abs_res = sandbox.write_file("/etc/passwd", b"bad").await;
        assert!(abs_res.is_err());
        assert!(matches!(
            abs_res.unwrap_err(),
            SandboxError::PathTraversal { .. }
        ));

        // 2. Parent directory traversal
        let parent_res = sandbox.write_file("../../evil.txt", b"bad").await;
        assert!(parent_res.is_err());
        assert!(matches!(
            parent_res.unwrap_err(),
            SandboxError::PathTraversal { .. }
        ));

        // 3. Middle traversal
        let mid_res = sandbox.write_file("sub/../../evil.txt", b"bad").await;
        assert!(mid_res.is_err());
        assert!(matches!(
            mid_res.unwrap_err(),
            SandboxError::PathTraversal { .. }
        ));

        sandbox.destroy().await.unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_sandbox_nested_file_writing() {
        let temp_dir = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        let config = SandboxConfig::new(&temp_dir);
        let task_id = TaskId::new();
        let mut sandbox = Sandbox::create(&config, task_id).await.unwrap();

        let path = sandbox
            .write_file("src/nested/mod.rs", b"pub fn hello() {}")
            .await
            .unwrap();
        assert!(path.exists());
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "pub fn hello() {}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(&path).unwrap();
            let mode = metadata.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        sandbox.destroy().await.unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_sandbox_script_writing_executable() {
        let temp_dir = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        let config = SandboxConfig::new(&temp_dir);
        let task_id = TaskId::new();
        let mut sandbox = Sandbox::create(&config, task_id).await.unwrap();

        let script_path = sandbox
            .write_script("run.sh", "#!/bin/sh\necho hello")
            .await
            .unwrap();
        assert!(script_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(&script_path).unwrap();
            let mode = metadata.permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        sandbox.destroy().await.unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_sandbox_raii_cleanup() {
        let temp_dir = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        let config = SandboxConfig::new(&temp_dir);
        let task_id = TaskId::new();
        let sb_path;

        {
            let sandbox = Sandbox::create(&config, task_id).await.unwrap();
            sb_path = sandbox.path().to_path_buf();
            assert!(sb_path.exists());
            // Drop without destroy
        }

        assert!(!sb_path.exists(), "RAII Drop should clean up sandbox dir");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn test_default_base_dir_resolution_order() {
        let platform = PathBuf::from("/platform/tmp");
        let nested = |root: &str| {
            PathBuf::from(root)
                .join(default_root_name())
                .join("sandboxes")
        };
        #[cfg(unix)]
        assert_eq!(
            default_root_name(),
            format!("rusty_grid-{}", current_euid()),
            "one default root per user"
        );

        // 3. nothing set: the platform temp dir
        assert_eq!(
            resolve_default_base_dir(lookup(&[]), platform.clone()),
            nested("/platform/tmp")
        );
        // 2. TMPDIR beats the platform temp dir
        assert_eq!(
            resolve_default_base_dir(
                lookup(&[("TMPDIR", "/data/user/0/app/cache")]),
                platform.clone()
            ),
            nested("/data/user/0/app/cache")
        );
        // 1. RUSTY_GRID_SANDBOX_BASE_DIR beats both and is used as the base itself
        assert_eq!(
            resolve_default_base_dir(
                lookup(&[("TMPDIR", "/tmp/x"), (SANDBOX_BASE_DIR_ENV, "/big/disk/sb")]),
                platform.clone()
            ),
            PathBuf::from("/big/disk/sb")
        );
        // empty values do not count
        assert_eq!(
            resolve_default_base_dir(
                lookup(&[("TMPDIR", "  "), (SANDBOX_BASE_DIR_ENV, "")]),
                platform
            ),
            nested("/platform/tmp")
        );
    }

    #[tokio::test]
    async fn test_ensure_usable_creates_the_base_dir_and_leaves_no_probe_behind() {
        let root = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        let base = root.join("deep").join("base");
        let config = SandboxConfig::new(&base);

        config
            .ensure_usable()
            .await
            .expect("a creatable directory is usable");
        assert!(base.is_dir());
        assert_eq!(
            std::fs::read_dir(&base).unwrap().count(),
            0,
            "the probe file must be removed"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_ensure_usable_gives_a_clear_error_for_an_unwritable_base_dir() {
        let root = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        std::fs::create_dir_all(&root).unwrap();
        // A regular file in the way: nothing can be created below it, whoever runs the test.
        let blocker = root.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let config = SandboxConfig::new(blocker.join("sandboxes"));

        let err = config
            .ensure_usable()
            .await
            .expect_err("must not be usable");
        assert!(
            matches!(err, SandboxError::BaseDirUnusable { .. }),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(
            text.contains("blocker"),
            "the message must name the directory: {text}"
        );
        assert!(
            text.contains("--sandbox-base-dir") && text.contains("RUSTY_GRID_SANDBOX_BASE_DIR"),
            "the message must say how to fix it: {text}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A default configuration whose temp dir is a fresh directory below the platform temp dir,
    /// as `TMPDIR` would give it. Returns the temp dir, the private root and the configuration.
    #[cfg(unix)]
    fn default_config_in_fresh_temp() -> (PathBuf, PathBuf, SandboxConfig) {
        use std::os::unix::fs::PermissionsExt;
        let temp = std::env::temp_dir().join(format!("test_sb_temp_{}", TaskId::new()));
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = SandboxConfig::from_env(
            lookup(&[("TMPDIR", temp.to_str().unwrap())]),
            PathBuf::from("/unused/platform/tmp"),
        );
        let root = temp.join(default_root_name());
        (temp, root, config)
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    #[cfg(unix)]
    fn assert_unsafe(err: SandboxError, dir: &Path, reason_part: &str) {
        let text = err.to_string();
        assert!(
            matches!(&err, SandboxError::BaseDirUnsafe { path, reason, .. }
                if path == dir && reason.contains(reason_part)),
            "expected BaseDirUnsafe for {} containing {reason_part:?}, got {err:?}",
            dir.display()
        );
        assert!(
            text.contains(&dir.display().to_string())
                && text.contains("--sandbox-base-dir")
                && text.contains("RUSTY_GRID_SANDBOX_BASE_DIR"),
            "the message must name the directory and say how to fix it: {text}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_default_base_is_created_private() {
        let (temp, root, config) = default_config_in_fresh_temp();
        assert_eq!(config.base_dir, root.join("sandboxes"));

        config
            .ensure_usable()
            .await
            .expect("a fresh private root is usable");
        assert_eq!(
            mode_of(&root),
            0o700,
            "the private root must be created 700"
        );
        assert!(config.base_dir.is_dir());

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_default_base_refuses_an_open_root() {
        use std::os::unix::fs::PermissionsExt;
        let (temp, root, config) = default_config_in_fresh_temp();
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = config.ensure_usable().await.expect_err("mode 755 is open");
        assert_unsafe(err, &root, "mode is 755");
        assert_eq!(mode_of(&root), 0o755, "the worker must not change the mode");
        assert!(!config.base_dir.exists(), "nothing may be created inside");

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_default_base_refuses_a_symlinked_root() {
        let (temp, root, config) = default_config_in_fresh_temp();
        let elsewhere = temp.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();

        let err = config.ensure_usable().await.expect_err("a link is refused");
        assert_unsafe(err, &root, "symbolic link");
        assert_eq!(
            std::fs::read_dir(&elsewhere).unwrap().count(),
            0,
            "nothing may be created behind the link"
        );

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_default_base_refuses_a_root_that_is_a_file() {
        let (temp, root, config) = default_config_in_fresh_temp();
        std::fs::write(&root, b"x").unwrap();

        let err = config.ensure_usable().await.expect_err("a file is refused");
        assert_unsafe(err, &root, "not a directory");

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_default_base_refuses_a_root_or_temp_dir_owned_by_another_user() {
        let (temp, root, config) = default_config_in_fresh_temp();
        config.ensure_usable().await.expect("usable");
        // Both directories belong to the test's user. Checking them for any other user stands in
        // for directories that another user created.
        let euid = current_euid();
        let other = euid.wrapping_add(1);

        let root_meta = std::fs::symlink_metadata(&root).unwrap();
        assert_eq!(root_refusal(&root_meta, euid), None);
        let reason = root_refusal(&root_meta, other).expect("a root of another user is refused");
        assert!(
            reason.contains(&format!("belongs to user {euid}")),
            "{reason}"
        );

        let temp_meta = std::fs::metadata(&temp).unwrap();
        assert_eq!(parent_refusal(&temp_meta, euid), None);
        // Run as root, the temp dir belongs to root, which every user may rely on.
        if euid != 0 {
            let reason =
                parent_refusal(&temp_meta, other).expect("a temp dir of another user is refused");
            assert!(
                reason.contains(&format!("belongs to user {euid}")),
                "{reason}"
            );
        }
        // A temp dir that belongs to root, such as /tmp, is fine for every user.
        let slash_meta = std::fs::metadata("/").unwrap();
        assert_eq!(parent_refusal(&slash_meta, other), None);

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_default_base_refuses_an_open_temp_dir_without_sticky_bit() {
        use std::os::unix::fs::PermissionsExt;
        let (temp, root, config) = default_config_in_fresh_temp();

        // Writable by others, or by the group only: both could rename the root away.
        for mode in [0o777, 0o770] {
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(mode)).unwrap();
            let err = config
                .ensure_usable()
                .await
                .expect_err("others could rename the root away");
            assert_unsafe(err, &temp, &format!("mode is {mode:o}"));
            assert!(!root.exists(), "nothing may be created there");
        }

        // The sticky bit keeps others from renaming entries they do not own, as in /tmp.
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o1777)).unwrap();
        config
            .ensure_usable()
            .await
            .expect("a sticky temp dir like /tmp is fine");
        assert_eq!(mode_of(&root), 0o700);

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sandbox_create_rechecks_the_private_root() {
        let (temp, root, config) = default_config_in_fresh_temp();
        config.ensure_usable().await.expect("usable at start-up");

        // A temp cleaner removed the root after start-up: the next sandbox creates it again, private.
        std::fs::remove_dir_all(&root).unwrap();
        let mut sandbox = Sandbox::create(&config, TaskId::new())
            .await
            .expect("a removed root is created again");
        assert_eq!(mode_of(&root), 0o700);
        sandbox.destroy().await.unwrap();

        // Another user put their own directory there (a link stands in for it): no sandbox.
        std::fs::remove_dir_all(&root).unwrap();
        let elsewhere = temp.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        let err = match Sandbox::create(&config, TaskId::new()).await {
            Ok(_) => panic!("a sandbox must not be created behind a replaced root"),
            Err(err) => err,
        };
        assert_unsafe(err, &root, "symbolic link");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_explicit_base_dir_is_used_as_given() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("test_sb_explicit_{}", TaskId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();

        // Named by the operator: no private-root check, as before design 0021.
        let config = SandboxConfig::new(&dir);
        config
            .ensure_usable()
            .await
            .expect("an explicit directory is used as given");
        let mut sandbox = Sandbox::create(&config, TaskId::new()).await.unwrap();
        sandbox.destroy().await.unwrap();

        // A default configuration whose base was replaced by another directory skips the check too.
        let (temp, root, mut default_config) = default_config_in_fresh_temp();
        default_config.base_dir = dir.clone();
        default_config
            .ensure_usable()
            .await
            .expect("the private root applies only while the base lies inside it");
        assert!(
            !root.exists(),
            "the unused private root must not be created"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn test_base_from_the_variable_has_no_private_root() {
        let config = SandboxConfig::from_env(
            lookup(&[("TMPDIR", "/tmp/x"), (SANDBOX_BASE_DIR_ENV, "/big/disk/sb")]),
            PathBuf::from("/platform/tmp"),
        );
        assert_eq!(config.base_dir, PathBuf::from("/big/disk/sb"));
        assert_eq!(config.private_root, None);
        assert_eq!(SandboxConfig::new("/srv/sb").private_root, None);
        #[cfg(unix)]
        assert_eq!(
            SandboxConfig::from_env(lookup(&[("TMPDIR", "/tmp/x")]), PathBuf::from("/p"))
                .private_root,
            Some(PathBuf::from("/tmp/x").join(default_root_name()))
        );
    }

    #[tokio::test]
    async fn test_sandbox_keep_sandboxes() {
        let temp_dir = std::env::temp_dir().join(format!("test_sb_{}", TaskId::new()));
        let config = SandboxConfig::new(&temp_dir).with_keep_sandboxes(true);
        let task_id = TaskId::new();
        let sb_path;

        {
            let mut sandbox = Sandbox::create(&config, task_id).await.unwrap();
            sb_path = sandbox.path().to_path_buf();
            assert!(sb_path.exists());
            sandbox.destroy().await.unwrap();
        }

        assert!(
            sb_path.exists(),
            "Sandbox should be kept when keep_sandboxes is true"
        );
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_ensure_usable_removes_legacy_cache_dirs_and_leaves_cache_blobs_alone() {
        let root = std::env::temp_dir().join(format!("test_sb_legacy_cache_{}", TaskId::new()));
        let cache_dir = root.join("cache");
        let objects_dir = cache_dir.join("objects");
        let tmp_dir = cache_dir.join("tmp");
        let blobs_objects_dir = cache_dir.join("blobs").join("objects");
        let blobs_tmp_dir = cache_dir.join("blobs").join("tmp");

        std::fs::create_dir_all(&objects_dir).unwrap();
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::create_dir_all(&blobs_objects_dir).unwrap();
        std::fs::create_dir_all(&blobs_tmp_dir).unwrap();

        std::fs::write(objects_dir.join("deadbeef"), b"old_object").unwrap();
        std::fs::write(tmp_dir.join("partial.tmp"), b"old_tmp").unwrap();
        let blob_file = blobs_objects_dir.join("cd1234");
        let blob_tmp_file = blobs_tmp_dir.join("inflight.part");
        std::fs::write(&blob_file, b"keep_blob").unwrap();
        std::fs::write(&blob_tmp_file, b"keep_blob_tmp").unwrap();

        let config = SandboxConfig::new(&root);
        config
            .ensure_usable()
            .await
            .expect("ensure_usable succeeds and cleans legacy cache dirs");

        assert!(
            !objects_dir.exists(),
            "cache/objects must be removed at worker start"
        );
        assert!(
            !tmp_dir.exists(),
            "cache/tmp must be removed at worker start"
        );
        assert!(
            blob_file.is_file(),
            "cache/blobs/objects must be left untouched at worker start"
        );
        assert!(
            blob_tmp_file.is_file(),
            "cache/blobs/tmp must be left untouched at worker start"
        );
        assert_eq!(std::fs::read(&blob_file).unwrap(), b"keep_blob");
        assert_eq!(std::fs::read(&blob_tmp_file).unwrap(), b"keep_blob_tmp");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_ensure_usable_does_not_delete_through_symlinked_cache_dir() {
        let root = std::env::temp_dir().join(format!("test_sb_symlink_cache_{}", TaskId::new()));
        let outside =
            std::env::temp_dir().join(format!("test_sb_outside_target_{}", TaskId::new()));
        let outside_objects = outside.join("objects");
        let outside_tmp = outside.join("tmp");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside_objects).unwrap();
        std::fs::create_dir_all(&outside_tmp).unwrap();

        let outside_obj_file = outside_objects.join("pack-1234");
        let outside_tmp_file = outside_tmp.join("scratch");
        std::fs::write(&outside_obj_file, b"git_object_data").unwrap();
        std::fs::write(&outside_tmp_file, b"scratch_data").unwrap();

        let cache_link = root.join("cache");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &cache_link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(&outside, &cache_link).is_err() {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&cache_link)
                .arg(&outside)
                .status()
                .expect("run mklink /J");
            assert!(status.success(), "mklink /J must succeed");
        }

        let config = SandboxConfig::new(&root);
        config
            .ensure_usable()
            .await
            .expect("ensure_usable succeeds when cache is a symlink");

        assert!(
            outside_obj_file.is_file(),
            "symlinked cache target objects/ must not be deleted"
        );
        assert!(
            outside_tmp_file.is_file(),
            "symlinked cache target tmp/ must not be deleted"
        );
        assert_eq!(
            std::fs::read(&outside_obj_file).unwrap(),
            b"git_object_data"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn test_staged_file_in_place_mutation_does_not_corrupt_subsequent_tasks() {
        use rusty_grid_core::task::Bytes;
        use tokio::io::AsyncWriteExt;

        let temp_dir = std::env::temp_dir().join(format!("test_sb_bug1_{}", TaskId::new()));
        let config = SandboxConfig::new(&temp_dir);

        let original = b"original\n";
        let staged = StagedFile::new("input.txt", Bytes::from_static(original), false);

        // Task 1 stages and reads the file
        let mut sb1 = Sandbox::create(&config, TaskId::new()).await.unwrap();
        sb1.stage_files(std::slice::from_ref(&staged))
            .await
            .unwrap();
        let file1 = sb1.path().join("input.txt");
        assert_eq!(tokio::fs::read(&file1).await.unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&file1).unwrap().nlink(), 1);
        }

        // Task 2 stages the same file and appends in place
        let mut sb2 = Sandbox::create(&config, TaskId::new()).await.unwrap();
        sb2.stage_files(std::slice::from_ref(&staged))
            .await
            .unwrap();
        let file2 = sb2.path().join("input.txt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&file2).unwrap().nlink(), 1);
        }
        let mut f = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&file2)
            .await
            .unwrap();
        f.write_all(b"appended\n").await.unwrap();
        f.flush().await.unwrap();
        drop(f);
        assert_eq!(
            tokio::fs::read(&file2).await.unwrap(),
            b"original\nappended\n"
        );

        // Task 3 stages the same file and must still read the original bytes with nlink == 1
        let mut sb3 = Sandbox::create(&config, TaskId::new()).await.unwrap();
        sb3.stage_files(std::slice::from_ref(&staged))
            .await
            .unwrap();
        let file3 = sb3.path().join("input.txt");
        assert_eq!(tokio::fs::read(&file3).await.unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&file3).unwrap().nlink(), 1);
        }
        assert!(
            !temp_dir.join("cache").join("objects").exists(),
            "inline stage_files must not populate cache/objects"
        );

        sb1.destroy().await.unwrap();
        sb2.destroy().await.unwrap();
        sb3.destroy().await.unwrap();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// Design 0044 D5 (1): `ensure_usable` removes unlocked leftover `<base_dir>/<uuid>`
    /// directories and their `<base_dir>/.locks/<uuid>.lock` files (plus orphan lock files) when
    /// `keep_sandboxes == false`.
    #[tokio::test]
    async fn test_ensure_usable_sweeps_unlocked_leftover_uuid_sandboxes_and_locks() {
        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("sandboxes");
        let config = SandboxConfig::new(&base_dir);

        // Simulate two crashed task sandboxes whose lock files are no longer held by any process,
        // plus one orphan .lock file whose directory was already removed.
        let crashed_a = TaskId::new();
        let crashed_b = TaskId::new();
        let orphan_lock_id = TaskId::new();

        let dir_a = base_dir.join(crashed_a.to_string());
        let dir_b = base_dir.join(crashed_b.to_string());
        let locks_dir = base_dir.join(".locks");
        tokio::fs::create_dir_all(&dir_a).await.unwrap();
        tokio::fs::write(dir_a.join("partial.out"), b"leftover")
            .await
            .unwrap();
        tokio::fs::create_dir_all(&dir_b).await.unwrap();
        tokio::fs::create_dir_all(&locks_dir).await.unwrap();

        let lock_a = locks_dir.join(format!("{crashed_a}.lock"));
        let orphan_lock = locks_dir.join(format!("{orphan_lock_id}.lock"));
        tokio::fs::write(&lock_a, b"").await.unwrap();
        tokio::fs::write(&orphan_lock, b"").await.unwrap();

        config.ensure_usable().await.unwrap();

        assert!(!dir_a.exists(), "unlocked leftover sandbox A must be swept");
        assert!(!dir_b.exists(), "unlocked leftover sandbox B must be swept");
        assert!(
            !lock_a.exists(),
            "lock file for swept sandbox A must be removed"
        );
        assert!(!orphan_lock.exists(), "orphan lock file must be removed");
        assert!(locks_dir.is_dir(), ".locks directory itself must remain");
    }

    /// Design 0044 D5 (2): `ensure_usable` leaves a live `Sandbox` untouched even when a task
    /// deletes **everything** inside `<base_dir>/<task_id>` and a second `SandboxConfig` sharing
    /// the same `base_dir` runs `ensure_usable`.
    #[tokio::test]
    async fn test_ensure_usable_spares_live_sandbox_even_when_emptied() {
        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("sandboxes");
        let config_worker_1 = SandboxConfig::new(&base_dir);
        config_worker_1.ensure_usable().await.unwrap();

        let live_id = TaskId::new();
        let mut live_sb = Sandbox::create(&config_worker_1, live_id).await.unwrap();
        live_sb.write_file("work.txt", b"in-flight").await.unwrap();

        // Simulate a task deleting everything inside its own `<base_dir>/<task_id>` directory
        // (e.g. `rm -rf * .*`). Because the advisory lock lives in `<base_dir>/.locks/<task_id>.lock`,
        // the lock remains held.
        let mut entries = tokio::fs::read_dir(live_sb.path()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let p = entry.path();
            if p.is_dir() {
                tokio::fs::remove_dir_all(&p).await.unwrap();
            } else {
                tokio::fs::remove_file(&p).await.unwrap();
            }
        }
        assert!(
            std::fs::read_dir(live_sb.path()).unwrap().next().is_none(),
            "live sandbox directory is completely empty"
        );

        // Also place an unlocked crashed UUID sandbox alongside the live one to prove the sweep
        // actually ran.
        let crashed_id = TaskId::new();
        let crashed_dir = base_dir.join(crashed_id.to_string());
        tokio::fs::create_dir_all(&crashed_dir).await.unwrap();

        // A second worker sharing the same `base_dir` starts up and runs `ensure_usable`.
        let config_worker_2 = SandboxConfig::new(&base_dir);
        config_worker_2.ensure_usable().await.unwrap();

        assert!(
            !crashed_dir.exists(),
            "unlocked crashed sandbox must be swept"
        );
        assert!(
            live_sb.path().is_dir(),
            "live sandbox directory must survive even when completely emptied"
        );
        assert!(
            base_dir
                .join(".locks")
                .join(format!("{live_id}.lock"))
                .is_file(),
            "live sandbox external lock file must survive"
        );

        // The live task can still write outputs and clean up normally.
        live_sb.write_file("result.txt", b"done").await.unwrap();
        live_sb.destroy().await.unwrap();
        assert!(!base_dir.join(live_id.to_string()).exists());
    }

    /// Design 0044 D5 (3): `ensure_usable` leaves `<base_dir>/.locks`, `<base_dir>/cache/blobs`,
    /// `worker.id`, non-UUID directories, regular files with UUID names, and symbolic links
    /// untouched.
    #[tokio::test]
    async fn test_ensure_usable_leaves_locks_cache_blobs_worker_id_non_uuid_and_symlinks_untouched()
    {
        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("sandboxes");
        let outside_dir = temp.path().join("outside_target");
        tokio::fs::create_dir_all(&outside_dir).await.unwrap();
        tokio::fs::write(outside_dir.join(" precious.txt"), b"keep")
            .await
            .unwrap();

        let locks_dir = base_dir.join(".locks");
        tokio::fs::create_dir_all(&locks_dir).await.unwrap();
        let blobs_dir = base_dir.join("cache").join("blobs");
        tokio::fs::create_dir_all(&blobs_dir).await.unwrap();
        let blob_file = blobs_dir.join("deadbeef");
        tokio::fs::write(&blob_file, b"cached-blob").await.unwrap();

        let worker_id_file = base_dir.join("worker.id");
        tokio::fs::write(&worker_id_file, b"11111111-1111-1111-1111-111111111111")
            .await
            .unwrap();

        let custom_dir = base_dir.join("not-a-uuid-dir");
        tokio::fs::create_dir_all(&custom_dir).await.unwrap();

        let uuid_file = base_dir.join(TaskId::new().to_string());
        tokio::fs::write(&uuid_file, b"regular-file-with-uuid-name")
            .await
            .unwrap();

        #[cfg(unix)]
        let symlink_uuid = {
            let link_path = base_dir.join(TaskId::new().to_string());
            std::os::unix::fs::symlink(&outside_dir, &link_path).unwrap();
            link_path
        };

        let config = SandboxConfig::new(&base_dir);
        config.ensure_usable().await.unwrap();

        assert!(base_dir.join(".locks").is_dir());
        assert!(blob_file.is_file());
        assert!(worker_id_file.is_file());
        assert!(custom_dir.is_dir());
        assert!(uuid_file.is_file());
        assert!(outside_dir.join(" precious.txt").is_file());
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(&symlink_uuid)
                .unwrap()
                .file_type()
                .is_symlink(),
            "UUID-named symlink must not be followed or removed"
        );
    }

    /// Design 0044 D5 (4): `ensure_usable` removes nothing when `keep_sandboxes == true`, and a
    /// subsequent `ensure_usable` with `keep_sandboxes == false` sweeps those retained unlocked
    /// sandboxes.
    #[tokio::test]
    async fn test_ensure_usable_keep_sandboxes_retains_and_subsequent_default_sweeps() {
        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("sandboxes");

        let keep_config = SandboxConfig::new(&base_dir).with_keep_sandboxes(true);
        keep_config.ensure_usable().await.unwrap();

        let task_id = TaskId::new();
        let mut sb = Sandbox::create(&keep_config, task_id).await.unwrap();
        let sb_path = sb.path().to_path_buf();
        sb.write_file("debug.log", b"trace").await.unwrap();
        sb.destroy().await.unwrap();
        assert!(
            sb_path.is_dir(),
            "destroy() with keep_sandboxes == true must retain the sandbox directory"
        );

        // Restarting with keep_sandboxes == true must also leave retained sandboxes intact.
        keep_config.ensure_usable().await.unwrap();
        assert!(
            sb_path.is_dir(),
            "ensure_usable() with keep_sandboxes == true must not sweep retained sandboxes"
        );

        // Restarting without --keep-sandboxes (keep_sandboxes == false) sweeps the retained
        // unlocked sandbox directory and its lock file.
        let default_config = SandboxConfig::new(&base_dir).with_keep_sandboxes(false);
        default_config.ensure_usable().await.unwrap();
        assert!(
            !sb_path.exists(),
            "subsequent ensure_usable() with keep_sandboxes == false must sweep retained unlocked sandboxes"
        );
        assert!(
            !base_dir
                .join(".locks")
                .join(format!("{task_id}.lock"))
                .exists(),
            "lock file of swept retained sandbox must be removed"
        );
    }

    /// TEST-58, deterministic: `try_clone()` models a concurrent `fork()` inheriting the open lock
    /// descriptor before `exec`/`close`. On Unix, `flock` locks live on the open file description,
    /// so `destroy()` with `keep_sandboxes == true` must call `unlock()` (`LOCK_UN`) rather than
    /// merely dropping the worker's own `File`; otherwise the subsequent default `ensure_usable()`
    /// sees `WouldBlock` and leaves the retained sandbox unswept.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_keep_sandboxes_destroy_unlocks_even_with_inherited_lock_fd() {
        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("sandboxes");

        let keep_config = SandboxConfig::new(&base_dir).with_keep_sandboxes(true);
        keep_config.ensure_usable().await.unwrap();

        let task_id = TaskId::new();
        let mut sb = Sandbox::create(&keep_config, task_id).await.unwrap();
        let sb_path = sb.path().to_path_buf();
        let inherited_dup = sb
            .lock_file
            .as_ref()
            .expect("live sandbox holds lock file")
            .try_clone()
            .expect("dup lock fd");

        sb.destroy().await.unwrap();
        assert!(
            sb_path.is_dir(),
            "destroy() with keep_sandboxes == true must retain the sandbox directory"
        );

        let default_config = SandboxConfig::new(&base_dir).with_keep_sandboxes(false);
        default_config.ensure_usable().await.unwrap();
        assert!(
            !sb_path.exists(),
            "subsequent ensure_usable() with keep_sandboxes == false must sweep retained sandbox even while an inherited fd copy exists"
        );
        assert!(
            !base_dir
                .join(".locks")
                .join(format!("{task_id}.lock"))
                .exists(),
            "lock file of swept retained sandbox must be removed"
        );
        drop(inherited_dup);
    }

    #[cfg(unix)]
    #[test]
    fn pinned_dir_openat_never_follows_swapped_parent_symlink() {
        use std::ffi::OsStr;
        use std::io::Read;

        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"host-secret").unwrap();

        let cp_dir = temp.path().join("cp_root");
        let sub_dir = cp_dir.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("legit.txt"), b"legit-data").unwrap();

        // Pin `cp_root` and `sub` via `openat` before an attacker swaps `sub` on disk.
        let root_pinned = PinnedDir::open_root_nofollow(&cp_dir).unwrap();
        let sub_pinned = root_pinned.open_dir_nofollow(OsStr::new("sub")).unwrap();

        // Swap `cp_root/sub` to a symlink pointing to `outside`.
        let displaced = temp.path().join("displaced_sub");
        std::fs::rename(&sub_dir, &displaced).unwrap();
        std::os::unix::fs::symlink(&outside, &sub_dir).unwrap();

        // The already-pinned fd still reads the original `legit.txt` and never sees `secret.txt`.
        let entries = sub_pinned.read_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, OsStr::new("legit.txt"));
        assert_eq!(entries[0].kind, PinnedEntryKind::File);

        let (mut legit_file, _) = sub_pinned
            .open_file_nofollow(OsStr::new("legit.txt"))
            .unwrap();
        let mut buf = Vec::new();
        legit_file.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"legit-data");
        assert_eq!(
            sub_pinned
                .open_file_nofollow(OsStr::new("secret.txt"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );

        // Fresh traversal from `root_pinned` refuses the newly swapped `sub` symlink.
        let root_entries = root_pinned.read_entries().unwrap();
        assert_eq!(root_entries.len(), 1);
        assert_eq!(root_entries[0].kind, PinnedEntryKind::Symlink);
        assert_eq!(
            root_pinned
                .open_dir_nofollow(OsStr::new("sub"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            PinnedDir::open_root_nofollow(&sub_dir)
                .err()
                .map(|e| e.kind()),
            Some(std::io::ErrorKind::InvalidInput)
        );
    }

    #[test]
    fn test_normalize_relative_path_str_rejects_leading_slashes_and_collapses_curdir_and_empty() {
        for abs in [
            "/etc/passwd",
            "\\windows\\system32",
            "  /leading",
            "  \\unc",
        ] {
            let err = normalize_relative_path_str(abs)
                .expect_err("leading slash or backslash must be rejected");
            assert!(
                matches!(err, SandboxError::PathTraversal { ref reason, .. } if reason.contains("leading slash")),
                "unexpected error for {abs:?}: {err:?}"
            );
        }
        assert_eq!(
            normalize_relative_path_str("./a//b/./c").expect("curdir and empty segments"),
            "a/b/c"
        );
    }

    #[test]
    fn test_sandbox_config_default_under_and_blocking_private_root_checks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = SandboxConfig::default_under(tmp.path());
        assert!(
            cfg.base_dir.starts_with(tmp.path()),
            "default_under must place base_dir under the given temp_dir: {:?}",
            cfg.base_dir
        );
        assert_eq!(
            cfg.base_dir.file_name().and_then(|s| s.to_str()),
            Some("sandboxes")
        );

        #[cfg(unix)]
        {
            let root = tmp.path().join(default_root_name());
            std::fs::create_dir(&root).expect("mkdir root");
            set_permissions(&root, 0o777).expect("chmod 0777");

            let err1 = cfg
                .ensure_private_root_blocking()
                .expect_err("0o777 private root must fail ensure_private_root_blocking");
            assert!(
                matches!(err1, SandboxError::BaseDirUnsafe { .. }),
                "{err1:?}"
            );

            let err2 = cfg
                .ensure_private_root_recheck_blocking()
                .expect_err("0o777 private root must fail ensure_private_root_recheck_blocking");
            assert!(
                matches!(err2, SandboxError::BaseDirUnsafe { .. }),
                "{err2:?}"
            );

            // Non-AlreadyExists creation failure (read-only parent) must return PermissionDenied
            // rather than falling through to NotFound on symlink_metadata.
            if current_euid() != 0 {
                struct RestoreMode(PathBuf);
                impl Drop for RestoreMode {
                    fn drop(&mut self) {
                        let _ = set_permissions(&self.0, 0o700);
                    }
                }

                let ro_parent = tmp.path().join("ro_parent");
                std::fs::create_dir(&ro_parent).expect("mkdir ro_parent");
                set_permissions(&ro_parent, 0o500).expect("chmod 0500");
                let _guard = RestoreMode(ro_parent.clone());

                let ro_cfg = SandboxConfig::default_under(&ro_parent);
                let err_ro = ro_cfg
                    .ensure_private_root_blocking()
                    .expect_err("unwritable parent must fail");
                assert!(
                    matches!(
                        &err_ro,
                        SandboxError::BaseDirUnusable { source, .. }
                            if source.kind() == std::io::ErrorKind::PermissionDenied
                    ),
                    "expected BaseDirUnusable(PermissionDenied), got {err_ro:?}"
                );

                let err_locks =
                    ensure_locks_dir(&ro_parent).expect_err("unwritable base_dir must fail .locks");
                assert_eq!(
                    err_locks.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "expected PermissionDenied, got {err_locks:?}"
                );
            }
        }
    }

    #[test]
    fn test_legacy_cache_and_sandbox_sweep_skip_symlink_base_cache_locks_and_lockfile() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // 1. remove_legacy_staging_cache_sync must not follow symlinked base_dir or cache/objects.
        let real_base = tmp.path().join("real_base");
        let real_objects = real_base.join("cache").join("objects");
        std::fs::create_dir_all(&real_objects).expect("mkdir real_objects");
        let sentinel = real_objects.join("keep.txt");
        std::fs::write(&sentinel, b"keep").expect("write sentinel");

        let link_base = tmp.path().join("link_base");
        if try_create_test_symlink_dir(&real_base, &link_base) {
            remove_legacy_staging_cache_sync(&link_base);
            assert!(
                sentinel.exists(),
                "symlink base_dir must not traverse into real_base/cache/objects"
            );
        }

        let base2 = tmp.path().join("base2");
        let cache2 = base2.join("cache");
        std::fs::create_dir_all(&cache2).expect("mkdir cache2");
        let ext_objects = tmp.path().join("ext_objects");
        std::fs::create_dir_all(&ext_objects).expect("mkdir ext_objects");
        let ext_sentinel = ext_objects.join("keep.txt");
        std::fs::write(&ext_sentinel, b"keep").expect("write ext_sentinel");
        let link_objects = cache2.join("objects");
        if try_create_test_symlink_dir(&ext_objects, &link_objects) {
            remove_legacy_staging_cache_sync(&base2);
            assert!(
                ext_sentinel.exists(),
                "symlink cache/objects must not traverse into ext_objects"
            );
            assert!(
                std::fs::symlink_metadata(&link_objects).is_ok(),
                "symlink cache/objects itself must be skipped, not removed"
            );
        }

        // 2. sweep_leftover_sandboxes_sync must skip symlink base_dir, symlink .locks dir,
        //    and symlink .locks/<uuid>.lock file.
        let sweep_target = tmp.path().join("sweep_target");
        let orphan_id = TaskId::new();
        let orphan_dir = sweep_target.join(orphan_id.to_string());
        std::fs::create_dir_all(&orphan_dir).expect("mkdir orphan_dir");
        let link_sweep_base = tmp.path().join("link_sweep_base");
        if try_create_test_symlink_dir(&sweep_target, &link_sweep_base) {
            sweep_leftover_sandboxes_sync(&link_sweep_base);
            assert!(
                orphan_dir.exists(),
                "symlink base_dir must not sweep target sandbox directories"
            );
        }

        let base3 = tmp.path().join("base3");
        std::fs::create_dir_all(&base3).expect("mkdir base3");
        let ext_locks = tmp.path().join("ext_locks");
        std::fs::create_dir_all(&ext_locks).expect("mkdir ext_locks");
        let ext_lock_file = ext_locks.join(format!("{}.lock", TaskId::new()));
        std::fs::write(&ext_lock_file, b"").expect("write ext_lock_file");
        let link_locks = base3.join(".locks");
        if try_create_test_symlink_dir(&ext_locks, &link_locks) {
            sweep_leftover_sandboxes_sync(&base3);
            assert!(
                ext_lock_file.exists(),
                "symlink .locks dir must not unlink lock files in external target"
            );
        }

        let base4 = tmp.path().join("base4");
        let locks4 = base4.join(".locks");
        std::fs::create_dir_all(&locks4).expect("mkdir locks4");
        let ext_file = tmp.path().join("ext_file.txt");
        std::fs::write(&ext_file, b"keep").expect("write ext_file");
        let link_lock_file = locks4.join(format!("{}.lock", TaskId::new()));
        if try_create_test_symlink_file(&ext_file, &link_lock_file) {
            sweep_leftover_sandboxes_sync(&base4);
            assert!(
                ext_file.exists() && std::fs::symlink_metadata(&link_lock_file).is_ok(),
                "symlink .locks/<uuid>.lock must be skipped safely"
            );
        }
    }

    #[test]
    fn test_sandbox_error_classifiers_cover_every_variant() {
        let tid = TaskId::new();
        let base_unusable = SandboxError::BaseDirUnusable {
            path: PathBuf::from("/tmp/x"),
            source: std::io::Error::other("io"),
        };
        let base_unsafe = SandboxError::BaseDirUnsafe {
            path: PathBuf::from("/tmp/x"),
            reason: "world-writable".into(),
            remedy: "chmod 700".into(),
        };
        let io_err = SandboxError::Io {
            task_id: tid,
            source: std::io::Error::other("io"),
        };
        let already = SandboxError::AlreadyExists {
            task_id: tid,
            path: PathBuf::from("/tmp/x"),
        };
        let perm = SandboxError::Permission {
            task_id: tid,
            path: "a".into(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        };
        let traversal = SandboxError::PathTraversal {
            task_id: tid,
            path: "../etc".into(),
            reason: "traversal".into(),
        };

        assert!(base_unusable.is_base_failure());
        assert!(base_unsafe.is_base_failure());
        assert!(!io_err.is_base_failure());
        assert!(!already.is_base_failure());
        assert!(!perm.is_base_failure());
        assert!(!traversal.is_base_failure());

        assert!(base_unusable.is_create_refusal());
        assert!(base_unsafe.is_create_refusal());
        assert!(io_err.is_create_refusal());
        assert!(already.is_create_refusal());
        assert!(perm.is_create_refusal());
        assert!(!traversal.is_create_refusal());
    }

    #[test]
    fn test_is_real_owned_helpers_distinguish_dir_file_and_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("real_dir");
        std::fs::create_dir(&dir).expect("mkdir");
        let file_path = tmp.path().join("real_file.txt");
        std::fs::write(&file_path, b"hi").expect("write");

        let dir_meta = std::fs::symlink_metadata(&dir).expect("dir meta");
        let file_meta = std::fs::symlink_metadata(&file_path).expect("file meta");

        assert!(is_real_owned_dir(&dir, &dir_meta));
        assert!(!is_real_owned_dir(&file_path, &file_meta));

        assert!(is_real_owned_file(&file_path, &file_meta));
        assert!(!is_real_owned_file(&dir, &dir_meta));

        let open_file = std::fs::File::open(&file_path).expect("open file");
        let open_file_meta = open_file.metadata().expect("open file meta");
        assert!(is_real_owned_open_file(&open_file, &open_file_meta));

        #[cfg(unix)]
        {
            let open_dir = std::fs::File::open(&dir).expect("open dir");
            let open_dir_meta = open_dir.metadata().expect("open dir meta");
            assert!(!is_real_owned_open_file(&open_dir, &open_dir_meta));
        }

        let dir_link = tmp.path().join("dir_link");
        if try_create_test_symlink_dir(&dir, &dir_link) {
            let link_meta = std::fs::symlink_metadata(&dir_link).expect("dir_link meta");
            assert!(!is_real_owned_dir(&dir_link, &link_meta));
            assert!(!is_real_owned_file(&dir_link, &link_meta));
        }

        let file_link = tmp.path().join("file_link");
        if try_create_test_symlink_file(&file_path, &file_link) {
            let link_meta = std::fs::symlink_metadata(&file_link).expect("file_link meta");
            assert!(!is_real_owned_dir(&file_link, &link_meta));
            assert!(!is_real_owned_file(&file_link, &link_meta));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_pinned_dir_security_flags_dev_ino_entries_and_lock_inode_swap() {
        use std::ffi::{CString, OsStr};
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root_path = tmp.path().join("root");
        let sub_path = root_path.join("subdir");
        let file_path = root_path.join("hello.txt");
        let link_file = root_path.join("sym_file");
        let link_dir = root_path.join("sym_dir");
        let fifo_path = root_path.join("pipe.fifo");
        std::fs::create_dir_all(&sub_path).expect("mkdir sub");
        std::fs::write(&file_path, b"payload").expect("write file");
        std::os::unix::fs::symlink(&file_path, &link_file).expect("symlink file");
        std::os::unix::fs::symlink(&sub_path, &link_dir).expect("symlink dir");

        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("c_fifo");
        // SAFETY: valid NUL-terminated path inside test tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        // verify_owned_dir_stat rejects non-directory stat and foreign UID.
        let file_fd = std::fs::File::open(&file_path).expect("open file");
        let file_st = fstat_raw(file_fd.as_raw_fd()).expect("fstat file");
        assert_eq!(
            verify_owned_dir_stat(&file_st)
                .expect_err("file stat must fail")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        let dir_fd = std::fs::File::open(&root_path).expect("open dir");
        let mut dir_st = fstat_raw(dir_fd.as_raw_fd()).expect("fstat dir");
        verify_owned_dir_stat(&dir_st).expect("owned dir stat passes");
        dir_st.st_uid = current_euid().wrapping_add(1);
        assert_eq!(
            verify_owned_dir_stat(&dir_st)
                .expect_err("foreign uid must fail")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        // open_root_nofollow sets FD_CLOEXEC, returns real (dev, ino), rejects file & symlink.
        let pinned_root = PinnedDir::open_root_nofollow(&root_path).expect("open root");
        // SAFETY: `pinned_root.fd` is an open directory fd.
        let root_fd_flags = unsafe { libc::fcntl(pinned_root.fd.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(
            root_fd_flags & libc::FD_CLOEXEC,
            0,
            "open_root_nofollow must set O_CLOEXEC"
        );
        let root_meta = std::fs::metadata(&root_path).expect("root meta");
        assert_eq!(
            pinned_root.dev_ino().expect("dev_ino"),
            (root_meta.dev(), root_meta.ino())
        );
        assert_eq!(
            PinnedDir::open_root_nofollow(&file_path)
                .expect_err("file as root")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            PinnedDir::open_root_nofollow(&link_dir)
                .expect_err("symlink as root")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        // read_entries_limited classifies Dir, File, Symlink, and Other (FIFO).
        let entries = pinned_root.read_entries().expect("read_entries");
        let find_kind = |name: &str| {
            entries
                .iter()
                .find(|e| e.name == OsStr::new(name))
                .map(|e| e.kind)
        };
        assert_eq!(find_kind("subdir"), Some(PinnedEntryKind::Dir));
        assert_eq!(find_kind("hello.txt"), Some(PinnedEntryKind::File));
        assert_eq!(find_kind("sym_file"), Some(PinnedEntryKind::Symlink));
        assert_eq!(find_kind("pipe.fifo"), Some(PinnedEntryKind::Other));

        // open_dir_nofollow sets FD_CLOEXEC and rejects non-dir and symlink.
        let pinned_sub = pinned_root
            .open_dir_nofollow(OsStr::new("subdir"))
            .expect("open subdir");
        // SAFETY: `pinned_sub.fd` is an open directory fd.
        let sub_fd_flags = unsafe { libc::fcntl(pinned_sub.fd.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(
            sub_fd_flags & libc::FD_CLOEXEC,
            0,
            "open_dir_nofollow must set O_CLOEXEC"
        );
        assert_eq!(
            pinned_root
                .open_dir_nofollow(OsStr::new("hello.txt"))
                .expect_err("file as subdir")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            pinned_root
                .open_dir_nofollow(OsStr::new("sym_dir"))
                .expect_err("symlink as subdir")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        // open_file_nofollow sets FD_CLOEXEC, rejects symlink (O_NOFOLLOW), and rejects FIFO
        // immediately without blocking (O_NONBLOCK).
        let (opened_file, _) = pinned_root
            .open_file_nofollow(OsStr::new("hello.txt"))
            .expect("open hello.txt");
        // SAFETY: `opened_file` is an open file fd.
        let file_fd_flags = unsafe { libc::fcntl(opened_file.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(
            file_fd_flags & libc::FD_CLOEXEC,
            0,
            "open_file_nofollow must set O_CLOEXEC"
        );
        assert_eq!(
            pinned_root
                .open_file_nofollow(OsStr::new("sym_file"))
                .expect_err("symlink file must fail")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            pinned_root
                .open_file_nofollow(OsStr::new("pipe.fifo"))
                .expect_err("FIFO must fail non-blocking")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        // lock_file_is_still_named must require BOTH dev AND ino to match (same-fs unlink +
        // recreate keeps dev identical while changing ino).
        let lock_path = tmp.path().join("swap.lock");
        let f1 = std::fs::File::create(&lock_path).expect("create lock1");
        let m1 = f1.metadata().expect("meta1");
        assert!(lock_file_is_still_named(&lock_path, &f1, &m1));
        std::fs::remove_file(&lock_path).expect("unlink lock1");
        let _f2 = std::fs::File::create(&lock_path).expect("create lock2");
        assert!(
            !lock_file_is_still_named(&lock_path, &f1, &m1),
            "replaced lock file on same filesystem (same dev, new ino) must return false"
        );
    }

    #[tokio::test]
    async fn test_sandbox_task_id_stage_size_boundaries_and_keep_on_drop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = SandboxConfig::new(tmp.path().join("sandboxes")).with_keep_sandboxes(true);
        let task_id = TaskId::new();
        assert_ne!(task_id, TaskId::default());

        let sandbox = Sandbox::create(&config, task_id)
            .await
            .expect("create sandbox");
        let sb_path = sandbox.path().to_path_buf();
        assert_eq!(sandbox.task_id(), task_id);

        let fake_file = |name: &str, size: u64| StagedFile {
            path: name.to_string(),
            size,
            sha256: [0u8; 32],
            executable: false,
            data: rusty_grid_core::task::Bytes::new(),
        };

        // Exact per-file limit passes the size check and reaches checksum verification.
        let err_exact_single = sandbox
            .stage_files(&[fake_file("exact.bin", MAX_STAGED_FILE_BYTES as u64)])
            .await
            .expect_err("bogus checksum at exact limit");
        assert!(
            matches!(err_exact_single, SandboxError::PathTraversal { ref reason, .. } if reason.contains("Checksum")),
            "exact MAX_STAGED_FILE_BYTES must pass size check, got {err_exact_single:?}"
        );

        // One byte over per-file limit fails the per-file size check.
        let err_over_single = sandbox
            .stage_files(&[fake_file("over.bin", MAX_STAGED_FILE_BYTES as u64 + 1)])
            .await
            .expect_err("over per-file limit");
        assert!(
            matches!(err_over_single, SandboxError::PathTraversal { ref reason, .. } if reason.contains("exceeds limit")),
            "MAX_STAGED_FILE_BYTES + 1 must fail per-file limit, got {err_over_single:?}"
        );

        // Two files summing to exact aggregate limit pass aggregate check and hit checksum on
        // the second file; adding 1 byte triggers the aggregate size check (1 byte allocated).
        let first_valid = StagedFile::new("part1.bin", vec![0u8; 1], false);
        assert!(first_valid.verify_checksum());
        let remaining_exact = (MAX_AGGREGATE_STAGED_BYTES as u64) - 1;
        let remaining_over = MAX_AGGREGATE_STAGED_BYTES as u64;
        assert!(remaining_over <= MAX_STAGED_FILE_BYTES as u64);

        let err_exact_agg = sandbox
            .stage_files(&[first_valid.clone(), fake_file("part2.bin", remaining_exact)])
            .await
            .expect_err("bogus checksum at exact aggregate limit");
        assert!(
            matches!(err_exact_agg, SandboxError::PathTraversal { ref reason, .. } if reason.contains("Checksum")),
            "exact MAX_AGGREGATE_STAGED_BYTES must pass aggregate check, got {err_exact_agg:?}"
        );

        let err_over_agg = sandbox
            .stage_files(&[first_valid, fake_file("part2.bin", remaining_over)])
            .await
            .expect_err("over aggregate limit");
        assert!(
            matches!(err_over_agg, SandboxError::PathTraversal { ref reason, .. } if reason.contains("Aggregate")),
            "MAX_AGGREGATE_STAGED_BYTES + 1 must fail aggregate check, got {err_over_agg:?}"
        );

        // Dropping an un-destroyed Sandbox with keep_sandboxes=true must preserve its directory.
        drop(sandbox);
        assert!(
            sb_path.exists(),
            "Drop must preserve sandbox directory when keep_sandboxes=true and destroyed=false"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_private_dir_tests {
    use super::{
        ensure_locks_dir, ensure_private_dir, ensure_private_dir_recheck,
        ensure_private_dir_windows_with, is_real_owned_dir, Sandbox, SandboxConfig, SandboxError,
    };
    use rusty_grid_core::private_file::{
        create_or_open_private_dir_all_with_hooks, current_user_sid, dir_open_grants,
        inspect_dir_security_no_follow, read_dacl, DirSecuritySnapshot, PrivateDirOutcome,
        SID_ALL_APP_PACKAGES, SID_ANONYMOUS_LOGON, SID_AUTHENTICATED_USERS, SID_GUESTS,
        SID_NETWORK, SID_USERS,
    };
    use rusty_grid_core::task::TaskId;
    use std::path::Path;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    fn open_parent() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let status = Command::new("icacls")
            .arg(dir.path())
            .args(["/grant", "*S-1-1-0:(OI)(CI)R", "*S-1-5-32-545:(OI)(CI)R"])
            .status()
            .expect("icacls");
        assert!(status.success());
        dir
    }

    fn make_junction(link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("mklink /J")
            .status;
        assert!(status.success(), "mklink /J failed");
    }

    fn capture_thread_warnings<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
        #[derive(Default)]
        struct Visitor(String);
        impl tracing::field::Visit for Visitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.0 = value.to_string();
                }
            }
        }
        struct WarnCollector {
            warnings: Arc<Mutex<Vec<String>>>,
            thread_id: std::thread::ThreadId,
        }
        impl tracing::Subscriber for WarnCollector {
            fn register_callsite(
                &self,
                metadata: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                if *metadata.level() <= tracing::Level::WARN {
                    tracing::subscriber::Interest::always()
                } else {
                    tracing::subscriber::Interest::never()
                }
            }
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                *metadata.level() <= tracing::Level::WARN
            }
            fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
                Some(tracing::metadata::LevelFilter::WARN)
            }
            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }
            fn event(&self, event: &tracing::Event<'_>) {
                if *event.metadata().level() == tracing::Level::WARN
                    && std::thread::current().id() == self.thread_id
                {
                    let mut v = Visitor::default();
                    event.record(&mut v);
                    self.warnings.lock().unwrap().push(v.0);
                }
            }
            fn enter(&self, _span: &tracing::span::Id) {}
            fn exit(&self, _span: &tracing::span::Id) {}
        }

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let thread_id = std::thread::current().id();
        let dispatch = tracing::Dispatch::new(WarnCollector {
            warnings: Arc::clone(&warnings),
            thread_id,
        });
        let _second_dispatch = tracing::Dispatch::new(WarnCollector {
            warnings: Arc::clone(&warnings),
            thread_id,
        });
        let out = tracing::dispatcher::with_default(&dispatch, || {
            tracing::callsite::rebuild_interest_cache();
            f()
        });
        let collected = warnings.lock().unwrap().clone();
        (out, collected)
    }

    #[test]
    fn a_missing_dir_is_created_with_the_protected_owner_only_dacl() {
        let tmp = open_parent();
        let base = tmp.path().join("work").join("sandboxes");
        ensure_private_dir(&base).unwrap();
        assert!(base.is_dir());
        let user = current_user_sid().unwrap();
        // Both the missing intermediate ancestor (`work`) and `sandboxes` must be created private.
        for dir in [tmp.path().join("work"), base.clone()] {
            let (aces, protected) = read_dacl(&dir).unwrap();
            assert!(
                protected,
                "the DACL of {} must not inherit entries from its parent",
                dir.display()
            );
            assert!(dir_open_grants(&aces, &user).is_empty(), "{aces:?}");
            assert!(
                aces.iter().any(|a| a.sid.eq_ignore_ascii_case(&user)),
                "{aces:?}"
            );
        }
        // A task folder created inside inherits only the private entries.
        let task = base.join("task");
        std::fs::create_dir(&task).unwrap();
        let (task_aces, _) = read_dacl(&task).unwrap();
        assert!(
            dir_open_grants(&task_aces, &user).is_empty(),
            "{task_aces:?}"
        );
    }

    #[test]
    fn an_existing_dir_is_used_as_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let before = read_dacl(tmp.path()).unwrap();
        ensure_private_dir(tmp.path()).unwrap();
        assert_eq!(read_dacl(tmp.path()).unwrap(), before);
    }

    #[tokio::test]
    async fn s1_junction_and_file_bases_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let junction = tmp.path().join("junction_base");
        make_junction(&junction, &elsewhere);

        let err = SandboxConfig::new(&junction)
            .ensure_usable()
            .await
            .expect_err("a junction base must be refused");
        assert!(
            matches!(&err, SandboxError::BaseDirUnsafe { path, reason, .. }
                if path == &junction && reason.contains("reparse point")),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read_dir(&elsewhere).unwrap().count(),
            0,
            "nothing may be created inside the junction target"
        );

        // Even a dangling junction (target removed) is refused as BaseDirUnsafe, never overwritten.
        std::fs::remove_dir(&elsewhere).unwrap();
        let err_dangling = ensure_private_dir(&junction).expect_err("dangling junction refused");
        assert!(
            matches!(&err_dangling, SandboxError::BaseDirUnsafe { reason, .. }
                if reason.contains("reparse point")),
            "{err_dangling:?}"
        );

        // A regular file at the base path is refused as BaseDirUnsafe.
        let file_base = tmp.path().join("file_base");
        std::fs::write(&file_base, b"not a dir").unwrap();
        let err_file = ensure_private_dir(&file_base).expect_err("file base refused");
        assert!(
            matches!(&err_file, SandboxError::BaseDirUnsafe { path, reason, .. }
                if path == &file_base && reason.contains("not a directory")),
            "{err_file:?}"
        );
    }

    #[test]
    fn s1_base_owned_by_untrusted_sid_is_refused() {
        // 1. Real read-only check on `%SystemRoot%` (`C:\Windows`), which is owned by
        //    `NT SERVICE\TrustedInstaller` (`S-1-5-80-...`), outside {user, SYSTEM, Administrators}.
        if let Some(sys_root) = std::env::var_os("SystemRoot") {
            let sys_path = std::path::PathBuf::from(sys_root);
            if let Ok(snap) = inspect_dir_security_no_follow(&sys_path) {
                if let Ok(ref owner) = snap.owner_sid {
                    let me = current_user_sid().unwrap();
                    if !rusty_grid_core::private_file::is_trusted_owner_sid(owner, &me) {
                        let err = ensure_private_dir(&sys_path)
                            .expect_err("TrustedInstaller-owned directory must be refused");
                        assert!(
                            matches!(&err, SandboxError::BaseDirUnsafe { path, reason, .. }
                                if path == &sys_path && reason.contains(owner)),
                            "{err:?}"
                        );
                        if let Ok(sys_meta) = std::fs::symlink_metadata(&sys_path) {
                            assert!(
                                !is_real_owned_dir(&sys_path, &sys_meta),
                                "is_real_owned_dir must reject directories owned by untrusted SIDs"
                            );
                        }
                    }
                }
            }
        }

        // 2. Deterministic check for another local user SID (`S-1-5-21-1-2-3-1002`) without elevation.
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path();
        let me = "S-1-5-21-1-2-3-1001";
        let other_local = "S-1-5-21-1-2-3-1002";
        let err = ensure_private_dir_windows_with(
            target,
            true,
            || Ok(me.to_string()),
            |_| Ok(PrivateDirOutcome::Existing),
            |p| {
                let owner = if p == target { other_local } else { me };
                Ok(DirSecuritySnapshot {
                    is_reparse_point: false,
                    is_dir: true,
                    persistent_acls: Ok(true),
                    owner_sid: Ok(owner.to_string()),
                    dacl: Ok((Vec::new(), true)),
                })
            },
        )
        .expect_err("foreign local user owner must be refused");
        assert!(
            matches!(&err, SandboxError::BaseDirUnsafe { reason, .. }
                if reason.contains(other_local)),
            "{err:?}"
        );
    }

    #[test]
    fn s1_write_grants_are_refused_and_read_only_grants_warn_once_with_working_remedy() {
        let tmp = tempfile::tempdir().unwrap();
        let user = current_user_sid().unwrap();

        // 1. Write-class foreign grant (`Modify` to `BUILTIN\Guests`, which exists on every
        //    Windows edition including Home, unlike `Remote Desktop Users`) is REFUSED.
        let write_dir = tmp.path().join("existing_write_open");
        ensure_private_dir(&write_dir).unwrap();
        let status = Command::new("icacls")
            .arg(&write_dir)
            .args([
                "/grant",
                &format!("*{SID_GUESTS}:(OI)(CI)M"),
                &format!("*{SID_NETWORK}:(OI)(CI)R"),
            ])
            .status()
            .expect("icacls");
        assert!(status.success());
        let err_write =
            ensure_private_dir(&write_dir).expect_err("foreign write grant must be refused");
        match &err_write {
            SandboxError::BaseDirUnsafe {
                path,
                reason,
                remedy,
            } => {
                assert_eq!(path, &write_dir);
                assert!(reason.contains("BUILTIN\\Guests"), "{reason}");
                assert!(remedy.contains("/remove:g"), "{remedy}");
                assert!(remedy.contains(SID_GUESTS), "{remedy}");
                assert!(remedy.contains(SID_NETWORK), "{remedy}");
            }
            other => panic!("expected BaseDirUnsafe, got {other:?}"),
        }

        // 1b. ProgramData-style `(CI)(WD,AD,WEA,WA)` + `(OI)(CI)RX` to `BUILTIN\Users` is REFUSED.
        let programdata_like = tmp.path().join("programdata_like");
        ensure_private_dir(&programdata_like).unwrap();
        let status_pd = Command::new("icacls")
            .arg(&programdata_like)
            .args([
                "/grant",
                &format!("*{SID_USERS}:(OI)(CI)RX"),
                &format!("*{SID_USERS}:(CI)(WD,AD,WEA,WA)"),
            ])
            .status()
            .expect("icacls");
        assert!(status_pd.success());
        let err_pd = ensure_private_dir(&programdata_like)
            .expect_err("ProgramData-style Users write grant must be refused");
        assert!(
            matches!(&err_pd, SandboxError::BaseDirUnsafe { path, reason, .. }
                if path == &programdata_like && reason.contains("BUILTIN\\Users")),
            "{err_pd:?}"
        );

        // 2. Read-only foreign grants warn ONCE per path per process, stay silent on recheck, and
        //    executing the printed `icacls` remedy leaves zero foreign entries.
        let read_dir = tmp.path().join("existing_read_open");
        ensure_private_dir(&read_dir).unwrap();
        let status_ro = Command::new("icacls")
            .arg(&read_dir)
            .args([
                "/grant",
                &format!("*{SID_NETWORK}:(OI)(CI)R"),
                &format!("*{SID_ANONYMOUS_LOGON}:(OI)(CI)R"),
                &format!("*{SID_GUESTS}:(OI)(CI)RX"),
                &format!("*{SID_ALL_APP_PACKAGES}:(OI)(CI)RX"),
            ])
            .status()
            .expect("icacls");
        assert!(status_ro.success());

        // A per-task recheck before startup warning is silent and does not consume the one-time
        // startup warning.
        let (recheck_res, recheck_warnings) =
            capture_thread_warnings(|| ensure_private_dir_recheck(&read_dir));
        recheck_res.unwrap();
        assert!(recheck_warnings.is_empty(), "{recheck_warnings:?}");

        let (res1, warnings1) = capture_thread_warnings(|| ensure_private_dir(&read_dir));
        res1.expect("read-only foreign grants warn rather than refusing");
        assert_eq!(warnings1.len(), 1, "{warnings1:?}");
        let msg = &warnings1[0];
        for expected in [
            "NETWORK",
            "ANONYMOUS LOGON",
            "BUILTIN\\Guests",
            "ALL APPLICATION PACKAGES",
            &format!("*{user}:(OI)(CI)F"),
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            "/remove:g",
        ] {
            assert!(
                msg.contains(expected),
                "expected {expected:?} in warning: {msg}"
            );
        }

        // Subsequent `ensure_private_dir` and `ensure_private_dir_recheck` calls on the same path
        // do NOT repeat the warning.
        let (res2, warnings2) = capture_thread_warnings(|| {
            ensure_private_dir(&read_dir).unwrap();
            ensure_private_dir_recheck(&read_dir).unwrap();
        });
        let () = res2;
        assert!(warnings2.is_empty(), "{warnings2:?}");

        // Execute the exact printed `icacls` command and verify no foreign entry remains.
        use std::os::windows::process::CommandExt;
        let cmd_str = msg
            .split("to make it private run: ")
            .nth(1)
            .expect("warning must contain remedy command");
        let fix_out = Command::new("cmd")
            .arg("/C")
            .raw_arg(cmd_str)
            .output()
            .expect("run icacls remedy");
        assert!(
            fix_out.status.success(),
            "remedy failed: {cmd_str}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&fix_out.stdout),
            String::from_utf8_lossy(&fix_out.stderr)
        );
        let (fixed_aces, fixed_protected) = read_dacl(&read_dir).unwrap();
        assert!(fixed_protected);
        assert!(
            dir_open_grants(&fixed_aces, &user).is_empty(),
            "foreign entries remained after running remedy: {fixed_aces:?}"
        );

        // 3. Unreadable DACL on an existing trusted-owner directory emits WARN once (not DEBUG).
        let unreadable_dir = tmp.path().join("unreadable_dacl_dir");
        ensure_private_dir(&unreadable_dir).unwrap();
        let inspect_unreadable = |p: &Path| {
            if p == unreadable_dir {
                Ok(DirSecuritySnapshot {
                    is_reparse_point: false,
                    is_dir: true,
                    persistent_acls: Ok(true),
                    owner_sid: Ok(user.clone()),
                    dacl: Err(std::io::Error::from_raw_os_error(5)),
                })
            } else {
                inspect_dir_security_no_follow(p)
            }
        };
        let (res_unreadable, warn_unreadable) = capture_thread_warnings(|| {
            ensure_private_dir_windows_with(
                &unreadable_dir,
                true,
                || Ok(user.clone()),
                |_| Ok(PrivateDirOutcome::Existing),
                inspect_unreadable,
            )
        });
        res_unreadable.unwrap();
        assert_eq!(warn_unreadable.len(), 1, "{warn_unreadable:?}");
        assert!(
            warn_unreadable[0].contains("could not read the DACL of task directory"),
            "{warn_unreadable:?}"
        );
        let (_, warn_unreadable_again) = capture_thread_warnings(|| {
            ensure_private_dir_windows_with(
                &unreadable_dir,
                true,
                || Ok(user.clone()),
                |_| Ok(PrivateDirOutcome::Existing),
                inspect_unreadable,
            )
            .unwrap();
        });
        assert!(
            warn_unreadable_again.is_empty(),
            "{warn_unreadable_again:?}"
        );
    }

    #[test]
    fn s2_parent_chain_refuses_mutable_or_reparse_ancestors_and_creates_missing_ancestors_privately(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let user = current_user_sid().unwrap();

        // 1. Ancestor granting `Authenticated Users: (OI)(CI)M` (like an unprotected `D:\ox`
        //    inheriting from a drive root) is refused BEFORE creating `sandboxes` inside it.
        let open_anc = tmp.path().join("ox");
        ensure_private_dir(&open_anc).unwrap();
        let status = Command::new("icacls")
            .arg(&open_anc)
            .args(["/grant", &format!("*{SID_AUTHENTICATED_USERS}:(OI)(CI)M")])
            .status()
            .expect("icacls");
        assert!(status.success());

        let under_open_anc = open_anc.join("sandboxes");
        let err_anc = ensure_private_dir(&under_open_anc)
            .expect_err("ancestor mutable by Authenticated Users must be refused");
        assert!(
            matches!(&err_anc, SandboxError::BaseDirUnsafe { path, reason, .. }
                if path == &open_anc && reason.contains("Authenticated Users")),
            "{err_anc:?}"
        );
        assert!(
            !under_open_anc.exists(),
            "must not create target inside an unsafe ancestor"
        );

        // 2. Ancestor below the drive root that is a junction is refused before following it.
        let real_anc = tmp.path().join("real_anc");
        ensure_private_dir(&real_anc).unwrap();
        let junc_anc = tmp.path().join("junc_anc");
        make_junction(&junc_anc, &real_anc);
        let under_junc = junc_anc.join("sandboxes");
        let err_junc =
            ensure_private_dir(&under_junc).expect_err("junction ancestor must be refused");
        assert!(
            matches!(&err_junc, SandboxError::BaseDirUnsafe { path, reason, .. }
                if path == &junc_anc && reason.contains("reparse point")),
            "{err_junc:?}"
        );
        assert!(!real_anc.join("sandboxes").exists());

        // 3. Missing intermediate ancestors under a read-open parent are created with the
        //    protected owner-only descriptor rather than `create_dir_all`.
        let parent = open_parent();
        let a = parent.path().join("missing_a");
        let b = a.join("missing_b");
        let leaf = b.join("sandboxes");
        ensure_private_dir(&leaf).unwrap();
        for dir in [&a, &b, &leaf] {
            let (aces, protected) = read_dacl(dir).unwrap();
            assert!(protected, "{} must be protected", dir.display());
            assert!(
                dir_open_grants(&aces, &user).is_empty(),
                "{}: {aces:?}",
                dir.display()
            );
        }

        // 4. A non-directory file on the ancestor chain is reported with that ancestor's path, not
        //    the target root's path.
        let file_anc = tmp.path().join("file_anc");
        std::fs::write(&file_anc, b"not a directory").unwrap();
        let under_file_anc = file_anc.join("sandboxes");
        let err_file_anc =
            ensure_private_dir(&under_file_anc).expect_err("file ancestor must be refused");
        assert!(
            matches!(&err_file_anc, SandboxError::BaseDirUnusable { path, .. }
                if path == &file_anc),
            "{err_file_anc:?}"
        );
    }

    #[tokio::test]
    async fn s2_per_task_recheck_runs_and_deleted_base_is_recreated_privately() {
        let parent = open_parent();
        let base = parent.path().join("sandboxes");
        let config = SandboxConfig::new(&base);
        config.ensure_usable().await.unwrap();
        let user = current_user_sid().unwrap();

        // 1. Delete the base after startup: `Sandbox::create` must recreate it via
        //    `ensure_private_dir_recheck` (protected owner-only DACL), NOT `create_dir_all`.
        std::fs::remove_dir_all(&base).unwrap();
        let mut sb = Sandbox::create(&config, TaskId::new()).await.unwrap();
        let (aces, protected) = read_dacl(&base).unwrap();
        assert!(protected, "recreated base must have a protected DACL");
        assert!(dir_open_grants(&aces, &user).is_empty(), "{aces:?}");
        sb.destroy().await.unwrap();

        // 2. Delete the base and call `ensure_locks_dir` directly: still recreated privately.
        std::fs::remove_dir_all(&base).unwrap();
        ensure_locks_dir(&base).unwrap();
        let (locks_base_aces, locks_base_protected) = read_dacl(&base).unwrap();
        assert!(locks_base_protected);
        assert!(
            dir_open_grants(&locks_base_aces, &user).is_empty(),
            "{locks_base_aces:?}"
        );

        // 3. Replace the base with a junction after startup: `Sandbox::create` refuses it.
        std::fs::remove_dir_all(&base).unwrap();
        let elsewhere = parent.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        make_junction(&base, &elsewhere);
        let err = match Sandbox::create(&config, TaskId::new()).await {
            Ok(_) => panic!("Sandbox::create must refuse a junction-replaced base"),
            Err(e) => e,
        };
        assert!(
            matches!(&err, SandboxError::BaseDirUnsafe { path, reason, .. }
                if path == &base && reason.contains("reparse point")),
            "{err:?}"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn s3_creation_race_runs_the_existing_directory_checks() {
        let parent = open_parent();
        let user = current_user_sid().unwrap();

        // 1. Race lost to a junction (`CreateDirectoryW` hits real `ERROR_ALREADY_EXISTS`): refused.
        let elsewhere = parent.path().join("race_target");
        std::fs::create_dir(&elsewhere).unwrap();
        let race_junction = parent.path().join("race_junction");
        let err_j = ensure_private_dir_windows_with(
            &race_junction,
            true,
            current_user_sid,
            |p| {
                create_or_open_private_dir_all_with_hooks(
                    p,
                    |target| make_junction(target, &elsewhere),
                    |_| {},
                )
            },
            inspect_dir_security_no_follow,
        )
        .expect_err("junction winning creation race must be refused");
        assert!(
            matches!(&err_j, SandboxError::BaseDirUnsafe { reason, .. }
                if reason.contains("reparse point")),
            "{err_j:?}"
        );

        // 2. Race lost to another user's directory (`ERROR_ALREADY_EXISTS`): refused.
        let race_foreign = parent.path().join("race_foreign");
        let err_f = ensure_private_dir_windows_with(
            &race_foreign,
            true,
            || Ok(user.clone()),
            |p| {
                create_or_open_private_dir_all_with_hooks(
                    p,
                    |target| std::fs::create_dir(target).unwrap(),
                    |_| {},
                )
            },
            |p| {
                let mut snap = inspect_dir_security_no_follow(p)?;
                if p == race_foreign {
                    snap.owner_sid = Ok("S-1-5-21-1-2-3-1002".to_string());
                }
                Ok(snap)
            },
        )
        .expect_err("foreign-owned directory winning creation race must be refused");
        assert!(
            matches!(&err_f, SandboxError::BaseDirUnsafe { reason, .. }
                if reason.contains("S-1-5-21-1-2-3-1002")),
            "{err_f:?}"
        );

        // 3a. Race lost to same user's write-open directory (`ERROR_ALREADY_EXISTS`): refused.
        let race_write_open = parent.path().join("race_write_open");
        let err_w = ensure_private_dir_windows_with(
            &race_write_open,
            true,
            current_user_sid,
            |p| {
                create_or_open_private_dir_all_with_hooks(
                    p,
                    |target| {
                        std::fs::create_dir(target).unwrap();
                        let status = Command::new("icacls")
                            .arg(target)
                            .args(["/grant", "*S-1-5-32-545:(OI)(CI)M"])
                            .status()
                            .unwrap();
                        assert!(status.success());
                    },
                    |_| {},
                )
            },
            inspect_dir_security_no_follow,
        )
        .expect_err("write-open directory winning creation race must be refused");
        assert!(
            matches!(&err_w, SandboxError::BaseDirUnsafe { reason, .. }
                if reason.contains("BUILTIN\\Users")),
            "{err_w:?}"
        );

        // 3b. Race lost to same user's read-open directory (`ERROR_ALREADY_EXISTS`): checked and warns.
        let race_open = parent.path().join("race_open");
        let (res_open, warnings) = capture_thread_warnings(|| {
            ensure_private_dir_windows_with(
                &race_open,
                true,
                current_user_sid,
                |p| {
                    create_or_open_private_dir_all_with_hooks(
                        p,
                        |target| std::fs::create_dir(target).unwrap(),
                        |_| {},
                    )
                },
                inspect_dir_security_no_follow,
            )
        });
        res_open.unwrap();
        assert_eq!(
            warnings.len(),
            1,
            "read-open winner must still trigger one-time ACL warning"
        );
    }

    #[test]
    fn s4_non_acl_volume_and_dropped_security_descriptor_are_refused() {
        let parent = open_parent();
        let user = current_user_sid().unwrap();

        // 1a. Volume without `FILE_PERSISTENT_ACLS` (FAT / exFAT) is refused as BaseDirUnsafe.
        let fat_dir = parent.path().join("simulated_exfat");
        let err_fat = ensure_private_dir_windows_with(
            &fat_dir,
            true,
            || Ok(user.clone()),
            |p| create_or_open_private_dir_all_with_hooks(p, |_| {}, |_| {}),
            |p| {
                let mut snap = inspect_dir_security_no_follow(p)?;
                if p == fat_dir {
                    snap.persistent_acls = Ok(false);
                }
                Ok(snap)
            },
        )
        .expect_err("volume without persistent ACLs must be refused");
        assert!(
            matches!(&err_fat, SandboxError::BaseDirUnsafe { reason, .. }
                if reason.contains("persistent ACLs")),
            "{err_fat:?}"
        );

        // 1b. A real `GetVolumeInformationByHandleW` failure surfaces the real OS error as
        //     `BaseDirUnusable`, not a misleading FAT/exFAT message.
        let vol_err_dir = parent.path().join("vol_info_error");
        let err_vol = ensure_private_dir_windows_with(
            &vol_err_dir,
            true,
            || Ok(user.clone()),
            |p| create_or_open_private_dir_all_with_hooks(p, |_| {}, |_| {}),
            |p| {
                let mut snap = inspect_dir_security_no_follow(p)?;
                if p == vol_err_dir {
                    snap.persistent_acls = Err(std::io::Error::from_raw_os_error(21));
                }
                Ok(snap)
            },
        )
        .expect_err("GetVolumeInformationByHandleW failure must fail");
        assert!(
            matches!(&err_vol, SandboxError::BaseDirUnusable { path, source }
                if path == &vol_err_dir && source.raw_os_error() == Some(21)),
            "{err_vol:?}"
        );

        // 2. Cloud/virtual volume that reports `FILE_PERSISTENT_ACLS` yet silently drops the
        //    protected descriptor on `CreateDirectoryW` is caught by the post-create read-back.
        let dropped_sd_dir = parent.path().join("dropped_sd");
        let err_drop = ensure_private_dir_windows_with(
            &dropped_sd_dir,
            true,
            current_user_sid,
            |p| {
                create_or_open_private_dir_all_with_hooks(
                    p,
                    |_| {},
                    |created| {
                        let status = Command::new("icacls")
                            .arg(created)
                            .arg("/inheritance:e")
                            .status()
                            .expect("icacls /inheritance:e");
                        assert!(status.success());
                    },
                )
            },
            inspect_dir_security_no_follow,
        )
        .expect_err("dropped security descriptor on newly created dir must be refused");
        assert!(
            matches!(&err_drop, SandboxError::BaseDirUnsafe { reason, .. }
                if reason.contains("dropped or widened the private DACL")),
            "{err_drop:?}"
        );

        // 3. Live read-only check when the test's working directory itself is on a non-ACL volume
        //    (e.g. exFAT): `current_dir()` already exists so nothing is written there.
        if let Ok(cwd) = std::env::current_dir() {
            if let Ok(snap) = inspect_dir_security_no_follow(&cwd) {
                if matches!(snap.persistent_acls, Ok(false))
                    && !snap.is_reparse_point
                    && snap.is_dir
                {
                    let err_live = ensure_private_dir(&cwd)
                        .expect_err("live exFAT/FAT directory must be refused");
                    assert!(
                        matches!(&err_live, SandboxError::BaseDirUnsafe { path, reason, .. }
                            if path == &cwd && reason.contains("persistent ACLs")),
                        "{err_live:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod bug104_tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn bug104_sandbox_base_dir_and_sweep_refuse_symlinks_and_trailing_sep_links() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tmp.path().join("outside_target");
        let legacy_objects = outside.join("cache").join("objects");
        std::fs::create_dir_all(&legacy_objects).expect("create legacy objects");
        let legacy_sentinel = legacy_objects.join("keep.txt");
        std::fs::write(&legacy_sentinel, b"keep-legacy").expect("write legacy sentinel");

        let leftover_id = TaskId::new();
        let leftover_dir = outside.join(leftover_id.to_string());
        std::fs::create_dir_all(&leftover_dir).expect("create leftover uuid dir");
        let leftover_sentinel = leftover_dir.join("keep.txt");
        std::fs::write(&leftover_sentinel, b"keep-leftover").expect("write leftover sentinel");

        let link_dir = tmp.path().join("base_link");
        std::os::unix::fs::symlink(&outside, &link_dir).expect("symlink base_dir");
        let link_trailing = PathBuf::from(format!("{}/", link_dir.display()));

        // 1. ensure_usable must refuse symlink and trailing-sep symlink base_dir.
        assert!(
            SandboxConfig::new(&link_dir).ensure_usable().await.is_err(),
            "ensure_usable must refuse symlinked base_dir"
        );
        assert!(
            SandboxConfig::new(&link_trailing)
                .ensure_usable()
                .await
                .is_err(),
            "ensure_usable must refuse trailing-separator symlinked base_dir"
        );

        // 2. Legacy staging cache cleanup and leftover sweep must NOT follow a trailing-sep symlink
        //    to delete directories inside the symlink target.
        remove_legacy_staging_cache_sync(&link_trailing);
        assert!(
            legacy_sentinel.exists(),
            "remove_legacy_staging_cache_sync deleted outside legacy directory through trailing-sep symlink"
        );
        sweep_leftover_sandboxes_sync(&link_trailing);
        assert!(
            leftover_sentinel.exists(),
            "sweep_leftover_sandboxes_sync deleted outside uuid directory through trailing-sep symlink"
        );

        // 3. ensure_private_dir must refuse trailing-sep symlink root.
        assert!(
            ensure_private_dir(&link_trailing).is_err(),
            "ensure_private_dir must refuse trailing-separator symlink root"
        );

        // 4. Genuine real directory still succeeds cleanly.
        let real_base = tmp.path().join("real_base");
        SandboxConfig::new(&real_base)
            .ensure_usable()
            .await
            .expect("real sandbox base dir should be usable");
        assert!(real_base.is_dir());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bug104_windows_junction_base_dir_and_trailing_sep_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tmp.path().join("outside_target");
        let legacy_objects = outside.join("cache").join("objects");
        std::fs::create_dir_all(&legacy_objects).expect("create legacy objects");
        let legacy_sentinel = legacy_objects.join("keep.txt");
        std::fs::write(&legacy_sentinel, b"keep-legacy").expect("write legacy sentinel");

        let junc = tmp.path().join("base_junction");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc)
            .arg(&outside)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J failed: {status:?}");

        let junc_trailing = PathBuf::from(format!("{}\\", junc.display()));
        assert!(
            ensure_base_dir_usable_sync(&junc).is_err(),
            "ensure_base_dir_usable_sync must refuse NTFS junction base_dir"
        );
        assert!(
            ensure_base_dir_usable_sync(&junc_trailing).is_err(),
            "ensure_base_dir_usable_sync must refuse trailing-sep NTFS junction base_dir"
        );
        remove_legacy_staging_cache_sync(&junc_trailing);
        assert!(
            legacy_sentinel.exists(),
            "remove_legacy_staging_cache_sync deleted outside legacy dir via trailing-sep junction"
        );
    }
}
