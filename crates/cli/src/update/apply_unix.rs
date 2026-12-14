//! macOS and Linux atomic same-filesystem binary swap, rollback, and service restart (`UPD-1a`).

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

use super::{previous_exe_path, RestartAction, SwapResult};
use crate::update::UpdateError;

fn has_trailing_sep_or_dot(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() || bytes[bytes.len() - 1] == b'/' {
        return true;
    }
    if bytes == b"." || bytes == b".." {
        return true;
    }
    if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'.' && bytes[bytes.len() - 2] == b'/' {
        return true;
    }
    if bytes.len() >= 3
        && bytes[bytes.len() - 1] == b'.'
        && bytes[bytes.len() - 2] == b'.'
        && bytes[bytes.len() - 3] == b'/'
    {
        return true;
    }
    false
}

pub fn apply_binary_swap(
    current_exe: &Path,
    staged_exe: &Path,
    no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    let parent = validate_swap_paths(current_exe)?;
    let prev_path = previous_exe_path(current_exe);
    ensure_missing_or_regular_file(&prev_path, "previous binary backup")?;
    if has_trailing_sep_or_dot(staged_exe) {
        return Err(UpdateError::Verify(format!(
            "refusing staged executable path with trailing separator or dot component '{}'",
            staged_exe.display()
        )));
    }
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
    match fs::symlink_metadata(&prev_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(UpdateError::Verify(format!(
                "refusing to update through symlink '{}'",
                prev_path.display()
            )));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(UpdateError::General(format!(
                "previous binary backup '{}' is not a regular file",
                prev_path.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(UpdateError::General(format!(
                "no previous binary backup found at '{}'; cannot roll back",
                prev_path.display()
            )));
        }
        Err(e) => {
            return Err(UpdateError::General(format!(
                "failed inspecting previous binary backup '{}': {e}",
                prev_path.display()
            )));
        }
    }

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
    if has_trailing_sep_or_dot(current_exe) {
        return Err(UpdateError::Verify(format!(
            "refusing executable path with trailing separator or dot component '{}'",
            current_exe.display()
        )));
    }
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

fn ensure_missing_or_regular_file(path: &Path, label: &str) -> Result<(), UpdateError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(UpdateError::Verify(format!(
            "refusing to update through symlink '{}'",
            path.display()
        ))),
        Ok(meta) if !meta.file_type().is_file() => Err(UpdateError::General(format!(
            "{label} '{}' is not a regular file",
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
    if has_trailing_sep_or_dot(src) {
        return Err(UpdateError::Verify(format!(
            "refusing source path with trailing separator or dot component '{}'",
            src.display()
        )));
    }
    let (mut reader, _) = rusty_grid_core::blob::open_regular_file_nofollow(src)
        .map_err(|e| UpdateError::General(format!("failed opening '{}': {e}", src.display())))?;

    let pid = std::process::id();
    let mut created = None;
    for _ in 0..32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".oxideswarm-update-{pid}-{nanos}-{seq}-{tag}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o755)
            .open(&tmp_path)
        {
            Ok(writer) => {
                created = Some((tmp_path, writer));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(UpdateError::General(format!(
                    "failed creating sibling temp file '{}': {e}",
                    tmp_path.display()
                )));
            }
        }
    }
    let (tmp_path, mut writer) = created.ok_or_else(|| {
        UpdateError::General(format!(
            "failed creating unique sibling temp file in '{}'",
            parent.display()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn ensure_not_symlink_distinguishes_regular_missing_symlink_and_enotdir() {
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("bin");
        fs::write(&regular, b"regular").unwrap();
        let link = dir.path().join("link");
        symlink(&regular, &link).unwrap();
        let missing = dir.path().join("does-not-exist");
        // Using a regular file as a parent directory triggers ENOTDIR (non-NotFound error)
        // reliably on both macOS and Linux, even when running as root.
        let not_a_dir_child = regular.join("child");

        assert!(ensure_not_symlink(&regular).is_ok());
        assert!(ensure_not_symlink(&missing).is_ok());

        match ensure_not_symlink(&link) {
            Err(UpdateError::Verify(msg)) => assert!(msg.contains("symlink"), "{msg}"),
            other => panic!("expected Verify error for symlink, got {other:?}"),
        }
        match ensure_not_symlink(&not_a_dir_child) {
            Err(UpdateError::General(msg)) => assert!(msg.contains("failed inspecting"), "{msg}"),
            other => panic!("expected General error for ENOTDIR, got {other:?}"),
        }
    }

    #[test]
    fn ensure_regular_file_rejects_symlinks_directories_and_missing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("bin");
        fs::write(&regular, b"ok").unwrap();
        let link = dir.path().join("link");
        symlink(&regular, &link).unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let missing = dir.path().join("missing");

        assert!(ensure_regular_file(&regular, "exe").is_ok());
        assert!(matches!(
            ensure_regular_file(&link, "exe"),
            Err(UpdateError::Verify(_))
        ));
        assert!(matches!(
            ensure_regular_file(&subdir, "exe"),
            Err(UpdateError::General(ref m)) if m.contains("not a regular file")
        ));
        assert!(matches!(
            ensure_regular_file(&missing, "exe"),
            Err(UpdateError::General(_))
        ));
    }

    #[test]
    fn write_sibling_temp_copies_bytes_sets_executable_mode_and_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("staged");
        fs::write(&src, b"new-binary-bytes").unwrap();
        let tmp = write_sibling_temp(dir.path(), "unit", &src).unwrap();
        assert_eq!(tmp.parent(), Some(dir.path()));
        assert_eq!(fs::read(&tmp).unwrap(), b"new-binary-bytes");
        let mode = fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        let link = dir.path().join("staged-link");
        symlink(&src, &link).unwrap();
        assert!(write_sibling_temp(dir.path(), "unit-link", &link).is_err());
    }

    #[test]
    fn apply_and_rollback_binary_swap_round_trip_and_enforce_safety_guards() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("oxideswarm");
        let staged = dir.path().join("staged-oxideswarm");
        fs::write(&current, b"v1-binary").unwrap();
        fs::write(&staged, b"v2-binary").unwrap();

        // Rollback before any previous backup exists must fail cleanly.
        assert!(matches!(
            rollback_binary_swap(&current, true),
            Err(UpdateError::General(ref m)) if m.contains("no previous binary backup")
        ));

        // Refuse symlink current_exe and symlink parent directory.
        let cur_link = dir.path().join("oxideswarm-link");
        symlink(&current, &cur_link).unwrap();
        assert!(matches!(
            apply_binary_swap(&cur_link, &staged, true),
            Err(UpdateError::Verify(_))
        ));
        let dir_link = dir.path().join("parent-link");
        let real_sub = dir.path().join("real-sub");
        fs::create_dir(&real_sub).unwrap();
        fs::write(real_sub.join("oxideswarm"), b"sub-v1").unwrap();
        symlink(&real_sub, &dir_link).unwrap();
        assert!(matches!(
            apply_binary_swap(&dir_link.join("oxideswarm"), &staged, true),
            Err(UpdateError::Verify(_))
        ));

        // Refuse symlink staged executable.
        let staged_link = dir.path().join("staged-link");
        symlink(&staged, &staged_link).unwrap();
        assert!(matches!(
            apply_binary_swap(&current, &staged_link, true),
            Err(UpdateError::Verify(_))
        ));

        // Refuse symlink at <exe>.previous destination.
        let prev = previous_exe_path(&current);
        symlink(&staged, &prev).unwrap();
        assert!(matches!(
            apply_binary_swap(&current, &staged, true),
            Err(UpdateError::Verify(_))
        ));
        fs::remove_file(&prev).unwrap();

        // Real atomic swap with no_restart = true.
        let swapped = apply_binary_swap(&current, &staged, true).unwrap();
        assert_eq!(swapped.installed_path, current);
        assert_eq!(swapped.previous_path, prev);
        assert_eq!(swapped.restart, RestartAction::Skipped);
        assert_eq!(fs::read(&current).unwrap(), b"v2-binary");
        assert_eq!(fs::read(&prev).unwrap(), b"v1-binary");
        assert_eq!(
            fs::metadata(&current).unwrap().permissions().mode() & 0o777,
            0o755
        );

        // No leftover sibling `.tmp` files in target directory.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        // Atomic rollback restores v1-binary with 0o755 mode.
        let rolled = rollback_binary_swap(&current, true).unwrap();
        assert_eq!(rolled.installed_path, current);
        assert_eq!(rolled.previous_path, prev);
        assert_eq!(rolled.restart, RestartAction::Skipped);
        assert_eq!(fs::read(&current).unwrap(), b"v1-binary");
        assert_eq!(
            fs::metadata(&current).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn current_uid_string_matches_id_command_digits() {
        // Hold `test_env_lock` so parallel tests mutating `PATH` cannot hide `/usr/bin/id`.
        let _env = crate::test_env_lock::lock_blocking();
        let expected = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_string();
        let actual = current_uid_string().expect("macOS `id -u` should return numeric uid");
        assert!(!actual.is_empty());
        assert!(actual.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(actual, expected);
    }

    #[test]
    fn bug116_apply_unix_refuses_fifo_trailing_sep_and_non_regular_backup() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("oxideswarm");
        let staged = dir.path().join("staged-oxideswarm");
        fs::write(&current, b"v1").unwrap();
        fs::write(&staged, b"v2").unwrap();

        // 1. write_sibling_temp must reject a FIFO without blocking on open().
        let fifo = dir.path().join("staged.fifo");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = std::sync::mpsc::channel();
        let parent_dir = dir.path().to_path_buf();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let res = write_sibling_temp(&parent_dir, "fifo", &fifo_clone);
            let _ = tx.send(res);
        });
        match rx.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok(Ok(p)) => {
                let _ = fs::remove_file(p);
                panic!("write_sibling_temp must reject FIFO");
            }
            Ok(Err(_)) => {
                handle.join().unwrap();
            }
            Err(_) => {
                // Unblock the wedged reader by opening the write end so the test exits cleanly.
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("write_sibling_temp blocked opening a FIFO");
            }
        }

        // 2. Trailing separator or dot final component must be rejected as Verify errors.
        let current_trailing = PathBuf::from(format!("{}/", current.display()));
        assert!(matches!(
            apply_binary_swap(&current_trailing, &staged, true),
            Err(UpdateError::Verify(_))
        ));
        let staged_trailing = PathBuf::from(format!("{}/", staged.display()));
        assert!(matches!(
            apply_binary_swap(&current, &staged_trailing, true),
            Err(UpdateError::Verify(_))
        ));

        // 3. Non-regular existing <exe>.previous (directory or FIFO) must be refused before swap.
        let prev = previous_exe_path(&current);
        let status2 = Command::new("mkfifo").arg(&prev).status().unwrap();
        assert!(status2.success(), "mkfifo prev failed");
        assert!(matches!(
            apply_binary_swap(&current, &staged, true),
            Err(UpdateError::General(ref m)) if m.contains("not a regular file")
        ));
        // Current binary must remain untouched and no leftover .tmp files exist.
        assert_eq!(fs::read(&current).unwrap(), b"v1");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
        fs::remove_file(&prev).unwrap();

        fs::create_dir(&prev).unwrap();
        assert!(matches!(
            apply_binary_swap(&current, &staged, true),
            Err(UpdateError::General(ref m)) if m.contains("not a regular file")
        ));
        assert_eq!(fs::read(&current).unwrap(), b"v1");
        fs::remove_dir(&prev).unwrap();
    }
}
