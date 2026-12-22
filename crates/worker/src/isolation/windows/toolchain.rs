//! Windows worker toolchain permission setup, workspace/sandbox validation, and ACL revocation.

use super::acl::{
    dacl_already_denies_sid, dacl_already_grants_sid, dacl_already_grants_sid_with_flags,
    explicit_access, get_handle_dacl_sddl, handle_dacl_grants_sid, merge_entries_on_path,
    merge_entries_on_path_unprotected, open_verified_dacl_handle, record_acl_grant,
    record_sddl_restore, remove_sid_aces_from_path, restore_path_dacl_sddl,
    set_protected_dacl_on_handle, ExpectedHandleKind, OwnedSid,
};
use super::path::{
    abs_win_no_canon, components_ci_eq, discover_msvc_details, is_reparse_point,
    lexically_resolve_dots, normalize_win_path, path_starts_with_ci,
};
use super::spawn::ensure_process_token_default_dacl_grants_current_user;
use super::PREPARE_LOCK;
use crate::isolation::{acl_grant_manifest_path, HostDirs};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read, Seek, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, DENY_ACCESS, GRANT_ACCESS, SET_ACCESS,
};
use windows_sys::Win32::Security::{
    IsValidSid, WinBuiltinAdministratorsSid, WinBuiltinAnyPackageSid,
    WinCapabilityInternetClientSid, WinCapabilityPrivateNetworkClientServerSid, WinLocalSystemSid,
    CONTAINER_INHERIT_ACE, NO_INHERITANCE, OBJECT_INHERIT_ACE, PSID,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ALL_ACCESS,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_TRAVERSE, SYNCHRONIZE,
};

fn grant_rx_non_inherited(path: &Path, sid: PSID, manifest_path: Option<&Path>) -> io::Result<()> {
    if !path.exists() || is_reparse_point(path) {
        return Ok(());
    }
    let rx_mask = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | SYNCHRONIZE;
    let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;
    let user_sid = OwnedSid::current_user()?;
    let has_sid = dacl_already_grants_sid(path, sid, check_mask);
    let has_user = dacl_already_grants_sid(path, user_sid.as_psid(), check_mask);
    if has_sid && has_user {
        return Ok(());
    }
    record_acl_grant(manifest_path, path)?;
    let mut entries = Vec::with_capacity(2);
    if !has_sid {
        entries.push(explicit_access(sid, rx_mask, GRANT_ACCESS, NO_INHERITANCE));
    }
    if !has_user {
        entries.push(explicit_access(
            user_sid.as_psid(),
            rx_mask,
            GRANT_ACCESS,
            NO_INHERITANCE,
        ));
    }
    merge_entries_on_path(path, &entries)
}

/// Ensures every existing directory and file under `root` grants `FILE_GENERIC_READ |
/// FILE_GENERIC_EXECUTE | SYNCHRONIZE` (`check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE |
/// FILE_READ_DATA`) to both `sid` and `user_sid`. When `SetNamedSecurityInfoW` on `root` has
/// already propagated `(I)(RX)` to a child, `dacl_already_grants_sid` returns `true` and the
/// child's DACL is left untouched (preserving N6 single-root-ACE inheritance). If any existing
/// child did not inherit `(RX)` (e.g. due to a protected DACL or non-auto-inheriting parent),
/// merges `(RX)` with `UNPROTECTED_DACL_SECURITY_INFORMATION`.
#[cfg(test)]
static DESCENDANT_WALK_COUNT: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
thread_local! {
    /// Runs once inside the next descendant walk of this thread.
    static DURING_WALK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Grants what is missing below `root`. Returns `false` when an entry could not be read or
/// granted, so that the caller does not persist the walk as complete.
fn ensure_descendants_grant_rx(root: &Path, sid: PSID, user_sid: PSID) -> bool {
    #[cfg(test)]
    {
        DESCENDANT_WALK_COUNT.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = DURING_WALK.with(|h| h.borrow_mut().take()) {
            hook();
        }
    }
    let mut complete = true;
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;
    let rx_mask = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | SYNCHRONIZE;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            complete = false;
            continue;
        };
        for entry in rd {
            let Some((entry, meta)) = entry.and_then(|e| e.metadata().map(|m| (e, m))).ok() else {
                complete = false;
                continue;
            };
            if meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            {
                continue;
            }
            let p = entry.path();
            let is_dir = meta.is_dir();
            let c_has_sid = dacl_already_grants_sid(&p, sid, check_mask);
            let c_has_user = dacl_already_grants_sid(&p, user_sid, check_mask);
            if !c_has_sid || !c_has_user {
                let flags = if is_dir { inherit } else { NO_INHERITANCE };
                let mut c_entries = Vec::with_capacity(2);
                if !c_has_sid {
                    c_entries.push(explicit_access(sid, rx_mask, GRANT_ACCESS, flags));
                }
                if !c_has_user {
                    c_entries.push(explicit_access(user_sid, rx_mask, GRANT_ACCESS, flags));
                }
                complete &= merge_entries_on_path_unprotected(&p, &c_entries).is_ok();
            }
            if is_dir {
                stack.push(p);
            }
        }
    }
    complete
}

/// Normalized lowercase directory roots whose existing descendants have already been verified
/// (and repaired where protected DACLs blocked inheritance) by [`ensure_descendants_grant_rx`]
/// in this process. Steady-state per-task `prepare_worker_toolchains` calls still check the root
/// directory's on-disk DACL in $O(1)$ (`has_sid && has_user`) and immediately re-walk descendants
/// whenever the root ACE is missing/revoked or after in-process revocation (BUG-52). The value is
/// the [`rx_root_fingerprint`] taken before that walk: another fingerprint means a new walk.
static VERIFIED_RX_DESCENDANTS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
const MAX_VERIFIED_RX_DESCENDANTS: usize = 1024;
/// Upper bound on the sibling `<manifest>.verified` cache file read on worker start-up (`BUG-174`).
const MAX_VERIFIED_CACHE_BYTES: u64 = 256 * 1024;

fn verified_rx_descendants() -> &'static Mutex<HashMap<String, String>> {
    VERIFIED_RX_DESCENDANTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Files that rustup rewrites inside a toolchain on every install, update and component change;
/// `multirust-channel-manifest.toml` is written last.
const RUSTUP_INSTALL_MARKERS: [&str; 2] = ["components", "multirust-channel-manifest.toml"];

/// Hashes what tells that files were moved into `root` after its descendants were verified
/// (`BUG-174`). rustup unpacks into `RUSTUP_HOME\tmp` and renames the files into place, and a
/// rename keeps the DACL of `tmp`, so such files carry no toolchain ACE although the root ACE is
/// intact.
///
/// Reads the name and file id of every direct child of `root` (a new or replaced object has
/// another id, a write in place keeps both id and DACL) and the size and write time of the
/// [`RUSTUP_INSTALL_MARKERS`] of every direct child directory. This sees toolchains and components
/// that rustup adds, updates or removes, and programs that `cargo install` puts into
/// `CARGO_HOME\bin`. It cannot see other files that are moved in below the direct children, such
/// as by hand inside a toolchain; an `--isolation-read-dir`, where that is likely, is therefore
/// never recorded on disk. Its cost depends on the number of direct children, not on the size of
/// the tree.
///
/// Returns `None`, which means "walk and record nothing", when an entry cannot be read.
fn rx_root_fingerprint(root: &Path) -> Option<String> {
    let mut children = Vec::new();
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let meta = entry.metadata().ok()?;
        let path = entry.path();
        let id = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .and_then(|file| read_windows_file_info(&file))
            .ok()?;
        let mut line = format!(
            "{:?}|{:x}:{:x}:{:x}",
            entry.file_name(),
            id.dwVolumeSerialNumber,
            id.nFileIndexHigh,
            id.nFileIndexLow
        );
        if meta.is_dir() && !rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
            let rustlib = path.join("lib").join("rustlib");
            for marker in RUSTUP_INSTALL_MARKERS {
                match std::fs::symlink_metadata(rustlib.join(marker)) {
                    Ok(m) => {
                        line.push_str(&format!("|{}:{}", m.file_size(), m.last_write_time()));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => line.push_str("|-"),
                    Err(_) => return None,
                }
            }
        }
        children.push(line);
    }
    children.sort_unstable();
    let digest = rusty_grid_core::task::sha256_digest(children.join("\n").as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn verified_rx_key(path: &Path) -> String {
    normalize_win_path(path)
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

fn is_rx_descendants_verified(path: &Path, fingerprint: &str) -> bool {
    let key = verified_rx_key(path);
    let set = verified_rx_descendants()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    set.get(&key).is_some_and(|known| known == fingerprint)
}

/// Whether `path`, as it is on disk now, counts as verified in this process.
#[cfg(test)]
fn verified_as_is(path: &Path) -> bool {
    rx_root_fingerprint(path).is_some_and(|fp| is_rx_descendants_verified(path, &fp))
}

fn mark_rx_descendants_verified(path: &Path, fingerprint: &str) {
    let key = verified_rx_key(path);
    let mut set = verified_rx_descendants()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if set.len() >= MAX_VERIFIED_RX_DESCENDANTS && !set.contains_key(&key) {
        set.clear();
    }
    set.insert(key, fingerprint.to_string());
}

fn invalidate_rx_descendants_verified(path: &Path) {
    let key = verified_rx_key(path);
    let prefix = format!("{key}\\");
    let mut set = verified_rx_descendants()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    set.retain(|existing, _| {
        if existing == &key || existing.starts_with(&prefix) {
            return false;
        }
        let existing_prefix = format!("{existing}\\");
        !key.starts_with(&existing_prefix)
    });
}

/// Converts a raw Win32 `PSID` into its canonical SDDL string form (`S-1-...`).
fn psid_to_string(sid: PSID) -> Option<String> {
    // SAFETY: checked non-null before `IsValidSid`; `sid` is a live caller-owned SID.
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return None;
    }
    let mut wide_ptr: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` was validated by `IsValidSid` above; `wide_ptr` receives a `LocalAlloc`
    // NUL-terminated UTF-16 string freed once via `LocalFree` below.
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut wide_ptr) };
    if ok == 0 || wide_ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` guarantees NUL termination on success.
    unsafe {
        while *wide_ptr.add(len) != 0 {
            len += 1;
        }
    }
    // SAFETY: `wide_ptr` points to `len` initialized `u16` elements before its NUL terminator.
    let slice = unsafe { std::slice::from_raw_parts(wide_ptr, len) };
    let out = OsString::from_wide(slice).to_string_lossy().into_owned();
    // SAFETY: `wide_ptr` was allocated by `ConvertSidToStringSidW` and is freed once here.
    unsafe {
        LocalFree(wide_ptr as HLOCAL);
    }
    Some(out)
}

/// Sibling cache path `<manifest_path>.verified` storing
/// `(capability_sid, user_sid, root, fingerprint)` tuples whose descendants have already been
/// verified by [`ensure_descendants_grant_rx`] (`BUG-174`). Stored separately from `windows_acl_grants.txt` so `windows/revoke-isolation-acls.ps1` never
/// sees non-path lines in the grant manifest.
fn verified_cache_path(manifest_path: &Path) -> PathBuf {
    let mut raw = manifest_path.as_os_str().to_os_string();
    raw.push(".verified");
    PathBuf::from(raw)
}

/// The `sid|user|root|` part of a cache line; [`rx_root_fingerprint`] follows it.
fn verified_cache_line_prefix(sid_str: &str, user_sid_str: &str, root: &Path) -> String {
    format!(
        "{}|{}|{}|",
        sid_str.to_ascii_lowercase(),
        user_sid_str.to_ascii_lowercase(),
        verified_rx_key(root)
    )
}

/// Returns `true` iff no existing component along `path` (including ancestors and `path` itself)
/// is a symlink or NTFS reparse point (`BUG-174`).
fn has_no_reparse_ancestors(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return false;
    }
    let mut cur = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {
                cur.push(comp.as_os_str());
                continue;
            }
            Component::ParentDir => return false,
            Component::Normal(c) => cur.push(c),
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
                    return false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return false,
        }
    }
    true
}

