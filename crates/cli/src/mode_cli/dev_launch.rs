//! Helpers of `launch_local_dev_cluster_with_ports`: the master's log file (TEST-43), the cleanup of
//! a failed launch, and (on Windows) the stdio inheritance fix for detached children.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use rusty_grid_core::fs_safety::is_link_or_reparse;

/// How many lines of the master's output a failed launch quotes.
const MASTER_LOG_TAIL_LINES: usize = 40;
/// Maximum tail bytes read from `.dev_cluster.master.log` when quoting a failed launch.
pub(super) const MAX_MASTER_LOG_READ_BYTES: u64 = 1024 * 1024;
/// Maximum size of dev cluster tracking files (`.dev_cluster.json`, `.dev_cluster.pids`, port files).
pub(super) const MAX_DEV_TRACKING_BYTES: u64 = 1024 * 1024;

#[cfg(windows)]
const WINDOWS_FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Opens an existing regular file read-only without following symlinks/reparse points and without
/// blocking on Unix FIFOs.
pub(super) fn open_regular_nofollow_read(path: &Path) -> io::Result<(File, fs::Metadata)> {
    let pre_meta = fs::symlink_metadata(path)?;
    if is_link_or_reparse(&pre_meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing symbolic link or reparse point: {}",
                path.display()
            ),
        ));
    }
    if !pre_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    let mut opts = OpenOptions::new();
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
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if is_link_or_reparse(&meta) || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    Ok((file, meta))
}

/// Reads up to `max_bytes` from a regular file without following symlinks or blocking on FIFOs.
pub(super) fn read_regular_bytes_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let (file, meta) = open_regular_nofollow_read(path)?;
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} ({} bytes) exceeds {} byte limit",
                path.display(),
                meta.len(),
                max_bytes
            ),
        ));
    }
    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds {} byte limit", path.display(), max_bytes),
        ));
    }
    Ok(buf)
}

/// Reads a UTF-8 regular file up to `max_bytes` without following symlinks or blocking on FIFOs.
pub(super) fn read_regular_string_bounded(path: &Path, max_bytes: u64) -> io::Result<String> {
    let bytes = read_regular_bytes_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Atomically writes `bytes` to a private regular file at `path`, refusing symlinks and non-files.
pub(super) fn write_regular_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_link_or_reparse(&meta) || !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing symbolic link or non-regular target: {}",
                    path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    #[cfg(windows)]
    {
        rusty_grid_core::private_file::write_private_replace(path, bytes)
    }
    #[cfg(not(windows))]
    {
        use std::io::Write;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dev_cluster");
        let tmp = path.with_file_name(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let write_res = (|| -> io::Result<()> {
            let mut file = opts.open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if is_link_or_reparse(&meta) || !meta.is_file() {
                let _ = fs::remove_file(&tmp);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing symbolic link or non-regular target: {}",
                        path.display()
                    ),
                ));
            }
        }
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }
}

/// Removes `path` recursively only when it is a real directory (never a symlink or reparse point).
pub(super) fn remove_dir_if_real(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !is_link_or_reparse(&meta) && meta.is_dir() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// The file that receives the master's stdout and stderr (TEST-43). It is overwritten by every
/// launch, so a launch that fails can say what the master did, and a running cluster keeps its log
/// there. The name matches `.dev_cluster.*` in `.gitignore`.
pub(super) fn master_log_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".dev_cluster.master.log")
}

/// Stdout and stderr for the master: both into `log`, or nowhere when the file cannot be safely
/// created as a regular non-symlink file.
pub(super) fn master_log_stdio(log: &Path) -> (Stdio, Stdio) {
    if let Ok(meta) = fs::symlink_metadata(log) {
        if is_link_or_reparse(&meta) || !meta.is_file() {
            return (Stdio::null(), Stdio::null());
        }
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(WINDOWS_FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let opened = opts.open(log).and_then(|out| {
        let meta = out.metadata()?;
        if is_link_or_reparse(&meta) || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok((out.try_clone()?, out))
    });
    match opened {
        Ok((out, err)) => (Stdio::from(out), Stdio::from(err)),
        Err(_) => (Stdio::null(), Stdio::null()),
    }
}

/// `reason`, then the last lines of the master's output, so a failed wait shows whether the master
/// started late, could not bind the dashboard, or printed nothing at all.
pub(super) fn with_master_log_tail(reason: String, log: &Path) -> String {
    let read_tail = (|| -> io::Result<String> {
        let (mut file, meta) = open_regular_nofollow_read(log)?;
        if meta.len() > MAX_MASTER_LOG_READ_BYTES {
            file.seek(SeekFrom::Start(meta.len() - MAX_MASTER_LOG_READ_BYTES))?;
        }
        let mut bytes = Vec::with_capacity(
            usize::try_from(meta.len().min(MAX_MASTER_LOG_READ_BYTES)).unwrap_or(0),
        );
        file.take(MAX_MASTER_LOG_READ_BYTES)
            .read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })();
    match read_tail {
        Ok(text) if !text.trim().is_empty() => {
            let lines: Vec<&str> = text.lines().collect();
            let tail = &lines[lines.len().saturating_sub(MASTER_LOG_TAIL_LINES)..];
            format!(
                "{reason}\n--- last {} lines of the master's output ({}) ---\n{}",
                tail.len(),
                log.display(),
                tail.join("\n")
            )
        }
        Ok(_) => format!("{reason}\n(the master wrote nothing to {})", log.display()),
        Err(e) => format!("{reason}\n(could not read {}: {e})", log.display()),
    }
}

pub(super) fn cleanup_failed_cluster_launch(
    children: &mut [&mut std::process::Child],
    pid_file: &Path,
    json_file: &Path,
    master_port_file: &Path,
    dash_port_file: &Path,
    isolated_home: Option<&Path>,
) {
    for child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = fs::remove_file(pid_file);
    let _ = fs::remove_file(json_file);
    let _ = fs::remove_file(master_port_file);
    let _ = fs::remove_file(dash_port_file);
    if let Some(home) = isolated_home {
        remove_dir_if_real(home);
    }
}

#[cfg(windows)]
pub(super) fn clear_current_process_stdio_inherit_flags() {
    use std::os::windows::io::AsRawHandle;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    extern "system" {
        fn SetHandleInformation(
            h_object: *mut std::ffi::c_void,
            dw_mask: u32,
            dw_flags: u32,
        ) -> i32;
    }
    for h in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        if !h.is_null() {
            // SAFETY: `h` is a valid OS handle from `std::io::{stdin,stdout,stderr}`. Clearing
            // `HANDLE_FLAG_INHERIT` stops `CreateProcessW(..., bInheritHandles=TRUE, ...)` from
            // leaking `ox-mode`'s piped stdout/stderr handles into detached `rusty-grid` children.
            unsafe {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}
