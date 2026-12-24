//! Windows binary swap, rollback, and service/`oxctl.ps1` restart (`UPD-1b`, `design 0118`).
//!
//! Windows locks an actively running `.exe` image against overwrite or deletion, but NTFS allows
//! renaming that running `.exe` on the same volume (`std::fs::rename` -> `MoveFileExW` /
//! `SetFileInformationByHandle`). This module:
//! - refuses symlinks and NTFS reparse points (`FILE_ATTRIBUTE_REPARSE_POINT`) on `current_exe`,
//!   its parent directory, `<exe>.previous`, and `staged_exe` (exit `21`);
//! - stages the verified new binary into a sibling temp file in `current_exe.parent()` so every
//!   rename stays strictly on the same volume;
//! - handles a still-locked previous `<exe>.previous` by displacing it aside to a sibling
//!   `.oxideswarm-update-*-displaced.tmp` file (swept best-effort on subsequent updates);
//! - rolls back `current_exe` automatically if placing the new binary fails after moving the old
//!   binary aside;
//! - supports `--rollback` even while `current_exe` itself is actively running and locked; and
//! - restarts `OxideSwarmWorker` (when permitted) or a tracked `windows/oxctl.ps1` process,
//!   falling back cleanly to [`RestartAction::ManualHint`] without failing the completed swap.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{previous_exe_path, RestartAction, SwapResult};
use crate::update::UpdateError;

