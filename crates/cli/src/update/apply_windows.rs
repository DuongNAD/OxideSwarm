//! Windows binary swap, rollback, and service restart hook (`UPD-1b`, owned by `agent-win`).
//!
//! This placeholder satisfies cross-platform compilation in `UPD-1a` while `UPD-1b` implements
//! Windows locked-`.exe` rename-and-swap (`MoveFileExW` / `fs::rename`), rollback, and
//! Windows service / `oxctl.ps1` restart.

use std::path::Path;

use super::SwapResult;
use crate::update::UpdateError;

pub fn apply_binary_swap(
    _current_exe: &Path,
    _staged_exe: &Path,
    _no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    Err(UpdateError::General(
        "Windows binary swap is implemented in UPD-1b; use `--check` or the USB setup kit until UPD-1b lands".into(),
    ))
}

pub fn rollback_binary_swap(
    _current_exe: &Path,
    _no_restart: bool,
) -> Result<SwapResult, UpdateError> {
    Err(UpdateError::General(
        "Windows binary rollback is implemented in UPD-1b".into(),
    ))
}
