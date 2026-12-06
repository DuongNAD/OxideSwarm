//! macOS and Linux atomic same-filesystem binary swap, rollback, and service restart (`UPD-1a`).

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{previous_exe_path, RestartAction, SwapResult};
use crate::update::UpdateError;

pub fn apply_binary_swap(
    current_exe: &Path,
    staged_exe: &Path,
    no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    let parent = validate_swap_paths(current_exe)?;
    let prev_path = previous_exe_path(current_exe);
    ensure_not_symlink(&prev_path)?;
    ensure_regular_file(staged_exe, "staged executable")?;

    // Stage both the new executable and backup copy in the same directory so `rename` is atomic.
    let new_tmp = write_sibling_temp(parent, "new", staged_exe)?;
    let prev_tmp = match write_sibling_temp(parent, "prev", current_exe) {
        Ok(p) => p,
        Err(e) => {
            let _ = fs::remove_file(&new_tmp);
            return Err(e);
        }
    };

    if let Err(e) = fs::rename(&prev_tmp, &prev_path) {
        let _ = fs::remove_file(&prev_tmp);
        let _ = fs::remove_file(&new_tmp);
        return Err(UpdateError::General(format!(
            "failed to store previous binary backup '{}': {e}",
            prev_path.display()
        )));
    }

    if let Err(e) = fs::rename(&new_tmp, current_exe) {
        let _ = fs::remove_file(&new_tmp);
        return Err(UpdateError::General(format!(
            "failed to swap new binary into '{}': {e}",
            current_exe.display()
        )));
    }

    let restart = maybe_restart_unix(no_restart);
    Ok(SwapResult {
        installed_path: current_exe.to_path_buf(),
        previous_path: prev_path,
        restart,
    })
}

pub fn rollback_binary_swap(
    current_exe: &Path,
    no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    let parent = validate_swap_paths(current_exe)?;
    let prev_path = previous_exe_path(current_exe);
    ensure_not_symlink(&prev_path)?;
    if !prev_path.exists() {
        return Err(UpdateError::General(format!(
            "no previous binary backup found at '{}'; cannot roll back",
            prev_path.display()
        )));
    }
    ensure_regular_file(&prev_path, "previous binary backup")?;

    let rb_tmp = write_sibling_temp(parent, "rollback", &prev_path)?;
    if let Err(e) = fs::rename(&rb_tmp, current_exe) {
        let _ = fs::remove_file(&rb_tmp);
        return Err(UpdateError::General(format!(
            "failed to restore '{}' from '{}': {e}",
            current_exe.display(),
            prev_path.display()
        )));
    }

    let restart = maybe_restart_unix(no_restart);
    Ok(SwapResult {
        installed_path: current_exe.to_path_buf(),
        previous_path: prev_path,
        restart,
    })
}

fn validate_swap_paths(current_exe: &Path) -> Result<&Path, UpdateError> {
    ensure_not_symlink(current_exe)?;
    ensure_regular_file(current_exe, "current executable")?;
    let parent = current_exe.parent().ok_or_else(|| {
        UpdateError::General(format!(
            "executable '{}' has no parent directory",
            current_exe.display()
        ))
    })?;
    ensure_not_symlink(parent)?;
    Ok(parent)
}

fn ensure_not_symlink(path: &Path) -> Result<(), UpdateError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(UpdateError::Verify(format!(
            "refusing to update through symlink '{}'",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(UpdateError::General(format!(
            "failed inspecting '{}': {e}",
            path.display()
        ))),
    }
}

fn ensure_regular_file(path: &Path, label: &str) -> Result<(), UpdateError> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        UpdateError::General(format!(
            "failed inspecting {label} '{}': {e}",
            path.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(UpdateError::Verify(format!(
            "refusing symlink {label} '{}'",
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

fn write_sibling_temp(parent: &Path, tag: &str, src: &Path) -> Result<PathBuf, UpdateError> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = parent.join(format!(".oxideswarm-update-{pid}-{nanos}-{tag}.tmp"));

    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(src)
        .map_err(|e| UpdateError::General(format!("failed opening '{}': {e}", src.display())))?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o755)
        .open(&tmp_path)
        .map_err(|e| {
            UpdateError::General(format!(
                "failed creating sibling temp file '{}': {e}",
                tmp_path.display()
            ))
        })?;

    if let Err(e) = io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(UpdateError::General(format!(
            "failed staging binary into '{}': {e}",
            tmp_path.display()
        )));
    }
    Ok(tmp_path)
}

fn maybe_restart_unix(no_restart: bool) -> RestartAction {
    if no_restart {
        return RestartAction::Skipped;
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(uid) = current_uid_string() {
            for label in ["com.oxideswarm.worker", "com.oxideswarm.tray"] {
                let target = format!("gui/{uid}/{label}");
                let loaded = Command::new("launchctl")
                    .args(["print", &target])
                    .output()
                    .is_ok_and(|o| o.status.success());
                if loaded {
                    let kicked = Command::new("launchctl")
                        .args(["kickstart", "-k", &target])
                        .output()
                        .is_ok_and(|o| o.status.success());
                    if kicked {
                        return RestartAction::ServiceRestarted { service: target };
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for unit in ["oxideswarm-worker.service", "oxideswarm-master.service"] {
            let active = Command::new("systemctl")
                .args(["--user", "is-active", "--quiet", unit])
                .status()
                .is_ok_and(|s| s.success());
            if active {
                let restarted = Command::new("systemctl")
                    .args(["--user", "restart", unit])
                    .status()
                    .is_ok_and(|s| s.success());
                if restarted {
                    return RestartAction::ServiceRestarted {
                        service: unit.to_string(),
                    };
                }
            }
        }
    }

    RestartAction::ManualHint {
        command: "Restart any running `oxideswarm worker` or `oxideswarm master` process to pick up the updated binary.".into(),
    }
}

#[cfg(target_os = "macos")]
fn current_uid_string() -> Option<String> {
    let out = Command::new("id").arg("-u").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        None
    } else {
        Some(s)
    }
}