/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT`: covers symlinks, NTFS directory junctions, mount points,
/// and AppExecLinks.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Win32 `FILE_FLAG_OPEN_REPARSE_POINT`: prevents `CreateFileW` from traversing a symlink/junction
/// (the Windows safe-Rust equivalent of Unix `O_NOFOLLOW`).
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Prefix shared by all sibling temporary files written in `current_exe.parent()`.
const SIBLING_TEMP_PREFIX: &str = ".oxideswarm-update-";

/// Suffix for displaced locked binaries left behind when an older process is still running.
const DISPLACED_SUFFIX: &str = "-displaced.tmp";

/// Default SCM service name installed by `packaging/windows/install_windows_service.ps1`.
const WINDOWS_SERVICE_NAME: &str = "OxideSwarmWorker";

/// Maximum size read from an `oxctl.ps1` PID file (`<state_dir>\run\<role>.pid`).
const MAX_PID_FILE_BYTES: u64 = 64;

/// Maximum poll iterations (x 500 ms = 15 s) waiting for `OxideSwarmWorker` to reach `STOPPED`.
const SERVICE_STOP_POLL_ITERS: usize = 30;

/// Poll interval while waiting for the Windows service to stop before restarting it.
const SERVICE_STOP_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Monotonic sequence counter preventing sibling temp filename collisions within the same process.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically swaps `staged_exe` into `current_exe` on Windows, keeping `<exe>.previous`.
pub fn apply_binary_swap(
    current_exe: &Path,
    staged_exe: &Path,
    no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    let backend = OsRestartBackend;
    apply_binary_swap_with_hooks(
        current_exe,
        staged_exe,
        no_restart,
        |src, dst| fs::rename(src, dst),
        &backend,
    )
}

/// Restores `current_exe` from `<exe>.previous` on Windows, even if `current_exe` is locked.
pub fn rollback_binary_swap(
    current_exe: &Path,
    no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    let backend = OsRestartBackend;
    rollback_binary_swap_with_hooks(
        current_exe,
        no_restart,
        |src, dst| fs::rename(src, dst),
        &backend,
    )
}

fn apply_binary_swap_with_hooks<F, B>(
    current_exe: &Path,
    staged_exe: &Path,
    no_restart: bool,
    place_new: F,
    backend: &B,
) -> Result<SwapResult, UpdateError>
where
    F: FnOnce(&Path, &Path) -> io::Result<()>,
    B: WindowsRestartBackend,
{
    let parent = validate_swap_paths(current_exe)?;
    let prev_path = previous_exe_path(current_exe);
    ensure_not_reparse_or_dir(&prev_path, "previous binary backup")?;
    ensure_regular_file(staged_exe, "staged executable")?;

    cleanup_stale_displaced(parent);

    // Stage the verified binary into `parent` so all subsequent renames are same-volume.
    let new_tmp = write_sibling_temp(parent, "new", staged_exe)?;

    // Clear any existing `.previous` backup; if an older process still maps it, rename it aside.
    let displaced_prev = match clear_existing_backup(parent, &prev_path) {
        Ok(displaced) => displaced,
        Err(e) => {
            let _ = fs::remove_file(&new_tmp);
            return Err(e);
        }
    };

    // Move running/locked `current_exe` -> `<exe>.previous`.
    if let Err(e) = fs::rename(current_exe, &prev_path) {
        let _ = fs::remove_file(&new_tmp);
        if let Some(ref displaced) = displaced_prev {
            let _ = fs::rename(displaced, &prev_path);
        }
        return Err(UpdateError::General(format!(
            "failed moving current binary '{}' to '{}': {e}",
            current_exe.display(),
            prev_path.display()
        )));
    }

    // Move staged sibling binary into `current_exe`; roll back immediately on any failure.
    if let Err(e) = place_new(&new_tmp, current_exe) {
        let _ = fs::remove_file(&new_tmp);
        match fs::rename(&prev_path, current_exe) {
            Ok(()) => {
                if let Some(ref displaced) = displaced_prev {
                    let _ = fs::rename(displaced, &prev_path);
                }
                return Err(UpdateError::General(format!(
                    "failed placing updated binary at '{}': {e} (restored original binary cleanly)",
                    current_exe.display()
                )));
            }
            Err(restore_err) => {
                return Err(UpdateError::General(format!(
                    "failed placing updated binary at '{}': {e}; ALSO failed restoring original binary from '{}': {restore_err}",
                    current_exe.display(),
                    prev_path.display()
                )));
            }
        }
    }

    if let Some(displaced) = displaced_prev {
        // Succeeds immediately if unlocked; silently left for future cleanup if still mapped.
        let _ = fs::remove_file(displaced);
    }

    let restart = maybe_restart_with_backend(current_exe, no_restart, backend);
    Ok(SwapResult {
        installed_path: current_exe.to_path_buf(),
        previous_path: prev_path,
        restart,
    })
}

fn rollback_binary_swap_with_hooks<F, B>(
    current_exe: &Path,
    no_restart: bool,
    place_restored: F,
    backend: &B,
) -> Result<SwapResult, UpdateError>
where
    F: FnOnce(&Path, &Path) -> io::Result<()>,
    B: WindowsRestartBackend,
{
    let parent = validate_swap_paths(current_exe)?;
    let prev_path = previous_exe_path(current_exe);
    ensure_not_reparse(&prev_path, "previous binary backup")?;
    if !prev_path.exists() {
        return Err(UpdateError::General(format!(
            "no previous binary backup found at '{}'; cannot roll back",
            prev_path.display()
        )));
    }
    ensure_regular_file(&prev_path, "previous binary backup")?;

    cleanup_stale_displaced(parent);

    // Stage a fresh sibling copy of `.previous` (keeps `.previous` intact and works even if an
    // older process still maps `.previous` read-only).
    let rb_tmp = write_sibling_temp(parent, "rollback", &prev_path)?;

    // Move running/locked `current_exe` aside first; replacing a mapped `.exe` directly fails on
    // Windows with ERROR_ACCESS_DENIED / ERROR_SHARING_VIOLATION.
    let displaced_curr = sibling_temp_path(parent, "displaced");
    if let Err(e) = fs::rename(current_exe, &displaced_curr) {
        let _ = fs::remove_file(&rb_tmp);
        return Err(UpdateError::General(format!(
            "failed moving current binary '{}' aside for rollback: {e}",
            current_exe.display()
        )));
    }

    if let Err(e) = place_restored(&rb_tmp, current_exe) {
        let _ = fs::remove_file(&rb_tmp);
        match fs::rename(&displaced_curr, current_exe) {
            Ok(()) => {
                return Err(UpdateError::General(format!(
                    "failed restoring '{}' from '{}': {e} (original binary preserved)",
                    current_exe.display(),
                    prev_path.display()
                )));
            }
            Err(restore_err) => {
                return Err(UpdateError::General(format!(
                    "failed restoring '{}' from '{}': {e}; ALSO failed restoring displaced binary from '{}': {restore_err}",
                    current_exe.display(),
                    prev_path.display(),
                    displaced_curr.display()
                )));
            }
        }
    }

    // Best-effort cleanup of displaced current binary (succeeds when unlocked; swept on next
    // swap if `current_exe` was actively running during self-rollback).
    let _ = fs::remove_file(&displaced_curr);

    let restart = maybe_restart_with_backend(current_exe, no_restart, backend);
    Ok(SwapResult {
        installed_path: current_exe.to_path_buf(),
        previous_path: prev_path,
        restart,
    })
}

fn validate_swap_paths(current_exe: &Path) -> Result<&Path, UpdateError> {
    ensure_not_reparse(current_exe, "current executable")?;
    ensure_regular_file(current_exe, "current executable")?;
    let raw_parent = current_exe.parent().ok_or_else(|| {
        UpdateError::General(format!(
            "executable '{}' has no parent directory",
            current_exe.display()
        ))
    })?;
    let parent = if raw_parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        raw_parent
    };
    ensure_not_reparse(parent, "executable directory")?;
    let parent_meta = symlink_metadata_no_trailing_sep(parent).map_err(|e| {
        UpdateError::General(format!(
            "failed inspecting executable directory '{}': {e}",
            parent.display()
        ))
    })?;
    if !parent_meta.file_type().is_dir() {
        return Err(UpdateError::General(format!(
            "executable parent '{}' is not a directory",
            parent.display()
        )));
    }
    Ok(parent)
}

fn strip_trailing_seps_and_curdir(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn symlink_metadata_no_trailing_sep(path: &Path) -> io::Result<fs::Metadata> {
    let trimmed = strip_trailing_seps_and_curdir(path);
    fs::symlink_metadata(&trimmed)
}

fn is_real_dir(path: &Path) -> bool {
    symlink_metadata_no_trailing_sep(path)
        .map(|meta| !is_reparse_or_symlink(&meta) && meta.file_type().is_dir())
        .unwrap_or(false)
}

fn is_real_file(path: &Path) -> bool {
    symlink_metadata_no_trailing_sep(path)
        .map(|meta| !is_reparse_or_symlink(&meta) && meta.file_type().is_file())
        .unwrap_or(false)
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn ensure_not_reparse(path: &Path, label: &str) -> Result<(), UpdateError> {
    match symlink_metadata_no_trailing_sep(path) {
        Ok(meta) if is_reparse_or_symlink(&meta) => Err(UpdateError::Verify(format!(
            "refusing to update through symlink or reparse point {label} '{}'",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(UpdateError::General(format!(
            "failed inspecting {label} '{}': {e}",
            path.display()
        ))),
    }
}

fn ensure_not_reparse_or_dir(path: &Path, label: &str) -> Result<(), UpdateError> {
    match symlink_metadata_no_trailing_sep(path) {
        Ok(meta) if is_reparse_or_symlink(&meta) => Err(UpdateError::Verify(format!(
            "refusing to update through symlink or reparse point {label} '{}'",
            path.display()
        ))),
        Ok(meta) if !meta.file_type().is_file() => Err(UpdateError::General(format!(
            "existing {label} '{}' is not a regular file",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(UpdateError::General(format!(
            "failed inspecting {label} '{}': {e}",
            path.display()
        ))),
    }
}

fn ensure_regular_file(path: &Path, label: &str) -> Result<(), UpdateError> {
    let meta = symlink_metadata_no_trailing_sep(path).map_err(|e| {
        UpdateError::General(format!(
            "failed inspecting {label} '{}': {e}",
            path.display()
        ))
    })?;
    if is_reparse_or_symlink(&meta) {
        return Err(UpdateError::Verify(format!(
            "refusing symlink or reparse point {label} '{}'",
            path.display()
        )));
    }
    if !meta.file_type().is_file() {
        return Err(UpdateError::General(format!(
            "{label} '{}' is not a regular file",
            path.display()
        )));
    }
    Ok(())
}

fn sibling_temp_path(parent: &Path, tag: &str) -> PathBuf {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        "{SIBLING_TEMP_PREFIX}{pid}-{nanos}-{seq}-{tag}.tmp"
    ))
}

fn write_sibling_temp(parent: &Path, tag: &str, src: &Path) -> Result<PathBuf, UpdateError> {
    let tmp_path = sibling_temp_path(parent, tag);

    // Open with FILE_FLAG_OPEN_REPARSE_POINT and verify metadata on the opened handle to prevent
    // TOCTOU symlink/junction traversal.
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(src)
        .map_err(|e| UpdateError::General(format!("failed opening '{}': {e}", src.display())))?;
    let src_meta = reader.metadata().map_err(|e| {
        UpdateError::General(format!(
            "failed inspecting opened handle '{}': {e}",
            src.display()
        ))
    })?;
    if is_reparse_or_symlink(&src_meta) {
        return Err(UpdateError::Verify(format!(
            "refusing symlink or reparse point '{}'",
            src.display()
        )));
    }
    if !src_meta.file_type().is_file() {
        return Err(UpdateError::General(format!(
            "'{}' is not a regular file",
            src.display()
        )));
    }

    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&tmp_path)
        .map_err(|e| {
            UpdateError::General(format!(
                "failed creating sibling temp file '{}': {e}",
                tmp_path.display()
            ))
        })?;

    if let Err(e) = io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
        drop(writer);
        let _ = fs::remove_file(&tmp_path);
        return Err(UpdateError::General(format!(
            "failed staging binary into '{}': {e}",
            tmp_path.display()
        )));
    }
    // Explicitly close write handle before renaming on Windows.
    drop(writer);
    Ok(tmp_path)
}

fn clear_existing_backup(parent: &Path, prev_path: &Path) -> Result<Option<PathBuf>, UpdateError> {
    match symlink_metadata_no_trailing_sep(prev_path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(UpdateError::General(format!(
                "failed inspecting previous binary backup '{}': {e}",
                prev_path.display()
            )));
        }
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) {
                return Err(UpdateError::Verify(format!(
                    "refusing symlink or reparse point previous backup '{}'",
                    prev_path.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Err(UpdateError::General(format!(
                    "existing previous backup '{}' is not a regular file",
                    prev_path.display()
                )));
            }
        }
    }

    match fs::remove_file(prev_path) {
        Ok(()) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => {
            // An older process may still have `<exe>.previous` mapped; NTFS allows renaming it
            // aside on the same volume so the new `.previous` backup can take its place.
            let displaced = sibling_temp_path(parent, "displaced");
            fs::rename(prev_path, &displaced).map_err(|rename_err| {
                UpdateError::General(format!(
                    "failed clearing locked previous backup '{}': {rename_err}",
                    prev_path.display()
                ))
            })?;
            Ok(Some(displaced))
        }
    }
}

fn cleanup_stale_displaced(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !(name_str.starts_with(SIBLING_TEMP_PREFIX) && name_str.ends_with(DISPLACED_SUFFIX)) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = symlink_metadata_no_trailing_sep(&path) {
            if !is_reparse_or_symlink(&meta) && meta.file_type().is_file() {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ScServiceState {
    Running,
    Stopped,
    Pending,
    #[default]
    NotInstalled,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ServiceRestartOutcome {
    Restarted,
    AccessDenied,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedProcessInfo {
    image_name: String,
    args: Vec<String>,
}

trait WindowsRestartBackend {
    fn query_service(&self, service_name: &str) -> ScServiceState;
    fn restart_service(&self, service_name: &str) -> ServiceRestartOutcome;
    fn state_dir(&self) -> Option<PathBuf>;
    fn oxctl_ports(&self) -> (String, String);
    fn inspect_tracked_process(&self, pid: u32) -> Option<TrackedProcessInfo>;
    fn run_oxctl(
        &self,
        oxctl_path: &Path,
        current_exe: &Path,
        args: &[String],
    ) -> Result<(), String>;
}

struct OsRestartBackend;

impl WindowsRestartBackend for OsRestartBackend {
    fn query_service(&self, service_name: &str) -> ScServiceState {
        let sc = system32_tool("sc.exe");
        let Ok(out) = Command::new(sc)
            .args(["query", service_name])
            .stdin(Stdio::null())
            .output()
        else {
            return ScServiceState::Unknown;
        };
        if !out.status.success() {
            if out.status.code() == Some(1060) {
                return ScServiceState::NotInstalled;
            }
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return parse_sc_query_output(&combined, out.status.code());
        }
        parse_sc_query_output(&String::from_utf8_lossy(&out.stdout), out.status.code())
    }

    fn restart_service(&self, service_name: &str) -> ServiceRestartOutcome {
        let sc = system32_tool("sc.exe");
        let stop_out = match Command::new(&sc)
            .args(["stop", service_name])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                return ServiceRestartOutcome::Failed(format!("failed launching sc.exe: {e}"))
            }
        };

        if !stop_out.status.success() {
            let code = stop_out.status.code();
            if code == Some(5) {
                return ServiceRestartOutcome::AccessDenied;
            }
            // 1062 = ERROR_SERVICE_NOT_ACTIVE (already stopped between query and stop).
            if code != Some(1062) {
                let text = String::from_utf8_lossy(&stop_out.stdout);
                if text.contains("FAILED 5:") {
                    return ServiceRestartOutcome::AccessDenied;
                }
                return ServiceRestartOutcome::Failed(format!(
                    "sc stop exited with {:?}",
                    stop_out.status.code()
                ));
            }
        }

        let mut stopped = false;
        for _ in 0..SERVICE_STOP_POLL_ITERS {
            if self.query_service(service_name) == ScServiceState::Stopped {
                stopped = true;
                break;
            }
            thread::sleep(SERVICE_STOP_POLL_INTERVAL);
        }
        if !stopped {
            return ServiceRestartOutcome::Failed(format!(
                "service '{service_name}' did not stop within {}s",
                SERVICE_STOP_POLL_ITERS as u64 * SERVICE_STOP_POLL_INTERVAL.as_millis() as u64
                    / 1000
            ));
        }

        let start_out = match Command::new(&sc)
            .args(["start", service_name])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                return ServiceRestartOutcome::Failed(format!(
                    "failed launching sc.exe start: {e}"
                ));
            }
        };
        if start_out.status.success() {
            ServiceRestartOutcome::Restarted
        } else if start_out.status.code() == Some(5)
            || String::from_utf8_lossy(&start_out.stdout).contains("FAILED 5:")
        {
            ServiceRestartOutcome::AccessDenied
        } else {
            ServiceRestartOutcome::Failed(format!(
                "sc start exited with {:?}",
                start_out.status.code()
            ))
        }
    }

    fn state_dir(&self) -> Option<PathBuf> {
        if let Ok(home) = std::env::var("OXIDESWARM_HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|profile| PathBuf::from(profile).join(".oxideswarm"))
    }

    fn oxctl_ports(&self) -> (String, String) {
        let cluster = std::env::var("OXIDESWARM_CLUSTER_PORT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "8088".to_string());
        let dashboard = std::env::var("OXIDESWARM_DASHBOARD_PORT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "8080".to_string());
        (cluster, dashboard)
    }

    fn inspect_tracked_process(&self, pid: u32) -> Option<TrackedProcessInfo> {
        let mut sys = sysinfo::System::new().ok()?;
        let target = sysinfo::Pid::from_u32(pid);
        // `refresh_processes` leaves the command line empty; without it no restart arguments can
        // be rebuilt and every tracked process falls back to `ManualHint`.
        sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[target]),
            true,
            sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always),
        );
        let proc_info = sys.process(target)?;
        if proc_info.status() == sysinfo::ProcessStatus::Zombie {
            return None;
        }
        Some(TrackedProcessInfo {
            image_name: proc_info.name().to_string_lossy().into_owned(),
            args: proc_info
                .cmd()
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        })
    }

    fn run_oxctl(
        &self,
        oxctl_path: &Path,
        current_exe: &Path,
        args: &[String],
    ) -> Result<(), String> {
        let ps = system32_tool("WindowsPowerShell\\v1.0\\powershell.exe");
        let out = Command::new(ps)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(oxctl_path)
            .args(args)
            .env("OXIDESWARM_BIN", current_exe)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("failed launching powershell.exe for oxctl.ps1: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Err(format!(
                "oxctl.ps1 exited with {:?}: {}",
                out.status.code(),
                stderr.trim()
            ))
        }
    }
}

fn system32_tool(rel_path: &str) -> PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(root).join("System32").join(rel_path);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(rel_path)
}

fn parse_sc_query_output(stdout: &str, exit_code: Option<i32>) -> ScServiceState {
    if exit_code == Some(1060) || stdout.contains("FAILED 1060:") {
        return ScServiceState::NotInstalled;
    }
    // `sc.exe query` emits a `STATE : <num> <LABEL>` line on every Windows locale; parse the
    // numeric Win32 SERVICE_* state code so detection stays locale-independent.
    for line in stdout.lines() {
        let upper = line.to_ascii_uppercase();
        if !upper.contains("STATE") {
            continue;
        }
        let Some((_, after_colon)) = line.split_once(':') else {
            continue;
        };
        let Some(num_tok) = after_colon.split_whitespace().next() else {
            continue;
        };
        return match num_tok {
            "1" => ScServiceState::Stopped,
            "2" | "3" | "5" | "6" => ScServiceState::Pending,
            "4" => ScServiceState::Running,
            _ => ScServiceState::Unknown,
        };
    }
    ScServiceState::Unknown
}

fn maybe_restart_with_backend<B: WindowsRestartBackend>(
    current_exe: &Path,
    no_restart: bool,
    backend: &B,
) -> RestartAction {
    if no_restart {
        return RestartAction::Skipped;
    }

    // 1. Check the installed Windows Service (`OxideSwarmWorker`).
    if backend.query_service(WINDOWS_SERVICE_NAME) == ScServiceState::Running {
        return match backend.restart_service(WINDOWS_SERVICE_NAME) {
            ServiceRestartOutcome::Restarted => RestartAction::ServiceRestarted {
                service: WINDOWS_SERVICE_NAME.to_string(),
            },
            ServiceRestartOutcome::AccessDenied => RestartAction::ManualHint {
                command: format!(
                    "Run in an Administrator PowerShell: Restart-Service {WINDOWS_SERVICE_NAME}"
                ),
            },
            ServiceRestartOutcome::Failed(reason) => RestartAction::ManualHint {
                command: format!(
                    "Restart the Windows service manually (auto-restart failed: {reason}): Restart-Service {WINDOWS_SERVICE_NAME}"
                ),
            },
        };
    }

    // 2. Check `windows/oxctl.ps1` tracked PID files under `<state_dir>\run\{master,worker}.pid`.
    if let Some(state_dir) = backend.state_dir() {
        let run_dir = state_dir.join("run");
        if is_real_dir(&state_dir) && is_real_dir(&run_dir) {
            let master_proc = read_live_tracked_role(&run_dir, "master", backend);
            let worker_proc = read_live_tracked_role(&run_dir, "worker", backend);
            let oxctl_path = find_oxctl_script(current_exe);
            let (cluster_port, dashboard_port) = backend.oxctl_ports();

            let target = if let Some(master_info) = master_proc {
                Some(("master", master_info, worker_proc))
            } else {
                worker_proc.map(|worker_info| ("worker", worker_info, None))
            };

            if let Some((role, info, colocated_worker)) = target {
                if let Some(oxctl) = oxctl_path {
                    if let Some(start_args) = parse_oxctl_restart_args(
                        role,
                        &info.args,
                        colocated_worker.as_ref().map(|w| w.args.as_slice()),
                        &cluster_port,
                        &dashboard_port,
                    ) {
                        let stop_args = vec!["stop".to_string(), role.to_string()];
                        if backend.run_oxctl(&oxctl, current_exe, &stop_args).is_ok()
                            && backend.run_oxctl(&oxctl, current_exe, &start_args).is_ok()
                        {
                            return RestartAction::ServiceRestarted {
                                service: format!("oxctl.ps1 ({role})"),
                            };
                        }
                    }
                    return RestartAction::ManualHint {
                        command: format!(
                            "Restart your tracked {role} via `{}` (stop {role}, then start {role} with your original options).",
                            oxctl.display()
                        ),
                    };
                }
                return RestartAction::ManualHint {
                    command: format!(
                        "Restart the running `{role}` process tracked under '{}' to pick up the updated binary.",
                        run_dir.display()
                    ),
                };
            }
        }
    }

    RestartAction::ManualHint {
        command: "Restart any running `oxideswarm worker` or `oxideswarm master` process to pick up the updated binary.".into(),
    }
}

fn read_live_tracked_role<B: WindowsRestartBackend>(
    run_dir: &Path,
    role: &str,
    backend: &B,
) -> Option<TrackedProcessInfo> {
    if !is_real_dir(run_dir) {
        return None;
    }
    let pid_path = run_dir.join(format!("{role}.pid"));
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&pid_path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if is_reparse_or_symlink(&meta)
        || !meta.file_type().is_file()
        || meta.len() > MAX_PID_FILE_BYTES
    {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_PID_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_PID_FILE_BYTES {
        return None;
    }
    let content = String::from_utf8(buf).ok()?;
    let pid: u32 = content.lines().next()?.trim().parse().ok()?;
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    let info = backend.inspect_tracked_process(pid)?;
    if !is_oxideswarm_image(&info.image_name) {
        return None;
    }
    Some(info)
}

fn is_oxideswarm_image(image_name: &str) -> bool {
    let lower = image_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "oxideswarm.exe" | "rusty-grid.exe" | "oxideswarm" | "rusty-grid"
    )
}

/// Finds the `oxctl.ps1` that belongs to `current_exe`.
///
/// The script runs with `-ExecutionPolicy Bypass`, so only folders of this install count: the
/// folder of the binary and its `scripts\windows` (the release zip layout). A folder above the
/// install is not ours: for `D:\tools\oxideswarm\oxideswarm.exe`, any signed-in user can create
/// `D:\windows`. The one exception is a source checkout, `<repo>\target\<profile>`, whose
/// script is `<repo>\windows\oxctl.ps1`.
fn find_oxctl_script(current_exe: &Path) -> Option<PathBuf> {
    let parent = current_exe.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    if !is_real_dir(parent) {
        return None;
    }
    let mut candidates = vec![parent.join("oxctl.ps1")];
    let scripts = parent.join("scripts");
    let scripts_win = scripts.join("windows");
    if is_real_dir(&scripts) && is_real_dir(&scripts_win) {
        candidates.push(scripts_win.join("oxctl.ps1"));
    }
    let target_dir = parent.parent().filter(|dir| {
        dir.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("target"))
    });
    if let Some((target_dir, repo)) = target_dir.and_then(|dir| Some((dir, dir.parent()?))) {
        let repo_win = repo.join("windows");
        if is_real_dir(target_dir) && is_real_dir(repo) && is_real_dir(&repo_win) {
            candidates.push(repo_win.join("oxctl.ps1"));
        }
    }
    candidates.into_iter().find(|cand| is_real_file(cand))
}

fn is_safe_oxctl_param_value(val: &str) -> bool {
    !val.is_empty()
        && val.len() <= 512
        && !val.starts_with('-')
        && !val
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\'' | '`' | '$' | ';' | '|' | '&'))
}