/// Returns `true` iff no existing component along `cache_path` (including ancestors and `cache_path`
/// itself) is a symlink or NTFS reparse point, and if `cache_path` exists it is a regular file
/// within `MAX_VERIFIED_CACHE_BYTES` (`BUG-174`).
fn is_verified_cache_path_safe(cache_path: &Path) -> bool {
    if !has_no_reparse_ancestors(cache_path) {
        return false;
    }
    match std::fs::symlink_metadata(cache_path) {
        Ok(meta) => {
            !rusty_grid_core::fs_safety::is_link_or_reparse(&meta)
                && meta.file_type().is_file()
                && meta.len() <= MAX_VERIFIED_CACHE_BYTES
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Checks whether `(sid, user_sid, root, fingerprint)` is already recorded in
/// `<manifest_path>.verified`.
/// Fails closed (returns `false`, triggering a full descendant walk) on any missing, reparse-point,
/// non-regular, oversize, unreadable, or mismatched cache file (`BUG-174`).
fn is_rx_descendants_verified_on_disk(
    manifest_path: &Path,
    root: &Path,
    sid_str: &str,
    user_sid_str: &str,
    fingerprint: &str,
) -> bool {
    let cache_path = verified_cache_path(manifest_path);
    if !is_verified_cache_path_safe(&cache_path) {
        return false;
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&cache_path)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if rusty_grid_core::fs_safety::is_link_or_reparse(&meta)
        || !meta.file_type().is_file()
        || meta.len() > MAX_VERIFIED_CACHE_BYTES
    {
        return false;
    }
    if file.lock_shared().is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let read_res = (&file)
        .take(MAX_VERIFIED_CACHE_BYTES + 1)
        .read_to_end(&mut buf);
    let _ = file.unlock();
    let Ok(_) = read_res else {
        return false;
    };
    if buf.len() as u64 > MAX_VERIFIED_CACHE_BYTES {
        return false;
    }
    let Ok(content) = std::str::from_utf8(&buf) else {
        return false;
    };
    let expected = verified_cache_line_prefix(sid_str, user_sid_str, root) + fingerprint;
    content.lines().any(|line| {
        line.trim_start_matches('\u{feff}')
            .trim()
            .eq_ignore_ascii_case(&expected)
    })
}

/// Persists `(sid, user_sid, root, fingerprint)` into `<manifest_path>.verified`, replacing an
/// older fingerprint of the same root, or only removes that older one when `fingerprint` is
/// `None`. Works under an exclusive file lock without following symlinks or NTFS reparse points (`BUG-174`). Non-fatal on I/O errors since
/// on-disk ACL verification has already succeeded.
fn record_rx_descendants_verified_on_disk(
    manifest_path: &Path,
    root: &Path,
    sid_str: &str,
    user_sid_str: &str,
    fingerprint: Option<&str>,
) {
    let cache_path = verified_cache_path(manifest_path);
    if fingerprint.is_none() && !cache_path.exists() {
        return;
    }
    if let Some(parent) = cache_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !has_no_reparse_ancestors(parent) {
            return;
        }
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    if !is_verified_cache_path_safe(&cache_path) {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&cache_path)
    else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) || !meta.file_type().is_file() {
        return;
    }
    if file.lock().is_err() {
        return;
    }
    let prefix = verified_cache_line_prefix(sid_str, user_sid_str, root);
    let entry = fingerprint.map(|fp| format!("{prefix}{fp}"));
    let mut existing = String::new();
    let _ = (&file)
        .take(MAX_VERIFIED_CACHE_BYTES)
        .read_to_string(&mut existing);
    let mut lines: Vec<String> = existing
        .lines()
        .map(|l| l.trim_start_matches('\u{feff}').trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    let known = lines.len();
    // A line without a fingerprint (the first format) goes too.
    let old_format = prefix.trim_end_matches('|');
    lines.retain(|l| (!l.starts_with(&prefix) && l != old_format) || Some(l) == entry.as_ref());
    let is_new = entry.as_ref().is_some_and(|e| !lines.contains(e));
    if is_new || lines.len() != known {
        if is_new && lines.len() >= MAX_VERIFIED_RX_DESCENDANTS {
            lines.clear();
        }
        lines.extend(entry.filter(|_| is_new));
        let mut out = lines.join("\n");
        out.push('\n');
        if out.len() as u64 <= MAX_VERIFIED_CACHE_BYTES
            && file.set_len(0).is_ok()
            && file.seek(io::SeekFrom::Start(0)).is_ok()
        {
            let _ = file.write_all(out.as_bytes());
            let _ = file.flush();
        }
    }
    let _ = file.unlock();
}

/// Removes `<manifest_path>.verified` when revoking ACLs so the next worker start re-verifies all
/// descendants (`BUG-174`). Refuses to delete symlinks, reparse points, or directories.
fn invalidate_rx_descendants_verified_on_disk(manifest_path: &Path) {
    let cache_path = verified_cache_path(manifest_path);
    if !is_verified_cache_path_safe(&cache_path) {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&cache_path) {
        if !rusty_grid_core::fs_safety::is_link_or_reparse(&meta) && meta.file_type().is_file() {
            let _ = std::fs::remove_file(&cache_path);
        }
    }
}

/// Sets a single inheritable read+execute ACE (`OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE`)
/// on `path` itself and lets Win32 `SetNamedSecurityInfoW` propagate `(I)(OI)(CI)(RX)` to
/// descendants, then verifies via [`ensure_descendants_grant_rx`] that every existing
/// file and subdirectory under `path` actually received `(RX)` (N6).
///
/// Once a directory root has been verified (in this process or persisted in
/// `<manifest_path>.verified` for the same `(capability_sid, user_sid, root)`), its
/// [`rx_root_fingerprint`] is unchanged and its on-disk root DACL still grants `(OI)(CI)(RX)` to
/// both `sid` and the current user, steady-state per-task calls and subsequent worker startups
/// only list the root instead of re-walking the tree (`BUG-52`, `BUG-174`). Any missing/revoked
/// on-disk root ACE, manifest revocation or changed fingerprint (a toolchain or component that
/// rustup installed) forces a full descendant verification pass.
fn grant_rx_recursive(path: &Path, sid: PSID, manifest_path: Option<&Path>) -> io::Result<()> {
    grant_rx_recursive_with(path, sid, manifest_path, true)
}

/// [`grant_rx_recursive`], but `<manifest_path>.verified` is neither read nor written when `persist`
/// is `false`: the first call of each process then walks the tree. The grant itself is recorded in
/// `manifest_path` either way, so revocation stays complete.
fn grant_rx_recursive_with(
    path: &Path,
    sid: PSID,
    manifest_path: Option<&Path>,
    persist: bool,
) -> io::Result<()> {
    if !path.exists() || is_reparse_point(path) {
        return Ok(());
    }
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;
    let user_sid = OwnedSid::current_user()?;
    let has_sid = dacl_already_grants_sid_with_flags(path, sid, check_mask, inherit);
    let has_user =
        dacl_already_grants_sid_with_flags(path, user_sid.as_psid(), check_mask, inherit);
    let needs_root_grant = !has_sid || !has_user;

    let is_dir = path.is_dir();
    let fingerprint = is_dir.then(|| rx_root_fingerprint(path)).flatten();
    let known = fingerprint.as_deref().filter(|_| !needs_root_grant);
    if known.is_some_and(|fp| is_rx_descendants_verified(path, fp)) {
        return Ok(());
    }
    // (manifest, capability SID, user SID) of the on-disk record.
    let record = manifest_path.filter(|_| is_dir && persist).and_then(|m| {
        let (sid_s, user_s) = psid_to_string(sid).zip(user_sid.to_sid_string().ok())?;
        Some((m, sid_s, user_s))
    });
    if let Some((m, s, u)) = record.as_ref() {
        if let Some(fp) = known.filter(|fp| is_rx_descendants_verified_on_disk(m, path, s, u, fp)) {
            mark_rx_descendants_verified(path, fp);
            return Ok(());
        }
        // An interrupted or failed grant below must not find an older record on the next start.
        record_rx_descendants_verified_on_disk(m, path, s, u, None);
    }
    if needs_root_grant {
        record_acl_grant(manifest_path, path)?;
        let rx_mask = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | SYNCHRONIZE;
        let mut entries = Vec::with_capacity(2);
        if !has_sid {
            entries.push(explicit_access(sid, rx_mask, GRANT_ACCESS, inherit));
        }
        if !has_user {
            entries.push(explicit_access(
                user_sid.as_psid(),
                rx_mask,
                GRANT_ACCESS,
                inherit,
            ));
        }
        merge_entries_on_path_unprotected(path, &entries)?;
    }
    if !is_dir {
        return Ok(());
    }
    let complete = ensure_descendants_grant_rx(path, sid, user_sid.as_psid());
    // Something was installed during the walk, or the root cannot be read: walk again next time.
    let Some(fp) = fingerprint.filter(|fp| rx_root_fingerprint(path).as_ref() == Some(fp)) else {
        return Ok(());
    };
    // An entry that cannot be granted must not cost every task a walk (BUG-52), so this process
    // does not try again, but the next start does.
    mark_rx_descendants_verified(path, &fp);
    if let Some((m, s, u)) = record.as_ref().filter(|_| complete) {
        record_rx_descendants_verified_on_disk(m, path, s, u, Some(&fp));
    }
    Ok(())
}

/// Grants `oxideswarm.toolchain` read+execute on the existing subdirectories and config files
/// of `cargo_home` (`bin`, `registry`, `git`, `vendor`, `config.toml`, `config`) while NEVER
/// placing an inheritable allow ACE on `cargo_home` itself and NEVER granting access to
/// `credentials` or `credentials.toml`.
///
/// Why: if `cargo_home` had an inheritable allow ACE and `credentials.toml` were later
/// replaced by atomic rename (`MoveFileExW`), the new file would inherit the allow ACE and
/// lose any per-file deny ACE. With `NO_INHERITANCE` on `cargo_home`, any file created or
/// renamed inside `cargo_home` inherits zero `oxideswarm.toolchain` permissions.
fn prepare_one_cargo_dir(
    cargo: &Path,
    toolchain_sid: PSID,
    manifest_path: Option<&Path>,
) -> io::Result<()> {
    if !cargo.exists() || is_reparse_point(cargo) {
        return Ok(());
    }
    grant_rx_non_inherited(cargo, toolchain_sid, manifest_path)?;
    for file in [
        "config.toml",
        "config",
        ".package-cache",
        ".package-cache-lock",
    ] {
        let p = cargo.join(file);
        if p.exists() && !is_reparse_point(&p) {
            grant_rx_non_inherited(&p, toolchain_sid, manifest_path)?;
        }
    }
    for subdir in ["bin", "git", "vendor", "registry"] {
        let p = cargo.join(subdir);
        if p.exists() && !is_reparse_point(&p) {
            grant_rx_recursive(&p, toolchain_sid, manifest_path)?;
        }
    }
    for cred in ["credentials", "credentials.toml"] {
        let p = cargo.join(cred);
        if p.exists() && !is_reparse_point(&p) {
            if dacl_already_grants_sid(&p, toolchain_sid, FILE_READ_ATTRIBUTES) {
                let _ = remove_sid_aces_from_path(&p, toolchain_sid);
            }
            if !dacl_already_denies_sid(&p, toolchain_sid, FILE_ALL_ACCESS) {
                record_acl_grant(manifest_path, &p)?;
                let deny =
                    explicit_access(toolchain_sid, FILE_ALL_ACCESS, DENY_ACCESS, NO_INHERITANCE);
                let _ = merge_entries_on_path(&p, &[deny]);
            }
        }
    }
    Ok(())
}

/// Validates that no `protected_files` entry (e.g. `--join-token-file`, `--admin-token-file`,
/// TLS key, or worker config file):
/// 1. Lies inside any directory that receives an `oxideswarm.toolchain` read+execute grant
///    (`rustup_home`, `cargo_home`, or MSVC/SDK) or inside a system directory (`C:\Windows`,
///    `C:\Program Files`, `C:\Program Files (x86)`) that AppContainers can read by default.
/// 2. Carries an on-disk DACL granting read access to `oxideswarm.toolchain`, `S-1-15-2-1`
///    (`ALL APPLICATION PACKAGES`), `S-1-15-3-1` (`InternetClient`), or `S-1-15-3-3`
///    (`PrivateNetworkClientServer`) (N5).
pub fn validate_protected_files_outside_toolchains(
    host: &HostDirs,
    protected_files: &[PathBuf],
) -> Result<(), String> {
    let mut forbidden_roots: Vec<(&str, PathBuf)> = Vec::new();
    if !host.rustup_home.as_os_str().is_empty() {
        forbidden_roots.push(("RUSTUP_HOME", host.rustup_home.clone()));
    }
    if !host.cargo_home.as_os_str().is_empty() {
        forbidden_roots.push(("CARGO_HOME", host.cargo_home.clone()));
    }
    for extra_dir in &host.extra_read_only_dirs {
        if !extra_dir.as_os_str().is_empty() {
            forbidden_roots.push(("isolation read dir", extra_dir.clone()));
        }
    }
    if let Some((_, _, grant_roots)) = discover_msvc_details() {
        for r in grant_roots {
            forbidden_roots.push(("MSVC/Windows SDK toolchain", r));
        }
    }
    for (label, env_var, fallback) in [
        ("Windows system", "SystemRoot", r"C:\Windows"),
        ("Program Files", "ProgramFiles", r"C:\Program Files"),
        (
            "Program Files (x86)",
            "ProgramFiles(x86)",
            r"C:\Program Files (x86)",
        ),
    ] {
        let root = std::env::var_os(env_var)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(fallback));
        forbidden_roots.push((label, root));
    }

    let check_sids: Vec<(&str, OwnedSid)> = [
        (
            "oxideswarm.toolchain",
            OwnedSid::oxideswarm_toolchain().ok(),
        ),
        (
            "S-1-15-2-1 (ALL APPLICATION PACKAGES)",
            OwnedSid::from_well_known(WinBuiltinAnyPackageSid).ok(),
        ),
        (
            "S-1-15-2-2 (ALL RESTRICTED APPLICATION PACKAGES)",
            OwnedSid::from_sid_string("S-1-15-2-2").ok(),
        ),
        (
            "S-1-15-3-1 (InternetClient)",
            OwnedSid::from_well_known(WinCapabilityInternetClientSid).ok(),
        ),
        (
            "S-1-15-3-3 (PrivateNetworkClientServer)",
            OwnedSid::from_well_known(WinCapabilityPrivateNetworkClientServerSid).ok(),
        ),
    ]
    .into_iter()
    .filter_map(|(name, sid_opt)| sid_opt.map(|s| (name, s)))
    .collect();

    for pf in protected_files {
        if pf.as_os_str().is_empty() {
            continue;
        }
        for (label, root) in &forbidden_roots {
            if path_starts_with_ci(pf, root) {
                return Err(format!(
                    "refusing to start isolated worker: protected file '{}' lies inside AppContainer-readable {} directory '{}'; move the secret/config file outside toolchain and system directories",
                    pf.display(),
                    label,
                    root.display()
                ));
            }
        }
        if pf.exists() {
            for (sid_label, sid) in &check_sids {
                if dacl_already_grants_sid(pf, sid.as_psid(), FILE_READ_DATA)
                    && !dacl_already_denies_sid(pf, sid.as_psid(), FILE_READ_DATA)
                {
                    return Err(format!(
                        "refusing to start isolated worker: protected file '{}' has a DACL granting read access to {sid_label}",
                        pf.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Validates that `sandbox_base` is a dedicated sandbox directory and NOT a drive root,
/// system directory, user home, toolchain directory, or ancestor thereof before its DACL is
/// replaced with a protected DACL (N4).
pub fn validate_sandbox_base_safe(sandbox_base: &Path, host: &HostDirs) -> Result<(), String> {
    let env_up = std::env::var_os("USERPROFILE").map(PathBuf::from);
    validate_root_ancestors_safe_with_env_home(
        sandbox_base,
        "sandbox_base",
        "--sandbox-base-dir",
        host,
        env_up.as_deref(),
    )?;

    let norm = normalize_win_path(sandbox_base);
    if norm.parent().is_none()
        || matches!(
            norm.components().next_back(),
            Some(Component::RootDir | Component::Prefix(_))
        )
    {
        return Err(format!(
            "refusing to use drive root '{}' as sandbox_base; point --sandbox-base-dir at a dedicated subdirectory",
            sandbox_base.display()
        ));
    }
    for (label, dir) in [
        ("USERPROFILE", &host.user_home),
        ("RUSTUP_HOME", &host.rustup_home),
        ("CARGO_HOME", &host.cargo_home),
    ] {
        if !dir.as_os_str().is_empty() && path_starts_with_ci(dir, sandbox_base) {
            return Err(format!(
                "refusing to rewrite the DACL of '{}' as sandbox_base because {} ('{}') is equal to or inside it; point --sandbox-base-dir at a dedicated OxideSwarm sandbox directory",
                sandbox_base.display(),
                label,
                dir.display()
            ));
        }
    }
    for extra_dir in &host.extra_read_only_dirs {
        if !extra_dir.as_os_str().is_empty()
            && (path_starts_with_ci(extra_dir, sandbox_base)
                || path_starts_with_ci(sandbox_base, extra_dir))
        {
            return Err(format!(
                "refusing '{}' as sandbox_base because it overlaps --isolation-read-dir '{}'",
                sandbox_base.display(),
                extra_dir.display()
            ));
        }
    }
    let temp_root = normalize_win_path(&std::env::temp_dir());
    if norm.as_os_str().eq_ignore_ascii_case(temp_root.as_os_str()) {
        return Err(format!(
            "refusing to rewrite the DACL of the shared system temp directory '{}' as sandbox_base; use a subdirectory such as '{}\\rusty_grid\\sandboxes'",
            sandbox_base.display(),
            sandbox_base.display()
        ));
    }
    for env_var in [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "PUBLIC",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Some(sys_dir) = std::env::var_os(env_var).map(PathBuf::from) {
            if !sys_dir.as_os_str().is_empty() && path_starts_with_ci(&sys_dir, sandbox_base) {
                return Err(format!(
                    "refusing to rewrite the DACL of '{}' as sandbox_base because system directory %{env_var}% ('{}') is equal to or inside it",
                    sandbox_base.display(),
                    sys_dir.display()
                ));
            }
        }
    }
    // Refuse to rewrite the DACL of a folder inside the user's home directory (such as
    // `C:\Users\me\Documents` or `C:\Users\me\Desktop`) unless it is inside OxideSwarm's own
    // `<user_home>\.oxideswarm\sandboxes` directory or a dedicated subdirectory under `%TEMP%`
    // (such as the default `%TEMP%\rusty_grid\sandboxes`).
    let is_allowed_under_home = |home: &Path| -> bool {
        let allowed_ox = home.join(".oxideswarm").join("sandboxes");
        let allowed_local_ox = home
            .join("AppData")
            .join("Local")
            .join("oxideswarm")
            .join("sandboxes");
        let allowed_home_temp = home.join("AppData").join("Local").join("Temp");
        let in_home_temp = path_starts_with_ci(sandbox_base, &allowed_home_temp)
            && !path_starts_with_ci(&allowed_home_temp, sandbox_base);
        let temp_is_inside_home = !temp_root.as_os_str().is_empty()
            && path_starts_with_ci(&temp_root, home)
            && !path_starts_with_ci(home, &temp_root);
        let in_env_temp = temp_is_inside_home
            && path_starts_with_ci(sandbox_base, &temp_root)
            && !path_starts_with_ci(&temp_root, sandbox_base);
        path_starts_with_ci(sandbox_base, &allowed_ox)
            || path_starts_with_ci(sandbox_base, &allowed_local_ox)
            || in_home_temp
            || in_env_temp
    };
    if !host.user_home.as_os_str().is_empty()
        && path_starts_with_ci(sandbox_base, &host.user_home)
        && !is_allowed_under_home(&host.user_home)
    {
        let allowed_ox = host.user_home.join(".oxideswarm").join("sandboxes");
        return Err(format!(
            "refusing to rewrite the DACL of user folder '{}' as sandbox_base; point --sandbox-base-dir at a dedicated OxideSwarm subdirectory such as '{}'",
            sandbox_base.display(),
            allowed_ox.display()
        ));
    }
    if let Some(env_up) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        if !env_up.as_os_str().is_empty()
            && path_starts_with_ci(sandbox_base, &env_up)
            && !is_allowed_under_home(&env_up)
        {
            let allowed_ox = env_up.join(".oxideswarm").join("sandboxes");
            return Err(format!(
                "refusing to rewrite the DACL of user folder '{}' as sandbox_base; point --sandbox-base-dir at a dedicated OxideSwarm subdirectory such as '{}'",
                sandbox_base.display(),
                allowed_ox.display()
            ));
        }
    }
    // If `sandbox_base` already exists on disk, refuse to rewrite its DACL if it cannot be read,
    // if any entry is a symlink/junction (reparse point), or if it contains any entry not created
    // by OxideSwarm (`cache`, `.locks`, `other_task`, `.isolation-probe-*`, `.isolation-outside-*`,
    // `.write_probe_*`, or a UUID task sandbox directory).
    let entries = match std::fs::read_dir(sandbox_base) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because it could not be read: {e}",
                sandbox_base.display()
            ));
        }
    };
    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "refusing to rewrite the DACL of existing folder '{}' because an entry could not be read: {e}",
                    sandbox_base.display()
                ));
            }
        };
        let name = entry.file_name();
        let s = name.to_string_lossy();
        let entry_path = entry.path();
        match std::fs::symlink_metadata(&entry_path) {
            Ok(meta) => {
                if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
                    return Err(format!(
                        "refusing to rewrite the DACL of existing folder '{}' because entry '{}' is a symlink or reparse point",
                        sandbox_base.display(),
                        s
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "refusing to rewrite the DACL of existing folder '{}' because metadata for '{}' could not be read: {e}",
                    sandbox_base.display(),
                    s
                ));
            }
        }
        let is_oxideswarm_entry = s == ".locks"
            || s == "cache"
            || s == "other_task"
            || s.starts_with(".isolation-probe-")
            || s.starts_with(".isolation-outside-")
            || s.starts_with(".write_probe_")
            || uuid::Uuid::try_parse(&s).is_ok();
        if !is_oxideswarm_entry {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' containing non-sandbox entry '{}'; point --sandbox-base-dir at a dedicated OxideSwarm subdirectory",
                sandbox_base.display(),
                s
            ));
        }
    }
    Ok(())
}

