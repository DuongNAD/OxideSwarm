//! Local-only owner-device policy and `owner.request` / `owner.result` file IPC (design 0130 D2).
//!
//! Marking or clearing an owner device is performed only at the machine of the master by writing a
//! private `owner.request` file into the master's state directory. The running master picks it up
//! on its reaper tick, updates `members.json` and in-memory state, writes `owner.result`, and
//! removes `owner.request`.

use std::path::Path;

use rusty_grid_core::noise_auth::PublicKey;
use rusty_grid_core::{GridError, GridResult};
use serde::{Deserialize, Serialize};

/// File name of the local owner-mark request inside the master state directory.
pub const OWNER_REQUEST_FILE: &str = "owner.request";

/// File name of the local owner-mark response written by the running master.
pub const OWNER_RESULT_FILE: &str = "owner.result";

/// Maximum number of owner device public keys permitted in `members.json` (design 0130 D2:
/// the phone, and a spare).
pub const MAX_OWNER_KEYS: usize = 2;

/// Maximum serialized size of `owner.request` or `owner.result` (16 KiB).
pub const MAX_OWNER_REQUEST_BYTES: usize = 16 * 1024;

/// Who initiated a privileged member-store operation (design 0130 D2).
///
/// Every admin mutation on [`crate::server::MemberStore`] takes this type as a required argument
/// so no network handler, dashboard handler, or future caller can bypass the owner-device policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminCaller {
    /// An OXS-AUTH v3 enrolled member authenticated with its Noise static public key.
    Member(PublicKey),
    /// A client authenticated with the OXS-AUTH v2 shared cluster secret.
    ClusterSecret,
    /// The HTTP dashboard (admin bearer token or local dev bypass).
    Dashboard,
    /// An operation executed directly at the machine of the master (never over the wire).
    LocalHost,
}

/// Returns `true` when `caller` is the machine of the master itself (matched strictly by the
/// master host's live `node.key` public key, never by the display name `"local-host"`).
pub fn is_master_host_caller(local_host_pubkey: Option<PublicKey>, caller: AdminCaller) -> bool {
    match caller {
        AdminCaller::LocalHost => true,
        AdminCaller::Member(pk) => local_host_pubkey == Some(pk),
        AdminCaller::ClusterSecret | AdminCaller::Dashboard => false,
    }
}

/// Returns `true` when `caller` authenticated with one of the configured `owner_keys`.
pub fn is_owner_caller(owner_keys: &[PublicKey], caller: AdminCaller) -> bool {
    match caller {
        AdminCaller::Member(pk) => owner_keys.contains(&pk),
        AdminCaller::LocalHost | AdminCaller::ClusterSecret | AdminCaller::Dashboard => false,
    }
}

/// Enforces design 0130 D2 for the four admin-level operations once at least one owner key is set:
/// creating an admin invite, approving an admin enrollment, revoking an admin, or renaming an
/// admin. Refuses other admins, cluster-secret clients, and the dashboard with a sentence naming
/// the owner's device.
pub fn check_admin_mutation_policy(
    owner_keys: &[PublicKey],
    local_host_pubkey: Option<PublicKey>,
    caller: AdminCaller,
    action_desc: &str,
) -> GridResult<()> {
    if owner_keys.is_empty()
        || is_master_host_caller(local_host_pubkey, caller)
        || is_owner_caller(owner_keys, caller)
    {
        return Ok(());
    }
    Err(GridError::AuthFailed(format!(
        "only the owner's device or the master machine can {action_desc} while an owner device is set"
    )))
}

/// Enforces design 0130 D2 protection for owner targets: an owner device can never be revoked or
/// renamed from afar, not even by another owner; only at the machine of the master.
pub fn check_owner_target_protected(
    owner_keys: &[PublicKey],
    local_host_pubkey: Option<PublicKey>,
    caller: AdminCaller,
    target_pubkey: &PublicKey,
    target_name: &str,
    verb: &str,
) -> GridResult<()> {
    if owner_keys.contains(target_pubkey) && !is_master_host_caller(local_host_pubkey, caller) {
        return Err(GridError::AuthFailed(format!(
            "owner device '{target_name}' cannot be {verb} from afar; do this at the machine of the master"
        )));
    }
    Ok(())
}

/// Enforces design 0130 D2 invariant that holds always (even when no owner is set): the last
/// `admin` cannot be revoked.
pub fn check_not_last_admin(admin_count: usize) -> GridResult<()> {
    if admin_count <= 1 {
        return Err(GridError::Config(
            "cannot revoke the last admin; enrol another admin first".into(),
        ));
    }
    Ok(())
}

/// Requested owner-mark operation in `owner.request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwnerAction {
    Set,
    Clear,
}

/// Local request written by `oxideswarm members owner` into `<state_dir>/owner.request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRequest {
    pub request_id: String,
    pub action: OwnerAction,
    pub target: String,
}

/// Local response written by the master's reaper tick into `<state_dir>/owner.result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRequestOutcome {
    pub request_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub owner_keys: Vec<PublicKey>,
}