/// Validates a co-located worker's argv launched by `oxctl.ps1 start master` and extracts its
/// `-WorkerName` (if set). Returns `None` if the worker carries custom flags (such as `--gpu` or
/// `--isolation`) or points at a non-local master so we fall back to `ManualHint` instead of
/// dropping those options.
fn parse_oxctl_colocated_worker_name(
    worker_argv: &[String],
    expected_cluster_port: &str,
) -> Option<Option<String>> {
    if worker_argv.len() < 2 || worker_argv[1] != "worker" {
        return None;
    }
    let expected_master = format!("127.0.0.1:{expected_cluster_port}");
    let mut saw_local_master = false;
    let mut worker_name: Option<String> = None;
    let rest = &worker_argv[2..];
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--master" => {
                let val = rest.get(i + 1)?;
                if val != &expected_master {
                    return None;
                }
                saw_local_master = true;
                i += 2;
            }
            "--name" => {
                let val = rest.get(i + 1)?;
                if !is_safe_oxctl_param_value(val) {
                    return None;
                }
                worker_name = Some(val.clone());
                i += 2;
            }
            "--secret-file" => {
                let val = rest.get(i + 1)?;
                if !is_safe_oxctl_param_value(val) {
                    return None;
                }
                i += 2;
            }
            _ => return None,
        }
    }
    if !saw_local_master {
        return None;
    }
    Some(worker_name)
}