/// Checks every folder along `chain` from `home` down to the end of `chain` for NTFS reparse
/// points (symlinks or junctions), without calling `canonicalize` below `home`. Returns `Ok(true)`
/// if `chain` reaches or traverses `home` cleanly.
fn check_chain_from_home(
    chain: &Path,
    root_display: &Path,
    label: &str,
    flag_hint: &str,
    home_lex: &Path,
    home_norm: &Path,
) -> Result<bool, String> {
    let mut cur = PathBuf::new();
    let mut in_home = false;
    let mut matched_home = false;
    let mut depth_below_home: usize = 0;

    for comp in chain.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {
                cur.push(comp.as_os_str());
                // Match home only on Normal components so a bare drive prefix (`C:`) never
                // expands via the worker's current working directory on that drive.
                continue;
            }
            Component::ParentDir => {
                if in_home {
                    if depth_below_home == 0 {
                        in_home = false;
                        cur.pop();
                    } else {
                        depth_below_home -= 1;
                        cur.pop();
                    }
                } else {
                    cur.push(comp.as_os_str());
                }
                continue;
            }
            Component::Normal(c) => {
                cur.push(c);
                if in_home {
                    depth_below_home += 1;
                }
            }
        }

        if !in_home
            && (components_ci_eq(&cur, home_lex)
                || (!is_reparse_point(&cur)
                    && components_ci_eq(&normalize_win_path(&cur), home_norm)))
        {
            in_home = true;
            matched_home = true;
            depth_below_home = 0;
        }

        if in_home && is_reparse_point(&cur) {
            return Err(format!(
                "refusing '{}' as {label} because '{}' is a symlink or junction (reparse point); if your user home or AppData\\Local is redirected via a junction, pass {flag_hint} pointing directly at the junction's target directory",
                root_display.display(),
                cur.display()
            ));
        }
    }

    Ok(matched_home)
}