fn ensure_not_symlink_or_reparse(path: &Path) -> GridResult<Option<std::fs::Metadata>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(GridError::Config(format!(
                "failed to stat '{}': {e}",
                path.display()
            )))
        }
    };
    if meta.file_type().is_symlink() {
        return Err(GridError::Config(format!(
            "refusing symbolic link '{}'",
            path.display()
        )));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(GridError::Config(format!(
                "refusing reparse point '{}'",
                path.display()
            )));
        }
    }
    Ok(Some(meta))
}

fn check_private_dir(dir: &Path) -> GridResult<()> {
    let Some(meta) = ensure_not_symlink_or_reparse(dir)? else {
        return Err(GridError::Config(format!(
            "state directory '{}' does not exist",
            dir.display()
        )));
    };
    if !meta.file_type().is_dir() {
        return Err(GridError::Config(format!(
            "state directory '{}' is not a directory",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = meta.permissions().mode() & 0o777;
        if dir_mode & 0o022 != 0 {
            return Err(GridError::Config(format!(
                "refusing state directory {}: permissions {:03o} allow group/others write access (fix with: chmod 700 {})",
                dir.display(),
                dir_mode,
                dir.display()
            )));
        }
    }
    #[cfg(windows)]
    {
        use rusty_grid_core::private_file::{
            current_user_sid, open_dir_acl_or_volume_message_for_aces, open_grants, read_dacl,
        };
        let user_sid = current_user_sid().map_err(|e| {
            GridError::Config(format!(
                "failed to query current user SID while checking {}: {e}",
                dir.display()
            ))
        })?;
        let (dir_aces, _) = read_dacl(dir).map_err(|e| {
            GridError::Config(format!(
                "failed to read DACL of state directory {}: {e}",
                dir.display()
            ))
        })?;
        let dir_offenders = open_grants(&dir_aces, &user_sid);
        if let Some(msg) = open_dir_acl_or_volume_message_for_aces(
            dir,
            "state directory",
            &dir_aces,
            &dir_offenders,
            &user_sid,
        ) {
            return Err(GridError::Config(msg));
        }
    }
    Ok(())
}

fn check_private_regular_file(path: &Path, label: &str) -> GridResult<Option<std::fs::Metadata>> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        check_private_dir(parent)?;
    }
    let Some(meta) = ensure_not_symlink_or_reparse(path)? else {
        return Ok(None);
    };
    if !meta.file_type().is_file() {
        return Err(GridError::Config(format!(
            "refusing non-regular {label} '{}'",
            path.display()
        )));
    }
    if meta.len() > MAX_OWNER_REQUEST_BYTES as u64 {
        return Err(GridError::Config(format!(
            "refusing oversized {label} '{}' ({} bytes; max {MAX_OWNER_REQUEST_BYTES})",
            path.display(),
            meta.len()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(GridError::Config(format!(
                "refusing {label} {}: permissions {:03o} allow group/others access (fix with: chmod 600 {})",
                path.display(),
                mode,
                path.display()
            )));
        }
    }
    #[cfg(windows)]
    {
        use rusty_grid_core::private_file::{
            current_user_sid, open_acl_or_volume_message_for_aces, open_grants, read_dacl,
        };
        let user_sid = current_user_sid().map_err(|e| {
            GridError::Config(format!(
                "failed to query current user SID while checking {}: {e}",
                path.display()
            ))
        })?;
        let (aces, _) = read_dacl(path).map_err(|e| {
            GridError::Config(format!(
                "failed to read DACL of {label} {}: {e}",
                path.display()
            ))
        })?;
        let offenders = open_grants(&aces, &user_sid);
        if let Some(msg) =
            open_acl_or_volume_message_for_aces(path, label, &aces, &offenders, &user_sid)
        {
            return Err(GridError::Config(msg));
        }
    }
    Ok(Some(meta))
}

fn write_private_json<T: Serialize>(dir: &Path, file_name: &str, value: &T) -> GridResult<()> {
    check_private_dir(dir)?;
    let path = dir.join(file_name);
    let _ = ensure_not_symlink_or_reparse(&path)?;
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| GridError::Config(format!("failed to serialize {file_name}: {e}")))?;

    #[cfg(windows)]
    {
        rusty_grid_core::private_file::write_private_replace(&path, json.as_bytes()).map_err(|e| {
            GridError::Config(format!(
                "cannot write {file_name} '{}': {e}",
                path.display()
            ))
        })
    }
    #[cfg(not(windows))]
    {
        use std::io::Write;
        let nonce = uuid::Uuid::new_v4();
        let tmp = dir.join(format!(".{file_name}.{}.{nonce}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let res = opts
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(json.as_bytes())?;
                f.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(GridError::Config(format!(
                "cannot write {file_name} '{}': {e}",
                path.display()
            )));
        }
        Ok(())
    }
}

/// Fast non-following existence check used on reaper ticks before spawning blocking I/O.
pub fn has_pending_owner_request(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(OWNER_REQUEST_FILE)).is_ok()
}

/// Removes a stale `owner.result` file if it is a safe regular file.
pub fn clear_stale_owner_result(dir: &Path) -> GridResult<()> {
    let path = dir.join(OWNER_RESULT_FILE);
    if check_private_regular_file(&path, "owner result file")?.is_some() {
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(GridError::Config(format!(
                    "failed to clear stale owner result '{}': {e}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Writes `<dir>/owner.request` with private permissions (refusing symlinks and reparse points).
pub fn write_owner_request(dir: &Path, request: &OwnerRequest) -> GridResult<()> {
    write_private_json(dir, OWNER_REQUEST_FILE, request)
}

/// Reads and removes `<dir>/owner.request` if present and private.
pub fn take_owner_request(dir: &Path) -> GridResult<Option<OwnerRequest>> {
    let path = dir.join(OWNER_REQUEST_FILE);
    if check_private_regular_file(&path, "owner request file")?.is_none() {
        return Ok(None);
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(GridError::Config(format!(
                "failed to read owner request '{}': {e}",
                path.display()
            )))
        }
    };
    let _ = std::fs::remove_file(&path);
    let req: OwnerRequest = serde_json::from_str(&raw).map_err(|e| {
        GridError::Config(format!("invalid owner request '{}': {e}", path.display()))
    })?;
    Ok(Some(req))
}

/// Writes `<dir>/owner.result` with private permissions.
pub fn write_owner_result(dir: &Path, outcome: &OwnerRequestOutcome) -> GridResult<()> {
    write_private_json(dir, OWNER_RESULT_FILE, outcome)
}

/// Reads and removes `<dir>/owner.result` when it exists and matches `expected_request_id`.
pub fn take_owner_result(
    dir: &Path,
    expected_request_id: &str,
) -> GridResult<Option<OwnerRequestOutcome>> {
    let path = dir.join(OWNER_RESULT_FILE);
    if check_private_regular_file(&path, "owner result file")?.is_none() {
        return Ok(None);
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(GridError::Config(format!(
                "failed to read owner result '{}': {e}",
                path.display()
            )))
        }
    };
    let outcome: OwnerRequestOutcome = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if outcome.request_id != expected_request_id {
        return Ok(None);
    }
    let _ = std::fs::remove_file(&path);
    Ok(Some(outcome))
}

/// Attempts to reclaim and delete `<dir>/owner.request` if it still holds `expected_request_id`.
/// Returns `Ok(true)` when reclaimed (no running master took it), or `Ok(false)` when already
/// consumed by a running master or replaced by another request.
pub fn reclaim_owner_request(dir: &Path, expected_request_id: &str) -> GridResult<bool> {
    let path = dir.join(OWNER_REQUEST_FILE);
    if check_private_regular_file(&path, "owner request file")?.is_none() {
        return Ok(false);
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(GridError::Config(format!(
                "failed to read owner request '{}': {e}",
                path.display()
            )))
        }
    };
    let req: OwnerRequest = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    if req.request_id != expected_request_id {
        return Ok(false);
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(GridError::Config(format!(
            "failed to remove unclaimed owner request '{}': {e}",
            path.display()
        ))),
    }
}

impl crate::server::MemberStore {
    /// Fast check used on each reaper tick to avoid spawning blocking work when no
    /// `owner.request` file exists.
    pub fn has_pending_owner_request(&self) -> bool {
        self.save_dir()
            .is_some_and(|dir| has_pending_owner_request(&dir))
    }

    /// Consumes a local `<state_dir>/owner.request` file (if present), applies the owner-mark
    /// change in memory and on disk, and writes `<state_dir>/owner.result` (design 0130 D2).
    pub fn process_owner_request(&self) -> bool {
        let Some(dir) = self.save_dir() else {
            return false;
        };
        let req = match take_owner_request(&dir) {
            Ok(Some(req)) => req,
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(error = %e, "Ignoring invalid or unsafe owner.request file");
                return false;
            }
        };
        let res = match req.action {
            OwnerAction::Set => self.set_owner(&req.target),
            OwnerAction::Clear => self.clear_owner(&req.target),
        };
        let outcome = match res {
            Ok(entry) => {
                tracing::info!(
                    action = ?req.action,
                    member_id = %entry.id,
                    name = %entry.name,
                    "Applied local owner.request"
                );
                OwnerRequestOutcome {
                    request_id: req.request_id,
                    ok: true,
                    member_id: Some(entry.id),
                    name: (!entry.name.is_empty()).then_some(entry.name),
                    message: None,
                    owner_keys: self.owner_keys(),
                }
            }
            Err(e) => {
                tracing::warn!(
                    action = ?req.action,
                    target = %req.target,
                    error = %e,
                    "Refused local owner.request"
                );
                OwnerRequestOutcome {
                    request_id: req.request_id,
                    ok: false,
                    member_id: None,
                    name: None,
                    message: Some(e.to_string()),
                    owner_keys: self.owner_keys(),
                }
            }
        };
        if let Err(e) = write_owner_result(&dir, &outcome) {
            tracing::warn!(error = %e, "Failed to write owner.result");
        }
        true
    }
}