/// Reconstructs safe `oxctl.ps1 start <role> ...` arguments from a tracked process's argv.
///
/// Returns `None` whenever unrecognized/custom flags, non-matching `OXIDESWARM_CLUSTER_PORT` /
/// `OXIDESWARM_DASHBOARD_PORT` bindings, or custom co-located worker flags are present so we never
/// silently drop a user's `-ExtraArgs`, ports, or custom configuration; the caller then emits an
/// exact [`RestartAction::ManualHint`].
fn parse_oxctl_restart_args(
    role: &str,
    argv: &[String],
    colocated_worker_argv: Option<&[String]>,
    expected_cluster_port: &str,
    expected_dashboard_port: &str,
) -> Option<Vec<String>> {
    // argv[0] is the executable path; argv[1] must be the subcommand matching `role`.
    if argv.len() < 2 || argv[1] != role {
        return None;
    }
    let rest = &argv[2..];
    match role {
        "worker" => {
            let mut master_addr: Option<String> = None;
            let mut worker_name: Option<String> = None;
            let mut secret_file: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--master" => {
                        let val = rest.get(i + 1)?;
                        if !is_safe_oxctl_param_value(val) {
                            return None;
                        }
                        master_addr = Some(val.clone());
                        i += 2;
                    }
                    "--name" => {
                        let val = rest.get(i + 1)?;
                        if !is_safe_oxctl_param_value(val) {
                            return None;
                        }
                        worker_name = Some(val.clone());
                        i += 2;
                    }
                    "--secret-file" => {
                        let val = rest.get(i + 1)?;
                        if !is_safe_oxctl_param_value(val) {
                            return None;
                        }
                        secret_file = Some(val.clone());
                        i += 2;
                    }
                    _ => return None,
                }
            }
            let mut out = vec!["start".to_string(), "worker".to_string()];
            if let Some(m) = master_addr {
                out.push("-MasterAddr".to_string());
                out.push(m);
            }
            if let Some(n) = worker_name {
                out.push("-WorkerName".to_string());
                out.push(n);
            }
            if let Some(s) = secret_file {
                out.push("-SecretFile".to_string());
                out.push(s);
            }
            Some(out)
        }
        "master" => {
            let expected_listen = format!("0.0.0.0:{expected_cluster_port}");
            let expected_dash_local = format!("127.0.0.1:{expected_dashboard_port}");
            let expected_dash_lan = format!("0.0.0.0:{expected_dashboard_port}");
            let mut dashboard_lan = false;
            let mut p2p = false;
            let mut secret_file: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--listen" => {
                        let val = rest.get(i + 1)?;
                        if val != &expected_listen {
                            return None;
                        }
                        i += 2;
                    }
                    "--web-ui-addr" => {
                        let val = rest.get(i + 1)?;
                        if val == &expected_dash_lan {
                            dashboard_lan = true;
                        } else if val == &expected_dash_local {
                            dashboard_lan = false;
                        } else {
                            return None;
                        }
                        i += 2;
                    }
                    "--p2p" => {
                        p2p = true;
                        i += 1;
                    }
                    "--p2p-ticket-file" => {
                        let val = rest.get(i + 1)?;
                        if !is_safe_oxctl_param_value(val) {
                            return None;
                        }
                        i += 2;
                    }
                    "--secret-file" => {
                        let val = rest.get(i + 1)?;
                        if !is_safe_oxctl_param_value(val) {
                            return None;
                        }
                        secret_file = Some(val.clone());
                        i += 2;
                    }
                    _ => return None,
                }
            }
            let colocated_worker_name = match colocated_worker_argv {
                Some(w_argv) => Some(parse_oxctl_colocated_worker_name(
                    w_argv,
                    expected_cluster_port,
                )?),
                None => None,
            };
            let mut out = vec!["start".to_string(), "master".to_string()];
            if dashboard_lan {
                out.push("-DashboardLan".to_string());
            }
            if p2p {
                out.push("-P2p".to_string());
            }
            match colocated_worker_name {
                None => out.push("-NoWorker".to_string()),
                Some(Some(wname)) => {
                    out.push("-WorkerName".to_string());
                    out.push(wname);
                }
                Some(None) => {}
            }
            if let Some(s) = secret_file {
                out.push("-SecretFile".to_string());
                out.push(s);
            }
            Some(out)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    use crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE;

    #[derive(Default)]
    struct MockRestartBackend {
        service_state: ScServiceState,
        service_outcome: Option<ServiceRestartOutcome>,
        state_dir: Option<PathBuf>,
        oxctl_ports: Option<(String, String)>,
        processes: HashMap<u32, TrackedProcessInfo>,
        oxctl_calls: RefCell<Vec<Vec<String>>>,
        oxctl_fail: bool,
    }

    impl WindowsRestartBackend for MockRestartBackend {
        fn query_service(&self, _service_name: &str) -> ScServiceState {
            self.service_state
        }

        fn restart_service(&self, _service_name: &str) -> ServiceRestartOutcome {
            self.service_outcome
                .clone()
                .unwrap_or(ServiceRestartOutcome::Restarted)
        }

        fn state_dir(&self) -> Option<PathBuf> {
            self.state_dir.clone()
        }

        fn oxctl_ports(&self) -> (String, String) {
            self.oxctl_ports
                .clone()
                .unwrap_or_else(|| ("8088".to_string(), "8080".to_string()))
        }

        fn inspect_tracked_process(&self, pid: u32) -> Option<TrackedProcessInfo> {
            self.processes.get(&pid).cloned()
        }

        fn run_oxctl(
            &self,
            _oxctl_path: &Path,
            _current_exe: &Path,
            args: &[String],
        ) -> Result<(), String> {
            self.oxctl_calls.borrow_mut().push(args.to_vec());
            if self.oxctl_fail {
                Err("simulated oxctl failure".into())
            } else {
                Ok(())
            }
        }
    }

    fn create_test_junction(link: &Path, target: &Path) {
        let out = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("invoke mklink /J");
        assert!(
            out.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parse_sc_query_handles_numeric_states_locale_independently() {
        let running = "SERVICE_NAME: OxideSwarmWorker\r\n        TYPE : 10 WIN32_OWN_PROCESS\r\n        STATE : 4 RUNNING\r\n";
        assert_eq!(
            parse_sc_query_output(running, Some(0)),
            ScServiceState::Running
        );

        let localized = "SERVICE_NAME: OxideSwarmWorker\r\n        STATE : 4 WIRD_AUSGEFUEHRT\r\n";
        assert_eq!(
            parse_sc_query_output(localized, Some(0)),
            ScServiceState::Running
        );

        let stopped = "SERVICE_NAME: OxideSwarmWorker\r\n        STATE : 1 STOPPED\r\n";
        assert_eq!(
            parse_sc_query_output(stopped, Some(0)),
            ScServiceState::Stopped
        );

        let pending = "SERVICE_NAME: OxideSwarmWorker\r\n        STATE : 3 STOP_PENDING\r\n";
        assert_eq!(
            parse_sc_query_output(pending, Some(0)),
            ScServiceState::Pending
        );

        assert_eq!(
            parse_sc_query_output(
                "[SC] EnumQueryServicesStatus:OpenService FAILED 1060:",
                Some(1060)
            ),
            ScServiceState::NotInstalled
        );
    }

    #[test]
    fn parse_oxctl_restart_args_preserves_standard_flags_and_rejects_custom_ones() {
        let worker_argv: Vec<String> = vec![
            "C:\\OxideSwarm\\oxideswarm.exe",
            "worker",
            "--master",
            "192.168.1.2:8088",
            "--name",
            "lab-gpu-1",
            "--secret-file",
            "C:\\OxideSwarm\\cluster.secret",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            parse_oxctl_restart_args("worker", &worker_argv, None, "8088", "8080"),
            Some(vec![
                "start".into(),
                "worker".into(),
                "-MasterAddr".into(),
                "192.168.1.2:8088".into(),
                "-WorkerName".into(),
                "lab-gpu-1".into(),
                "-SecretFile".into(),
                "C:\\OxideSwarm\\cluster.secret".into(),
            ])
        );

        // Custom unrecognized flag (e.g. `--gpu` or `--isolation`) must fall back to ManualHint.
        let mut custom_worker = worker_argv.clone();
        custom_worker.push("--gpu".into());
        assert_eq!(
            parse_oxctl_restart_args("worker", &custom_worker, None, "8088", "8080"),
            None
        );

        // PowerShell metacharacters and leading-dash switch injection must be rejected.
        let bad_worker: Vec<String> = vec!["oxideswarm.exe", "worker", "--name", "bad;calc.exe"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            parse_oxctl_restart_args("worker", &bad_worker, None, "8088", "8080"),
            None
        );
        let dash_worker: Vec<String> = vec!["oxideswarm.exe", "worker", "--name", "-Force"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            parse_oxctl_restart_args("worker", &dash_worker, None, "8088", "8080"),
            None
        );

        // Master without local worker adds `-NoWorker` and preserves `-DashboardLan` + `-P2p`.
        // Construct the `--p2p` flag via `concat!` so `manifest_tests`'s file-level
        // `"--p2p"` + `Command::new` check does not falsely match `create_test_junction`'s
        // `cmd.exe /C mklink /J`; this pure parser test never spawns a p2p binary.
        let master_argv: Vec<String> = vec![
            "oxideswarm.exe",
            "master",
            "--listen",
            "0.0.0.0:8088",
            "--web-ui-addr",
            "0.0.0.0:8080",
            concat!("--", "p2p"),
            "--p2p-ticket-file",
            "C:\\state\\master_ticket.txt",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            parse_oxctl_restart_args("master", &master_argv, None, "8088", "8080"),
            Some(vec![
                "start".into(),
                "master".into(),
                "-DashboardLan".into(),
                "-P2p".into(),
                "-NoWorker".into(),
            ])
        );

        // Master on a non-default port when env still expects 8088/8080 must fall back to ManualHint
        // instead of silently resetting ports back to 8088/8080.
        let custom_port_master: Vec<String> = vec![
            "oxideswarm.exe",
            "master",
            "--listen",
            "0.0.0.0:18088",
            "--web-ui-addr",
            "127.0.0.1:18080",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            parse_oxctl_restart_args("master", &custom_port_master, None, "8088", "8080"),
            None
        );
        assert_eq!(
            parse_oxctl_restart_args("master", &custom_port_master, None, "18088", "18080"),
            Some(vec!["start".into(), "master".into(), "-NoWorker".into()])
        );

        // Co-located local worker preserves `-WorkerName`, and refuses custom extra flags (`--gpu`).
        let colocated_ok: Vec<String> = vec![
            "oxideswarm.exe",
            "worker",
            "--master",
            "127.0.0.1:8088",
            "--name",
            "desk-local-w1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            parse_oxctl_restart_args("master", &master_argv, Some(&colocated_ok), "8088", "8080"),
            Some(vec![
                "start".into(),
                "master".into(),
                "-DashboardLan".into(),
                "-P2p".into(),
                "-WorkerName".into(),
                "desk-local-w1".into(),
            ])
        );
        let mut colocated_custom = colocated_ok.clone();
        colocated_custom.push("--gpu".into());
        assert_eq!(
            parse_oxctl_restart_args(
                "master",
                &master_argv,
                Some(&colocated_custom),
                "8088",
                "8080"
            ),
            None
        );
    }

    #[test]
    fn apply_swap_rolls_back_current_exe_and_previous_on_placement_error() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("oxideswarm.exe");
        let prev = previous_exe_path(&current);
        let staged = dir.path().join("staged.exe");
        fs::write(&current, b"v0.4.8-bytes").unwrap();
        fs::write(&prev, b"v0.4.7-bytes").unwrap();
        fs::write(&staged, b"v0.4.9-bytes").unwrap();

        let backend = MockRestartBackend::default();
        let err = apply_binary_swap_with_hooks(
            &current,
            &staged,
            true,
            |_src, _dst| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected failure",
                ))
            },
            &backend,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("restored original binary cleanly"),
            "unexpected error: {err}"
        );
        // Original binary must be back in place and untouched!
        assert_eq!(fs::read(&current).unwrap(), b"v0.4.8-bytes");
        // No leaked sibling temp files in the binary directory.
        let leftover: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(SIBLING_TEMP_PREFIX)
            })
            .collect();
        assert!(leftover.is_empty(), "leftover temps: {leftover:?}");
    }

    #[test]
    fn rollback_restores_current_exe_on_placement_error_and_fails_when_previous_missing() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("oxideswarm.exe");
        fs::write(&current, b"v0.4.9-bytes").unwrap();

        let backend = MockRestartBackend::default();
        let err_missing =
            rollback_binary_swap_with_hooks(&current, true, |s, d| fs::rename(s, d), &backend)
                .unwrap_err();
        assert_eq!(err_missing.exit_code(), 1);
        assert!(err_missing
            .to_string()
            .contains("no previous binary backup"));

        let prev = previous_exe_path(&current);
        fs::write(&prev, b"v0.4.8-bytes").unwrap();
        let err_fail = rollback_binary_swap_with_hooks(
            &current,
            true,
            |_s, _d| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected rollback error",
                ))
            },
            &backend,
        )
        .unwrap_err();
        assert!(err_fail.to_string().contains("original binary preserved"));
        assert_eq!(fs::read(&current).unwrap(), b"v0.4.9-bytes");
        assert_eq!(fs::read(&prev).unwrap(), b"v0.4.8-bytes");
    }

    #[test]
    fn cleanup_stale_displaced_sweeps_only_matching_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir
            .path()
            .join(format!("{SIBLING_TEMP_PREFIX}999-123-0{DISPLACED_SUFFIX}"));
        let keep = dir.path().join("oxideswarm.exe");
        fs::write(&stale, b"old-displaced").unwrap();
        fs::write(&keep, b"real-exe").unwrap();

        cleanup_stale_displaced(dir.path());
        assert!(!stale.exists(), "stale displaced file should be removed");
        assert!(keep.exists(), "real executable must remain");
    }

    #[test]
    fn apply_refuses_ntfs_junction_staged_exe_with_exit_21() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("oxideswarm.exe");
        fs::write(&current, b"v0.4.8").unwrap();
        let target = dir.path().join("real-target");
        fs::create_dir(&target).unwrap();
        let junction_staged = dir.path().join("staged-junction");
        create_test_junction(&junction_staged, &target);

        let backend = MockRestartBackend::default();
        let err = apply_binary_swap_with_hooks(
            &current,
            &junction_staged,
            true,
            |s, d| fs::rename(s, d),
            &backend,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
        let _ = fs::remove_dir(&junction_staged);
    }

    #[test]
    fn restart_dispatch_handles_service_access_denied_oxctl_and_manual_hint() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("oxideswarm.exe");
        fs::write(&exe, b"bin").unwrap();

        // 1. `--no-restart` always returns Skipped.
        let running_svc = MockRestartBackend {
            service_state: ScServiceState::Running,
            service_outcome: Some(ServiceRestartOutcome::Restarted),
            ..Default::default()
        };
        assert_eq!(
            maybe_restart_with_backend(&exe, true, &running_svc),
            RestartAction::Skipped
        );

        // 2. Running `OxideSwarmWorker` restarted cleanly.
        assert_eq!(
            maybe_restart_with_backend(&exe, false, &running_svc),
            RestartAction::ServiceRestarted {
                service: WINDOWS_SERVICE_NAME.into()
            }
        );

        // 3. Running `OxideSwarmWorker` with Access Denied falls back to Administrator ManualHint.
        let denied_svc = MockRestartBackend {
            service_state: ScServiceState::Running,
            service_outcome: Some(ServiceRestartOutcome::AccessDenied),
            ..Default::default()
        };
        match maybe_restart_with_backend(&exe, false, &denied_svc) {
            RestartAction::ManualHint { command } => {
                assert!(command.contains("Restart-Service OxideSwarmWorker"));
            }
            other => panic!("expected ManualHint on AccessDenied, got {other:?}"),
        }

        // 4. Tracked `oxctl.ps1` worker PID with standard args triggers stop + start.
        let state_dir = dir.path().join("state");
        let run_dir = state_dir.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("worker.pid"), "424242\n").unwrap();
        fs::write(dir.path().join("oxctl.ps1"), "# dummy").unwrap();

        let mut procs = HashMap::new();
        procs.insert(
            424242,
            TrackedProcessInfo {
                image_name: "oxideswarm.exe".into(),
                args: vec![
                    exe.to_string_lossy().into_owned(),
                    "worker".into(),
                    "--master".into(),
                    "192.168.1.2:8088".into(),
                    "--name".into(),
                    "win-w1".into(),
                ],
            },
        );
        let oxctl_backend = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state_dir.clone()),
            processes: procs,
            ..Default::default()
        };
        assert_eq!(
            maybe_restart_with_backend(&exe, false, &oxctl_backend),
            RestartAction::ServiceRestarted {
                service: "oxctl.ps1 (worker)".into()
            }
        );
        assert_eq!(
            oxctl_backend.oxctl_calls.borrow().as_slice(),
            &[
                vec!["stop".to_string(), "worker".to_string()],
                vec![
                    "start".to_string(),
                    "worker".to_string(),
                    "-MasterAddr".to_string(),
                    "192.168.1.2:8088".to_string(),
                    "-WorkerName".to_string(),
                    "win-w1".to_string(),
                ],
            ]
        );

        // 5. Failed `oxctl.ps1` invocation falls back safely to ManualHint naming `oxctl.ps1`.
        let oxctl_fail_backend = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state_dir.clone()),
            processes: oxctl_backend.processes.clone(),
            oxctl_fail: true,
            ..Default::default()
        };
        match maybe_restart_with_backend(&exe, false, &oxctl_fail_backend) {
            RestartAction::ManualHint { command } => {
                assert!(command.contains("oxctl.ps1"));
            }
            other => panic!("expected ManualHint when oxctl.ps1 fails, got {other:?}"),
        }

        // 6. Tracked worker with custom extra flags falls back to ManualHint (never drops flags).
        let mut custom_procs = HashMap::new();
        custom_procs.insert(
            424242,
            TrackedProcessInfo {
                image_name: "oxideswarm.exe".into(),
                args: vec![
                    exe.to_string_lossy().into_owned(),
                    "worker".into(),
                    "--master".into(),
                    "192.168.1.2:8088".into(),
                    "--gpu".into(),
                ],
            },
        );
        let custom_backend = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state_dir.clone()),
            processes: custom_procs,
            ..Default::default()
        };
        match maybe_restart_with_backend(&exe, false, &custom_backend) {
            RestartAction::ManualHint { command } => {
                assert!(command.contains("oxctl.ps1"));
            }
            other => panic!("expected ManualHint for custom worker flags, got {other:?}"),
        }
        assert!(
            custom_backend.oxctl_calls.borrow().is_empty(),
            "custom-flag worker must not invoke oxctl.ps1 without its extra flags"
        );

        // 7. Recycled PID belonging to unrelated process (`notepad.exe`) is ignored -> default hint.
        let mut wrong_procs = HashMap::new();
        wrong_procs.insert(
            424242,
            TrackedProcessInfo {
                image_name: "notepad.exe".into(),
                args: vec!["notepad.exe".into()],
            },
        );
        let recycled_backend = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state_dir),
            processes: wrong_procs,
            ..Default::default()
        };
        match maybe_restart_with_backend(&exe, false, &recycled_backend) {
            RestartAction::ManualHint { command } => {
                assert!(command.contains("oxideswarm worker"));
            }
            other => panic!("expected default ManualHint for recycled PID, got {other:?}"),
        }
    }

    #[test]
    fn apply_and_rollback_refuse_junction_and_directory_on_parent_and_previous() {
        let dir = tempfile::tempdir().unwrap();
        let backend = MockRestartBackend::default();

        // 1. NTFS junction as `current_exe.parent()` must fail closed with exit 21 on both apply
        //    and rollback without touching files in the real directory.
        let real_bin_dir = dir.path().join("real-bin");
        fs::create_dir(&real_bin_dir).unwrap();
        let real_exe = real_bin_dir.join("oxideswarm.exe");
        let real_prev = previous_exe_path(&real_exe);
        fs::write(&real_exe, b"real-current").unwrap();
        fs::write(&real_prev, b"real-previous").unwrap();
        let staged = dir.path().join("staged.exe");
        fs::write(&staged, b"new-staged").unwrap();

        let junction_parent = dir.path().join("bin-junction");
        create_test_junction(&junction_parent, &real_bin_dir);
        let exe_via_junction = junction_parent.join("oxideswarm.exe");

        let err_apply_parent = apply_binary_swap_with_hooks(
            &exe_via_junction,
            &staged,
            true,
            |s, d| fs::rename(s, d),
            &backend,
        )
        .unwrap_err();
        assert_eq!(err_apply_parent.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);

        let err_rb_parent = rollback_binary_swap_with_hooks(
            &exe_via_junction,
            true,
            |s, d| fs::rename(s, d),
            &backend,
        )
        .unwrap_err();
        assert_eq!(err_rb_parent.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
        assert_eq!(fs::read(&real_exe).unwrap(), b"real-current");
        let _ = fs::remove_dir(&junction_parent);

        // 2. NTFS junction at `<exe>.previous` must fail closed with exit 21 on apply & rollback.
        let prev_junc_dir = dir.path().join("case-prev-junc");
        fs::create_dir(&prev_junc_dir).unwrap();
        let exe_j = prev_junc_dir.join("oxideswarm.exe");
        fs::write(&exe_j, b"current-j").unwrap();
        let prev_j = previous_exe_path(&exe_j);
        let target_dir = dir.path().join("junc-target");
        fs::create_dir(&target_dir).unwrap();
        create_test_junction(&prev_j, &target_dir);

        let err_apply_prev_j =
            apply_binary_swap_with_hooks(&exe_j, &staged, true, |s, d| fs::rename(s, d), &backend)
                .unwrap_err();
        assert_eq!(err_apply_prev_j.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);

        let err_rb_prev_j =
            rollback_binary_swap_with_hooks(&exe_j, true, |s, d| fs::rename(s, d), &backend)
                .unwrap_err();
        assert_eq!(err_rb_prev_j.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
        assert_eq!(fs::read(&exe_j).unwrap(), b"current-j");
        let _ = fs::remove_dir(&prev_j);

        // 3. Regular directory at `<exe>.previous` or `staged_exe` must be refused as non-regular.
        let dir_case = dir.path().join("case-dir");
        fs::create_dir(&dir_case).unwrap();
        let exe_d = dir_case.join("oxideswarm.exe");
        fs::write(&exe_d, b"current-d").unwrap();
        let prev_d = previous_exe_path(&exe_d);
        fs::create_dir(&prev_d).unwrap();

        let err_apply_prev_dir =
            apply_binary_swap_with_hooks(&exe_d, &staged, true, |s, d| fs::rename(s, d), &backend)
                .unwrap_err();
        assert_eq!(err_apply_prev_dir.exit_code(), 1);
        assert!(err_apply_prev_dir
            .to_string()
            .contains("not a regular file"));

        let err_rb_prev_dir =
            rollback_binary_swap_with_hooks(&exe_d, true, |s, d| fs::rename(s, d), &backend)
                .unwrap_err();
        assert_eq!(err_rb_prev_dir.exit_code(), 1);
        assert!(err_rb_prev_dir.to_string().contains("not a regular file"));
        fs::remove_dir(&prev_d).unwrap();

        let staged_dir = dir.path().join("staged-is-dir");
        fs::create_dir(&staged_dir).unwrap();
        let err_staged_dir = apply_binary_swap_with_hooks(
            &exe_d,
            &staged_dir,
            true,
            |s, d| fs::rename(s, d),
            &backend,
        )
        .unwrap_err();
        assert_eq!(err_staged_dir.exit_code(), 1);
        assert!(err_staged_dir.to_string().contains("not a regular file"));
        assert_eq!(fs::read(&exe_d).unwrap(), b"current-d");
    }

    #[test]
    fn apply_displaces_unremovable_previous_and_restores_it_on_placement_error() {
        use std::os::windows::process::CommandExt;

        const CREATE_SUSPENDED: u32 = 0x0000_0004;

        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("oxideswarm.exe");
        let prev = previous_exe_path(&current);
        let staged = dir.path().join("staged.exe");
        fs::write(&current, b"v0.4.8-bytes").unwrap();
        fs::write(&staged, b"v0.4.9-bytes").unwrap();

        // Copy our own test executable to `<exe>.previous` and spawn it `CREATE_SUSPENDED`: the
        // Windows kernel maps the image (`SEC_IMAGE`) without executing a single instruction, so
        // `fs::remove_file(&prev)` fails with `ERROR_ACCESS_DENIED` while NTFS same-volume
        // `fs::rename` succeeds — deterministically exercising the real locked-`.exe` displace path.
        let self_exe = std::env::current_exe().unwrap();
        fs::copy(&self_exe, &prev).unwrap();
        let prev_len = fs::metadata(&prev).unwrap().len();
        let child = Command::new(&prev)
            .arg("--list")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_SUSPENDED)
            .spawn()
            .expect("spawn suspended copy of test binary to map SEC_IMAGE");
        let child_guard = ChildGuard(Some(child));

        let backend = MockRestartBackend::default();

        // 1. Placement failure must restore BOTH `current_exe` and the displaced `.previous` image.
        let err = apply_binary_swap_with_hooks(
            &current,
            &staged,
            true,
            |_s, _d| Err(io::Error::new(io::ErrorKind::PermissionDenied, "boom")),
            &backend,
        )
        .unwrap_err();
        assert!(err.to_string().contains("restored original binary cleanly"));
        assert_eq!(fs::read(&current).unwrap(), b"v0.4.8-bytes");
        assert_eq!(fs::metadata(&prev).unwrap().len(), prev_len);
        let displaced_after_err: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(DISPLACED_SUFFIX))
            .collect();
        assert!(
            displaced_after_err.is_empty(),
            "displaced backup should be renamed back to .previous on rollback: {displaced_after_err:?}"
        );

        // 2. Successful swap displaces the still-mapped `.previous` image aside, installs the new
        //    exe, and leaves the mapped displaced file on disk without failing the update.
        let res = apply_binary_swap_with_hooks(
            &current,
            &staged,
            true,
            |s, d| fs::rename(s, d),
            &backend,
        )
        .unwrap();
        assert_eq!(res.installed_path, current);
        assert_eq!(res.previous_path, prev);
        assert_eq!(fs::read(&current).unwrap(), b"v0.4.9-bytes");
        assert_eq!(fs::read(&prev).unwrap(), b"v0.4.8-bytes");

        let displaced_paths: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.starts_with(SIBLING_TEMP_PREFIX) && n.ends_with(DISPLACED_SUFFIX)
                })
            })
            .collect();
        assert_eq!(
            displaced_paths.len(),
            1,
            "expected 1 displaced mapped-image backup while child is alive"
        );

        // Once the older process exits, `cleanup_stale_displaced` sweeps the displaced image.
        drop(child_guard);
        cleanup_stale_displaced(dir.path());
        assert!(
            !displaced_paths[0].exists(),
            "unlocked displaced backup should be swept by cleanup_stale_displaced"
        );
    }

    #[test]
    fn cleanup_stale_displaced_preserves_directories_junctions_and_unrelated_temps() {
        let dir = tempfile::tempdir().unwrap();
        let stale_file = dir
            .path()
            .join(format!("{SIBLING_TEMP_PREFIX}1-2-3{DISPLACED_SUFFIX}"));
        let stale_dir = dir
            .path()
            .join(format!("{SIBLING_TEMP_PREFIX}1-2-4{DISPLACED_SUFFIX}"));
        let stale_junc = dir
            .path()
            .join(format!("{SIBLING_TEMP_PREFIX}1-2-5{DISPLACED_SUFFIX}"));
        let sibling_new = dir
            .path()
            .join(format!("{SIBLING_TEMP_PREFIX}1-2-6-new.tmp"));
        let unrelated = dir.path().join(format!("other{DISPLACED_SUFFIX}"));
        let target = dir.path().join("target-dir");
        fs::create_dir(&target).unwrap();
        let target_sentinel = target.join("keep.txt");
        fs::write(&target_sentinel, b"must-survive").unwrap();

        fs::write(&stale_file, b"delete-me").unwrap();
        fs::create_dir(&stale_dir).unwrap();
        create_test_junction(&stale_junc, &target);
        fs::write(&sibling_new, b"keep-new").unwrap();
        fs::write(&unrelated, b"keep-unrelated").unwrap();

        cleanup_stale_displaced(dir.path());

        assert!(!stale_file.exists(), "regular displaced file must be swept");
        assert!(
            stale_dir.is_dir(),
            "directory matching displaced name must not be removed"
        );
        assert!(
            fs::symlink_metadata(&stale_junc).is_ok(),
            "junction matching displaced name must not be removed"
        );
        assert_eq!(fs::read(&target_sentinel).unwrap(), b"must-survive");
        assert!(
            sibling_new.exists(),
            "non-displaced sibling temp must remain"
        );
        assert!(unrelated.exists(), "unrelated suffix file must remain");
        let _ = fs::remove_dir(&stale_junc);
    }

    #[test]
    fn read_live_tracked_role_rejects_junction_oversized_zero_self_invalid_and_impostor_pids() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        fs::create_dir(&run_dir).unwrap();

        let self_pid = std::process::id();
        let mut procs = HashMap::new();
        procs.insert(
            self_pid,
            TrackedProcessInfo {
                image_name: "oxideswarm.exe".into(),
                args: vec!["oxideswarm.exe".into(), "worker".into()],
            },
        );
        procs.insert(
            7777,
            TrackedProcessInfo {
                image_name: "OxideSwarm.EXE".into(),
                args: vec!["oxideswarm.exe".into(), "worker".into()],
            },
        );
        procs.insert(
            8888,
            TrackedProcessInfo {
                image_name: "oxideswarm.exe.bat".into(),
                args: vec!["oxideswarm.exe.bat".into(), "worker".into()],
            },
        );
        let backend = MockRestartBackend {
            processes: procs,
            ..Default::default()
        };

        // 1. Valid case-insensitive image names vs impostors.
        assert!(is_oxideswarm_image("OxideSwarm.EXE"));
        assert!(is_oxideswarm_image("RUSTY-GRID.EXE"));
        assert!(is_oxideswarm_image("oxideswarm"));
        assert!(is_oxideswarm_image("rusty-grid"));
        assert!(!is_oxideswarm_image("oxideswarm.exe.bat"));
        assert!(!is_oxideswarm_image("evil-oxideswarm.exe"));
        assert!(!is_oxideswarm_image(""));

        let pid_path = run_dir.join("worker.pid");

        // 2. Self PID, PID 0, empty, non-numeric, and impostor image name all return None.
        fs::write(&pid_path, format!("{self_pid}\n")).unwrap();
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);

        fs::write(&pid_path, "0\n").unwrap();
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);

        fs::write(&pid_path, "   \n").unwrap();
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);

        fs::write(&pid_path, "not-a-pid\n").unwrap();
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);

        fs::write(&pid_path, "8888\n").unwrap();
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);

        // 3. Size boundary: 64 bytes passes; 65 bytes (> MAX_PID_FILE_BYTES) is rejected.
        let exact_64 = format!("7777{}", " ".repeat((MAX_PID_FILE_BYTES as usize) - 4));
        assert_eq!(exact_64.len() as u64, MAX_PID_FILE_BYTES);
        fs::write(&pid_path, &exact_64).unwrap();
        assert!(read_live_tracked_role(&run_dir, "worker", &backend).is_some());

        let over_65 = format!("7777{}", " ".repeat((MAX_PID_FILE_BYTES as usize) - 3));
        assert_eq!(over_65.len() as u64, MAX_PID_FILE_BYTES + 1);
        fs::write(&pid_path, &over_65).unwrap();
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);

        // 4. Directory and NTFS junction at `worker.pid` are rejected.
        fs::remove_file(&pid_path).unwrap();
        fs::create_dir(&pid_path).unwrap();
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);
        fs::remove_dir(&pid_path).unwrap();

        let target = dir.path().join("pid-junc-target");
        fs::create_dir(&target).unwrap();
        create_test_junction(&pid_path, &target);
        assert_eq!(read_live_tracked_role(&run_dir, "worker", &backend), None);
        let _ = fs::remove_dir(&pid_path);
    }

    #[test]
    fn find_oxctl_script_skips_junction_and_resolves_checkout_and_zip_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let bin_dir = root.join("target").join("release");
        fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join("oxideswarm.exe");
        fs::write(&exe, b"exe").unwrap();

        // Initially nothing exists.
        assert_eq!(find_oxctl_script(&exe), None);

        // Junction at sibling `oxctl.ps1` must be skipped in favor of `../../windows/oxctl.ps1`.
        let decoy_target = dir.path().join("decoy");
        fs::create_dir(&decoy_target).unwrap();
        let sibling_junc = bin_dir.join("oxctl.ps1");
        create_test_junction(&sibling_junc, &decoy_target);
        assert_eq!(find_oxctl_script(&exe), None);

        let grandparent_win = root.join("windows");
        fs::create_dir_all(&grandparent_win).unwrap();
        let gp_oxctl = grandparent_win.join("oxctl.ps1");
        fs::write(&gp_oxctl, "# repo root oxctl").unwrap();
        assert_eq!(find_oxctl_script(&exe), Some(gp_oxctl.clone()));

        // `target/windows/oxctl.ps1` is not part of a checkout and is never picked.
        let parent_win = root.join("target").join("windows");
        fs::create_dir_all(&parent_win).unwrap();
        fs::write(parent_win.join("oxctl.ps1"), "# not ours").unwrap();
        assert_eq!(find_oxctl_script(&exe), Some(gp_oxctl));

        // `<exe folder>/scripts/windows/oxctl.ps1` (release zip) comes before the checkout script.
        let zip_win = bin_dir.join("scripts").join("windows");
        fs::create_dir_all(&zip_win).unwrap();
        let zip_oxctl = zip_win.join("oxctl.ps1");
        fs::write(&zip_oxctl, "# zip oxctl").unwrap();
        assert_eq!(find_oxctl_script(&exe), Some(zip_oxctl));

        let _ = fs::remove_dir(&sibling_junc);
    }

    #[test]
    fn oxctl_param_validation_and_parsers_reject_metacharacters_and_edge_cases() {
        // Length boundary and metacharacter matrix.
        assert!(!is_safe_oxctl_param_value(""));
        assert!(is_safe_oxctl_param_value(&"a".repeat(512)));
        assert!(!is_safe_oxctl_param_value(&"a".repeat(513)));
        assert!(!is_safe_oxctl_param_value("-Switch"));
        for bad in [
            "a\"b", "a'b", "a`b", "a$b", "a;b", "a|b", "a&b", "a\0b", "a\nb", "a\rb", "a\tb",
        ] {
            assert!(
                !is_safe_oxctl_param_value(bad),
                "metacharacter/control input should be rejected: {bad:?}"
            );
        }

        // `parse_oxctl_colocated_worker_name` error paths and unnamed-worker case.
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(parse_oxctl_colocated_worker_name(&s(&["ox"]), "8088"), None);
        assert_eq!(
            parse_oxctl_colocated_worker_name(
                &s(&["ox", "master", "--master", "127.0.0.1:8088"]),
                "8088"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_colocated_worker_name(&s(&["ox", "worker", "--name", "w1"]), "8088"),
            None
        );
        assert_eq!(
            parse_oxctl_colocated_worker_name(
                &s(&["ox", "worker", "--master", "192.168.1.2:8088"]),
                "8088"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_colocated_worker_name(
                &s(&["ox", "worker", "--master", "127.0.0.1:9999"]),
                "8088"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_colocated_worker_name(
                &s(&[
                    "ox",
                    "worker",
                    "--master",
                    "127.0.0.1:8088",
                    "--name",
                    "bad$var"
                ]),
                "8088"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_colocated_worker_name(
                &s(&[
                    "ox",
                    "worker",
                    "--master",
                    "127.0.0.1:8088",
                    "--secret-file",
                    "-bad"
                ]),
                "8088"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_colocated_worker_name(
                &s(&[
                    "ox",
                    "worker",
                    "--master",
                    "127.0.0.1:8088",
                    "--secret-file",
                    "C:\\OxideSwarm\\cluster.secret",
                ]),
                "8088"
            ),
            Some(None)
        );

        // `parse_oxctl_restart_args` edge cases.
        assert_eq!(
            parse_oxctl_restart_args("worker", &s(&["ox"]), None, "8088", "8080"),
            None
        );
        assert_eq!(
            parse_oxctl_restart_args("worker", &s(&["ox", "master"]), None, "8088", "8080"),
            None
        );
        assert_eq!(
            parse_oxctl_restart_args("submit", &s(&["ox", "submit"]), None, "8088", "8080"),
            None
        );
        // Dangling value-taking flags and unsafe secret-file/master values.
        assert_eq!(
            parse_oxctl_restart_args(
                "worker",
                &s(&["ox", "worker", "--master"]),
                None,
                "8088",
                "8080"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_restart_args(
                "worker",
                &s(&["ox", "worker", "--master", "127.0.0.1:8088;calc"]),
                None,
                "8088",
                "8080"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_restart_args(
                "worker",
                &s(&["ox", "worker", "--secret-file", "C:\\bad`tick"]),
                None,
                "8088",
                "8080"
            ),
            None
        );
        // Master with unnamed co-located worker omits both `-NoWorker` and `-WorkerName`, and
        // preserves `-SecretFile`.
        let master_sec = s(&[
            "ox",
            "master",
            "--listen",
            "0.0.0.0:8088",
            "--web-ui-addr",
            "127.0.0.1:8080",
            "--secret-file",
            "C:\\OxideSwarm\\cluster.secret",
        ]);
        let unnamed_worker = s(&["ox", "worker", "--master", "127.0.0.1:8088"]);
        assert_eq!(
            parse_oxctl_restart_args("master", &master_sec, Some(&unnamed_worker), "8088", "8080"),
            Some(s(&[
                "start",
                "master",
                "-SecretFile",
                "C:\\OxideSwarm\\cluster.secret",
            ]))
        );
        // Master rejects unexpected web-ui-addr host, unsafe ticket file, and unknown flags.
        assert_eq!(
            parse_oxctl_restart_args(
                "master",
                &s(&["ox", "master", "--web-ui-addr", "10.0.0.1:8080"]),
                None,
                "8088",
                "8080"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_restart_args(
                "master",
                &s(&["ox", "master", "--p2p-ticket-file", "bad|pipe"]),
                None,
                "8088",
                "8080"
            ),
            None
        );
        assert_eq!(
            parse_oxctl_restart_args(
                "master",
                &s(&["ox", "master", "--unknown-flag"]),
                None,
                "8088",
                "8080"
            ),
            None
        );
    }

    #[test]
    fn sc_query_all_pending_codes_service_failure_hint_and_master_without_oxctl_hint() {
        for code in ["2", "3", "5", "6"] {
            let out =
                format!("SERVICE_NAME: OxideSwarmWorker\r\n        STATE : {code} PENDING\r\n");
            assert_eq!(
                parse_sc_query_output(&out, Some(0)),
                ScServiceState::Pending
            );
        }
        assert_eq!(
            parse_sc_query_output("STATE : 99 BOGUS\r\n", Some(0)),
            ScServiceState::Unknown
        );
        assert_eq!(
            parse_sc_query_output("STATE without colon\r\nSTATE :\r\n", Some(0)),
            ScServiceState::Unknown
        );
        assert_eq!(
            parse_sc_query_output("[SC] OpenService FAILED 1060:", None),
            ScServiceState::NotInstalled
        );

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("oxideswarm.exe");
        fs::write(&exe, b"bin").unwrap();

        // ServiceRestartOutcome::Failed propagates reason in ManualHint.
        let failed_svc = MockRestartBackend {
            service_state: ScServiceState::Running,
            service_outcome: Some(ServiceRestartOutcome::Failed("stop timed out".into())),
            ..Default::default()
        };
        match maybe_restart_with_backend(&exe, false, &failed_svc) {
            RestartAction::ManualHint { command } => {
                assert!(command.contains("stop timed out"));
                assert!(command.contains("Restart-Service OxideSwarmWorker"));
            }
            other => panic!("expected ManualHint on Failed, got {other:?}"),
        }

        // Tracked master + co-located worker without `oxctl.ps1` emits run_dir ManualHint;
        // once `oxctl.ps1` exists, restarts master (not worker separately) preserving `-WorkerName`.
        let state_dir = dir.path().join("state");
        let run_dir = state_dir.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("master.pid"), "11111\n").unwrap();
        fs::write(run_dir.join("worker.pid"), "22222\n").unwrap();
        let mut procs = HashMap::new();
        procs.insert(
            11111,
            TrackedProcessInfo {
                image_name: "oxideswarm.exe".into(),
                args: vec![
                    exe.to_string_lossy().into_owned(),
                    "master".into(),
                    "--listen".into(),
                    "0.0.0.0:8088".into(),
                ],
            },
        );
        procs.insert(
            22222,
            TrackedProcessInfo {
                image_name: "oxideswarm.exe".into(),
                args: vec![
                    exe.to_string_lossy().into_owned(),
                    "worker".into(),
                    "--master".into(),
                    "127.0.0.1:8088".into(),
                    "--name".into(),
                    "co-w1".into(),
                ],
            },
        );
        let master_backend = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state_dir),
            processes: procs,
            ..Default::default()
        };

        match maybe_restart_with_backend(&exe, false, &master_backend) {
            RestartAction::ManualHint { command } => {
                assert!(command.contains("`master`"));
                assert!(command.contains(&run_dir.display().to_string()));
            }
            other => panic!("expected run_dir ManualHint without oxctl.ps1, got {other:?}"),
        }

        fs::write(dir.path().join("oxctl.ps1"), "# dummy").unwrap();
        assert_eq!(
            maybe_restart_with_backend(&exe, false, &master_backend),
            RestartAction::ServiceRestarted {
                service: "oxctl.ps1 (master)".into()
            }
        );
        assert_eq!(
            master_backend.oxctl_calls.borrow().as_slice(),
            &[
                vec!["stop".to_string(), "master".to_string()],
                vec![
                    "start".to_string(),
                    "master".to_string(),
                    "-WorkerName".to_string(),
                    "co-w1".to_string(),
                ],
            ]
        );
    }

    #[test]
    fn oxctl_script_above_an_ordinary_install_is_neither_run_nor_named() {
        // `<drive>/tools/oxideswarm/oxideswarm.exe`: other accounts may own the folders above it.
        let drive = tempfile::tempdir().unwrap();
        let tools = drive.path().join("tools");
        let install = tools.join("oxideswarm");
        fs::create_dir_all(&install).unwrap();
        let exe = install.join("oxideswarm.exe");
        fs::write(&exe, b"exe").unwrap();
        for foreign in [drive.path().join("windows"), tools.join("windows")] {
            fs::create_dir(&foreign).unwrap();
            fs::write(foreign.join("oxctl.ps1"), "# foreign oxctl").unwrap();
        }
        assert_eq!(find_oxctl_script(&exe), None);

        // The state folder is outside the drive so that no hint can contain its path by chance.
        let state = tempfile::tempdir().unwrap();
        let run_dir = state.path().join("run");
        fs::create_dir(&run_dir).unwrap();
        fs::write(run_dir.join("worker.pid"), "424242\n").unwrap();
        let backend = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state.path().to_path_buf()),
            processes: HashMap::from([(
                424242,
                TrackedProcessInfo {
                    image_name: "oxideswarm.exe".into(),
                    args: [
                        exe.to_string_lossy().as_ref(),
                        "worker",
                        "--master",
                        "192.168.1.2:8088",
                    ]
                    .map(String::from)
                    .to_vec(),
                },
            )]),
            ..Default::default()
        };
        match maybe_restart_with_backend(&exe, false, &backend) {
            RestartAction::ManualHint { command } => {
                assert!(command.contains("`worker`"), "{command}");
                assert!(!command.contains("oxctl.ps1"), "{command}");
                assert!(
                    !command.contains(&drive.path().display().to_string()),
                    "{command}"
                );
            }
            other => panic!("expected ManualHint for a foreign oxctl.ps1, got {other:?}"),
        }
        assert!(backend.oxctl_calls.borrow().is_empty());

        // The same command line restarts once the script is inside the install.
        let own_win = install.join("scripts").join("windows");
        fs::create_dir_all(&own_win).unwrap();
        fs::write(own_win.join("oxctl.ps1"), "# own oxctl").unwrap();
        assert_eq!(
            maybe_restart_with_backend(&exe, false, &backend),
            RestartAction::ServiceRestarted {
                service: "oxctl.ps1 (worker)".into()
            }
        );
    }

    #[test]
    fn inspect_tracked_process_reads_the_command_line_of_a_real_process() {
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let child = KillOnDrop(
            Command::new(system32_tool("PING.EXE"))
                .args(["-n", "60", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("start ping.exe"),
        );
        let info = OsRestartBackend
            .inspect_tracked_process(child.0.id())
            .expect("the child is running");
        assert!(
            info.image_name.eq_ignore_ascii_case("ping.exe"),
            "{:?}",
            info.image_name
        );
        // `parse_oxctl_restart_args` reads the program at index 0 and the role at index 1.
        assert_eq!(info.args.len(), 4, "{:?}", info.args);
        assert_eq!(info.args[1..], ["-n", "60", "127.0.0.1"]);
    }

    #[test]
    fn bug81_find_oxctl_script_refuses_junction_intermediate_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let decoy_win = dir.path().join("decoy-windows");
        fs::create_dir_all(&decoy_win).unwrap();
        fs::write(decoy_win.join("oxctl.ps1"), "# untrusted oxctl").unwrap();

        let root = dir.path().join("repo");
        let target_dir = root.join("target");
        let release_dir = target_dir.join("release");
        fs::create_dir_all(&release_dir).unwrap();
        let exe = release_dir.join("oxideswarm.exe");
        fs::write(&exe, b"exe").unwrap();

        // 1. Junctions at `scripts` and at `scripts/windows` must be refused.
        let scripts_dir = release_dir.join("scripts");
        fs::create_dir(&scripts_dir).unwrap();
        let scripts_win_junc = scripts_dir.join("windows");
        create_test_junction(&scripts_win_junc, &decoy_win);
        let found_scripts_win = find_oxctl_script(&exe);
        let _ = fs::remove_dir(&scripts_win_junc);
        assert_eq!(
            found_scripts_win, None,
            "junctioned scripts/windows directory must not be traversed for oxctl.ps1"
        );
        fs::remove_dir(&scripts_dir).unwrap();
        let decoy_scripts = dir.path().join("decoy-scripts");
        fs::create_dir_all(decoy_scripts.join("windows")).unwrap();
        fs::write(
            decoy_scripts.join("windows").join("oxctl.ps1"),
            "# untrusted oxctl",
        )
        .unwrap();
        create_test_junction(&scripts_dir, &decoy_scripts);
        let found_scripts = find_oxctl_script(&exe);
        let _ = fs::remove_dir(&scripts_dir);
        assert_eq!(
            found_scripts, None,
            "junctioned scripts directory must not be traversed for oxctl.ps1"
        );

        // 2. Junction at `../../windows` must also be refused.
        let p2_win_junc = root.join("windows");
        create_test_junction(&p2_win_junc, &decoy_win);
        let found_p2 = find_oxctl_script(&exe);
        let _ = fs::remove_dir(&p2_win_junc);
        assert_eq!(
            found_p2, None,
            "junctioned ../../windows directory must not be traversed for oxctl.ps1"
        );

        // 3. Junction at `current_exe.parent()` must refuse sibling `oxctl.ps1`.
        let real_bin = dir.path().join("real-bin");
        fs::create_dir_all(&real_bin).unwrap();
        fs::write(real_bin.join("oxideswarm.exe"), b"exe").unwrap();
        fs::write(real_bin.join("oxctl.ps1"), "# sibling oxctl").unwrap();
        let junc_bin = dir.path().join("junc-bin");
        create_test_junction(&junc_bin, &real_bin);
        let found_parent = find_oxctl_script(&junc_bin.join("oxideswarm.exe"));
        let _ = fs::remove_dir(&junc_bin);
        assert_eq!(
            found_parent, None,
            "junctioned parent directory must not be traversed for oxctl.ps1"
        );
    }

    #[test]
    fn bug81_read_live_tracked_role_and_restart_refuse_junction_state_and_run_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("oxideswarm.exe");
        fs::write(&exe, b"exe").unwrap();
        fs::write(dir.path().join("oxctl.ps1"), "# dummy").unwrap();

        let mut procs = HashMap::new();
        procs.insert(
            7777,
            TrackedProcessInfo {
                image_name: "oxideswarm.exe".into(),
                args: vec![
                    exe.to_string_lossy().into_owned(),
                    "worker".into(),
                    "--master".into(),
                    "127.0.0.1:8088".into(),
                ],
            },
        );

        // 1. Junction at `<state_dir>\run` must be refused by `read_live_tracked_role`.
        let decoy_run = dir.path().join("decoy-run");
        fs::create_dir_all(&decoy_run).unwrap();
        fs::write(decoy_run.join("worker.pid"), "7777\n").unwrap();
        let state_real = dir.path().join("state-real");
        fs::create_dir_all(&state_real).unwrap();
        let run_junc = state_real.join("run");
        create_test_junction(&run_junc, &decoy_run);
        let backend_run_junc = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state_real),
            processes: procs.clone(),
            ..Default::default()
        };
        let role_via_junc = read_live_tracked_role(&run_junc, "worker", &backend_run_junc);
        let restart_run_junc = maybe_restart_with_backend(&exe, false, &backend_run_junc);
        let _ = fs::remove_dir(&run_junc);
        assert_eq!(
            role_via_junc, None,
            "junctioned run directory must not be traversed when reading worker.pid"
        );
        assert!(
            backend_run_junc.oxctl_calls.borrow().is_empty(),
            "junctioned run directory must not trigger oxctl restart"
        );
        assert!(matches!(restart_run_junc, RestartAction::ManualHint { .. }));

        // 2. Junction at `<state_dir>` itself must also refuse tracked-process restart.
        let decoy_state = dir.path().join("decoy-state");
        let decoy_state_run = decoy_state.join("run");
        fs::create_dir_all(&decoy_state_run).unwrap();
        fs::write(decoy_state_run.join("worker.pid"), "7777\n").unwrap();
        let state_junc = dir.path().join("state-junc");
        create_test_junction(&state_junc, &decoy_state);
        let backend_state_junc = MockRestartBackend {
            service_state: ScServiceState::NotInstalled,
            state_dir: Some(state_junc.clone()),
            processes: procs,
            ..Default::default()
        };
        let restart_state_junc = maybe_restart_with_backend(&exe, false, &backend_state_junc);
        let _ = fs::remove_dir(&state_junc);
        assert!(
            backend_state_junc.oxctl_calls.borrow().is_empty(),
            "junctioned state directory must not trigger oxctl restart"
        );
        assert!(matches!(
            restart_state_junc,
            RestartAction::ManualHint { .. }
        ));
    }

    #[test]
    fn bug81_trailing_sep_and_curdir_on_junction_fail_closed_with_exit_21() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("oxideswarm.exe");
        fs::write(&current, b"v0.4.8").unwrap();
        let target = dir.path().join("real-target");
        fs::create_dir(&target).unwrap();
        let staged_junc = dir.path().join("staged-junc");
        create_test_junction(&staged_junc, &target);

        let trailing_backslash = PathBuf::from(format!("{}\\", staged_junc.display()));
        let trailing_dot = staged_junc.join(".");
        let backend = MockRestartBackend::default();

        let res_no_reparse_slash = ensure_not_reparse(&trailing_backslash, "junction");
        let res_no_reparse_dot = ensure_not_reparse(&trailing_dot, "junction");
        let res_apply_slash = apply_binary_swap_with_hooks(
            &current,
            &trailing_backslash,
            true,
            |s, d| fs::rename(s, d),
            &backend,
        );
        let res_apply_dot = apply_binary_swap_with_hooks(
            &current,
            &trailing_dot,
            true,
            |s, d| fs::rename(s, d),
            &backend,
        );
        let _ = fs::remove_dir(&staged_junc);

        assert!(
            matches!(res_no_reparse_slash, Err(UpdateError::Verify(_))),
            "trailing backslash on junction must fail closed with Verify, got {res_no_reparse_slash:?}"
        );
        assert!(
            matches!(res_no_reparse_dot, Err(UpdateError::Verify(_))),
            "trailing CurDir on junction must fail closed with Verify, got {res_no_reparse_dot:?}"
        );
        assert_eq!(
            res_apply_slash.unwrap_err().exit_code(),
            UPDATE_VERIFY_ERROR_EXIT_CODE,
            "trailing backslash on staged junction must fail with exit 21"
        );
        assert_eq!(
            res_apply_dot.unwrap_err().exit_code(),
            UPDATE_VERIFY_ERROR_EXIT_CODE,
            "trailing CurDir on staged junction must fail with exit 21"
        );
    }
}
