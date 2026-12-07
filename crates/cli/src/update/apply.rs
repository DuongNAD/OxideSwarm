//! Cross-platform binary swap, rollback, and service restart contract (`UPD-1`, `design 0118`).
//!
//! Unix implementation lives in `apply_unix.rs` (`UPD-1a`); Windows implementation lives in
//! `apply_windows.rs` (`UPD-1b`, owned by `agent-win`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::UpdateError;

#[cfg(unix)]
#[path = "apply_unix.rs"]
mod platform;

#[cfg(windows)]
#[path = "apply_windows.rs"]
mod platform;

/// Outcome of the post-swap service/launcher restart step.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestartAction {
    /// Restart was skipped because `--no-restart` was passed.
    Skipped,
    /// A managed OS service/launcher was restarted automatically.
    ServiceRestarted { service: String },
    /// No managed background service was detected; print an exact manual hint.
    ManualHint { command: String },
}

/// Summary of an atomic binary swap or rollback operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapResult {
    pub installed_path: PathBuf,
    pub previous_path: PathBuf,
    pub restart: RestartAction,
}

/// Computes the canonical backup path alongside `current_exe` (`<exe>.previous`).
///
/// Examples:
/// - `/usr/local/bin/oxideswarm` -> `/usr/local/bin/oxideswarm.previous`
/// - `C:\OxideSwarm\oxideswarm.exe` -> `C:\OxideSwarm\oxideswarm.exe.previous`
pub fn previous_exe_path(current_exe: &Path) -> PathBuf {
    let mut os = OsString::from(current_exe.as_os_str());
    os.push(".previous");
    PathBuf::from(os)
}

/// Atomically replaces `current_exe` with `staged_exe`, backing up the previous binary to
/// [`previous_exe_path`], and optionally restarts managed background services.
pub fn apply_binary_swap(
    current_exe: &Path,
    staged_exe: &Path,
    no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    platform::apply_binary_swap(current_exe, staged_exe, no_restart)
}

/// Restores `current_exe` from [`previous_exe_path`] and optionally restarts managed services.
pub fn rollback_binary_swap(
    current_exe: &Path,
    no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    platform::rollback_binary_swap(current_exe, no_restart)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_exe_path_appends_suffix_cleanly() {
        assert_eq!(
            previous_exe_path(Path::new("/usr/local/bin/oxideswarm")),
            PathBuf::from("/usr/local/bin/oxideswarm.previous")
        );
        assert_eq!(
            previous_exe_path(Path::new("oxideswarm.exe")),
            PathBuf::from("oxideswarm.exe.previous")
        );
    }
}