fn check_any_reparse_in_chain(
    chain: &Path,
    root_display: &Path,
    label: &str,
    flag_hint: &str,
) -> Result<(), String> {
    let mut cur = PathBuf::new();
    for comp in chain.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {
                cur.push(comp.as_os_str());
            }
            Component::ParentDir => {
                if matches!(cur.components().next_back(), Some(Component::Normal(_))) {
                    cur.pop();
                }
            }
            Component::Normal(c) => {
                cur.push(c);
                if is_reparse_point(&cur) {
                    return Err(format!(
                        "refusing '{}' as {label} because '{}' is a symlink or junction (reparse point); if your user home or AppData\\Local is redirected via a junction, pass {flag_hint} pointing directly at the junction's target directory",
                        root_display.display(),
                        cur.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Refuses `root` when any directory from `home` down to `root` (or any ancestor along
/// the raw, lexical, or canonical path when `root` is under or resolves into `home`) is a
/// symlink or junction (`FILE_ATTRIBUTE_REPARSE_POINT`), before `normalize_win_path` /
/// `path_starts_with_ci` canonicalises past it or `SetNamedSecurityInfoW` rewrites the
/// target's DACL. Roots outside `home` that do not resolve into `home` have no ancestor check
/// (only `root` itself is checked).
fn check_no_reparse_from_home(
    root: &Path,
    label: &str,
    flag_hint: &str,
    raw_abs: &Path,
    lex_abs: &Path,
    home: &Path,
) -> Result<(), String> {
    if home.as_os_str().is_empty() {
        return Ok(());
    }
    let home_lex = lexically_resolve_dots(&abs_win_no_canon(home));
    let home_norm = normalize_win_path(home);
    let raw_matched =
        check_chain_from_home(raw_abs, root, label, flag_hint, &home_lex, &home_norm)?;
    let lex_matched =
        check_chain_from_home(lex_abs, root, label, flag_hint, &home_lex, &home_norm)?;
    if raw_matched || lex_matched || path_starts_with_ci(root, home) {
        check_any_reparse_in_chain(raw_abs, root, label, flag_hint)?;
        check_any_reparse_in_chain(lex_abs, root, label, flag_hint)?;
        check_any_reparse_in_chain(&normalize_win_path(root), root, label, flag_hint)?;
    }
    Ok(())
}

fn validate_root_ancestors_safe_with_env_home(
    root: &Path,
    label: &str,
    flag_hint: &str,
    host: &HostDirs,
    env_userprofile: Option<&Path>,
) -> Result<(), String> {
    let raw_abs = abs_win_no_canon(root);
    let lex_abs = lexically_resolve_dots(&raw_abs);
    if is_reparse_point(root) || is_reparse_point(&raw_abs) || is_reparse_point(&lex_abs) {
        return Err(format!(
            "refusing '{}' as {label} because it is a symlink or junction (reparse point); pass {flag_hint} pointing directly at the target directory",
            root.display()
        ));
    }
    check_no_reparse_from_home(root, label, flag_hint, &raw_abs, &lex_abs, &host.user_home)?;
    if let Some(env_up) = env_userprofile {
        check_no_reparse_from_home(root, label, flag_hint, &raw_abs, &lex_abs, env_up)?;
    }
    Ok(())
}

fn read_windows_file_info(file: &std::fs::File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: `BY_HANDLE_FILE_INFORMATION` contains only plain integer and `FILETIME` fields.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` keeps `handle` valid for the duration of this call, and `&mut info` is a
    // valid writable `BY_HANDLE_FILE_INFORMATION`.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

pub(in crate::isolation) fn validate_single_link_file_info(
    ws_root: &Path,
    entry_name: &str,
    info: io::Result<BY_HANDLE_FILE_INFORMATION>,
) -> Result<(), String> {
    let info = match info {
        Ok(info) => info,
        Err(e) => {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because file link information (GetFileInformationByHandle) for '{}' could not be read: {e}",
                ws_root.display(),
                entry_name
            ));
        }
    };
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' is a symlink or reparse point",
            ws_root.display(),
            entry_name
        ));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' is not a regular file",
            ws_root.display(),
            entry_name
        ));
    }
    if info.nNumberOfLinks == 0 {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' reported nNumberOfLinks == 0 (cannot confirm a single hard link, nlink == 1)",
            ws_root.display(),
            entry_name
        ));
    }
    if info.nNumberOfLinks != 1 {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' has {} hard links (must be a single-link regular file, nlink == 1)",
            ws_root.display(),
            entry_name,
            info.nNumberOfLinks
        ));
    }
    Ok(())
}

/// Validates that `entry_path` is a real non-reparse directory, returning `Ok(false)` if the
/// entry vanished concurrently (for example during another slot's workspace eviction/wipe) and
/// `Ok(true)` if it exists and is valid.
fn check_real_directory_allow_missing(
    ws_root: &Path,
    entry_name: &str,
    entry_path: &Path,
) -> Result<bool, String> {
    let meta = match std::fs::symlink_metadata(entry_path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because metadata for '{}' could not be read: {e}",
                ws_root.display(),
                entry_name
            ));
        }
    };
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' is a symlink or reparse point",
            ws_root.display(),
            entry_name
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' is not a directory",
            ws_root.display(),
            entry_name
        ));
    }
    Ok(true)
}

/// Validates that `entry_path`, if still present, is a regular non-reparse file with
/// `nNumberOfLinks == 1` (reading `nNumberOfLinks` directly from `GetFileInformationByHandle`),
/// returning `Ok(())` when the entry vanished concurrently (e.g. eviction/wipe).
fn check_single_link_regular_file_allow_missing(
    ws_root: &Path,
    entry_name: &str,
    entry_path: &Path,
) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(entry_path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because metadata for '{}' could not be read: {e}",
                ws_root.display(),
                entry_name
            ));
        }
    };
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' is a symlink or reparse point",
            ws_root.display(),
            entry_name
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' because '{}' is not a regular file",
            ws_root.display(),
            entry_name
        ));
    }
    let file = match rusty_grid_core::blob::open_regular_file_nofollow(entry_path) {
        Ok((file, _)) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            let msg = e.to_string();
            if msg.contains("symbolic links") {
                return Err(format!(
                    "refusing to rewrite the DACL of existing folder '{}' because '{}' is a symlink or reparse point",
                    ws_root.display(),
                    entry_name
                ));
            }
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because '{}' is not a regular file",
                ws_root.display(),
                entry_name
            ));
        }
        Err(e) => {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because '{}' could not be opened without following reparse points: {e}",
                ws_root.display(),
                entry_name
            ));
        }
    };
    validate_single_link_file_info(ws_root, entry_name, read_windows_file_info(&file))
}

/// Validates one named workspace directory (`<ws_root>\<ws_name>`) and its direct entries
/// (`tree`, `tmp` as real non-reparse directories; `state.json`, `lock`, and transient
/// `state.json.tmp` as single-link non-reparse regular files). Entries removed concurrently by
/// another slot's workspace eviction (`NotFound`) are skipped safely.
pub(in crate::isolation) fn validate_workspace_dir_entries_safe(
    ws_root: &Path,
    ws_name: &str,
    ws_dir: &Path,
) -> Result<(), String> {
    if !check_real_directory_allow_missing(ws_root, ws_name, ws_dir)? {
        return Ok(());
    }
    let sub_entries = match std::fs::read_dir(ws_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because subdirectory '{}' could not be read: {e}",
                ws_root.display(),
                ws_name
            ));
        }
    };
    for sub_res in sub_entries {
        let sub = match sub_res {
            Ok(sub) => sub,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "refusing to rewrite the DACL of existing folder '{}' because an entry in '{}' could not be read: {e}",
                    ws_root.display(),
                    ws_name
                ));
            }
        };
        let sub_name = sub.file_name();
        let sub_s = sub_name.to_string_lossy();
        let sub_path = sub.path();
        let rel = format!("{ws_name}/{sub_s}");
        match sub_s.as_ref() {
            "tree" | "tmp" => {
                let _ = check_real_directory_allow_missing(ws_root, &rel, &sub_path)?;
            }
            "state.json" | "lock" | "state.json.tmp" => {
                check_single_link_regular_file_allow_missing(ws_root, &rel, &sub_path)?;
            }
            _ => {
                return Err(format!(
                    "refusing to rewrite the DACL of existing folder '{}' because subdirectory '{}' contains non-workspace entry '{}'",
                    ws_root.display(),
                    ws_name,
                    sub_s
                ));
            }
        }
    }
    Ok(())
}

/// Validates every top-level entry of `ws_root` that a DACL rewrite can reach, failing closed on
/// unexpected files, symlinks/junctions, hard-linked metadata or lock files, or unreadable
/// directories (`Ok(())` when `ws_root` does not exist yet or an entry disappears mid-walk due
/// to eviction).
pub(in crate::isolation) fn validate_workspace_root_entries_safe(
    ws_root: &Path,
) -> Result<(), String> {
    let entries = match std::fs::read_dir(ws_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "refusing to rewrite the DACL of existing folder '{}' because it could not be read: {e}",
                ws_root.display()
            ));
        }
    };
    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "refusing to rewrite the DACL of existing folder '{}' because an entry could not be read: {e}",
                    ws_root.display()
                ));
            }
        };
        let name = entry.file_name();
        let s = name.to_string_lossy();
        let entry_path = entry.path();
        if s == ".oxideswarm-usb-workspaces" || s == "store.lock" {
            check_single_link_regular_file_allow_missing(ws_root, &s, &entry_path)?;
            continue;
        }
        if s == ".locks" {
            if !check_real_directory_allow_missing(ws_root, &s, &entry_path)? {
                continue;
            }
            let lock_entries = match std::fs::read_dir(&entry_path) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(format!(
                        "refusing to rewrite the DACL of existing folder '{}' because subdirectory '{}' could not be read: {e}",
                        ws_root.display(),
                        s
                    ));
                }
            };
            for sub_res in lock_entries {
                let sub = match sub_res {
                    Ok(sub) => sub,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(format!(
                            "refusing to rewrite the DACL of existing folder '{}' because an entry in '{}' could not be read: {e}",
                            ws_root.display(),
                            s
                        ));
                    }
                };
                let sub_name = sub.file_name();
                let sub_s = sub_name.to_string_lossy();
                check_single_link_regular_file_allow_missing(
                    ws_root,
                    &format!(".locks/{sub_s}"),
                    &sub.path(),
                )?;
            }
            continue;
        }
        if rusty_grid_core::task::validate_workspace_name(&s).is_ok() {
            validate_workspace_dir_entries_safe(ws_root, &s, &entry_path)?;
            continue;
        }
        return Err(format!(
            "refusing to rewrite the DACL of existing folder '{}' containing non-workspace entry '{}'; point --workspace-root at a dedicated OxideSwarm workspace subdirectory",
            ws_root.display(),
            s
        ));
    }
    Ok(())
}

/// Refuses `ws_root` if it is a reparse point or has a reparse point in any ancestor when it is
/// under or resolves into `host.user_home` or `%USERPROFILE%`.
pub(super) fn validate_workspace_root_ancestors_safe(
    ws_root: &Path,
    host: &HostDirs,
) -> Result<(), String> {
    let env_up = std::env::var_os("USERPROFILE").map(PathBuf::from);
    validate_workspace_root_ancestors_safe_with_env_home(ws_root, host, env_up.as_deref())
}

pub(super) fn validate_workspace_root_ancestors_safe_with_env_home(
    ws_root: &Path,
    host: &HostDirs,
    env_userprofile: Option<&Path>,
) -> Result<(), String> {
    validate_root_ancestors_safe_with_env_home(
        ws_root,
        "workspace_root",
        "--workspace-root",
        host,
        env_userprofile,
    )
}

/// Validates that `ws_root` is a dedicated OxideSwarm workspace root directory and not a
/// drive root, home directory, toolchain directory, shared system `%TEMP%` root, or arbitrary
/// user directory.
pub fn validate_workspace_root_safe(ws_root: &Path, host: &HostDirs) -> Result<(), String> {
    let env_up = std::env::var_os("USERPROFILE").map(PathBuf::from);
    validate_workspace_root_safe_with_env_home(ws_root, host, env_up.as_deref())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::isolation) fn validate_workspace_root_safe_with_env_home(
    ws_root: &Path,
    host: &HostDirs,
    env_userprofile: Option<&Path>,
) -> Result<(), String> {
    validate_workspace_root_ancestors_safe_with_env_home(ws_root, host, env_userprofile)?;

    let norm = normalize_win_path(ws_root);
    if norm.parent().is_none()
        || matches!(
            norm.components().next_back(),
            Some(Component::RootDir | Component::Prefix(_))
        )
    {
        return Err(format!(
            "refusing to use drive root '{}' as workspace_root; point --workspace-root at a dedicated subdirectory",
            ws_root.display()
        ));
    }
    for (label, dir) in [
        ("USERPROFILE", &host.user_home),
        ("RUSTUP_HOME", &host.rustup_home),
        ("CARGO_HOME", &host.cargo_home),
    ] {
        if !dir.as_os_str().is_empty() && path_starts_with_ci(dir, ws_root) {
            return Err(format!(
                "refusing to rewrite the DACL of '{}' as workspace_root because {} ('{}') is equal to or inside it; point --workspace-root at a dedicated OxideSwarm workspace directory",
                ws_root.display(),
                label,
                dir.display()
            ));
        }
    }
    for extra_dir in &host.extra_read_only_dirs {
        if !extra_dir.as_os_str().is_empty()
            && (path_starts_with_ci(extra_dir, ws_root) || path_starts_with_ci(ws_root, extra_dir))
        {
            return Err(format!(
                "refusing '{}' as workspace_root because it overlaps --isolation-read-dir '{}'",
                ws_root.display(),
                extra_dir.display()
            ));
        }
    }
    let temp_root = normalize_win_path(&std::env::temp_dir());
    if norm.as_os_str().eq_ignore_ascii_case(temp_root.as_os_str()) {
        return Err(format!(
            "refusing to rewrite the DACL of the shared system temp directory '{}' as workspace_root; use a subdirectory",
            ws_root.display()
        ));
    }
    for env_var in [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "PUBLIC",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Some(sys_dir) = std::env::var_os(env_var).map(PathBuf::from) {
            if !sys_dir.as_os_str().is_empty() && path_starts_with_ci(&sys_dir, ws_root) {
                return Err(format!(
                    "refusing to rewrite the DACL of '{}' as workspace_root because system directory %{env_var}% ('{}') is equal to or inside it",
                    ws_root.display(),
                    sys_dir.display()
                ));
            }
        }
    }
    let is_allowed_under_home = |home: &Path| -> bool {
        let allowed1 = home.join(".oxideswarm").join("workspaces");
        let allowed2 = home.join(".cache").join("oxideswarm").join("workspaces");
        let allowed3 = home
            .join("AppData")
            .join("Local")
            .join("oxideswarm")
            .join("workspaces");
        let allowed_usb = home
            .join("AppData")
            .join("Local")
            .join("OxideSwarm-USB")
            .join("workspaces");
        let allowed_usb_legacy = home
            .join("AppData")
            .join("Local")
            .join("OxideSwarm")
            .join("usb-kit")
            .join("workspaces");
        let allowed_home_temp = home.join("AppData").join("Local").join("Temp");
        let in_home_temp = path_starts_with_ci(ws_root, &allowed_home_temp)
            && !path_starts_with_ci(&allowed_home_temp, ws_root);
        let temp_is_inside_home = !temp_root.as_os_str().is_empty()
            && path_starts_with_ci(&temp_root, home)
            && !path_starts_with_ci(home, &temp_root);
        let in_env_temp = temp_is_inside_home
            && path_starts_with_ci(ws_root, &temp_root)
            && !path_starts_with_ci(&temp_root, ws_root);
        path_starts_with_ci(ws_root, &allowed1)
            || path_starts_with_ci(ws_root, &allowed2)
            || path_starts_with_ci(ws_root, &allowed3)
            || path_starts_with_ci(ws_root, &allowed_usb)
            || path_starts_with_ci(ws_root, &allowed_usb_legacy)
            || in_home_temp
            || in_env_temp
    };
    if !host.user_home.as_os_str().is_empty()
        && path_starts_with_ci(ws_root, &host.user_home)
        && !is_allowed_under_home(&host.user_home)
    {
        return Err(format!(
            "refusing to rewrite the DACL of user folder '{}' as workspace_root; point --workspace-root at a dedicated OxideSwarm workspace subdirectory",
            ws_root.display()
        ));
    }
    if let Some(env_up) = env_userprofile {
        if !env_up.as_os_str().is_empty()
            && path_starts_with_ci(ws_root, env_up)
            && !is_allowed_under_home(env_up)
        {
            return Err(format!(
                "refusing to rewrite the DACL of user folder '{}' as workspace_root; point --workspace-root at a dedicated OxideSwarm workspace subdirectory",
                ws_root.display()
            ));
        }
    }
    validate_workspace_root_entries_safe(ws_root)
}

/// Protects `sandbox_base` so tasks holding `oxideswarm.toolchain` can traverse `sandbox_base`
/// (`FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE`, `NO_INHERITANCE`) without being able
/// to list `sandbox_base` (`FILE_LIST_DIRECTORY` omitted) or read sibling sandboxes.
/// Records the original DACL SDDL of `sandbox_base` in `manifest_path` before modifying it so
/// `revoke_oxideswarm_toolchain_acls` and `windows/revoke-isolation-acls.ps1` restore the
/// exact original DACL and inheritance state (N4).
pub(super) fn protect_sandbox_base(
    sandbox_base: &Path,
    toolchain_sid: PSID,
    manifest_path: Option<&Path>,
) -> io::Result<()> {
    let Some((handle, _)) = open_verified_dacl_handle(
        sandbox_base,
        ExpectedHandleKind::Directory {
            allow_missing: true,
        },
    )?
    else {
        return Ok(());
    };
    let traverse_mask = FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    if handle_dacl_grants_sid(handle.0, toolchain_sid, traverse_mask)
        && !handle_dacl_grants_sid(handle.0, toolchain_sid, FILE_LIST_DIRECTORY)
    {
        return Ok(());
    }
    if let Ok(orig_sddl) = get_handle_dacl_sddl(handle.0) {
        record_sddl_restore(manifest_path, sandbox_base, &orig_sddl)?;
    }
    record_acl_grant(manifest_path, sandbox_base)?;
    let user_sid = OwnedSid::current_user()?;
    let system_sid = OwnedSid::from_well_known(WinLocalSystemSid)?;
    let admins_sid = OwnedSid::from_well_known(WinBuiltinAdministratorsSid)?;
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let base_entries = [
        explicit_access(user_sid.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, inherit),
        explicit_access(system_sid.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, inherit),
        explicit_access(admins_sid.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, inherit),
        explicit_access(toolchain_sid, traverse_mask, SET_ACCESS, NO_INHERITANCE),
    ];
    set_protected_dacl_on_handle(handle.0, &base_entries)
}

/// Prepares the worker's own toolchain directories (`host.rustup_home` and `host.cargo_home`)
/// for the `oxideswarm.toolchain` capability SID, and configures `sandbox_base` with
/// non-inherited traverse-only access.
///
/// Security invariants enforced here:
/// - Grants `oxideswarm.toolchain` (`S-1-15-3-...`), NEVER `S-1-15-2-1` (`ALL APPLICATION PACKAGES`).
/// - Never modifies `<user_home>` (`C:\Users\<user>`) or any secret directory under it.
/// - Never reads task env (`CARGO_HOME`, `RUSTUP_HOME`) or task `Cargo.lock`.
/// - Refuses if any `protected_files` path lies inside a granted toolchain root or is readable
///   by AppContainer SIDs.
/// - Sets a single inheritable ACE on each root (`<rustup_home>/toolchains`,
///   `<cargo_home>/{bin,git,vendor,registry}`) without walking descendants (N6).
/// - Checks the actual on-disk root DACL (`dacl_already_grants_sid`) in $O(1)$ before writing
///   any ACE, with no stale in-memory cache.
/// - Logs every modified path (plus `SDDL|<sandbox_base>|<orig_sddl>`) to
///   `acl_grant_manifest_path(host)` before modifying its DACL.
pub fn prepare_worker_toolchains(
    host: &HostDirs,
    protected_files: &[PathBuf],
    sandbox_base: Option<&Path>,
) -> Result<(), String> {
    ensure_process_token_default_dacl_grants_current_user();
    crate::isolation::validate_extra_read_only_dirs(
        &host.extra_read_only_dirs,
        host,
        sandbox_base,
        None,
        protected_files,
    )?;
    validate_protected_files_outside_toolchains(host, protected_files)?;
    if let Some(base) = sandbox_base {
        validate_sandbox_base_safe(base, host)?;
    }

    let _guard = PREPARE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let toolchain_sid = OwnedSid::oxideswarm_toolchain()
        .map_err(|e| format!("DeriveCapabilitySidsFromName(oxideswarm.toolchain) failed: {e}"))?;

    let manifest = acl_grant_manifest_path(host);
    let manifest_opt = if host.user_home.as_os_str().is_empty()
        && std::env::var_os("RUSTY_GRID_ACL_GRANT_LOG")
            .filter(|v| !v.is_empty())
            .is_none()
        && std::env::var_os("OXIDESWARM_HOME")
            .filter(|v| !v.is_empty())
            .is_none()
    {
        None
    } else {
        Some(manifest.as_path())
    };

    if let Some(base) = sandbox_base {
        if base.exists() {
            protect_sandbox_base(base, toolchain_sid.as_psid(), manifest_opt).map_err(|e| {
                format!(
                    "failed to configure sandbox_base DACL on {}: {e}",
                    base.display()
                )
            })?;
        }
    }

    // Never touch `host.user_home` itself. Windows `SeChangeNotifyPrivilege` (Bypass Traverse
    // Checking, held by AppContainers) allows opening `<user_home>\.rustup` or
    // `<user_home>\.cargo` directly by full path without any ACE on `<user_home>`.
    // If a secret file under `<user_home>\.oxideswarm` or `<OXIDESWARM_HOME>` was atomically
    // replaced via same-volume `MoveFileExW` (`std::fs::rename`) from a staging location that
    // carried an `oxideswarm.toolchain` allow ACE, strip that allow ACE so the secret stays
    // unreadable.
    if let Some(ox_home) = std::env::var_os("OXIDESWARM_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        for rel in [
            "cluster.secret",
            "node.key",
            "p2p_secret.key",
            "master_noise.key",
        ] {
            let sec = ox_home.join(rel);
            if sec.exists()
                && !is_reparse_point(&sec)
                && dacl_already_grants_sid(&sec, toolchain_sid.as_psid(), FILE_READ_ATTRIBUTES)
            {
                let _ = remove_sid_aces_from_path(&sec, toolchain_sid.as_psid());
            }
        }
    }
    if !host.user_home.as_os_str().is_empty() {
        for rel in [
            ".oxideswarm/cluster.secret",
            ".oxideswarm/node.key",
            ".oxideswarm/p2p_secret.key",
            ".oxideswarm/master_noise.key",
        ] {
            let sec = host.user_home.join(rel);
            if sec.exists()
                && !is_reparse_point(&sec)
                && dacl_already_grants_sid(&sec, toolchain_sid.as_psid(), FILE_READ_ATTRIBUTES)
            {
                let _ = remove_sid_aces_from_path(&sec, toolchain_sid.as_psid());
            }
        }
    }
    if !host.rustup_home.as_os_str().is_empty()
        && host.rustup_home.exists()
        && (host.user_home.as_os_str().is_empty()
            || !path_starts_with_ci(&host.user_home, &host.rustup_home))
    {
        let rustup = &host.rustup_home;
        grant_rx_non_inherited(rustup, toolchain_sid.as_psid(), manifest_opt)
            .map_err(|e| format!("failed to prepare RUSTUP_HOME {}: {e}", rustup.display()))?;
        let settings = rustup.join("settings.toml");
        if settings.exists() {
            let _ = grant_rx_non_inherited(&settings, toolchain_sid.as_psid(), manifest_opt);
        }
        // Grant a single inheritable `(OI)(CI)(RX)` ACE on `<rustup_home>/toolchains` itself
        // so both existing toolchains and any toolchain installed later by `rustup update`
        // inherit read+execute automatically without walking (N6).
        let tc_root = rustup.join("toolchains");
        if tc_root.exists() {
            grant_rx_recursive(&tc_root, toolchain_sid.as_psid(), manifest_opt).map_err(|e| {
                format!(
                    "failed to prepare RUSTUP_HOME toolchains {}: {e}",
                    tc_root.display()
                )
            })?;
        }
    }

    if !host.cargo_home.as_os_str().is_empty()
        && host.cargo_home.exists()
        && (host.user_home.as_os_str().is_empty()
            || !path_starts_with_ci(&host.user_home, &host.cargo_home))
    {
        prepare_one_cargo_dir(&host.cargo_home, toolchain_sid.as_psid(), manifest_opt).map_err(
            |e| {
                format!(
                    "failed to prepare CARGO_HOME {}: {e}",
                    host.cargo_home.display()
                )
            },
        )?;
    }

    for dir in &host.extra_read_only_dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if !dir.exists() || is_reparse_point(dir) {
            return Err(format!(
                "refusing to grant AppContainer ACL on missing or reparse-point --isolation-read-dir {}",
                dir.display()
            ));
        }
        let norm_dir = normalize_win_path(dir);
        if !host.user_home.as_os_str().is_empty() && path_starts_with_ci(&host.user_home, &norm_dir)
        {
            return Err(format!(
                "refusing to grant AppContainer ACL on '{}' because USERPROFILE '{}' is equal to or inside it",
                norm_dir.display(),
                host.user_home.display()
            ));
        }
        // Any tool may move files in here at any depth, which `rx_root_fingerprint` cannot see, so
        // every start walks these directories (BUG-174).
        grant_rx_recursive_with(&norm_dir, toolchain_sid.as_psid(), manifest_opt, false).map_err(
            |e| {
                format!(
                    "failed to prepare --isolation-read-dir {}: {e}",
                    dir.display()
                )
            },
        )?;
    }

    Ok(())
}

/// Removes all explicit ACEs (both allow and deny) for `oxideswarm.toolchain` from `path`
/// and any descendants that still carry an explicit `oxideswarm.toolchain` ACE, skipping
/// reparse points (N4, N6).
pub fn revoke_toolchain_sid_on_tree(path: &Path, toolchain_sid: PSID) -> io::Result<()> {
    invalidate_rx_descendants_verified(path);
    if !path.exists() || is_reparse_point(path) {
        return Ok(());
    }
    remove_sid_aces_from_path(path, toolchain_sid)?;
    if path.is_dir() {
        let mut stack = vec![path.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                if is_reparse_point(&p) {
                    continue;
                }
                if dacl_already_grants_sid(&p, toolchain_sid, FILE_READ_ATTRIBUTES)
                    || dacl_already_denies_sid(&p, toolchain_sid, FILE_READ_ATTRIBUTES)
                {
                    let _ = remove_sid_aces_from_path(&p, toolchain_sid);
                }
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    stack.push(p);
                }
            }
        }
    }
    Ok(())
}

/// Reads the ACL grant manifest at `manifest_path` under a shared OS file lock
/// (`File::lock_shared`), matching the exclusive `File::lock()` held by `record_acl_grant` and
/// `record_sddl_restore` (`BUG-47`). On Windows, `File::lock()` enforces mandatory byte-range
/// locking, so an unlocked `std::fs::read_to_string` fails immediately with
/// `ERROR_LOCK_VIOLATION` (code 33) whenever a concurrent worker appends to the manifest (`BUG-57`).
/// Returns `Ok(None)` if `manifest_path` does not exist.
fn read_manifest_shared_locked(manifest_path: &Path) -> io::Result<Option<String>> {
    use std::io::Read;
    let mut file = match rusty_grid_core::blob::open_regular_file_nofollow(manifest_path) {
        Ok((f, _)) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    file.lock_shared()?;
    let mut content = String::new();
    let read_res = file.read_to_string(&mut content);
    let _ = file.unlock();
    read_res?;
    Ok(Some(content))
}

/// Reads the ACL grant manifest at `manifest_path`, revokes `oxideswarm.toolchain` allow and
/// deny ACEs from every recorded path, and restores any `SDDL|<path>|<orig_sddl>` entries
/// (such as `sandbox_base`). Returns the list of paths processed.
pub fn revoke_oxideswarm_toolchain_acls(manifest_path: &Path) -> io::Result<Vec<PathBuf>> {
    invalidate_rx_descendants_verified_on_disk(manifest_path);
    let Some(content) = read_manifest_shared_locked(manifest_path)? else {
        return Ok(Vec::new());
    };
    let toolchain_sid = OwnedSid::oxideswarm_toolchain()?;
    let mut revoked = Vec::new();
    let mut sddl_restores: Vec<(PathBuf, String)> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("SDDL|") {
            if let Some((path_str, sddl_str)) = rest.split_once('|') {
                if !path_str.is_empty() && !sddl_str.is_empty() {
                    sddl_restores.push((PathBuf::from(path_str), sddl_str.to_string()));
                }
            }
            continue;
        }
        let p = PathBuf::from(trimmed);
        if p.exists() {
            revoke_toolchain_sid_on_tree(&p, toolchain_sid.as_psid())?;
            revoked.push(p);
        }
    }
    for (p, orig_sddl) in sddl_restores {
        invalidate_rx_descendants_verified(&p);
        if p.exists() {
            restore_path_dacl_sddl(&p, &orig_sddl)?;
            if !revoked.contains(&p) {
                revoked.push(p);
            }
        }
    }
    Ok(revoked)
}

#[cfg(test)]
mod bug174_r30_tests {
    use super::*;

    /// BUG-174 / R30 regression: across simulated worker restarts (process-local
    /// `VERIFIED_RX_DESCENDANTS` cleared), `grant_rx_recursive` must skip the recursive descendant
    /// walk in O(1) when both the on-disk root `(OI)(CI)(RX)` ACEs and `<manifest>.verified` are
    /// intact, yet still re-walk immediately if the root ACE is externally stripped or after
    /// `revoke_oxideswarm_toolchain_acls` clears `<manifest>.verified`.
    #[test]
    fn test_bug174_verified_cache_skips_walk_across_restart_and_rewalks_on_revoke() {
        let _serial = bug52_tests::BUG52_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("rustup_toolchains");
        let sub = root.join("stable").join("lib");
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        let leaf = sub.join("libstd.rlib");
        std::fs::write(&leaf, b"rlib").expect("write leaf");

        // Protected owner-only DACL on `sub` ensures initial walk genuinely repairs descendants.
        let user_sid = OwnedSid::current_user().expect("user_sid");
        let owner_only = [explicit_access(
            user_sid.as_psid(),
            FILE_ALL_ACCESS,
            SET_ACCESS,
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        )];
        super::super::acl::set_protected_dacl_on_path(&sub, &owner_only).expect("protect sub");

        let manifest = tmp.path().join("windows_acl_grants.txt");
        let cache = verified_cache_path(&manifest);
        let tc_sid = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;

        let _lock = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // 1. First worker startup walks once, repairs protected child, and writes `.verified`.
        let before1 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&manifest)).expect("first startup");
        assert_eq!(DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - before1, 1);
        assert!(dacl_already_grants_sid(&leaf, tc_sid.as_psid(), check_mask));
        assert!(
            cache.is_file(),
            "expected sibling verified cache at {}",
            cache.display()
        );

        // 2. Simulate a brand-new worker process: clear in-memory `VERIFIED_RX_DESCENDANTS`.
        invalidate_rx_descendants_verified(&root);
        assert!(!verified_as_is(&root));

        let before2 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&manifest))
            .expect("second startup (fresh process)");
        assert_eq!(
            DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - before2,
            0,
            "BUG-174: fresh worker startup must skip descendant walk when root ACE and .verified cache match"
        );
        assert!(
            verified_as_is(&root),
            "on-disk cache hit must warm in-process verified set"
        );

        // 3. Simulate external root ACE removal while `.verified` still exists: MUST re-walk!
        invalidate_rx_descendants_verified(&root);
        remove_sid_aces_from_path(&root, tc_sid.as_psid()).expect("strip root ACE");
        let before3 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&manifest))
            .expect("startup after external root strip");
        assert_eq!(
            DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - before3,
            1,
            "BUG-174: missing on-disk root ACE must force descendant re-walk even when .verified exists"
        );

        // 4. `revoke_oxideswarm_toolchain_acls` must delete `<manifest>.verified`.
        revoke_oxideswarm_toolchain_acls(&manifest).expect("revoke manifest");
        assert!(
            !cache.exists(),
            "revoke_oxideswarm_toolchain_acls must remove sibling .verified cache"
        );
    }

    /// BUG-174: `.verified` is trusted only for a complete walk of an unchanged root. An old-format
    /// line, an install during the walk and an entry that cannot be granted leave no valid record.
    #[test]
    fn test_bug174_no_record_for_old_format_changed_or_incomplete_walks() {
        let _serial = bug52_tests::BUG52_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _lock = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = tmp.path().join("windows_acl_grants.txt");
        let cache = verified_cache_path(&manifest);
        let root = tmp.path().join("toolchains");
        std::fs::create_dir_all(root.join("stable")).expect("mkdir stable");
        let tc_sid = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        // One worker start: empty in-process set, returns the number of walks.
        let start = || {
            invalidate_rx_descendants_verified(&root);
            let before = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            grant_rx_recursive(&root, tc_sid.as_psid(), Some(&manifest)).expect("grant");
            DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - before
        };
        let records = || std::fs::read_to_string(&cache).unwrap_or_default();
        assert_eq!(
            (start(), start()),
            (1, 0),
            "control: a valid record skips the walk"
        );

        // A `sid|user|root` line without a fingerprint, as the first version wrote it.
        let line = records().trim().to_string();
        let (old, _) = line.rsplit_once('|').expect("fingerprint field");
        std::fs::write(&cache, format!("{old}\n")).expect("write old-format line");
        assert_eq!((start(), start()), (1, 0), "old-format line");

        // A toolchain that appears while the walk of another change runs.
        std::fs::create_dir(root.join("beta")).expect("mkdir beta");
        let late = root.join("nightly");
        DURING_WALK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                std::fs::create_dir(late).expect("mkdir during the walk");
            }));
        });
        assert_eq!(start(), 1);
        assert!(
            !records().contains('|'),
            "changed during the walk: {}",
            records()
        );
        assert!(
            !verified_as_is(&root),
            "in-process set after a change during the walk"
        );
        assert_eq!((start(), start()), (1, 0), "walk after the late change");

        // The owner of this file may only read it, so its DACL cannot be changed.
        let locked = root.join("locked.txt");
        std::fs::write(&locked, b"x").expect("write locked");
        let icacls = std::process::Command::new("icacls")
            .arg(&locked)
            .args(["/inheritance:r", "/grant:r", "*S-1-3-4:(R)"])
            .output()
            .expect("run icacls");
        assert!(icacls.status.success(), "icacls: {icacls:?}");
        assert_eq!(start(), 1);
        assert!(!records().contains('|'), "incomplete walk: {}", records());
        assert_eq!(start(), 1, "the next start tries again");
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&manifest)).expect("second task");
        assert!(
            verified_as_is(&root),
            "one process walks an incomplete root once"
        );
    }

    /// BUG-174: the fingerprint cannot see a file moved in below a direct child, so an
    /// `--isolation-read-dir` is walked at every start and never recorded in `.verified`.
    #[test]
    fn test_bug174_isolation_read_dir_is_walked_at_every_start() {
        let _serial = bug52_tests::BUG52_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).expect("mkdir home");
        let read_dir = tmp.path().join("py_runtime");
        let deep = read_dir.join("Lib").join("site-packages");
        std::fs::create_dir_all(&deep).expect("mkdir read dir");
        let mut host = HostDirs::from_home(home, None, None);
        host.extra_read_only_dirs = vec![read_dir.clone()];
        let manifest = acl_grant_manifest_path(&host);
        let tc_sid = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;
        let granted = |p: &Path| dacl_already_grants_sid(p, tc_sid.as_psid(), check_mask);

        prepare_worker_toolchains(&host, &[], None).expect("first start");
        let staged = tmp.path().join("staged.py");
        std::fs::write(&staged, b"x = 1\n").expect("write staged file");
        let moved = deep.join("mod.py");
        std::fs::rename(&staged, &moved).expect("move file in");
        assert!(
            !granted(&moved),
            "a moved-in file must start without the ACE"
        );

        invalidate_rx_descendants_verified(&read_dir);
        prepare_worker_toolchains(&host, &[], None).expect("second start");
        assert!(
            granted(&moved),
            "the next start must grant a file moved in deeper"
        );

        let key = verified_rx_key(&read_dir);
        let grants = std::fs::read_to_string(&manifest).expect("grant manifest");
        assert!(
            grants
                .lines()
                .any(|l| verified_rx_key(Path::new(l.trim())) == key),
            "revocation needs the manifest line of the read dir: {grants}"
        );
        let cache = std::fs::read_to_string(verified_cache_path(&manifest)).unwrap_or_default();
        assert!(!cache.contains(&key), "read dir in .verified: {cache}");
        revoke_oxideswarm_toolchain_acls(&manifest).expect("revoke");
        assert!(!granted(&moved), "revocation must cover the read dir");
    }

    /// BUG-174 fail-closed safety: mismatched SIDs, NTFS junction cache paths, directories, and
    /// oversize `.verified` files must never skip descendant verification and must never be
    /// followed on write.
    #[test]
    fn test_bug174_verified_cache_fails_closed_on_mismatched_sid_junction_and_bad_targets() {
        use std::ffi::OsStr;
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let _serial = bug52_tests::BUG52_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("cargo_registry");
        std::fs::create_dir_all(&root).expect("mkdir root");
        std::fs::write(root.join("crate.rs"), b"fn f() {}").expect("write leaf");

        let tc_sid = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let manifest = tmp.path().join("m_bad.txt");
        let cache = verified_cache_path(&manifest);

        let _lock = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Seed root ACE first, then clear in-memory cache so `.verified` is consulted.
        grant_rx_recursive(&root, tc_sid.as_psid(), None).expect("seed root ACE");
        invalidate_rx_descendants_verified(&root);

        // (a) Mismatched capability SID in `.verified` must fail closed and re-walk.
        std::fs::write(
            &cache,
            format!(
                "s-1-15-3-999999|s-1-5-21-0|{}|{}\n",
                verified_rx_key(&root),
                rx_root_fingerprint(&root).expect("fingerprint")
            ),
        )
        .expect("write mismatched cache");
        let b_mis = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&manifest)).expect("mismatched sid walk");
        assert_eq!(DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - b_mis, 1);

        // (b) Directory at `.verified` path must fail closed and re-walk without panicking.
        invalidate_rx_descendants_verified(&root);
        let dir_manifest = tmp.path().join("m_dir.txt");
        std::fs::create_dir_all(verified_cache_path(&dir_manifest)).expect("mkdir cache dir");
        let b_dir = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&dir_manifest))
            .expect("directory cache walk");
        assert_eq!(DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - b_dir, 1);

        // (c) Oversize `.verified` file (> MAX_VERIFIED_CACHE_BYTES) must fail closed.
        invalidate_rx_descendants_verified(&root);
        let big_manifest = tmp.path().join("m_big.txt");
        std::fs::write(
            verified_cache_path(&big_manifest),
            vec![b'a'; (MAX_VERIFIED_CACHE_BYTES as usize) + 16],
        )
        .expect("write oversize cache");
        let b_big = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&big_manifest))
            .expect("oversize cache walk");
        assert_eq!(DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - b_big, 1);

        // (d) NTFS junction ancestor for `<manifest>.verified` must never be read or written.
        invalidate_rx_descendants_verified(&root);
        let outside = tmp.path().join("outside_target");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        let junc_dir = tmp.path().join("junc_manifest_dir");
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let mk = Command::new(sys_root.join("System32").join("cmd.exe"))
            .args([
                OsStr::new("/C"),
                OsStr::new("mklink"),
                OsStr::new("/J"),
                junc_dir.as_os_str(),
                outside.as_os_str(),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("mklink /J");
        assert!(mk.status.success(), "mklink /J failed: {:?}", mk.status);

        let junc_manifest = junc_dir.join("grants.txt");
        let b_junc = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&root, tc_sid.as_psid(), Some(&junc_manifest))
            .expect("junction manifest walk");
        assert_eq!(DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - b_junc, 1);
        assert!(
            !outside.join("grants.txt.verified").exists(),
            "BUG-174: must never write .verified through an NTFS junction ancestor"
        );

        let _ = Command::new(sys_root.join("System32").join("cmd.exe"))
            .args([OsStr::new("/C"), OsStr::new("rmdir"), junc_dir.as_os_str()])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = revoke_toolchain_sid_on_tree(&root, tc_sid.as_psid());
    }

    /// BUG-174 regression: rustup unpacks files in `RUSTUP_HOME\tmp` and renames them into the
    /// toolchain, so they keep the DACL of `tmp` and carry no toolchain ACE. A reinstalled
    /// toolchain, an added component and a renamed-in `CARGO_HOME\bin` executable must therefore
    /// be walked again, by the running worker as well as by a restarted one that finds `.verified`.
    #[test]
    fn test_bug174_running_worker_walks_files_renamed_in_by_rustup() {
        check_files_renamed_in_by_rustup(false);
    }

    #[test]
    fn test_bug174_restarted_worker_walks_files_renamed_in_by_rustup() {
        check_files_renamed_in_by_rustup(true);
    }

    fn check_files_renamed_in_by_rustup(restart: bool) {
        let _serial = bug52_tests::BUG52_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _lock = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tc_sid = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;
        let granted = |p: &Path| dacl_already_grants_sid(p, tc_sid.as_psid(), check_mask);

        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = tmp.path().join("windows_acl_grants.txt");
        let staging = tmp.path().join("tmp");
        let root = tmp.path().join("toolchains");
        let tc = root.join("stable");
        let rustlib = tc.join("lib").join("rustlib");
        std::fs::create_dir_all(&staging).expect("mkdir staging");

        // Like rustup: directories are created in place, files are renamed in.
        let rename_in = |to: &Path| {
            let from = staging.join("unpacked");
            std::fs::write(&from, b"image").expect("write staged file");
            std::fs::rename(&from, to).expect("rename staged file");
        };
        let install = || {
            std::fs::create_dir_all(tc.join("bin")).expect("mkdir bin");
            std::fs::create_dir_all(&rustlib).expect("mkdir rustlib");
            rename_in(&tc.join("bin").join("rustc.exe"));
            std::fs::write(rustlib.join("components"), b"rustc\n").expect("components");
        };
        // Returns the number of descendant walks of one start-up or task launch.
        let prepare = |path: &Path| {
            if restart {
                invalidate_rx_descendants_verified(path);
            }
            let before = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            grant_rx_recursive(path, tc_sid.as_psid(), Some(&manifest)).expect("grant");
            DESCENDANT_WALK_COUNT.load(Ordering::SeqCst) - before
        };

        install();
        let rustc = tc.join("bin").join("rustc.exe");
        assert_eq!(prepare(&root), 1, "restart={restart}: first walk");
        assert!(granted(&rustc));
        assert_eq!(prepare(&root), 0, "restart={restart}: unchanged root");

        // `rustup toolchain uninstall` + `install` of the same name.
        std::fs::remove_dir_all(&tc).expect("uninstall");
        install();
        assert!(
            !granted(&rustc),
            "a renamed-in file must start without the ACE"
        );
        assert_eq!(
            prepare(&root),
            1,
            "restart={restart}: reinstalled toolchain"
        );
        assert!(granted(&rustc), "restart={restart}: reinstalled rustc.exe");
        assert_eq!(prepare(&root), 0, "restart={restart}: after reinstall");

        // `rustup component add`: only files deep inside an existing toolchain change.
        let clippy = tc.join("bin").join("cargo-clippy.exe");
        rename_in(&clippy);
        std::fs::write(rustlib.join("components"), b"rustc\nclippy\n").expect("components");
        assert_eq!(prepare(&root), 1, "restart={restart}: added component");
        assert!(granted(&clippy), "restart={restart}: cargo-clippy.exe");
        assert_eq!(prepare(&root), 0, "restart={restart}: after component add");
        std::fs::write(rustlib.join("components"), b"rustc\n").expect("components");
        assert_eq!(prepare(&root), 1, "restart={restart}: removed component");

        // A second toolchain, installed after the record was written.
        let beta = root.join("beta").join("bin");
        std::fs::create_dir_all(&beta).expect("mkdir beta");
        rename_in(&beta.join("rustc.exe"));
        assert_eq!(prepare(&root), 1, "restart={restart}: new toolchain");
        assert!(granted(&beta.join("rustc.exe")), "restart={restart}: beta");

        // `cargo install` replaces an executable directly inside `CARGO_HOME\bin`.
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir cargo bin");
        let tool = bin.join("tool.exe");
        rename_in(&tool);
        assert_eq!(prepare(&bin), 1, "restart={restart}: first bin walk");
        std::fs::write(&tool, b"longer image, same file").expect("write in place");
        assert_eq!(
            prepare(&bin),
            0,
            "restart={restart}: a write keeps the DACL"
        );
        rename_in(&tool);
        assert!(!granted(&tool));
        assert_eq!(prepare(&bin), 1, "restart={restart}: replaced tool.exe");
        assert!(granted(&tool), "restart={restart}: tool.exe");
    }
}

#[cfg(test)]
mod bug52_tests {
    use super::*;
    use crate::isolation::HostDirs;

    pub(super) static BUG52_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// BUG-52 regression: `prepare_worker_toolchains` runs on every task launch (`supervise.rs`).
    /// The first call must walk descendants (`ensure_descendants_grant_rx`) to repair any
    /// non-inheriting child DACLs, but subsequent steady-state calls when the root still carries
    /// `(OI)(CI)(RX)` must be O(1) (zero descendant walks). After revocation strips the root ACE,
    /// the next call must re-grant the root and walk descendants again.
    #[test]
    fn test_bug52_grant_rx_recursive_skips_repeat_descendant_walk_until_revoked() {
        let _serial = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let runtime_dir = tmp.path().join("py_runtime");
        let sub_dir = runtime_dir.join("Lib");
        std::fs::create_dir_all(&sub_dir).expect("create runtime dir");
        let child_file = sub_dir.join("site.py");
        std::fs::write(&child_file, "# sample\n").expect("write child");

        // Give `sub_dir` a protected owner-only DACL (inheritable to `child_file`) so neither
        // `sub_dir` nor `child_file` inherits from `runtime_dir` and both genuinely require
        // `ensure_descendants_grant_rx` to repair them.
        let user_sid = OwnedSid::current_user().expect("user_sid");
        let owner_only = [explicit_access(
            user_sid.as_psid(),
            FILE_ALL_ACCESS,
            SET_ACCESS,
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        )];
        super::super::acl::set_protected_dacl_on_path(&sub_dir, &owner_only)
            .expect("protect sub_dir DACL");

        let mut host = HostDirs::from_home(tmp.path().join("empty_home"), None, None);
        host.extra_read_only_dirs = vec![runtime_dir.clone()];
        let manifest = tmp.path().join("acl_manifest.txt");

        // Serialize against any concurrent toolchain test using PREPARE_LOCK indirectly via
        // direct `grant_rx_recursive` under `PREPARE_LOCK` and verify `prepare_worker_toolchains`.
        let tc_sid = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;

        {
            let _lock = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let before1 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            grant_rx_recursive(&runtime_dir, tc_sid.as_psid(), Some(&manifest))
                .expect("first grant_rx_recursive");
            let after1 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            assert_eq!(
                after1 - before1,
                1,
                "first grant_rx_recursive must walk descendants once to repair protected children"
            );
            assert!(
                dacl_already_grants_sid(&child_file, tc_sid.as_psid(), check_mask),
                "protected child must be granted (RX) on initial walk"
            );

            // Second steady-state call (same root, root ACE still intact): must NOT re-walk!
            let before2 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            grant_rx_recursive(&runtime_dir, tc_sid.as_psid(), Some(&manifest))
                .expect("second grant_rx_recursive");
            let after2 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            assert_eq!(
                after2 - before2,
                0,
                "BUG-52: steady-state grant_rx_recursive must not re-walk descendants on every task"
            );

            // Revoke ACLs and verify a subsequent call re-walks and re-grants descendants.
            revoke_toolchain_sid_on_tree(&runtime_dir, tc_sid.as_psid())
                .expect("revoke_toolchain_sid_on_tree");
            assert!(
                !dacl_already_grants_sid(&runtime_dir, tc_sid.as_psid(), check_mask),
                "root ACE must be revoked"
            );
            let before3 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            grant_rx_recursive(&runtime_dir, tc_sid.as_psid(), Some(&manifest))
                .expect("third grant_rx_recursive after revoke");
            let after3 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
            assert_eq!(
                after3 - before3,
                1,
                "after revocation, grant_rx_recursive must re-grant root and re-walk descendants"
            );
            assert!(
                dacl_already_grants_sid(&child_file, tc_sid.as_psid(), check_mask),
                "child must regain (RX) after re-grant"
            );

            // Cleanup ACLs on tempdir before drop.
            let _ = revoke_toolchain_sid_on_tree(&runtime_dir, tc_sid.as_psid());
        }
        let _ = host;
    }

    /// BUG-52 out-of-process revocation safety: even if an external tool (e.g.
    /// `revoke-isolation-acls.ps1` or `icacls`) strips the root ACE without touching this
    /// process's verified set, the on-disk root DACL check (`has_sid`) detects it and forces a
    /// full root re-grant plus descendant walk on the next call.
    #[test]
    fn test_bug52_external_root_ace_removal_forces_descendant_rewalk() {
        let _serial = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let runtime_dir = tmp.path().join("ext_runtime");
        let sub_dir = runtime_dir.join("bin");
        std::fs::create_dir_all(&sub_dir).expect("create runtime dir");
        let child_file = sub_dir.join("tool.exe");
        std::fs::write(&child_file, b"stub").expect("write child");

        let tc_sid = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let check_mask = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_DATA;

        let _lock = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        grant_rx_recursive(&runtime_dir, tc_sid.as_psid(), None).expect("initial grant");
        assert!(verified_as_is(&runtime_dir));

        // Simulate out-of-process root ACE removal (bypasses `revoke_toolchain_sid_on_tree`
        // so `VERIFIED_RX_DESCENDANTS` still contains `runtime_dir`).
        remove_sid_aces_from_path(&runtime_dir, tc_sid.as_psid()).expect("strip root ACE");
        assert!(!dacl_already_grants_sid(
            &runtime_dir,
            tc_sid.as_psid(),
            check_mask
        ));
        assert!(verified_as_is(&runtime_dir));

        let before = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        grant_rx_recursive(&runtime_dir, tc_sid.as_psid(), None).expect("re-grant after strip");
        let after = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        assert_eq!(
            after - before,
            1,
            "missing on-disk root ACE must re-walk descendants even if path was previously verified"
        );
        assert!(dacl_already_grants_sid(
            &runtime_dir,
            tc_sid.as_psid(),
            check_mask
        ));
        assert!(dacl_already_grants_sid(
            &child_file,
            tc_sid.as_psid(),
            check_mask
        ));

        let _ = revoke_toolchain_sid_on_tree(&runtime_dir, tc_sid.as_psid());
    }

    /// BUG-52 end-to-end `prepare_worker_toolchains` + `revoke_oxideswarm_toolchain_acls` +
    /// parent/child invalidation coverage.
    #[test]
    fn test_bug52_prepare_worker_toolchains_skips_repeat_walk_and_manifest_revoke_invalidates() {
        let _serial = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let empty_home = tmp.path().join("empty_home");
        std::fs::create_dir_all(&empty_home).expect("create home");
        let runtime_dir = tmp.path().join("py_e2e");
        let nested = runtime_dir.join("Lib").join("site-packages");
        std::fs::create_dir_all(&nested).expect("create nested");
        let leaf = nested.join("mod.py");
        std::fs::write(&leaf, "x = 1\n").expect("write leaf");

        let mut host = HostDirs::from_home(empty_home, None, None);
        host.extra_read_only_dirs = vec![runtime_dir.clone()];

        // First call walks descendants once.
        let before1 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        prepare_worker_toolchains(&host, &[], None).expect("first prepare_worker_toolchains");
        let after1 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        assert!(
            after1 > before1,
            "initial prepare_worker_toolchains must walk extra_read_only_dirs"
        );
        assert!(verified_as_is(&runtime_dir));

        // Second call (steady-state task spawn) must perform 0 descendant walks.
        let before2 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        prepare_worker_toolchains(&host, &[], None).expect("second prepare_worker_toolchains");
        let after2 = DESCENDANT_WALK_COUNT.load(Ordering::SeqCst);
        assert_eq!(
            after2 - before2,
            0,
            "steady-state prepare_worker_toolchains must not re-walk verified extra_read_only_dirs"
        );

        // Parent invalidation must evict child entries, and child invalidation must evict parent.
        mark_rx_descendants_verified(&nested, &rx_root_fingerprint(&nested).expect("nested"));
        invalidate_rx_descendants_verified(&runtime_dir);
        assert!(!verified_as_is(&runtime_dir));
        assert!(!verified_as_is(&nested));

        // Cleanup via manifest revocation.
        let manifest = acl_grant_manifest_path(&host);
        let _ = revoke_oxideswarm_toolchain_acls(&manifest);
    }

    #[test]
    fn test_validate_protected_files_outside_toolchains_blocks_toolchain_extra_system_and_dacl_grants(
    ) {
        use super::super::acl::{
            explicit_access, set_protected_dacl_on_single_link_file_if_exists, OwnedSid,
        };
        use windows_sys::Win32::Security::Authorization::SET_ACCESS;
        use windows_sys::Win32::Security::{
            WinBuiltinAdministratorsSid, WinLocalSystemSid, NO_INHERITANCE,
        };
        use windows_sys::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_GENERIC_READ};

        let tmp = tempfile::tempdir().expect("tempdir");
        let rustup = tmp.path().join("rustup");
        let cargo = tmp.path().join("cargo");
        let extra = tmp.path().join("extra_ro");
        let safe_dir = tmp.path().join("private_secrets");
        std::fs::create_dir_all(&rustup).expect("mkdir rustup");
        std::fs::create_dir_all(&cargo).expect("mkdir cargo");
        std::fs::create_dir_all(&extra).expect("mkdir extra");
        std::fs::create_dir_all(&safe_dir).expect("mkdir safe_dir");

        let mut host = HostDirs::from_home(
            tmp.path().join("home"),
            Some(rustup.clone()),
            Some(cargo.clone()),
        );
        host.extra_read_only_dirs.push(extra.clone());

        // Secret inside RUSTUP_HOME, CARGO_HOME, extra_read_only_dirs, or SystemRoot must fail.
        let err_rustup =
            validate_protected_files_outside_toolchains(&host, &[rustup.join("secret.key")])
                .expect_err("secret inside RUSTUP_HOME must be rejected");
        assert!(
            err_rustup.contains("RUSTUP_HOME"),
            "unexpected: {err_rustup}"
        );

        let err_cargo =
            validate_protected_files_outside_toolchains(&host, &[cargo.join("secret.key")])
                .expect_err("secret inside CARGO_HOME must be rejected");
        assert!(err_cargo.contains("CARGO_HOME"), "unexpected: {err_cargo}");

        let err_extra =
            validate_protected_files_outside_toolchains(&host, &[extra.join("secret.key")])
                .expect_err("secret inside extra_read_only_dirs must be rejected");
        assert!(
            err_extra.contains("isolation read dir"),
            "unexpected: {err_extra}"
        );

        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let err_sys = validate_protected_files_outside_toolchains(
            &host,
            &[sys_root.join("Temp").join("secret.key")],
        )
        .expect_err("secret inside Windows system dir must be rejected");
        assert!(err_sys.contains("Windows system"), "unexpected: {err_sys}");

        // Private file outside toolchains with clean DACL passes (empty entry is ignored).
        let secret_file = safe_dir.join("cluster.key");
        std::fs::write(&secret_file, b"secret").expect("write secret_file");
        let user = OwnedSid::current_user().expect("user");
        let sys = OwnedSid::from_well_known(WinLocalSystemSid).expect("sys");
        let admins = OwnedSid::from_well_known(WinBuiltinAdministratorsSid).expect("admins");
        let clean_entries = [
            explicit_access(user.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, NO_INHERITANCE),
            explicit_access(sys.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, NO_INHERITANCE),
            explicit_access(
                admins.as_psid(),
                FILE_ALL_ACCESS,
                SET_ACCESS,
                NO_INHERITANCE,
            ),
        ];
        set_protected_dacl_on_single_link_file_if_exists(&secret_file, &clean_entries)
            .expect("lock down secret_file");
        validate_protected_files_outside_toolchains(&host, &[PathBuf::new(), secret_file.clone()])
            .expect("private secret outside toolchains must pass");

        // Granting `oxideswarm.toolchain` read access on that secret file must be caught and refused.
        let tc = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let leaky_entries = [
            explicit_access(user.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, NO_INHERITANCE),
            explicit_access(sys.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, NO_INHERITANCE),
            explicit_access(
                admins.as_psid(),
                FILE_ALL_ACCESS,
                SET_ACCESS,
                NO_INHERITANCE,
            ),
            explicit_access(tc.as_psid(), FILE_GENERIC_READ, SET_ACCESS, NO_INHERITANCE),
        ];
        set_protected_dacl_on_single_link_file_if_exists(&secret_file, &leaky_entries)
            .expect("grant toolchain read on secret_file");
        let err_dacl = validate_protected_files_outside_toolchains(&host, &[secret_file])
            .expect_err("secret with oxideswarm.toolchain read ACE must be rejected");
        assert!(
            err_dacl.contains("oxideswarm.toolchain"),
            "unexpected: {err_dacl}"
        );
    }

    #[test]
    fn test_revoke_toolchain_sid_on_tree_skips_reparse_points_and_restores_sddl_from_manifest() {
        use super::super::acl::{
            dacl_already_grants_sid, get_path_dacl_sddl, record_acl_grant, record_sddl_restore,
            OwnedSid,
        };
        use std::ffi::OsStr;
        use std::process::Command;
        use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;

        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");

        // Nonexistent manifest is a clean empty Ok(()).
        let missing_manifest = tmp.path().join("no_such_manifest.txt");
        assert!(revoke_oxideswarm_toolchain_acls(&missing_manifest)
            .expect("missing manifest")
            .is_empty());

        let tree_root = tmp.path().join("tc_tree");
        let regular_child = tree_root.join("child");
        let external_target = tmp.path().join("external_target");
        let junction_inside_tree = tree_root.join("ext_junction");
        let sddl_box = tmp.path().join("sddl_box");
        std::fs::create_dir_all(&regular_child).expect("mkdir child");
        std::fs::create_dir_all(&external_target).expect("mkdir external_target");
        std::fs::create_dir_all(&sddl_box).expect("mkdir sddl_box");

        let tc = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let orig_box_sddl = get_path_dacl_sddl(&sddl_box).expect("orig sddl");

        let manifest = tmp.path().join("windows_acl_grants.txt");
        grant_rx_recursive(&tree_root, tc.as_psid(), Some(&manifest)).expect("grant tree_root");
        grant_rx_recursive(&external_target, tc.as_psid(), None).expect("grant external_target");
        grant_rx_recursive(&sddl_box, tc.as_psid(), None).expect("grant sddl_box");
        record_sddl_restore(Some(&manifest), &sddl_box, &orig_box_sddl).expect("record sddl");
        // Add a missing path and a malformed SDDL line to confirm revocation skips them safely.
        record_acl_grant(Some(&manifest), &tmp.path().join("deleted_path"))
            .expect("record missing");
        let mut raw = std::fs::read_to_string(&manifest).expect("read manifest");
        raw.push_str("\nSDDL|malformed_without_second_pipe\nSDDL||\n");
        std::fs::write(&manifest, raw).expect("rewrite manifest");

        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let out = Command::new(sys_root.join("System32").join("cmd.exe"))
            .args([
                OsStr::new("/C"),
                OsStr::new("mklink"),
                OsStr::new("/J"),
                junction_inside_tree.as_os_str(),
                external_target.as_os_str(),
            ])
            .output()
            .expect("spawn mklink /J");
        assert!(out.status.success(), "mklink /J failed: {}", out.status);

        assert!(dacl_already_grants_sid(
            &regular_child,
            tc.as_psid(),
            FILE_GENERIC_READ
        ));
        assert!(dacl_already_grants_sid(
            &external_target,
            tc.as_psid(),
            FILE_GENERIC_READ
        ));
        assert!(dacl_already_grants_sid(
            &sddl_box,
            tc.as_psid(),
            FILE_GENERIC_READ
        ));

        let revoked = revoke_oxideswarm_toolchain_acls(&manifest).expect("revoke manifest");
        let _ = std::fs::remove_dir(&junction_inside_tree);

        assert!(
            !dacl_already_grants_sid(&tree_root, tc.as_psid(), FILE_GENERIC_READ),
            "tree_root toolchain ACE must be revoked"
        );
        assert!(
            !dacl_already_grants_sid(&regular_child, tc.as_psid(), FILE_GENERIC_READ),
            "regular child toolchain ACE must be revoked"
        );
        assert!(
            dacl_already_grants_sid(&external_target, tc.as_psid(), FILE_GENERIC_READ),
            "revocation must NOT traverse NTFS junction into external target"
        );
        assert!(
            !dacl_already_grants_sid(&sddl_box, tc.as_psid(), FILE_GENERIC_READ),
            "SDDL restore entry must restore pre-grant DACL on sddl_box"
        );
        assert!(
            revoked.len() >= 2,
            "expected tree_root and sddl_box in revoked list: {revoked:?}"
        );

        // Clean up external_target explicitly now that non-traversal was verified.
        revoke_toolchain_sid_on_tree(&external_target, tc.as_psid())
            .expect("cleanup external_target");
        assert!(!dacl_already_grants_sid(
            &external_target,
            tc.as_psid(),
            FILE_GENERIC_READ
        ));
    }

    /// BUG-57 regression: `record_acl_grant` / `record_sddl_restore` hold a mandatory Windows
    /// exclusive OS lock (`File::lock()`, BUG-47) on `windows_acl_grants.txt`. A concurrent
    /// `revoke_oxideswarm_toolchain_acls` call must acquire `File::lock_shared()` and wait for
    /// the writer to finish instead of failing immediately with `ERROR_LOCK_VIOLATION` (code 33).
    #[test]
    fn test_bug57_revoke_waits_for_concurrent_manifest_lock_instead_of_lock_violation() {
        use std::io::{Seek, SeekFrom, Write};
        use std::sync::{Arc, Barrier};
        use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;

        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_a = tmp.path().join("dir_a");
        let dir_b = tmp.path().join("dir_b");
        std::fs::create_dir_all(&dir_a).expect("mkdir dir_a");
        std::fs::create_dir_all(&dir_b).expect("mkdir dir_b");

        let tc = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let manifest = tmp.path().join("windows_acl_grants.txt");
        grant_rx_recursive(&dir_a, tc.as_psid(), Some(&manifest)).expect("grant dir_a");
        grant_rx_recursive(&dir_b, tc.as_psid(), None).expect("grant dir_b");

        let norm_b = normalize_win_path(&dir_b).to_string_lossy().into_owned();
        let locked_barrier = Arc::new(Barrier::new(2));
        let locked_barrier_bg = Arc::clone(&locked_barrier);
        let manifest_bg = manifest.clone();

        // Hold the exact same exclusive OS lock as `append_manifest_line_if_absent` (BUG-47)
        // across a 150 ms window, appending `dir_b` before unlocking.
        let writer = std::thread::spawn(move || {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&manifest_bg)
                .expect("open manifest for exclusive lock");
            f.lock().expect("acquire exclusive manifest lock");
            locked_barrier_bg.wait();
            std::thread::sleep(std::time::Duration::from_millis(150));
            f.seek(SeekFrom::End(0)).expect("seek end");
            writeln!(f, "{norm_b}").expect("append dir_b while locked");
            f.flush().expect("flush manifest");
            f.unlock().expect("unlock manifest");
        });

        locked_barrier.wait();
        let revoked = revoke_oxideswarm_toolchain_acls(&manifest)
            .expect("revoke_oxideswarm_toolchain_acls must wait on shared lock instead of ERROR_LOCK_VIOLATION");
        writer.join().expect("writer thread join");

        assert!(
            !dacl_already_grants_sid(&dir_a, tc.as_psid(), FILE_GENERIC_READ),
            "dir_a toolchain ACE must be revoked"
        );
        assert!(
            !dacl_already_grants_sid(&dir_b, tc.as_psid(), FILE_GENERIC_READ),
            "dir_b written while locked must be observed and revoked after shared lock acquires"
        );
        assert!(
            revoked.len() >= 2,
            "expected both dir_a and dir_b in revoked list: {revoked:?}"
        );
    }

    /// BUG-57 companion regression: `windows/revoke-isolation-acls.ps1` must open
    /// `windows_acl_grants.txt` with `FileShare.ReadWrite | FileShare.Delete` and acquire a
    /// blocking shared `LockFileEx` lock matching Rust's `File::lock()` (`BUG-47`), waiting for
    /// a concurrent writer instead of failing with `ERROR_SHARING_VIOLATION` /
    /// `ERROR_LOCK_VIOLATION` (code 32/33), and must handle a missing manifest cleanly.
    #[test]
    fn test_bug57_ps1_revoke_script_waits_for_concurrent_manifest_lock() {
        use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let script = workspace_root
            .join("windows")
            .join("revoke-isolation-acls.ps1");
        assert!(script.is_file(), "missing script {}", script.display());

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_a = tmp.path().join("dir_a");
        let dir_b = tmp.path().join("dir_b_Nguy\u{1ec5}n");
        std::fs::create_dir_all(&dir_a).expect("mkdir dir_a");
        std::fs::create_dir_all(&dir_b).expect("mkdir dir_b");

        let manifest = tmp.path().join("windows_acl_grants.txt");
        let norm_a = normalize_win_path(&dir_a).to_string_lossy().into_owned();
        let norm_b = normalize_win_path(&dir_b).to_string_lossy().into_owned();
        std::fs::write(&manifest, format!("{norm_a}\n")).expect("seed manifest");

        // Hold the exact exclusive OS lock used by `append_manifest_line_if_absent` (BUG-47)
        // before spawning PowerShell so the script MUST synchronize on `LockFileEx`.
        let mut lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&manifest)
            .expect("open manifest for exclusive lock");
        lock_file.lock().expect("acquire exclusive manifest lock");

        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&manifest)
            .arg("-DryRun")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn powershell revoke-isolation-acls.ps1");

        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut BufReader::new(stderr), &mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });

        let mut reader = BufReader::new(stdout);
        let mut all_stdout = String::new();
        let mut raw_line = Vec::new();
        // Synchronize on the script's `ManifestPath:` line, printed right before reading the
        // manifest, so we hold the exclusive lock past PowerShell startup with zero guessing.
        while reader.read_until(b'\n', &mut raw_line).unwrap_or(0) > 0 {
            let text = String::from_utf8_lossy(&raw_line);
            all_stdout.push_str(&text);
            let reached = text.starts_with("ManifestPath:");
            raw_line.clear();
            if reached {
                break;
            }
        }

        // Give the script time to reach the manifest read while locked (unfixed code fails
        // immediately here with ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION), then append
        // `dir_b` and release the exclusive lock.
        std::thread::sleep(std::time::Duration::from_millis(200));
        lock_file.seek(SeekFrom::End(0)).expect("seek end");
        writeln!(lock_file, "{norm_b}").expect("append dir_b while locked");
        lock_file.flush().expect("flush manifest");
        lock_file.unlock().expect("unlock manifest");
        drop(lock_file);

        while reader.read_until(b'\n', &mut raw_line).unwrap_or(0) > 0 {
            all_stdout.push_str(&String::from_utf8_lossy(&raw_line));
            raw_line.clear();
        }
        let status = child.wait().expect("wait powershell");
        let all_stderr = stderr_reader.join().expect("join stderr");

        assert!(
            status.success(),
            "revoke-isolation-acls.ps1 -DryRun failed under concurrent File::lock(): status={status:?}\nstdout:\n{all_stdout}\nstderr:\n{all_stderr}"
        );
        assert!(
            all_stdout.contains(&format!("[DryRun] icacls \"{norm_a}\"")),
            "expected dry-run icacls for dir_a in stdout:\n{all_stdout}"
        );
        assert!(
            all_stdout.contains("dir_b_"),
            "expected dir_b appended under exclusive lock to be observed after shared lock acquires:\n{all_stdout}"
        );
        assert!(
            !all_stdout.contains("Skipping missing path:"),
            "non-ASCII dir_b path must not be corrupted:\n{all_stdout}"
        );

        // Missing manifest path must still succeed cleanly without TOCTOU `Test-Path`.
        let missing = tmp.path().join("does_not_exist.txt");
        let missing_out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&missing)
            .arg("-DryRun")
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("run script with missing manifest");
        let missing_stdout = String::from_utf8_lossy(&missing_out.stdout);
        let missing_stderr = String::from_utf8_lossy(&missing_out.stderr);
        assert!(
            missing_out.status.success(),
            "missing manifest failed: status={:?}\nstdout:\n{missing_stdout}\nstderr:\n{missing_stderr}",
            missing_out.status
        );
        assert!(
            missing_stdout.contains("No manifest file found at"),
            "expected missing-manifest notice:\n{missing_stdout}"
        );
    }

    /// BUG-123 regression: after a worker crashes mid-task, default invocation of
    /// `windows/revoke-isolation-acls.ps1` (without `-RemoveManifest`) must:
    /// 1. restore `sandbox_base` SDDL and remove root `oxideswarm.toolchain` ACEs,
    /// 2. strip explicit `oxideswarm.toolchain` ACEs on non-reparse protected descendants placed
    ///    by `ensure_descendants_grant_rx` without traversing NTFS junctions,
    /// 3. remove stale unlocked `oxideswarm.task.*.lock` files, and
    /// 4. empty `windows_acl_grants.txt` (0 bytes) under exclusive `LockFileEx`.
    #[test]
    fn test_bug123_ps1_revoke_empties_manifest_strips_protected_descendants_skips_junction_and_cleans_stale_lock(
    ) {
        use std::ffi::OsStr;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let script = workspace_root
            .join("windows")
            .join("revoke-isolation-acls.ps1");
        assert!(script.is_file(), "missing script {}", script.display());

        let tmp = tempfile::tempdir().expect("tempdir");
        let sandboxes = tmp.path().join("sandboxes");
        let ro_dir = tmp.path().join("ro_dir");
        let prot_sub = ro_dir.join("protected_sub");
        let prot_file = prot_sub.join("secret.txt");
        let ext_target = tmp.path().join("ext_target");
        let junction = ro_dir.join("ext_junction");
        let isolated_temp = tmp.path().join("temp");
        let isolated_local = tmp.path().join("localappdata");
        std::fs::create_dir_all(&sandboxes).expect("mkdir sandboxes");
        std::fs::create_dir_all(&prot_sub).expect("mkdir prot_sub");
        std::fs::create_dir_all(&ext_target).expect("mkdir ext_target");
        std::fs::create_dir_all(&isolated_temp).expect("mkdir isolated_temp");
        std::fs::create_dir_all(isolated_local.join("Packages")).expect("mkdir Packages");
        std::fs::write(&prot_file, "protected-content\n").expect("write prot_file");

        // Give `prot_sub` a protected owner-only DACL so `grant_rx_recursive` must place explicit
        // `oxideswarm.toolchain` ACEs on `prot_sub` and `prot_file`.
        let user_sid = OwnedSid::current_user().expect("user_sid");
        let sys_sid = OwnedSid::from_well_known(WinLocalSystemSid).expect("sys_sid");
        let admins_sid = OwnedSid::from_well_known(WinBuiltinAdministratorsSid).expect("admins");
        let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
        let owner_only = [
            explicit_access(user_sid.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, inherit),
            explicit_access(sys_sid.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, inherit),
            explicit_access(admins_sid.as_psid(), FILE_ALL_ACCESS, SET_ACCESS, inherit),
        ];
        super::super::acl::set_protected_dacl_on_path(&prot_sub, &owner_only)
            .expect("protect prot_sub");

        let tc = OwnedSid::oxideswarm_toolchain().expect("toolchain sid");
        let orig_sb_sddl =
            super::super::acl::get_path_dacl_sddl(&sandboxes).expect("orig sandbox sddl");
        let manifest = tmp.path().join("windows_acl_grants.txt");

        {
            let _lock = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            protect_sandbox_base(&sandboxes, tc.as_psid(), Some(&manifest))
                .expect("protect_sandbox_base");
            grant_rx_recursive(&ro_dir, tc.as_psid(), Some(&manifest)).expect("grant ro_dir");
            grant_rx_recursive(&ext_target, tc.as_psid(), None).expect("grant ext_target");
        }

        // Create an NTFS junction inside `ro_dir` pointing to `ext_target`.
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let mk = Command::new(sys_root.join("System32").join("cmd.exe"))
            .args([
                OsStr::new("/C"),
                OsStr::new("mklink"),
                OsStr::new("/J"),
                junction.as_os_str(),
                ext_target.as_os_str(),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("mklink /J");
        assert!(mk.status.success(), "mklink /J failed: {:?}", mk.status);

        // Seed a stale unlocked worker lock left behind after crash.
        let stale_lock = isolated_temp.join("oxideswarm.task.deadbeef.lock");
        std::fs::write(&stale_lock, b"").expect("seed stale lock");

        assert!(dacl_already_grants_sid(
            &prot_sub,
            tc.as_psid(),
            FILE_GENERIC_READ
        ));
        assert!(dacl_already_grants_sid(
            &prot_file,
            tc.as_psid(),
            FILE_GENERIC_READ
        ));
        assert!(dacl_already_grants_sid(
            &ext_target,
            tc.as_psid(),
            FILE_GENERIC_READ
        ));
        assert!(
            !std::fs::read_to_string(&manifest)
                .expect("read manifest")
                .trim()
                .is_empty(),
            "manifest must be populated before revoke"
        );

        let verified = verified_cache_path(&manifest);
        std::fs::write(&verified, "seeded\n").expect("seed verified cache");
        let dry = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&manifest)
            .arg("-DryRun")
            .env("TEMP", &isolated_temp)
            .env("TMP", &isolated_temp)
            .env("LOCALAPPDATA", &isolated_local)
            .env("OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT", tmp.path())
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("dry run revoke-isolation-acls.ps1");
        assert!(dry.status.success(), "dry run failed: {:?}", dry.status);
        assert!(
            verified.is_file(),
            "a dry run must leave the verified cache"
        );

        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&manifest)
            .env("TEMP", &isolated_temp)
            .env("TMP", &isolated_temp)
            .env("LOCALAPPDATA", &isolated_local)
            .env("OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT", tmp.path())
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("run revoke-isolation-acls.ps1");
        let _ = std::fs::remove_dir(&junction);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);

        assert!(
            out.status.success(),
            "revoke-isolation-acls.ps1 failed: {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );
        assert!(
            !verified.exists(),
            "BUG-123: the verified cache must not survive a revoke"
        );
        assert!(
            manifest.is_file(),
            "default invocation without -RemoveManifest should keep manifest file (emptied)"
        );
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("read manifest after revoke"),
            "",
            "BUG-123: recorded grants file must end empty after successful revoke"
        );
        // `SetAccessControl` in the script always sets the `AI` control flag
        // (`SE_DACL_AUTO_INHERITED`), which a fresh folder on `windows-latest` does not have. The
        // entries and the protection flag must be the same.
        let without_ai = |sddl: &str| sddl.replacen("D:AI(", "D:(", 1);
        assert_eq!(
            without_ai(&super::super::acl::get_path_dacl_sddl(&sandboxes).expect("restored sddl")),
            without_ai(&orig_sb_sddl),
            "sandbox_base SDDL must be restored"
        );
        assert!(
            !dacl_already_grants_sid(&ro_dir, tc.as_psid(), FILE_GENERIC_READ),
            "ro_dir root toolchain ACE must be removed"
        );
        assert!(
            !dacl_already_grants_sid(&prot_sub, tc.as_psid(), FILE_GENERIC_READ),
            "BUG-123: explicit descendant toolchain ACE on protected_sub must be removed"
        );
        assert!(
            !dacl_already_grants_sid(&prot_file, tc.as_psid(), FILE_GENERIC_READ),
            "BUG-123: explicit descendant toolchain ACE on protected_sub/secret.txt must be removed"
        );
        assert!(
            dacl_already_grants_sid(&ext_target, tc.as_psid(), FILE_GENERIC_READ),
            "BUG-123: revoke script must NOT follow NTFS junctions into external targets"
        );
        assert!(
            !stale_lock.exists(),
            "BUG-123: stale unlocked oxideswarm.task.*.lock must be removed after clean revoke"
        );

        let _ = revoke_toolchain_sid_on_tree(&ext_target, tc.as_psid());
    }

    /// BUG-123 regression: Rust's `std::env::temp_dir()` (`GetTempPathW`) checks `%TMP%` before
    /// `%TEMP%`, so `revoke-isolation-acls.ps1` must detect held `oxideswarm.task.*.lock` files
    /// in `%TMP%` even when `%TMP%` differs from `%TEMP%`, refusing with exit 2 and leaving the
    /// manifest untouched until the lock is released.
    #[test]
    fn test_bug123_ps1_revoke_detects_held_lock_in_tmp_when_tmp_differs_from_temp() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let script = workspace_root
            .join("windows")
            .join("revoke-isolation-acls.ps1");

        let tmp = tempfile::tempdir().expect("tempdir");
        let tmp_a = tmp.path().join("tmp_a");
        let tmp_b = tmp.path().join("tmp_b");
        let target_dir = tmp.path().join("target_dir");
        let isolated_local = tmp.path().join("localappdata");
        std::fs::create_dir_all(&tmp_a).expect("mkdir tmp_a");
        std::fs::create_dir_all(&tmp_b).expect("mkdir tmp_b");
        std::fs::create_dir_all(&target_dir).expect("mkdir target_dir");
        std::fs::create_dir_all(isolated_local.join("Packages")).expect("mkdir Packages");

        let manifest = tmp.path().join("windows_acl_grants.txt");
        let norm_target = normalize_win_path(&target_dir)
            .to_string_lossy()
            .into_owned();
        std::fs::write(&manifest, format!("{norm_target}\n")).expect("seed manifest");

        let lock_path = tmp_a.join("oxideswarm.task.b123live.lock");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(&lock_path)
            .expect("open exclusive lock in TMP");

        let busy_out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&manifest)
            .env("TMP", &tmp_a)
            .env("TEMP", &tmp_b)
            .env("LOCALAPPDATA", &isolated_local)
            .env("OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT", tmp.path())
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("run revoke while lock held in TMP");
        assert_eq!(
            busy_out.status.code(),
            Some(2),
            "BUG-123: revoke must exit 2 when lock is held in %TMP% (even when %TEMP% differs)\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&busy_out.stdout),
            String::from_utf8_lossy(&busy_out.stderr)
        );
        assert!(
            std::fs::read_to_string(&manifest)
                .expect("read manifest")
                .contains(&norm_target),
            "manifest must remain intact when revoke refuses due to active worker lock"
        );

        drop(held);

        let clean_out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&manifest)
            .env("TMP", &tmp_a)
            .env("TEMP", &tmp_b)
            .env("LOCALAPPDATA", &isolated_local)
            .env("OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT", tmp.path())
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("run revoke after lock released");
        assert!(
            clean_out.status.success(),
            "revoke must succeed once lock is released\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&clean_out.stdout),
            String::from_utf8_lossy(&clean_out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("read manifest after release"),
            "",
            "manifest must be emptied once lock is released"
        );
        assert!(
            !lock_path.exists(),
            "stale lock in %TMP% must be cleaned up after revoke"
        );
    }

    /// BUG-123 regression: `DeleteAppContainerProfile` in `windows/revoke-isolation-acls.ps1`
    /// must retry transient sharing violations (~2.5 s) and fail closed (exit 1, preserving the
    /// manifest) if a leftover `oxideswarm.task.*` profile still cannot be deleted after retries.
    #[test]
    fn test_bug123_ps1_revoke_retries_appcontainer_delete_and_fails_closed_when_locked() {
        use super::super::path::to_wide;
        use std::ffi::OsStr;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::Security::FreeSid;
        use windows_sys::Win32::Security::Isolation::{
            CreateAppContainerProfile, DeleteAppContainerProfile,
        };

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let script = workspace_root
            .join("windows")
            .join("revoke-isolation-acls.ps1");

        let real_local = PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA"));
        let prof_name = format!("oxideswarm.task.b123ac.{}", uuid::Uuid::new_v4().simple());
        let wide_prof = to_wide(OsStr::new(&prof_name));
        let wide_disp = to_wide(OsStr::new("OxideSwarm BUG-123 Test"));
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: `wide_prof` and `wide_disp` are live NUL-terminated UTF-16 buffers.
        let hr = unsafe {
            CreateAppContainerProfile(
                wide_prof.as_ptr(),
                wide_disp.as_ptr(),
                wide_disp.as_ptr(),
                std::ptr::null(),
                0,
                &mut sid,
            )
        };
        if !sid.is_null() {
            // SAFETY: `sid` was allocated by `CreateAppContainerProfile` and is freed once here.
            unsafe {
                FreeSid(sid);
            }
        }
        assert!(
            hr >= 0,
            "CreateAppContainerProfile({prof_name}) failed: 0x{hr:08x}"
        );

        let real_pkg_dir = real_local.join("Packages").join(&prof_name);
        let hold_dir = real_pkg_dir.join("AC").join("Temp");
        std::fs::create_dir_all(&hold_dir).expect("mkdir AC\\Temp");
        let hold_file = hold_dir.join("hold.lock");

        let tmp = tempfile::tempdir().expect("tempdir");
        let isolated_temp = tmp.path().join("temp");
        let fake_local = tmp.path().join("localappdata");
        let fake_pkg_dir = fake_local.join("Packages").join(&prof_name);
        std::fs::create_dir_all(&isolated_temp).expect("mkdir isolated_temp");
        std::fs::create_dir_all(&fake_pkg_dir).expect("mkdir fake_pkg_dir");

        let manifest = tmp.path().join("windows_acl_grants.txt");
        let dummy_target = tmp.path().join("dummy_dir");
        std::fs::create_dir_all(&dummy_target).expect("mkdir dummy_dir");
        let norm_dummy = normalize_win_path(&dummy_target)
            .to_string_lossy()
            .into_owned();
        std::fs::write(&manifest, format!("{norm_dummy}\n")).expect("seed manifest");

        // 1. Persistent sharing violation -> must fail closed (exit 1) and keep manifest!
        let hold_handle = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(&hold_file)
            .expect("lock AC\\Temp\\hold.lock");

        let fail_out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&manifest)
            .env("TEMP", &isolated_temp)
            .env("TMP", &isolated_temp)
            .env("LOCALAPPDATA", &fake_local)
            .env("OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT", tmp.path())
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("run revoke with locked AppContainer profile");
        drop(hold_handle);

        let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
        let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
        if fail_out.status.success() {
            // Ensure real profile is cleaned up before asserting failure on unfixed code.
            // SAFETY: `wide_prof` is a live NUL-terminated UTF-16 buffer.
            unsafe {
                let _ = DeleteAppContainerProfile(wide_prof.as_ptr());
            }
        }
        assert_eq!(
            fail_out.status.code(),
            Some(1),
            "BUG-123: revoke must exit 1 when DeleteAppContainerProfile fails\nstdout:\n{fail_stdout}\nstderr:\n{fail_stderr}"
        );
        assert!(
            std::fs::read_to_string(&manifest)
                .expect("read manifest after failed profile delete")
                .contains(&norm_dummy),
            "BUG-123: manifest must be preserved when DeleteAppContainerProfile fails"
        );

        // 2. Transient lock held past `Revoking *` stdout and released 250 ms later -> retry
        //    backoff must recover from the initial `ERROR_SHARING_VIOLATION` and empty manifest!
        use std::io::{BufRead, BufReader};
        let transient_handle = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(&hold_file)
            .expect("re-lock AC\\Temp\\hold.lock");

        let mut retry_child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(&manifest)
            .env("TEMP", &isolated_temp)
            .env("TMP", &isolated_temp)
            .env("LOCALAPPDATA", &fake_local)
            .env("OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT", tmp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn revoke with transient lock");

        let retry_stdout = retry_child.stdout.take().expect("retry stdout");
        let retry_stderr = retry_child.stderr.take().expect("retry stderr");
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut BufReader::new(retry_stderr), &mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });

        let mut reader = BufReader::new(retry_stdout);
        let mut all_retry_stdout = String::new();
        let mut raw_line = Vec::new();
        while reader.read_until(b'\n', &mut raw_line).unwrap_or(0) > 0 {
            let text = String::from_utf8_lossy(&raw_line);
            all_retry_stdout.push_str(&text);
            let reached = text.starts_with("Revoking *");
            raw_line.clear();
            if reached {
                break;
            }
        }
        // Hold the lock across the initial `DeleteAppContainerProfile` call, then release so
        // the script's retry loop succeeds.
        std::thread::sleep(std::time::Duration::from_millis(250));
        drop(transient_handle);

        while reader.read_until(b'\n', &mut raw_line).unwrap_or(0) > 0 {
            all_retry_stdout.push_str(&String::from_utf8_lossy(&raw_line));
            raw_line.clear();
        }
        let retry_status = retry_child.wait().expect("wait retry revoke");
        let all_retry_stderr = stderr_reader.join().expect("join retry stderr");

        // Always ensure real profile is removed even if test fails.
        if real_pkg_dir.exists() {
            // SAFETY: `wide_prof` is a live NUL-terminated UTF-16 buffer.
            unsafe {
                let _ = DeleteAppContainerProfile(wide_prof.as_ptr());
            }
        }

        assert!(
            retry_status.success(),
            "BUG-123: revoke must succeed via retry backoff once transient lock releases\nstdout:\n{all_retry_stdout}\nstderr:\n{all_retry_stderr}"
        );
        assert!(
            !real_pkg_dir.exists(),
            "BUG-123: real AppContainer profile must be deleted after retry"
        );
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("read manifest after retry"),
            "",
            "manifest must end empty after retry succeeds"
        );
    }

    fn run_revoke_script(
        manifest: &Path,
        tmp_var: &Path,
        temp_var: &Path,
        local: &Path,
        scope: &Path,
    ) -> std::process::Output {
        use std::os::windows::process::CommandExt;
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("windows")
            .join("revoke-isolation-acls.ps1");
        std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg("-ManifestPath")
            .arg(manifest)
            .env("TMP", tmp_var)
            .env("TEMP", temp_var)
            .env("LOCALAPPDATA", local)
            .env("OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT", scope)
            .stdin(std::process::Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .expect("run revoke-isolation-acls.ps1")
    }

    /// BUG-123: a manifest with an entry the script could not apply (here a path that is not
    /// there, such as an unplugged drive) is the only record of that grant and must survive.
    #[test]
    fn test_bug123_ps1_revoke_keeps_manifest_when_an_entry_is_skipped() {
        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let temp = tmp.path().join("temp");
        std::fs::create_dir_all(&temp).expect("mkdir temp");
        let manifest = tmp.path().join("windows_acl_grants.txt");
        let entry = format!("{}\n", tmp.path().join("not_mounted").display());
        std::fs::write(&manifest, &entry).expect("seed manifest");

        let out = run_revoke_script(&manifest, &temp, &temp, tmp.path(), tmp.path());
        assert!(out.status.success(), "script failed: {:?}", out.status);
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("read manifest"),
            entry,
            "a skipped entry must stay recorded"
        );
    }

    /// BUG-123: a folder the script cannot list may still hold an ACE, so the manifest stays.
    #[test]
    fn test_bug123_ps1_revoke_keeps_manifest_when_a_folder_cannot_be_listed() {
        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let temp = tmp.path().join("temp");
        let root = tmp.path().join("granted");
        let locked = root.join("locked");
        std::fs::create_dir_all(&temp).expect("mkdir temp");
        std::fs::create_dir_all(&locked).expect("mkdir locked");
        let manifest = tmp.path().join("windows_acl_grants.txt");
        let entry = format!("{}\n", root.display());
        std::fs::write(&manifest, &entry).expect("seed manifest");

        let sid = OwnedSid::current_user()
            .expect("user sid")
            .to_sid_string()
            .expect("sid string");
        let icacls = |verb: &str, ace: String| {
            std::process::Command::new("icacls.exe")
                .arg(&locked)
                .arg(verb)
                .arg(ace)
                .output()
                .expect("icacls")
                .status
        };
        assert!(icacls("/deny", format!("*{sid}:(RD)")).success());
        let out = run_revoke_script(&manifest, &temp, &temp, tmp.path(), tmp.path());
        let restored = icacls("/remove:d", format!("*{sid}"));

        assert!(restored.success(), "could not restore {}", locked.display());
        assert!(out.status.success(), "script failed: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("could not be examined"),
            "expected a warning:\n{stdout}"
        );
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("read manifest"),
            entry,
            "an unexamined folder must keep the manifest"
        );
    }

    /// BUG-123: a `%TMP%` that is a junction (redirected temp folder) must still be searched for
    /// held worker locks.
    #[test]
    fn test_bug123_ps1_revoke_detects_held_lock_through_redirected_tmp() {
        use std::os::windows::fs::OpenOptionsExt;

        let _guard = BUG52_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real_tmp");
        let link = tmp.path().join("tmp_junction");
        let other = tmp.path().join("temp");
        std::fs::create_dir_all(&real).expect("mkdir real");
        std::fs::create_dir_all(&other).expect("mkdir other");
        let mk = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .expect("mklink /J");
        assert!(mk.status.success(), "mklink /J failed: {:?}", mk.status);
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(real.join("oxideswarm.task.b123junc.lock"))
            .expect("hold lock");
        let manifest = tmp.path().join("windows_acl_grants.txt");

        let out = run_revoke_script(&manifest, &link, &other, tmp.path(), tmp.path());
        let _ = std::fs::remove_dir(&link);
        assert_eq!(
            out.status.code(),
            Some(2),
            "held lock behind a redirected %TMP% must refuse the run: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[cfg(test)]
mod bug79_tests {
    use super::*;
    use crate::isolation::HostDirs;
    use std::process::{Command, Stdio};

    fn create_junction(link: &Path, target: &Path) {
        let status = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("spawn cmd /C mklink /J");
        assert!(status.success(), "mklink /J failed: {status:?}");
    }

    #[test]
    fn bug79_validate_sandbox_base_refuses_reparse_point_ancestor_and_child_junctions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_home = tmp.path().join("fake_home");
        std::fs::create_dir_all(&fake_home).unwrap();
        let host = HostDirs::from_home(fake_home.clone(), None, None);

        // 1. Direct NTFS junction as `sandbox_base` must be refused.
        let real_outside = tmp.path().join("real_outside");
        std::fs::create_dir_all(&real_outside).unwrap();
        let linked_base = tmp.path().join("linked_sandbox_base");
        create_junction(&linked_base, &real_outside);
        let err = validate_sandbox_base_safe(&linked_base, &host)
            .expect_err("direct junction sandbox_base must be refused");
        assert!(
            err.contains("reparse point") || err.contains("junction"),
            "unexpected error for linked sandbox_base: {err}"
        );

        // 2. Junction ancestor under `host.user_home` (`fake_home/.oxideswarm` -> `real_outside`)
        //    must be refused before DACL rewrite.
        let linked_ox = fake_home.join(".oxideswarm");
        create_junction(&linked_ox, &real_outside);
        let nested_under_junction = linked_ox.join("sandboxes");
        let err = validate_sandbox_base_safe(&nested_under_junction, &host)
            .expect_err("junction ancestor under user_home must be refused");
        assert!(
            err.contains("reparse point") || err.contains("junction"),
            "unexpected error for junction ancestor: {err}"
        );

        // 3. Real `sandbox_base` containing an NTFS junction child (`cache` -> `real_outside`)
        //    must be refused.
        let clean_base = tmp.path().join("clean_sandbox_base");
        std::fs::create_dir_all(&clean_base).unwrap();
        let linked_cache = clean_base.join("cache");
        create_junction(&linked_cache, &real_outside);
        let err = validate_sandbox_base_safe(&clean_base, &host)
            .expect_err("junction child inside sandbox_base must be refused");
        assert!(
            err.contains("reparse point") || err.contains("junction"),
            "unexpected error for junction child: {err}"
        );
        std::fs::remove_dir(&linked_cache).unwrap();

        // 4. Real `sandbox_base` with real `cache` and UUID entry passes.
        std::fs::create_dir_all(clean_base.join("cache")).unwrap();
        std::fs::create_dir_all(clean_base.join(uuid::Uuid::new_v4().to_string())).unwrap();
        validate_sandbox_base_safe(&clean_base, &host)
            .expect("clean sandbox_base with real cache and UUID dir must pass");
    }

    #[test]
    fn bug79_read_manifest_shared_locked_refuses_directory_and_junction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_target = tmp.path().join("manifest_dir");
        std::fs::create_dir_all(&dir_target).unwrap();

        let dir_err = read_manifest_shared_locked(&dir_target)
            .expect_err("directory manifest path must be refused");
        assert_eq!(
            dir_err.kind(),
            io::ErrorKind::InvalidInput,
            "expected InvalidInput for directory manifest, got: {dir_err:?}"
        );

        let linked_manifest = tmp.path().join("linked_manifest");
        create_junction(&linked_manifest, &dir_target);
        let link_err = read_manifest_shared_locked(&linked_manifest)
            .expect_err("junction manifest path must be refused");
        assert_eq!(
            link_err.kind(),
            io::ErrorKind::InvalidInput,
            "expected InvalidInput for junction manifest, got: {link_err:?}"
        );
    }
}
