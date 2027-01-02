//! Private files on Windows (SEC-9, design 0047).
//!
//! On Unix a file that holds key material is created with mode 0600. On Windows a new file
//! inherits the DACL of its directory, and a user's home commonly grants `Everyone` and
//! `BUILTIN\Users` read access with inheritance, so the cluster secret and the master P2P key were
//! readable by every local account. This module closes that gap:
//!
//! * [`create_private_new`] creates a file whose DACL is *protected* (no inherited entries) and
//!   grants full control only to the current user, `SYSTEM` and `BUILTIN\Administrators`. The
//!   descriptor is passed to `CreateFileW`, so the file never exists with a wider DACL.
//! * [`create_private_dir_all`] does the same for a directory that holds such files.
//! * [`warn_if_readable_by_others`] logs a warning, with the `icacls` command that fixes it, when
//!   an existing file grants access to anyone else.
//!
//! The decision logic ([`open_grants`], [`private_sddl`], [`open_acl_warning`]) is pure and builds
//! on every platform; only the functions that call Win32 are `#[cfg(windows)]`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// `SYSTEM`.
pub const SID_SYSTEM: &str = "S-1-5-18";
/// `BUILTIN\Administrators`.
pub const SID_ADMINISTRATORS: &str = "S-1-5-32-544";
/// `NT SERVICE\TrustedInstaller` (owns Windows system roots such as `C:\` and `C:\Windows`).
pub const SID_TRUSTED_INSTALLER: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
/// `CREATOR OWNER`.
pub const SID_CREATOR_OWNER: &str = "S-1-3-0";
/// `OWNER RIGHTS`.
pub const SID_OWNER_RIGHTS: &str = "S-1-3-4";
/// `Everyone`.
pub const SID_EVERYONE: &str = "S-1-1-0";
/// `NT AUTHORITY\NETWORK`.
pub const SID_NETWORK: &str = "S-1-5-2";
/// `NT AUTHORITY\INTERACTIVE`.
pub const SID_INTERACTIVE: &str = "S-1-5-4";
/// `NT AUTHORITY\ANONYMOUS LOGON`.
pub const SID_ANONYMOUS_LOGON: &str = "S-1-5-7";
/// `NT AUTHORITY\Authenticated Users`.
pub const SID_AUTHENTICATED_USERS: &str = "S-1-5-11";
/// `BUILTIN\Users`.
pub const SID_USERS: &str = "S-1-5-32-545";
/// `BUILTIN\Guests`.
pub const SID_GUESTS: &str = "S-1-5-32-546";
/// `BUILTIN\Remote Desktop Users`.
pub const SID_REMOTE_DESKTOP_USERS: &str = "S-1-5-32-555";
/// `ALL APPLICATION PACKAGES`.
pub const SID_ALL_APP_PACKAGES: &str = "S-1-15-2-1";

/// `INHERIT_ONLY_ACE` (`ACE_HEADER.AceFlags`): the ACE propagates to children when inheritance is
/// enabled, and does not grant access to the directory itself.
pub const ACE_FLAG_INHERIT_ONLY: u8 = 0x08;
/// `INHERITED_ACE` (`ACE_HEADER.AceFlags`): the ACE was inherited from a parent object rather than
/// set explicitly on this object; `icacls /inheritance:r` removes all such ACEs.
pub const ACE_FLAG_INHERITED: u8 = 0x10;

/// Access-mask bits that make an entry a problem for a private file: read, write, append, change
/// the DACL, take ownership, or generic read/write/all (`GENERIC_EXECUTE`-only and
/// `FILE_READ_EA`-only are ignored).
const SENSITIVE_MASK: u32 = 0x0000_0001 // FILE_READ_DATA / FILE_LIST_DIRECTORY
    | 0x0000_0002 // FILE_WRITE_DATA
    | 0x0000_0004 // FILE_APPEND_DATA
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000 // GENERIC_WRITE
    | 0x8000_0000; // GENERIC_READ

/// Write-class directory access bits that let a foreign account pre-create, replace, delete, or
/// re-permission entries inside a private task directory.
pub const DIR_WRITE_MASK: u32 = 0x0000_0002 // FILE_ADD_FILE / FILE_WRITE_DATA
    | 0x0000_0004 // FILE_ADD_SUBDIRECTORY / FILE_APPEND_DATA
    | 0x0000_0010 // FILE_WRITE_EA
    | 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000; // GENERIC_WRITE

/// Read-class directory access bits that let a foreign account list or read entries inside a
/// private task directory (`GENERIC_EXECUTE`-only, `FILE_READ_EA`-only, and FEAT-3d's
/// traverse-only `0x0010_00A0` are ignored).
pub const DIR_READ_MASK: u32 = 0x0000_0001 // FILE_LIST_DIRECTORY / FILE_READ_DATA
    | 0x8000_0000; // GENERIC_READ

/// Access-mask bits that let a trustee list, create, delete, or change entries in a private task
/// directory. Leaves out traverse-only (`FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE` =
/// `0x0010_00A0`), `GENERIC_EXECUTE`-only (`0x2000_0000`), and `FILE_READ_EA`-only (`0x0000_0008`).
const DIR_SENSITIVE_MASK: u32 = DIR_WRITE_MASK | DIR_READ_MASK;

/// Rights on an ancestor directory below the drive root that would let another account rename,
/// delete, or re-permission the ancestor and swap the private root beneath it.
pub const ANCESTOR_RENAME_MASK: u32 = 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000; // GENERIC_ALL

/// Rights on the drive root itself that would let another account delete child folders or change
/// the drive root's permissions.
pub const DRIVE_ROOT_UNSAFE_MASK: u32 = 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000; // GENERIC_ALL

/// One allow entry extracted from a DACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaclAce {
    /// The trustee as an SDDL string SID (`S-1-5-...`).
    pub sid: String,
    /// The access mask the entry allows.
    pub mask: u32,
    /// `ACE_HEADER.AceFlags` (for example `INHERIT_ONLY_ACE` = `0x08`).
    pub flags: u8,
}

/// The SDDL text of the protected descriptor: full control for `user_sid`, `SYSTEM` and
/// `BUILTIN\Administrators`, nothing inherited. A directory's entries also flow to the files and
/// subdirectories created in it.
pub fn private_sddl(user_sid: &str, directory: bool) -> String {
    let flags = if directory { "OICI" } else { "" };
    format!("D:P(A;{flags};FA;;;{user_sid})(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)")
}

/// True when `owner_sid` is `current_user_sid`, `SYSTEM` (`S-1-5-18`) or `BUILTIN\Administrators`
/// (`S-1-5-32-544`).
pub fn is_trusted_owner_sid(owner_sid: &str, current_user_sid: &str) -> bool {
    owner_sid.eq_ignore_ascii_case(current_user_sid)
        || owner_sid.eq_ignore_ascii_case(SID_SYSTEM)
        || owner_sid.eq_ignore_ascii_case(SID_ADMINISTRATORS)
}

/// True when `owner_sid` is trusted to own an ancestor directory on the way to a private root:
/// `current_user_sid`, `SYSTEM`, `BUILTIN\Administrators`, or `NT SERVICE\TrustedInstaller`
/// (which owns `C:\` on Windows 11).
pub fn is_trusted_ancestor_owner_sid(owner_sid: &str, current_user_sid: &str) -> bool {
    is_trusted_owner_sid(owner_sid, current_user_sid)
        || owner_sid.eq_ignore_ascii_case(SID_TRUSTED_INSTALLER)
}

/// The SIDs in `aces` that are granted access to a private file and are not `current_user_sid`,
/// `SYSTEM` or `BUILTIN\Administrators`. Deny entries are not passed in, and a SID appears once.
pub fn open_grants(aces: &[DaclAce], current_user_sid: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ace in aces {
        if ace.mask & SENSITIVE_MASK == 0 {
            continue;
        }
        if !is_trusted_owner_sid(&ace.sid, current_user_sid)
            && !out.iter().any(|s| s.eq_ignore_ascii_case(&ace.sid))
        {
            out.push(ace.sid.clone());
        }
    }
    out
}

fn dir_grants_matching(aces: &[DaclAce], current_user_sid: &str, mask: u32) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ace in aces {
        if ace.mask & mask == 0 {
            continue;
        }
        let allowed = is_trusted_owner_sid(&ace.sid, current_user_sid)
            || ace.sid.eq_ignore_ascii_case(SID_CREATOR_OWNER)
            || ace.sid.eq_ignore_ascii_case(SID_OWNER_RIGHTS);
        if !allowed && !out.iter().any(|s| s.eq_ignore_ascii_case(&ace.sid)) {
            out.push(ace.sid.clone());
        }
    }
    out
}

/// Foreign SIDs in `aces` granted any write-class right (`DIR_WRITE_MASK`) on a task directory or
/// its children.
pub fn dir_write_grants(aces: &[DaclAce], current_user_sid: &str) -> Vec<String> {
    dir_grants_matching(aces, current_user_sid, DIR_WRITE_MASK)
}

/// Foreign SIDs in `aces` granted read/list access (`DIR_READ_MASK`) on a task directory or its
/// children.
pub fn dir_read_grants(aces: &[DaclAce], current_user_sid: &str) -> Vec<String> {
    dir_grants_matching(aces, current_user_sid, DIR_READ_MASK)
}

/// The SIDs in `aces` granted sensitive directory access (`DIR_SENSITIVE_MASK`) that are not
/// `current_user_sid`, `SYSTEM`, `BUILTIN\Administrators`, `CREATOR OWNER` (`S-1-3-0`) or
/// `OWNER RIGHTS` (`S-1-3-4`), each once. Catches broad groups (`Everyone`, `BUILTIN\Users`,
/// `Authenticated Users`, `INTERACTIVE`, `BUILTIN\Guests`, `Domain Users`, `NETWORK`,
/// `ANONYMOUS LOGON`, `Remote Desktop Users`, `ALL APPLICATION PACKAGES`) as well as any other
/// local or domain user SID, while ignoring traverse-only isolation ACEs (`0x0010_00A0`),
/// `GENERIC_EXECUTE`-only, and `FILE_READ_EA`-only grants.
pub fn dir_open_grants(aces: &[DaclAce], current_user_sid: &str) -> Vec<String> {
    dir_grants_matching(aces, current_user_sid, DIR_SENSITIVE_MASK)
}

/// Foreign SIDs granted any of `mask` directly on an ancestor directory (`INHERIT_ONLY_ACE`
/// entries are ignored because they do not grant rights on the ancestor itself and do not cross a
/// protected `D:P` boundary).
pub fn ancestor_unsafe_grants(aces: &[DaclAce], current_user_sid: &str, mask: u32) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ace in aces {
        if ace.flags & ACE_FLAG_INHERIT_ONLY != 0 {
            continue;
        }
        if ace.mask & mask == 0 {
            continue;
        }
        let allowed = is_trusted_ancestor_owner_sid(&ace.sid, current_user_sid)
            || ace.sid.eq_ignore_ascii_case(SID_CREATOR_OWNER)
            || ace.sid.eq_ignore_ascii_case(SID_OWNER_RIGHTS);
        if !allowed && !out.iter().any(|s| s.eq_ignore_ascii_case(&ace.sid)) {
            out.push(ace.sid.clone());
        }
    }
    out
}

/// A readable name for well-known SIDs (and `Domain Users`), the SID itself otherwise.
pub fn sid_label(sid: &str) -> String {
    if sid.eq_ignore_ascii_case(SID_SYSTEM) {
        return "SYSTEM".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_ADMINISTRATORS) {
        return "BUILTIN\\Administrators".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_TRUSTED_INSTALLER) {
        return "NT SERVICE\\TrustedInstaller".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_EVERYONE) {
        return "Everyone".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_USERS) {
        return "BUILTIN\\Users".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_AUTHENTICATED_USERS) {
        return "Authenticated Users".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_INTERACTIVE) {
        return "INTERACTIVE".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_GUESTS) {
        return "BUILTIN\\Guests".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_NETWORK) {
        return "NETWORK".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_ANONYMOUS_LOGON) {
        return "ANONYMOUS LOGON".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_REMOTE_DESKTOP_USERS) {
        return "BUILTIN\\Remote Desktop Users".to_string();
    }
    if sid.eq_ignore_ascii_case(SID_ALL_APP_PACKAGES) {
        return "ALL APPLICATION PACKAGES".to_string();
    }
    let upper = sid.to_ascii_uppercase();
    if upper.starts_with("S-1-5-21-") && upper.ends_with("-513") {
        return format!("Domain Users ({sid})");
    }
    sid.to_string()
}

fn append_icacls_remove_args(cmd: &mut String, offenders: &[String], user_sid: &str) {
    let remove_args: Vec<String> = offenders
        .iter()
        .filter(|s| !is_trusted_owner_sid(s, user_sid))
        .map(|s| format!("\"*{s}\""))
        .collect();
    if !remove_args.is_empty() {
        cmd.push_str(" /remove:g ");
        cmd.push_str(&remove_args.join(" "));
    }
}

/// Filters `offenders` to non-trusted SIDs that appear on at least one non-inherited ACE
/// (`ace.flags & ACE_FLAG_INHERITED == 0`). Inherited-only ACEs are stripped automatically by
/// `icacls /inheritance:r` and need not (and for unresolvable SIDs, must not) be passed to
/// `/remove:g`.
pub fn explicit_offending_sids(
    aces: &[DaclAce],
    offenders: &[String],
    user_sid: &str,
) -> Vec<String> {
    offenders
        .iter()
        .filter(|sid| !is_trusted_owner_sid(sid, user_sid))
        .filter(|sid| {
            aces.iter()
                .any(|ace| ace.flags & ACE_FLAG_INHERITED == 0 && ace.sid.eq_ignore_ascii_case(sid))
        })
        .cloned()
        .collect()
}

fn build_icacls_private_command(
    path: &Path,
    explicit_offenders: &[String],
    user_sid: &str,
    directory: bool,
    is_resolvable: impl Fn(&str) -> bool,
) -> String {
    let grant_suffix = if directory { ":(OI)(CI)F" } else { ":F" };
    let mut base = format!(
        "icacls \"{path}\" /inheritance:r /grant:r \"*{user_sid}{grant_suffix}\" \
         \"*S-1-5-18{grant_suffix}\" \"*S-1-5-32-544{grant_suffix}\"",
        path = path.display(),
    );
    let explicit: Vec<String> = explicit_offenders
        .iter()
        .filter(|s| !is_trusted_owner_sid(s, user_sid))
        .cloned()
        .collect();
    if explicit.iter().any(|s| !is_resolvable(s)) {
        // `/remove:g "*<sid>"` exits 1332 (`ERROR_NONE_MAPPED`) when any explicit SID fails
        // `LookupAccountSidW`. `/reset` replaces the explicit DACL with inherited ACEs without
        // name/SID lookup, and `/inheritance:r /grant:r` then locks it cleanly (BUG-39).
        return format!("icacls \"{path}\" /reset && {base}", path = path.display());
    }
    append_icacls_remove_args(&mut base, &explicit, user_sid);
    base
}

/// Locale-independent `icacls` command that locks `path` (a file) to `user_sid`, `SYSTEM` and
/// `Administrators`, removing any explicit grants to `offenders`.
pub fn icacls_private_file_command(path: &Path, offenders: &[String], user_sid: &str) -> String {
    icacls_private_file_command_with_resolver(path, offenders, user_sid, |_| true)
}

/// Like [`icacls_private_file_command`], using `is_resolvable` to fall back to `icacls /reset &&`
/// when any explicit offender SID does not resolve via `LookupAccountSidW` (`ERROR_NONE_MAPPED`).
pub fn icacls_private_file_command_with_resolver(
    path: &Path,
    explicit_offenders: &[String],
    user_sid: &str,
    is_resolvable: impl Fn(&str) -> bool,
) -> String {
    build_icacls_private_command(path, explicit_offenders, user_sid, false, is_resolvable)
}

/// Builds the private-file `icacls` remedy from parsed DACL ACEs, omitting inherited-only SIDs
/// from `/remove:g` and falling back to `/reset &&` when an explicit offending SID does not
/// resolve.
pub fn icacls_private_file_command_for_aces(
    path: &Path,
    aces: &[DaclAce],
    offenders: &[String],
    user_sid: &str,
    is_resolvable: impl Fn(&str) -> bool,
) -> String {
    let explicit = explicit_offending_sids(aces, offenders, user_sid);
    build_icacls_private_command(path, &explicit, user_sid, false, is_resolvable)
}

/// Locale-independent `icacls` command that locks `path` (a directory) to `user_sid`, `SYSTEM` and
/// `Administrators` with `(OI)(CI)F`, removing any explicit grants to `offenders`.
pub fn icacls_private_dir_command(path: &Path, offenders: &[String], user_sid: &str) -> String {
    icacls_private_dir_command_with_resolver(path, offenders, user_sid, |_| true)
}

/// Like [`icacls_private_dir_command`], using `is_resolvable` to fall back to `icacls /reset &&`
/// when any explicit offender SID does not resolve via `LookupAccountSidW` (`ERROR_NONE_MAPPED`).
pub fn icacls_private_dir_command_with_resolver(
    path: &Path,
    explicit_offenders: &[String],
    user_sid: &str,
    is_resolvable: impl Fn(&str) -> bool,
) -> String {
    build_icacls_private_command(path, explicit_offenders, user_sid, true, is_resolvable)
}

/// Builds the private-directory `icacls` remedy from parsed DACL ACEs, omitting inherited-only
/// SIDs from `/remove:g` and falling back to `/reset &&` when an explicit offending SID does not
/// resolve.
pub fn icacls_private_dir_command_for_aces(
    path: &Path,
    aces: &[DaclAce],
    offenders: &[String],
    user_sid: &str,
    is_resolvable: impl Fn(&str) -> bool,
) -> String {
    let explicit = explicit_offending_sids(aces, offenders, user_sid);
    build_icacls_private_command(path, &explicit, user_sid, true, is_resolvable)
}

/// The warning for a private file whose DACL grants access to `offenders`, with a
/// locale-independent `icacls` command that disables inheritance, grants full control to
/// `*<user_sid>`, `*S-1-5-18` and `*S-1-5-32-544`, and removes explicit grants to `offenders`.
/// `None` when `offenders` is empty.
pub fn open_acl_warning(
    path: &Path,
    what: &str,
    offenders: &[String],
    user_sid: &str,
) -> Option<String> {
    if offenders.is_empty() {
        return None;
    }
    let who: Vec<String> = offenders.iter().map(|s| sid_label(s)).collect();
    let cmd = icacls_private_file_command(path, offenders, user_sid);
    Some(format!(
        "{what} '{path}' is accessible by other accounts ({who}); to make it private run: {cmd}",
        path = path.display(),
        who = who.join(", "),
    ))
}

/// Like [`open_acl_warning`], using `aces` and `is_resolvable` so inherited-only SIDs and
/// unresolvable explicit SIDs never cause `icacls /remove:g` to exit `1332` (`ERROR_NONE_MAPPED`).
pub fn open_acl_warning_for_aces(
    path: &Path,
    what: &str,
    aces: &[DaclAce],
    offenders: &[String],
    user_sid: &str,
    is_resolvable: impl Fn(&str) -> bool,
) -> Option<String> {
    if offenders.is_empty() {
        return None;
    }
    let who: Vec<String> = offenders.iter().map(|s| sid_label(s)).collect();
    let cmd = icacls_private_file_command_for_aces(path, aces, offenders, user_sid, is_resolvable);
    Some(format!(
        "{what} '{path}' is accessible by other accounts ({who}); to make it private run: {cmd}",
        path = path.display(),
        who = who.join(", "),
    ))
}

/// Like [`open_acl_warning_for_aces`] for a directory `what` (for example "members directory"):
/// the `icacls` command it names grants `(OI)(CI)` so the files inside keep working after the
/// fix. `None` when `offenders` is empty.
pub fn open_acl_dir_warning_for_aces(
    path: &Path,
    what: &str,
    aces: &[DaclAce],
    offenders: &[String],
    user_sid: &str,
    is_resolvable: impl Fn(&str) -> bool,
) -> Option<String> {
    if offenders.is_empty() {
        return None;
    }
    let who: Vec<String> = offenders.iter().map(|s| sid_label(s)).collect();
    let cmd = icacls_private_dir_command_for_aces(path, aces, offenders, user_sid, is_resolvable);
    Some(format!(
        "{what} '{path}' is accessible by other accounts ({who}); to make it private run: {cmd}",
        path = path.display(),
        who = who.join(", "),
    ))
}

/// The warning for an existing task directory whose DACL grants read access to `offenders`, with a
/// locale-independent `icacls` command using `*<user_sid>`, `*S-1-5-18`, `*S-1-5-32-544` and
/// `/remove:g` for each offender. `None` when `offenders` is empty.
pub fn open_dir_acl_warning(path: &Path, offenders: &[String], user_sid: &str) -> Option<String> {
    if offenders.is_empty() {
        return None;
    }
    let who: Vec<String> = offenders.iter().map(|s| sid_label(s)).collect();
    let cmd = icacls_private_dir_command(path, offenders, user_sid);
    Some(format!(
        "'{path}' lets other accounts ({who}) read task files; to make it private run: {cmd}",
        path = path.display(),
        who = who.join(", "),
    ))
}

/// Like [`open_dir_acl_warning`], using `aces` and `is_resolvable` so inherited-only SIDs and
/// unresolvable explicit SIDs never cause `icacls /remove:g` to exit `1332` (`ERROR_NONE_MAPPED`).
pub fn open_dir_acl_warning_for_aces(
    path: &Path,
    aces: &[DaclAce],
    offenders: &[String],
    user_sid: &str,
    is_resolvable: impl Fn(&str) -> bool,
) -> Option<String> {
    if offenders.is_empty() {
        return None;
    }
    let who: Vec<String> = offenders.iter().map(|s| sid_label(s)).collect();
    let cmd = icacls_private_dir_command_for_aces(path, aces, offenders, user_sid, is_resolvable);
    Some(format!(
        "'{path}' lets other accounts ({who}) read task files; to make it private run: {cmd}",
        path = path.display(),
        who = who.join(", "),
    ))
}

/// `FILE_PERSISTENT_ACLS` in the file-system flags of `GetVolumeInformationW`: the volume keeps the
/// permissions (ACLs) set on its files. NTFS and ReFS set it; FAT32 and exFAT do not.
pub const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;

/// Whether a volume whose file-system flags are `fs_flags` keeps file permissions (BUG-24, design
/// 0085). On a volume without them every file grants full control to everyone, whatever a program
/// sets, so a private file can never be private there.
pub fn volume_keeps_permissions(fs_flags: u32) -> bool {
    fs_flags & FILE_PERSISTENT_ACLS != 0
}

/// The message for a private file or directory (`what`, for example "state directory") on a volume
/// that keeps no permissions. It names the file system and asks for an NTFS directory; it never
/// suggests `icacls`, which cannot work there.
pub fn no_permissions_volume_message(path: &Path, what: &str, fs_name: &str) -> String {
    let fs = if fs_name.trim().is_empty() {
        "unknown".to_string()
    } else {
        fs_name.trim().to_string()
    };
    format!(
        "{what} '{path}' is on a file system that keeps no file permissions ({fs}), so every \
         account on this machine could read or replace it; use a directory on an NTFS drive instead",
        path = path.display(),
    )
}

/// Records `path` in the process-wide warned-paths set and returns `true` the first time `path` is
/// seen in this process (`false` on subsequent calls for the same path).
pub fn claim_warning_for_path(path: &Path) -> bool {
    static WARNED_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let key = {
        #[cfg(windows)]
        {
            let trimmed = abs
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_lowercase();
            PathBuf::from(trimmed)
        }
        #[cfg(not(windows))]
        {
            abs
        }
    };
    WARNED_PATHS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key)
}

#[cfg(windows)]
pub use win::{
    create_or_open_private_dir_all, create_or_open_private_dir_all_with_hooks,
    create_private_dir_all, create_private_new, current_user_sid, ensure_volume_keeps_permissions,
    inspect_dir_security_no_follow, is_handle_trusted_owner, is_path_trusted_owner_no_follow,
    open_acl_or_volume_message, open_acl_or_volume_message_for_aces,
    open_dir_acl_or_volume_message_for_aces, open_private_append, read_dacl, sid_is_resolvable,
    volume_info, warn_if_readable_by_others, write_private_replace, write_private_replace_durable,
    DirSecuritySnapshot, PrivateDirOutcome,
};

/// Opens (or creates) `path` for appending with owner-only permissions (`0600` inside a `0700`
/// parent directory on Unix), refusing symbolic links.
#[cfg(not(windows))]
pub fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    use std::fs::OpenOptions;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if std::fs::symlink_metadata(parent).is_ok_and(|m| crate::fs_safety::is_link_or_reparse(&m))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to follow symlinked log directory {}",
                    parent.display()
                ),
            ));
        }
        #[cfg(unix)]
        {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(parent)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(parent)?;
        }
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| crate::fs_safety::is_link_or_reparse(&m)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to follow symlinked log file {}", path.display()),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
}

/// Builds a process- and call-unique sibling temp path for atomic replacement in the same
/// directory so concurrent writers in the same process never collide on NTFS.
#[cfg(any(windows, test))]
fn private_replace_temp_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "private".to_string());
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()))
}

/// Refuses `path` when its volume keeps no file permissions (BUG-24). Unix: not checked (design
/// 0085 lists it as not covered); always `Ok`.
#[cfg(not(windows))]
pub fn ensure_volume_keeps_permissions(_path: &Path, _what: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
mod win {
    use super::{
        claim_warning_for_path, is_trusted_owner_sid, no_permissions_volume_message,
        open_acl_dir_warning_for_aces, open_acl_warning, open_acl_warning_for_aces, open_grants,
        private_sddl, volume_keeps_permissions, DaclAce, FILE_PERSISTENT_ACLS,
    };
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        ConvertStringSidToSidW, GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1,
        SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, GetLengthSid, GetSecurityDescriptorControl,
        GetTokenInformation, IsValidSid, LookupAccountSidW, TokenUser, ACE_HEADER, ACL,
        ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SE_DACL_PROTECTED, SID_NAME_USE,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, GetFileInformationByHandle, GetVolumeInformationByHandleW,
        MoveFileExW, BY_HANDLE_FILE_INFORMATION, CREATE_NEW, FILE_APPEND_DATA,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x00;
    const ACCESS_ALLOWED_COMPOUND_ACE_TYPE: u8 = 0x04;
    const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 0x05;
    const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 0x09;
    const ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE: u8 = 0x0B;

    const ACE_OBJECT_TYPE_PRESENT: u32 = 0x0000_0001;
    const ACE_INHERITED_OBJECT_TYPE_PRESENT: u32 = 0x0000_0002;
    const GUID_BYTES: usize = 16;
    const SID_MAX_SUB_AUTHORITIES: usize = 15;

    /// `Everyone`: what a NULL DACL (no protection at all) amounts to.
    const FULL_ACCESS: u32 = 0x001F_01FF;

    /// Whether [`create_or_open_private_dir_all`] created the target directory itself or found an
    /// existing file-system entry there (including when another creator won a race).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PrivateDirOutcome {
        /// `CreateDirectoryW` created the directory with the protected owner-only descriptor.
        Created,
        /// An entry already existed at the path before or during `CreateDirectoryW`.
        Existing,
    }

    /// Security and volume attributes of a directory (or file/reparse point at its path), read by
    /// handle with `FILE_FLAG_OPEN_REPARSE_POINT` so links and junctions are never followed.
    #[derive(Debug)]
    pub struct DirSecuritySnapshot {
        /// `FILE_ATTRIBUTE_REPARSE_POINT` is set (every reparse tag: junction, symbolic link,
        /// mount point, OneDrive/Cloud Files placeholder, NTFS dedup, WOF).
        pub is_reparse_point: bool,
        /// `FILE_ATTRIBUTE_DIRECTORY` is set.
        pub is_dir: bool,
        /// Whether `FILE_PERSISTENT_ACLS` is reported by `GetVolumeInformationByHandleW` (or the
        /// OS error if `GetVolumeInformationByHandleW` itself failed).
        pub persistent_acls: io::Result<bool>,
        /// Owner SID (`S-1-5-...`) from `OWNER_SECURITY_INFORMATION`.
        pub owner_sid: io::Result<String>,
        /// `(aces, protected)` from `DACL_SECURITY_INFORMATION`.
        pub dacl: io::Result<(Vec<DaclAce>, bool)>,
    }

    /// Owns a Win32 `HANDLE` and closes it on drop.
    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is an open Win32 handle owned exclusively by `OwnedHandle`.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// Owns a buffer allocated by the system with `LocalAlloc`.
    struct LocalBuf(*mut c_void);

    impl Drop for LocalBuf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer came from a Win32 call documented to allocate with
                // `LocalAlloc`, and it is freed exactly once, here.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut v: Vec<u16> = path.as_os_str().encode_wide().collect();
        if v.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains a NUL character",
            ));
        }
        v.push(0);
        Ok(v)
    }

    /// # Safety
    /// `sid` must point to a valid Win32 `SID` allocation for the duration of this call.
    unsafe fn sid_to_string(sid: PSID) -> io::Result<String> {
        let mut raw: *mut u16 = null_mut();
        // SAFETY: caller guarantees `sid` is a valid SID; `raw` receives a system allocation freed below.
        if unsafe { ConvertSidToStringSidW(sid, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _guard = LocalBuf(raw.cast());
        let mut len = 0;
        // SAFETY: `raw` is a NUL-terminated wide string returned by `ConvertSidToStringSidW`.
        while unsafe { *raw.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` elements were just read from the same allocation.
        let slice = unsafe { std::slice::from_raw_parts(raw, len) };
        Ok(String::from_utf16_lossy(slice))
    }

    fn query_current_user_sid() -> io::Result<String> {
        let mut token: HANDLE = null_mut();
        // SAFETY: the pseudo handle of the current process is valid; `token` is closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = (|| {
            let mut needed = 0u32;
            // SAFETY: a size query with a null buffer; failure with the needed size is expected.
            unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed) };
            if needed == 0 {
                return Err(io::Error::last_os_error());
            }
            // u64 elements keep the buffer aligned for TOKEN_USER.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            // SAFETY: `buf` holds at least `needed` bytes.
            if unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    buf.as_mut_ptr().cast(),
                    needed,
                    &mut needed,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the buffer now holds a TOKEN_USER whose SID points into the same buffer.
            let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
            // SAFETY: `sid` points to a valid SID inside `buf`, which stays live through this call.
            unsafe { sid_to_string(sid) }
        })();
        // SAFETY: `token` was opened above and is closed once.
        unsafe { CloseHandle(token) };
        result
    }

    /// The SID of the user this process runs as, as an SDDL string (cached across calls).
    pub fn current_user_sid() -> io::Result<String> {
        static CACHED: OnceLock<String> = OnceLock::new();
        if let Some(sid) = CACHED.get() {
            return Ok(sid.clone());
        }
        let sid = query_current_user_sid()?;
        let _ = CACHED.set(sid.clone());
        Ok(sid)
    }

    /// Builds the protected security descriptor for `user_sid` (see [`private_sddl`]).
    fn private_descriptor(directory: bool) -> io::Result<LocalBuf> {
        let sddl = private_sddl(&current_user_sid()?, directory);
        let wide_sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `wide_sddl` is NUL-terminated; `sd` receives a system allocation.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(LocalBuf(sd))
    }

    fn attributes(sd: &LocalBuf) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        }
    }

    /// Creates any missing ancestors above `dir` top-down using `sa` (never `create_dir_all`,
    /// which would inherit an open parent DACL).
    fn create_missing_private_ancestors(dir: &Path, sa: &SECURITY_ATTRIBUTES) -> io::Result<()> {
        let abs = std::path::absolute(dir)?;
        let mut missing: Vec<PathBuf> = Vec::new();
        let mut cur = abs.parent();
        while let Some(p) = cur {
            if p.as_os_str().is_empty() || std::fs::symlink_metadata(p).is_ok() {
                break;
            }
            missing.push(p.to_path_buf());
            cur = p.parent();
        }
        missing.reverse();
        for anc in missing {
            let name = wide(&anc)?;
            // SAFETY: `name` is NUL-terminated and `sa` points at a live descriptor.
            if unsafe { CreateDirectoryW(name.as_ptr(), sa) } == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
                    if let Ok(meta) = std::fs::symlink_metadata(&anc) {
                        if meta.is_dir()
                            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0
                        {
                            continue;
                        }
                    }
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Creates `path` exclusively (it must not exist) with a protected DACL that grants full
    /// control to the current user, `SYSTEM` and `Administrators` only, and opens it for writing.
    /// The descriptor is applied by `CreateFileW` itself, so there is no moment at which the file
    /// is readable by anyone else. Fails (and creates nothing) if the descriptor cannot be built.
    pub fn create_private_new(path: &Path) -> io::Result<File> {
        let name = wide(path)?;
        let sd = private_descriptor(false)?;
        let sa = attributes(&sd);
        // SAFETY: `name` is NUL-terminated and `sa` points at a live descriptor.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle that this call owns; `File` closes it.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    /// Opens or creates `path` for atomic appending with the protected owner-only DACL of
    /// [`create_private_new`], creating missing parent directories privately and refusing reparse
    /// points.
    pub fn open_private_append(path: &Path) -> io::Result<File> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if std::fs::symlink_metadata(parent)
                .is_ok_and(|m| crate::fs_safety::is_link_or_reparse(&m))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to follow reparse-point log directory {}",
                        parent.display()
                    ),
                ));
            }
            create_private_dir_all(parent)?;
        }
        if std::fs::symlink_metadata(path).is_ok_and(|m| crate::fs_safety::is_link_or_reparse(&m)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to follow reparse-point log file {}",
                    path.display()
                ),
            ));
        }
        let name = wide(path)?;
        let sd = private_descriptor(false)?;
        let sa = attributes(&sd);
        // SAFETY: `name` is NUL-terminated and `sa` points at a live descriptor.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_APPEND_DATA | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &sa,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle that this call owns; `File` closes it.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    /// Creates `dir` and any missing ancestors with the protected DACL of [`create_private_new`],
    /// inherited by what is created inside it. An existing directory is left as it is.
    pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        let sd = private_descriptor(true)?;
        let sa = attributes(&sd);
        create_missing_private_ancestors(dir, &sa)?;
        let name = wide(dir)?;
        // SAFETY: `name` is NUL-terminated and `sa` points at a live descriptor.
        if unsafe { CreateDirectoryW(name.as_ptr(), &sa) } == 0 {
            let err = io::Error::last_os_error();
            // Lost a race with another creator: theirs stands.
            if err.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) && dir.is_dir() {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }

    /// Like [`create_private_dir_all`], returning whether `dir` was newly created by this call or
    /// already existed (including when another creator won the `ERROR_ALREADY_EXISTS` race). Uses
    /// `symlink_metadata` rather than `is_dir` so a dangling junction, symbolic link, or regular
    /// file at `dir` returns [`PrivateDirOutcome::Existing`] for the caller to inspect and refuse.
    pub fn create_or_open_private_dir_all(dir: &Path) -> io::Result<PrivateDirOutcome> {
        create_or_open_private_dir_all_with_hooks(dir, |_| {}, |_| {})
    }

    /// [`create_or_open_private_dir_all`] with pre- and post-`CreateDirectoryW` hooks so unit tests
    /// can deterministically exercise creation races (`ERROR_ALREADY_EXISTS`) and filesystems that
    /// drop the security descriptor. Missing intermediate ancestors are created with the same
    /// protected private descriptor.
    pub fn create_or_open_private_dir_all_with_hooks(
        dir: &Path,
        before_create: impl FnOnce(&Path),
        after_create: impl FnOnce(&Path),
    ) -> io::Result<PrivateDirOutcome> {
        if std::fs::symlink_metadata(dir).is_ok() {
            return Ok(PrivateDirOutcome::Existing);
        }
        let sd = private_descriptor(true)?;
        let sa = attributes(&sd);
        create_missing_private_ancestors(dir, &sa)?;
        let name = wide(dir)?;
        before_create(dir);
        // SAFETY: `name` is NUL-terminated and `sa` points at a live descriptor.
        if unsafe { CreateDirectoryW(name.as_ptr(), &sa) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32)
                && std::fs::symlink_metadata(dir).is_ok()
            {
                return Ok(PrivateDirOutcome::Existing);
            }
            return Err(err);
        }
        after_create(dir);
        Ok(PrivateDirOutcome::Created)
    }

    /// Writes `data` to `path`, replacing an existing file, through a private temporary file in
    /// the same directory (so the result always carries the protected DACL).
    pub fn write_private_replace(path: &Path, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let tmp = super::private_replace_temp_path(path);
        let _ = std::fs::remove_file(&tmp);
        let result = create_private_new(&tmp).and_then(|mut f| {
            f.write_all(data)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Writes `data` to `path` with a protected DACL and a crash-durable commit barrier for
    /// handover state files (`design 0127` D5):
    ///
    /// 1. Writes and `sync_all()`s a private sibling temporary file.
    /// 2. Atomically replaces `path` via `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
    ///    so Windows flushes the move to disk before returning.
    /// 3. Reopens the final `path` (refusing reparse points) and calls `sync_all()` (`FlushFileBuffers`)
    ///    on the final handle, returning every error.
    pub fn write_private_replace_durable(path: &Path, data: &[u8]) -> io::Result<()> {
        use std::fs::OpenOptions;
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;

        let tmp = super::private_replace_temp_path(path);
        let _ = std::fs::remove_file(&tmp);
        let move_result = create_private_new(&tmp).and_then(|mut f| {
            f.write_all(data)?;
            f.sync_all()?;
            drop(f);
            let src = wide(&tmp)?;
            let dst = wide(path)?;
            // SAFETY: `src` and `dst` are valid NUL-terminated UTF-16 paths.
            if unsafe {
                MoveFileExW(
                    src.as_ptr(),
                    dst.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        if let Err(err) = move_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        let final_file = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = final_file.metadata()?;
        if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to sync reparse point or non-file at handover target path",
            ));
        }
        final_file.sync_all()
    }

    fn sid_from_ace_bytes(ace_bytes: &[u8], offset: usize) -> io::Result<(String, usize)> {
        if ace_bytes.len() < offset.saturating_add(8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACE truncated before SID header",
            ));
        }
        let sub_count = usize::from(ace_bytes[offset + 1]);
        if sub_count > SID_MAX_SUB_AUTHORITIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACE SID exceeds maximum subauthority count",
            ));
        }
        let sid_len = 8usize + sub_count * 4;
        if ace_bytes.len() < offset.saturating_add(sid_len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACE truncated inside SID",
            ));
        }
        // Copy into an 8-byte-aligned stack buffer (maximum valid SID is 68 bytes <= 72 bytes).
        let mut aligned = [0u64; 9];
        // SAFETY: `aligned` is 72 bytes and `sid_len <= 68`; the source range
        // `offset..offset + sid_len` lies inside `ace_bytes` (checked above).
        unsafe {
            std::ptr::copy_nonoverlapping(
                ace_bytes.as_ptr().add(offset),
                aligned.as_mut_ptr().cast::<u8>(),
                sid_len,
            );
        }
        let sid_ptr: PSID = aligned.as_mut_ptr().cast();
        // SAFETY: `sid_ptr` points to `sid_len` initialized bytes in `aligned`.
        if unsafe { IsValidSid(sid_ptr) } == 0
            // SAFETY: `IsValidSid` accepted the SID at `sid_ptr`, inside the live `aligned`.
            || unsafe { GetLengthSid(sid_ptr) } as usize != sid_len
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACE contains an invalid SID",
            ));
        }
        // SAFETY: `sid_ptr` was just validated by `IsValidSid` and `GetLengthSid` inside `aligned`.
        Ok((unsafe { sid_to_string(sid_ptr) }?, sid_len))
    }

    /// Extracts `(sid, mask, flags)` grants from one raw ACE slice across all Windows allow ACE
    /// types:
    /// - `ACCESS_ALLOWED_ACE_TYPE` (`0x00`) and `ACCESS_ALLOWED_CALLBACK_ACE_TYPE` (`0x09`)
    /// - `ACCESS_ALLOWED_COMPOUND_ACE_TYPE` (`0x04`, both server and client SIDs)
    /// - `ACCESS_ALLOWED_OBJECT_ACE_TYPE` (`0x05`) and
    ///   `ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE` (`0x0B`, skipping optional `ObjectType` and
    ///   `InheritedObjectType` GUIDs)
    ///
    /// Conditional callback expressions and object GUID filters are treated conservatively as
    /// allowing `Mask` to the trustee, so conditional or object-scoped grants are never missed.
    pub(super) fn parse_ace_bytes(ace_bytes: &[u8]) -> io::Result<Vec<DaclAce>> {
        if ace_bytes.len() < std::mem::size_of::<ACE_HEADER>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACE smaller than ACE_HEADER",
            ));
        }
        let ace_type = ace_bytes[0];
        let ace_flags = ace_bytes[1];
        match ace_type {
            ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {
                if ace_bytes.len() < 8 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "allow ACE truncated before SidStart",
                    ));
                }
                let mask = u32::from_le_bytes(ace_bytes[4..8].try_into().unwrap());
                let (sid, _) = sid_from_ace_bytes(ace_bytes, 8)?;
                Ok(vec![DaclAce {
                    sid,
                    mask,
                    flags: ace_flags,
                }])
            }
            ACCESS_ALLOWED_COMPOUND_ACE_TYPE => {
                if ace_bytes.len() < 12 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "compound allow ACE truncated before SidStart",
                    ));
                }
                let mask = u32::from_le_bytes(ace_bytes[4..8].try_into().unwrap());
                let (server_sid, server_len) = sid_from_ace_bytes(ace_bytes, 12)?;
                let mut out = vec![DaclAce {
                    sid: server_sid,
                    mask,
                    flags: ace_flags,
                }];
                let client_offset = 12 + server_len;
                if client_offset < ace_bytes.len() {
                    let (client_sid, _) = sid_from_ace_bytes(ace_bytes, client_offset)?;
                    out.push(DaclAce {
                        sid: client_sid,
                        mask,
                        flags: ace_flags,
                    });
                }
                Ok(out)
            }
            ACCESS_ALLOWED_OBJECT_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
                if ace_bytes.len() < 12 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "object allow ACE truncated before Flags",
                    ));
                }
                let mask = u32::from_le_bytes(ace_bytes[4..8].try_into().unwrap());
                let obj_flags = u32::from_le_bytes(ace_bytes[8..12].try_into().unwrap());
                let mut sid_offset = 12usize;
                if obj_flags & ACE_OBJECT_TYPE_PRESENT != 0 {
                    sid_offset += GUID_BYTES;
                }
                if obj_flags & ACE_INHERITED_OBJECT_TYPE_PRESENT != 0 {
                    sid_offset += GUID_BYTES;
                }
                let (sid, _) = sid_from_ace_bytes(ace_bytes, sid_offset)?;
                Ok(vec![DaclAce {
                    sid,
                    mask,
                    flags: ace_flags,
                }])
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Parses up to `ace_count` ACEs from `dacl`, bounding every header and payload read within
    /// `bytes_in_use` and `acl_size`.
    ///
    /// # Safety
    /// `dacl` must be non-null and point to a readable allocation of at least `acl_size` bytes
    /// starting with an `ACL` header (though `dacl` itself need not be `DWORD`-aligned).
    pub(super) unsafe fn parse_dacl_aces_bounded(
        dacl: *const ACL,
        acl_size: usize,
        ace_count: u32,
        bytes_in_use: usize,
    ) -> io::Result<Vec<DaclAce>> {
        let acl_header_bytes = std::mem::size_of::<ACL>();
        let ace_header_bytes = std::mem::size_of::<ACE_HEADER>();
        if acl_size < acl_header_bytes || bytes_in_use > acl_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ACL header bounds",
            ));
        }
        let dacl_addr = dacl as usize;
        let mut aces = Vec::new();
        for i in 0..ace_count {
            let mut ace: *mut c_void = null_mut();
            // SAFETY: caller guarantees `dacl` points to an `ACL` allocation of `acl_size` bytes,
            // and `i < ace_count`.
            if unsafe { GetAce(dacl, i, &mut ace) } == 0 || ace.is_null() {
                return Err(io::Error::last_os_error());
            }
            let Some(off) = (ace as usize).checked_sub(dacl_addr) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ACE pointer precedes DACL buffer",
                ));
            };
            if off < acl_header_bytes
                || off.saturating_add(ace_header_bytes) > acl_size
                || off.saturating_add(ace_header_bytes) > bytes_in_use
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ACE header extends past DACL bounds",
                ));
            }
            // SAFETY: `off..off + 4` lies within `bytes_in_use` (<= `acl_size`) of `dacl`, and
            // `read_unaligned` allows unaligned pointers.
            let header = unsafe { std::ptr::read_unaligned(ace as *const ACE_HEADER) };
            let ace_size = usize::from(header.AceSize);
            if ace_size < ace_header_bytes
                || off.saturating_add(ace_size) > bytes_in_use
                || off.saturating_add(ace_size) > acl_size
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ACE extends past AclBytesInUse",
                ));
            }
            // SAFETY: `off..off + ace_size` lies within `bytes_in_use` (<= `acl_size`) of `dacl`.
            let ace_bytes = unsafe { std::slice::from_raw_parts(ace as *const u8, ace_size) };
            aces.extend(parse_ace_bytes(ace_bytes)?);
        }
        Ok(aces)
    }

    /// Parses all allow ACEs from `dacl` (treating a null `dacl` as a Win32 NULL DACL granting
    /// full access to `Everyone`).
    ///
    /// # Safety
    /// Either `dacl` is null, or `dacl` points to a readable `ACL` allocation of at least
    /// `(*dacl).AclSize` bytes.
    pub(super) unsafe fn parse_dacl_aces(dacl: *const ACL) -> io::Result<Vec<DaclAce>> {
        if dacl.is_null() {
            return Ok(vec![DaclAce {
                sid: super::SID_EVERYONE.to_string(),
                mask: FULL_ACCESS,
                flags: 0,
            }]);
        }
        // SAFETY: `dacl` is non-null and caller guarantees it points to a readable `ACL` header.
        let acl_header = unsafe { std::ptr::read_unaligned(dacl) };
        let acl_size = usize::from(acl_header.AclSize);
        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `dacl` points to a valid `ACL` and `info` is sized for `AclSizeInformation`.
        if unsafe {
            GetAclInformation(
                dacl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: caller guarantees `dacl` points to at least `acl_size` readable bytes.
        unsafe {
            parse_dacl_aces_bounded(dacl, acl_size, info.AceCount, info.AclBytesInUse as usize)
        }
    }

    /// # Safety
    /// `sd` must be a valid Win32 `SECURITY_DESCRIPTOR` and `dacl` must be either null or a valid
    /// `ACL` pointer within `sd`.
    unsafe fn parse_dacl_from_sd(
        sd: PSECURITY_DESCRIPTOR,
        dacl: *const ACL,
    ) -> io::Result<(Vec<DaclAce>, bool)> {
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: caller guarantees `sd` is a valid security descriptor.
        if unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let protected = control & SE_DACL_PROTECTED != 0;
        // SAFETY: caller guarantees `dacl` is null or a valid `ACL` inside `sd`.
        let aces = unsafe { parse_dacl_aces(dacl) }?;
        Ok((aces, protected))
    }

    fn read_owner_handle(handle: HANDLE) -> io::Result<String> {
        let mut owner: PSID = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `handle` is an open handle with `READ_CONTROL`; `sd` is freed below.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _guard = LocalBuf(sd);
        if owner.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "security descriptor has no owner SID",
            ));
        }
        // SAFETY: `owner` is a non-null SID inside `sd`, kept alive by `_guard`.
        unsafe { sid_to_string(owner) }
    }

    fn read_dacl_handle(handle: HANDLE) -> io::Result<(Vec<DaclAce>, bool)> {
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `handle` is an open handle with `READ_CONTROL`; `sd` is freed below.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _guard = LocalBuf(sd);
        // SAFETY: `sd` and `dacl` were returned by `GetSecurityInfo` and stay live via `_guard`.
        unsafe { parse_dacl_from_sd(sd, dacl) }
    }

    fn handle_attributes_and_volume(handle: HANDLE) -> io::Result<(bool, bool, io::Result<bool>)> {
        // SAFETY: `BY_HANDLE_FILE_INFORMATION` is plain integer fields.
        let mut file_info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is a valid open handle and `file_info` is writable.
        if unsafe { GetFileInformationByHandle(handle, &mut file_info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let is_reparse_point = (file_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
        let is_dir = (file_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;

        let mut fs_flags = 0u32;
        // SAFETY: `handle` is valid; optional name buffers are null with length 0.
        let vol_ok = unsafe {
            GetVolumeInformationByHandleW(
                handle,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut fs_flags,
                null_mut(),
                0,
            )
        };
        let persistent_acls = if vol_ok != 0 {
            Ok((fs_flags & FILE_PERSISTENT_ACLS) != 0)
        } else {
            Err(io::Error::last_os_error())
        };
        Ok((is_reparse_point, is_dir, persistent_acls))
    }

    /// Reads the DACL of `path`: its allow entries (across all Windows allow ACE types) and
    /// whether it is protected from inheritance. A NULL DACL (full access for everyone) is
    /// reported as an `Everyone` entry.
    pub fn read_dacl(path: &Path) -> io::Result<(Vec<DaclAce>, bool)> {
        let name = wide(path)?;
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `name` is NUL-terminated; the out pointers are valid; `sd` is freed below.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _guard = LocalBuf(sd);
        // SAFETY: `sd` and `dacl` were returned by `GetNamedSecurityInfoW` and stay live via `_guard`.
        unsafe { parse_dacl_from_sd(sd, dacl) }
    }

    /// Inspects `path` using a single `READ_CONTROL` handle opened with
    /// `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT` (never following junctions or
    /// symbolic links), falling back to desired access `0` only when `READ_CONTROL` is denied.
    pub fn inspect_dir_security_no_follow(path: &Path) -> io::Result<DirSecuritySnapshot> {
        let name = wide(path)?;
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;

        // SAFETY: `name` is NUL-terminated.
        let raw_sec = unsafe {
            CreateFileW(
                name.as_ptr(),
                READ_CONTROL,
                share,
                null_mut(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        if raw_sec != INVALID_HANDLE_VALUE {
            let sec_handle = OwnedHandle(raw_sec);
            let (is_reparse_point, is_dir, persistent_acls) =
                handle_attributes_and_volume(sec_handle.0)?;
            let owner_sid = read_owner_handle(sec_handle.0);
            let dacl = read_dacl_handle(sec_handle.0);
            return Ok(DirSecuritySnapshot {
                is_reparse_point,
                is_dir,
                persistent_acls,
                owner_sid,
                dacl,
            });
        }

        let err_owner = io::Error::last_os_error();
        if err_owner.kind() != io::ErrorKind::PermissionDenied {
            return Err(err_owner);
        }

        // `READ_CONTROL` was denied: fall back to desired access `0` so reparse-point, directory,
        // and volume checks still inspect the target without following links.
        // SAFETY: `name` is NUL-terminated.
        let raw_meta = unsafe {
            CreateFileW(
                name.as_ptr(),
                0,
                share,
                null_mut(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        if raw_meta == INVALID_HANDLE_VALUE {
            return Err(err_owner);
        }
        let meta_handle = OwnedHandle(raw_meta);
        let (is_reparse_point, is_dir, persistent_acls) =
            handle_attributes_and_volume(meta_handle.0)?;
        let err_dacl = io::Error::from_raw_os_error(err_owner.raw_os_error().unwrap_or(5));
        Ok(DirSecuritySnapshot {
            is_reparse_point,
            is_dir,
            persistent_acls,
            owner_sid: Err(err_owner),
            dacl: Err(err_dacl),
        })
    }

    /// True when `path` (opened without following reparse points) is not a reparse point and its
    /// owner SID is the current user, `SYSTEM`, or `BUILTIN\Administrators`.
    pub fn is_path_trusted_owner_no_follow(path: &Path) -> bool {
        let Ok(user_sid) = current_user_sid() else {
            return false;
        };
        let Ok(name) = wide(path) else {
            return false;
        };
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
        // SAFETY: `name` is NUL-terminated.
        let raw = unsafe {
            CreateFileW(
                name.as_ptr(),
                READ_CONTROL,
                share,
                null_mut(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return false;
        }
        let handle = OwnedHandle(raw);
        // SAFETY: `BY_HANDLE_FILE_INFORMATION` is plain integer fields.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is valid.
        if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
            return false;
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
        read_owner_handle(handle.0)
            .map(|owner| is_trusted_owner_sid(&owner, &user_sid))
            .unwrap_or(false)
    }

    /// True when the open handle `file` is not a reparse point and is owned by the current user,
    /// `SYSTEM`, or `BUILTIN\Administrators`.
    pub fn is_handle_trusted_owner(file: &File) -> bool {
        let Ok(user_sid) = current_user_sid() else {
            return false;
        };
        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY: `BY_HANDLE_FILE_INFORMATION` is plain integer fields.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `file` owns `handle` for the duration of this call.
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return false;
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
        read_owner_handle(handle)
            .map(|owner| is_trusted_owner_sid(&owner, &user_sid))
            .unwrap_or(false)
    }

    /// The file-system name (`"NTFS"`, `"exFAT"`, ...) and flags of the volume that holds `path`,
    /// or of its nearest existing ancestor when `path` does not exist yet (a state directory before
    /// the first start). Links are followed: the volume is the one the data would land on.
    pub fn volume_info(path: &Path) -> io::Result<(String, u32)> {
        let abs = std::path::absolute(path)?;
        let existing = abs
            .ancestors()
            .find(|p| std::fs::metadata(p).is_ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no existing directory on the path '{}'", abs.display()),
                )
            })?;
        let name = wide(existing)?;
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        // SAFETY: `name` is NUL-terminated; no security attributes or template handle.
        let raw = unsafe {
            CreateFileW(
                name.as_ptr(),
                0,
                share,
                null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle(raw);
        let mut fs_flags = 0u32;
        let mut fs_name = [0u16; 261]; // MAX_PATH + 1, as GetVolumeInformationByHandleW asks
                                       // SAFETY: `handle` is valid; `fs_name` is writable for its whole length; the volume name
                                       // and serial-number buffers are null with length 0.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle.0,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut fs_flags,
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len());
        Ok((String::from_utf16_lossy(&fs_name[..len]), fs_flags))
    }

    /// Refuses `path` (with [`no_permissions_volume_message`]) when its volume keeps no file
    /// permissions, such as exFAT or FAT32 (BUG-24). `Ok` when the volume keeps them, and when its
    /// flags cannot be read (logged at debug level; the per-file checks still apply).
    pub fn ensure_volume_keeps_permissions(path: &Path, what: &str) -> Result<(), String> {
        match volume_info(path) {
            Ok((fs_name, flags)) if !volume_keeps_permissions(flags) => {
                Err(no_permissions_volume_message(path, what, &fs_name))
            }
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::debug!(
                    path = %path.display(),
                    error = %e,
                    "could not read the volume flags of {what}"
                );
                Ok(())
            }
        }
    }

    /// True when Windows can map SDDL string `sid` to an account via `LookupAccountSidW`.
    /// Unresolvable SIDs (Deleted/orphaned accounts returning `ERROR_NONE_MAPPED` = `1332`)
    /// return `false` so `icacls` remedy builders avoid `/remove:g "*<sid>"`, which fails with
    /// exit code `1332` (BUG-39).
    pub fn sid_is_resolvable(sid: &str) -> bool {
        let wide_sid: Vec<u16> = sid.encode_utf16().chain(std::iter::once(0)).collect();
        let mut raw_sid: PSID = null_mut();
        // SAFETY: `wide_sid` is NUL-terminated; on success `raw_sid` points to a system
        // allocation owned and freed by `_guard`.
        if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut raw_sid) } == 0
            || raw_sid.is_null()
        {
            return false;
        }
        let _guard = LocalBuf(raw_sid);
        let mut name_len = 0u32;
        let mut domain_len = 0u32;
        let mut sid_use: SID_NAME_USE = 0;
        // SAFETY: `raw_sid` points to the live SID allocation guarded by `_guard`; null output
        // buffers with zero lengths probe resolvability without heap allocation.
        let ok = unsafe {
            LookupAccountSidW(
                null(),
                raw_sid,
                null_mut(),
                &mut name_len,
                null_mut(),
                &mut domain_len,
                &mut sid_use,
            )
        };
        ok != 0
            || io::Error::last_os_error().raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER as i32)
    }

    /// The message for a private file whose DACL grants access to `offenders`: on a volume that
    /// keeps no permissions, [`no_permissions_volume_message`] (no `icacls` command can fix that),
    /// otherwise [`open_acl_warning`]. `None` when `offenders` is empty.
    pub fn open_acl_or_volume_message(
        path: &Path,
        what: &str,
        offenders: &[String],
        user_sid: &str,
    ) -> Option<String> {
        if offenders.is_empty() {
            return None;
        }
        match volume_info(path) {
            Ok((fs_name, flags)) if !volume_keeps_permissions(flags) => {
                Some(no_permissions_volume_message(path, what, &fs_name))
            }
            _ => open_acl_warning(path, what, offenders, user_sid),
        }
    }

    /// Like [`open_acl_or_volume_message`], using `aces` and [`sid_is_resolvable`] so inherited
    /// and unresolvable SIDs yield an `icacls` command that exits `0` (BUG-39).
    pub fn open_acl_or_volume_message_for_aces(
        path: &Path,
        what: &str,
        aces: &[DaclAce],
        offenders: &[String],
        user_sid: &str,
    ) -> Option<String> {
        if offenders.is_empty() {
            return None;
        }
        match volume_info(path) {
            Ok((fs_name, flags)) if !volume_keeps_permissions(flags) => {
                Some(no_permissions_volume_message(path, what, &fs_name))
            }
            _ => {
                open_acl_warning_for_aces(path, what, aces, offenders, user_sid, sid_is_resolvable)
            }
        }
    }

    /// Directory variant of [`open_acl_or_volume_message_for_aces`]: the `icacls` command it names
    /// carries `(OI)(CI)` so files inside the directory stay readable by their owner.
    pub fn open_dir_acl_or_volume_message_for_aces(
        path: &Path,
        what: &str,
        aces: &[DaclAce],
        offenders: &[String],
        user_sid: &str,
    ) -> Option<String> {
        if offenders.is_empty() {
            return None;
        }
        match volume_info(path) {
            Ok((fs_name, flags)) if !volume_keeps_permissions(flags) => {
                Some(no_permissions_volume_message(path, what, &fs_name))
            }
            _ => open_acl_dir_warning_for_aces(
                path,
                what,
                aces,
                offenders,
                user_sid,
                sid_is_resolvable,
            ),
        }
    }

    /// Logs a warning (at most once per path per process, never an error) when the DACL of the
    /// existing file `path` grants access to an account other than the current user, `SYSTEM` and
    /// `Administrators`, or when reading the DACL fails. `what` names the file in the message
    /// ("cluster secret file").
    pub fn warn_if_readable_by_others(path: &Path, what: &str) {
        let checked = current_user_sid().and_then(|user_sid| {
            let (aces, _) = read_dacl(path)?;
            let offenders = open_grants(&aces, &user_sid);
            Ok((aces, offenders, user_sid))
        });
        match checked {
            Ok((aces, offenders, user_sid)) => {
                if let Some(msg) =
                    open_acl_or_volume_message_for_aces(path, what, &aces, &offenders, &user_sid)
                {
                    if claim_warning_for_path(path) {
                        tracing::warn!("{msg}");
                    }
                }
            }
            Err(e) => {
                if claim_warning_for_path(path) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "could not read the DACL of {what} '{}'",
                        path.display()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ace(sid: &str, mask: u32) -> DaclAce {
        DaclAce {
            sid: sid.to_string(),
            mask,
            flags: 0,
        }
    }

    fn ace_with_flags(sid: &str, mask: u32, flags: u8) -> DaclAce {
        DaclAce {
            sid: sid.to_string(),
            mask,
            flags,
        }
    }

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const OTHER_LOCAL_USER: &str = "S-1-5-21-1-2-3-1002";
    const DOMAIN_USERS: &str = "S-1-5-21-1-2-3-513";
    const TOOLCHAIN_CAPABILITY: &str = "S-1-15-3-1024-111-222-333-444-555-666-777-888";

    #[test]
    fn a_volume_keeps_permissions_only_with_the_persistent_acls_flag() {
        // Flags read on a Windows 11 machine: NTFS 0x03E7_2EFF, exFAT 0x0002_0206 (no 0x08).
        assert!(volume_keeps_permissions(0x03E7_2EFF));
        assert!(volume_keeps_permissions(FILE_PERSISTENT_ACLS));
        assert!(!volume_keeps_permissions(0x0002_0206));
        assert!(!volume_keeps_permissions(0));
        assert!(!volume_keeps_permissions(!FILE_PERSISTENT_ACLS));
    }

    #[test]
    fn the_no_permissions_message_names_the_file_system_and_never_suggests_icacls() {
        let path = Path::new(r"E:\oxide-state");
        let msg = no_permissions_volume_message(path, "state directory", "exFAT");
        assert!(
            msg.starts_with(r"state directory 'E:\oxide-state' is on a file system"),
            "{msg}"
        );
        assert!(msg.contains("keeps no file permissions (exFAT)"), "{msg}");
        assert!(msg.contains("NTFS"), "{msg}");
        assert!(!msg.contains("icacls"), "{msg}");
        let unknown = no_permissions_volume_message(path, "members file", " ");
        assert!(unknown.contains("(unknown)"), "{unknown}");
    }

    #[test]
    fn sddl_is_protected_and_has_three_entries() {
        let file = private_sddl(ME, false);
        assert_eq!(file, format!("D:P(A;;FA;;;{ME})(A;;FA;;;SY)(A;;FA;;;BA)"));
        let dir = private_sddl(ME, true);
        assert!(dir.starts_with("D:P(A;OICI;FA;;;"), "{dir}");
        assert_eq!(dir.matches("OICI").count(), 3);
    }

    #[test]
    fn trusted_owners_are_current_user_system_and_administrators_only() {
        assert!(is_trusted_owner_sid(ME, ME));
        assert!(is_trusted_owner_sid("s-1-5-21-1-2-3-1001", ME));
        assert!(is_trusted_owner_sid(SID_SYSTEM, ME));
        assert!(is_trusted_owner_sid(SID_ADMINISTRATORS, ME));
        assert!(!is_trusted_owner_sid(SID_TRUSTED_INSTALLER, ME));
        assert!(!is_trusted_owner_sid(OTHER_LOCAL_USER, ME));
        assert!(!is_trusted_owner_sid(SID_USERS, ME));
        assert!(!is_trusted_owner_sid(SID_CREATOR_OWNER, ME));

        assert!(is_trusted_ancestor_owner_sid(SID_TRUSTED_INSTALLER, ME));
        assert!(!is_trusted_ancestor_owner_sid(OTHER_LOCAL_USER, ME));
    }

    #[test]
    fn private_replace_temp_path_is_unique_across_calls() {
        let target = Path::new("/tmp/state/worker.daily-budget.json");
        let p1 = super::private_replace_temp_path(target);
        let p2 = super::private_replace_temp_path(target);
        assert_ne!(p1, p2);
        assert_eq!(p1.parent(), target.parent());
        assert_eq!(p2.parent(), target.parent());
        assert!(p1.to_string_lossy().ends_with(".tmp"));
        assert!(p2.to_string_lossy().ends_with(".tmp"));
    }

    #[test]
    fn private_dacl_has_no_open_grants() {
        let aces = [
            ace(ME, 0x001F_01FF),
            ace(SID_SYSTEM, 0x001F_01FF),
            ace(SID_ADMINISTRATORS, 0x001F_01FF),
        ];
        assert!(open_grants(&aces, ME).is_empty());
        assert!(dir_open_grants(&aces, ME).is_empty());
        assert!(dir_write_grants(&aces, ME).is_empty());
        assert!(dir_read_grants(&aces, ME).is_empty());
    }

    #[test]
    fn everyone_and_users_read_are_flagged_once() {
        let aces = [
            ace(ME, 0x001F_01FF),
            ace(SID_USERS, 0x0012_00A9),
            ace(SID_EVERYONE, 0x0012_00A9),
            ace(SID_EVERYONE, 0x0000_0001),
            ace(SID_AUTHENTICATED_USERS, 0x8000_0000),
        ];
        assert_eq!(
            open_grants(&aces, ME),
            vec![SID_USERS, SID_EVERYONE, SID_AUTHENTICATED_USERS]
        );
    }

    #[test]
    fn dir_write_and_read_grants_separate_write_class_from_read_only() {
        // Allowed on a private base / workspace root:
        // - current user, SYSTEM, Administrators
        // - CREATOR OWNER (S-1-3-0) and OWNER RIGHTS (S-1-3-4)
        // - FEAT-3d `oxideswarm.toolchain` traverse-only ACE (`0x0010_00A0`)
        let allowed_aces = [
            ace(ME, 0x001F_01FF),
            ace(SID_SYSTEM, 0x001F_01FF),
            ace(SID_ADMINISTRATORS, 0x001F_01FF),
            ace(SID_CREATOR_OWNER, 0x1000_0000),
            ace(SID_OWNER_RIGHTS, 0x0002_0000 | 0x0004_0000),
            ace(TOOLCHAIN_CAPABILITY, 0x0010_00A0),
        ];
        assert!(
            dir_open_grants(&allowed_aces, ME).is_empty(),
            "trusted owners, CREATOR OWNER, OWNER RIGHTS and traverse-only isolation ACE must pass"
        );
        assert!(dir_write_grants(&allowed_aces, ME).is_empty());
        assert!(dir_read_grants(&allowed_aces, ME).is_empty());

        let untrusted = [
            ace(OTHER_LOCAL_USER, 0x0012_00A9), // another local user (RX: read-only)
            ace(DOMAIN_USERS, 0x0012_00A9),     // Domain Users (RX: read-only)
            ace(SID_NETWORK, 0x0012_00A9),      // NETWORK (RX: read-only)
            ace(SID_ANONYMOUS_LOGON, 0x0000_0001), // ANONYMOUS LOGON (list dir: read-only)
            ace(SID_REMOTE_DESKTOP_USERS, 0x0013_01BF), // Remote Desktop Users (Modify: R + W)
            ace(SID_ALL_APP_PACKAGES, 0x0012_00A9), // ALL APPLICATION PACKAGES (RX: read-only)
            ace(SID_USERS, 0x0000_0040),        // FILE_DELETE_CHILD only (write-only)
            ace(SID_GUESTS, 0x0001_0000),       // DELETE only (write-only)
            ace(OTHER_LOCAL_USER, 0x001F_01FF), // duplicate SID appears once (R + W)
        ];
        assert_eq!(
            dir_open_grants(&untrusted, ME),
            vec![
                OTHER_LOCAL_USER.to_string(),
                DOMAIN_USERS.to_string(),
                SID_NETWORK.to_string(),
                SID_ANONYMOUS_LOGON.to_string(),
                SID_REMOTE_DESKTOP_USERS.to_string(),
                SID_ALL_APP_PACKAGES.to_string(),
                SID_USERS.to_string(),
                SID_GUESTS.to_string(),
            ]
        );
        assert_eq!(
            dir_write_grants(&untrusted, ME),
            vec![
                SID_REMOTE_DESKTOP_USERS.to_string(),
                SID_USERS.to_string(),
                SID_GUESTS.to_string(),
                OTHER_LOCAL_USER.to_string(),
            ]
        );
        assert_eq!(
            dir_read_grants(&untrusted, ME),
            vec![
                OTHER_LOCAL_USER.to_string(),
                DOMAIN_USERS.to_string(),
                SID_NETWORK.to_string(),
                SID_ANONYMOUS_LOGON.to_string(),
                SID_REMOTE_DESKTOP_USERS.to_string(),
                SID_ALL_APP_PACKAGES.to_string(),
            ]
        );
        assert_eq!(sid_label(SID_INTERACTIVE), "INTERACTIVE");
        assert_eq!(sid_label(SID_GUESTS), "BUILTIN\\Guests");
        assert_eq!(sid_label(SID_NETWORK), "NETWORK");
        assert_eq!(sid_label(SID_ANONYMOUS_LOGON), "ANONYMOUS LOGON");
        assert_eq!(
            sid_label(SID_REMOTE_DESKTOP_USERS),
            "BUILTIN\\Remote Desktop Users"
        );
        assert_eq!(sid_label(SID_ALL_APP_PACKAGES), "ALL APPLICATION PACKAGES");
        assert_eq!(
            sid_label(SID_TRUSTED_INSTALLER),
            "NT SERVICE\\TrustedInstaller"
        );
        assert_eq!(
            sid_label(DOMAIN_USERS),
            format!("Domain Users ({DOMAIN_USERS})")
        );
    }

    #[test]
    fn entries_without_data_access_including_generic_execute_and_read_ea_are_ignored() {
        // READ_CONTROL | SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_TRAVERSE | FILE_READ_EA |
        // GENERIC_EXECUTE only.
        let aces = [
            ace(SID_EVERYONE, 0x0010_0000 | 0x0002_0000 | 0x80 | 0x20),
            ace(SID_USERS, 0x2000_0000), // GENERIC_EXECUTE only
            ace(SID_AUTHENTICATED_USERS, 0x0000_0008), // FILE_READ_EA only
        ];
        assert!(open_grants(&aces, ME).is_empty());
        assert!(dir_open_grants(&aces, ME).is_empty());
        assert!(dir_write_grants(&aces, ME).is_empty());
        assert!(dir_read_grants(&aces, ME).is_empty());
    }

    #[test]
    fn ancestor_unsafe_grants_skips_inherit_only_and_catches_rename_rights() {
        // Windows 11 drive root `C:\` has TrustedInstaller full control, Authenticated Users
        // `FILE_ADD_SUBDIRECTORY` (`0x0004`) directly, and Authenticated Users `(OI)(CI)(IO)M`
        // (`ACE_FLAG_INHERIT_ONLY` set): safe on the drive root.
        let c_root_aces = [
            ace(SID_TRUSTED_INSTALLER, 0x1000_0000),
            ace(SID_SYSTEM, 0x001F_01FF),
            ace(SID_ADMINISTRATORS, 0x001F_01FF),
            ace(SID_USERS, 0x0012_00A9),
            ace(SID_AUTHENTICATED_USERS, 0x0000_0004),
            ace_with_flags(
                SID_AUTHENTICATED_USERS,
                0xE001_0000,
                ACE_FLAG_INHERIT_ONLY | 0x03,
            ),
        ];
        assert!(
            ancestor_unsafe_grants(&c_root_aces, ME, DRIVE_ROOT_UNSAFE_MASK).is_empty(),
            "standard Windows 11 C:\\ root must pass"
        );

        // Once inherited onto `D:\ox` without `INHERIT_ONLY_ACE`, `Authenticated Users: Modify`
        // (`0x0013_01BF`, containing `DELETE = 0x0001_0000`) is refused on an ancestor.
        let d_ox_aces = [
            ace(SID_SYSTEM, 0x001F_01FF),
            ace(SID_ADMINISTRATORS, 0x001F_01FF),
            ace_with_flags(SID_AUTHENTICATED_USERS, 0x0013_01BF, 0x13),
        ];
        assert_eq!(
            ancestor_unsafe_grants(&d_ox_aces, ME, ANCESTOR_RENAME_MASK),
            vec![SID_AUTHENTICATED_USERS.to_string()]
        );
    }

    #[test]
    fn current_user_sid_match_ignores_case() {
        let aces = [ace("s-1-5-21-1-2-3-1001", 0x001F_01FF)];
        assert!(open_grants(&aces, ME).is_empty());
        assert!(dir_open_grants(&aces, ME).is_empty());
    }

    #[test]
    fn warning_names_the_accounts_and_uses_unlocalized_sids_and_remove_g() {
        let path = Path::new(r"C:\Users\me\.oxideswarm\cluster.secret");
        assert!(open_acl_warning(path, "cluster secret file", &[], ME).is_none());
        let msg = open_acl_warning(
            path,
            "cluster secret file",
            &[SID_EVERYONE.to_string(), SID_USERS.to_string()],
            ME,
        )
        .unwrap();
        assert!(msg.contains("Everyone, BUILTIN\\Users"), "{msg}");
        assert!(
            msg.contains(&format!(
                r#"icacls "C:\Users\me\.oxideswarm\cluster.secret" /inheritance:r /grant:r "*{ME}:F" "*S-1-5-18:F" "*S-1-5-32-544:F" /remove:g "*S-1-1-0" "*S-1-5-32-545""#
            )),
            "{msg}"
        );
        assert!(
            !msg.contains("SYSTEM:F") && !msg.contains("Administrators:F"),
            "file icacls hint must use *S-1-5-18 and *S-1-5-32-544 rather than localized names: {msg}"
        );
    }

    #[test]
    fn dir_warning_uses_unlocalized_sids_and_remove_g_for_icacls() {
        let path = Path::new(r"E:\OxideSwarm\work");
        assert!(open_dir_acl_warning(path, &[], ME).is_none());
        let msg = open_dir_acl_warning(
            path,
            &[
                SID_AUTHENTICATED_USERS.to_string(),
                OTHER_LOCAL_USER.to_string(),
            ],
            ME,
        )
        .unwrap();
        assert!(
            msg.contains("Authenticated Users, S-1-5-21-1-2-3-1002"),
            "{msg}"
        );
        assert!(
            msg.contains(&format!(
                r#"icacls "E:\OxideSwarm\work" /inheritance:r /grant:r "*{ME}:(OI)(CI)F" "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" /remove:g "*S-1-5-11" "*{OTHER_LOCAL_USER}""#
            )),
            "{msg}"
        );
        assert!(
            !msg.contains("\"SYSTEM:") && !msg.contains("\"Administrators:"),
            "icacls hint must use *S-1-5-18 and *S-1-5-32-544 rather than localized names: {msg}"
        );
    }

    #[test]
    fn remedy_omits_inherited_only_aces_from_remove_g_including_unresolvable() {
        const UNRES_SID: &str = "S-1-5-21-111111111-222222222-333333333-88888";
        let dir_path = Path::new(r"C:\Temp\work");
        let file_path = Path::new(r"C:\Temp\cluster.secret");
        let aces = [
            ace(ME, 0x001F_01FF),
            ace_with_flags(SID_EVERYONE, 0x0012_00A9, ACE_FLAG_INHERITED | 0x03),
            ace_with_flags(UNRES_SID, 0x0012_00A9, ACE_FLAG_INHERITED | 0x03),
        ];

        let dir_offenders = dir_open_grants(&aces, ME);
        let dir_warn =
            open_dir_acl_warning_for_aces(dir_path, &aces, &dir_offenders, ME, |s| s != UNRES_SID)
                .unwrap();
        assert!(dir_warn.contains("Everyone"), "{dir_warn}");
        assert!(dir_warn.contains(UNRES_SID), "{dir_warn}");
        assert!(dir_warn.contains("/inheritance:r"), "{dir_warn}");
        assert!(
            !dir_warn.contains("/remove:g") && !dir_warn.contains("/reset"),
            "inherited-only ACEs are stripped by /inheritance:r and must omit /remove:g and /reset: {dir_warn}"
        );

        let file_offenders = open_grants(&aces, ME);
        let file_warn = open_acl_warning_for_aces(
            file_path,
            "cluster secret file",
            &aces,
            &file_offenders,
            ME,
            |s| s != UNRES_SID,
        )
        .unwrap();
        assert!(file_warn.contains(UNRES_SID), "{file_warn}");
        assert!(file_warn.contains("/inheritance:r"), "{file_warn}");
        assert!(
            !file_warn.contains("/remove:g") && !file_warn.contains("/reset"),
            "inherited-only ACEs on files must omit /remove:g and /reset: {file_warn}"
        );
    }

    #[test]
    fn directory_refusal_names_a_directory_safe_icacls_fix() {
        let dir_path = Path::new(r"C:\Users\me\.oxideswarm");
        let aces = [ace(ME, 0x001F_01FF), ace(SID_USERS, 0x0012_0089)];
        let offenders = open_grants(&aces, ME);
        let msg = open_acl_dir_warning_for_aces(
            dir_path,
            "members directory",
            &aces,
            &offenders,
            ME,
            |_| true,
        )
        .unwrap();
        assert!(msg.starts_with("members directory '"), "{msg}");
        assert!(msg.contains("to make it private run: icacls "), "{msg}");
        assert!(
            msg.contains(":(OI)(CI)F"),
            "files inside must keep access: {msg}"
        );
        assert!(open_acl_dir_warning_for_aces(
            dir_path,
            "members directory",
            &aces,
            &[],
            ME,
            |_| true
        )
        .is_none());
    }

    #[test]
    fn remedy_keeps_mixed_inherited_and_explicit_resolvable_and_omits_inherited_only() {
        const UNRES_SID: &str = "S-1-5-21-111111111-222222222-333333333-88888";
        let dir_path = Path::new(r"C:\Temp\work");
        let aces = [
            ace(ME, 0x001F_01FF),
            // Explicit + inherited ACE for SID_USERS -> must remain in /remove:g.
            ace_with_flags(SID_USERS, 0x0012_00A9, ACE_FLAG_INHERITED | 0x03),
            ace(SID_USERS, 0x0012_00A9),
            // Inherited-only ACE for UNRES_SID -> must be omitted from /remove:g.
            ace_with_flags(UNRES_SID, 0x0012_00A9, ACE_FLAG_INHERITED | 0x03),
        ];

        let offenders = dir_open_grants(&aces, ME);
        let cmd = icacls_private_dir_command_for_aces(dir_path, &aces, &offenders, ME, |s| {
            s != UNRES_SID
        });
        assert!(
            cmd.contains(&format!("/remove:g \"*{SID_USERS}\"")),
            "{cmd}"
        );
        assert!(!cmd.contains(UNRES_SID), "{cmd}");
        assert!(!cmd.contains("/reset"), "{cmd}");
    }

    #[test]
    fn remedy_uses_reset_chain_for_explicit_unresolvable_sid() {
        const UNRES_SID: &str = "S-1-5-21-111111111-222222222-333333333-99999";
        let dir_path = Path::new(r"C:\Temp\work");
        let file_path = Path::new(r"C:\Temp\cluster.secret");
        let aces = [
            ace(ME, 0x001F_01FF),
            ace(SID_USERS, 0x0012_00A9),
            ace(UNRES_SID, 0x0012_00A9),
        ];

        let dir_offenders = dir_open_grants(&aces, ME);
        let dir_cmd =
            icacls_private_dir_command_for_aces(dir_path, &aces, &dir_offenders, ME, |s| {
                s != UNRES_SID
            });
        assert_eq!(
            dir_cmd,
            format!(
                "icacls \"C:\\Temp\\work\" /reset && icacls \"C:\\Temp\\work\" /inheritance:r /grant:r \"*{ME}:(OI)(CI)F\" \"*S-1-5-18:(OI)(CI)F\" \"*S-1-5-32-544:(OI)(CI)F\""
            )
        );
        assert!(!dir_cmd.contains("/remove:g"), "{dir_cmd}");

        let file_offenders = open_grants(&aces, ME);
        let file_cmd =
            icacls_private_file_command_for_aces(file_path, &aces, &file_offenders, ME, |s| {
                s != UNRES_SID
            });
        assert_eq!(
            file_cmd,
            format!(
                "icacls \"C:\\Temp\\cluster.secret\" /reset && icacls \"C:\\Temp\\cluster.secret\" /inheritance:r /grant:r \"*{ME}:F\" \"*S-1-5-18:F\" \"*S-1-5-32-544:F\""
            )
        );
        assert!(!file_cmd.contains("/remove:g"), "{file_cmd}");
    }

    #[test]
    fn sensitive_dir_ancestor_and_drive_root_masks_flag_every_required_bit() {
        let sensitive_bits = [
            0x0000_0001u32, // FILE_READ_DATA
            0x0000_0002,    // FILE_WRITE_DATA
            0x0000_0004,    // FILE_APPEND_DATA
            0x0004_0000,    // WRITE_DAC
            0x0008_0000,    // WRITE_OWNER
            0x1000_0000,    // GENERIC_ALL
            0x4000_0000,    // GENERIC_WRITE
            0x8000_0000,    // GENERIC_READ
        ];
        for bit in sensitive_bits {
            assert_eq!(
                open_grants(&[ace(SID_USERS, bit)], ME),
                vec![SID_USERS.to_string()],
                "SENSITIVE_MASK must flag bit {bit:#010x}"
            );
        }
        assert!(open_grants(&[ace(SID_USERS, 0x2000_0000)], ME).is_empty()); // GENERIC_EXECUTE only
        assert!(open_grants(&[ace(SID_USERS, 0x0000_0008)], ME).is_empty()); // FILE_READ_EA only

        let dir_write_bits = [
            0x0000_0002u32, // FILE_ADD_FILE
            0x0000_0004,    // FILE_ADD_SUBDIRECTORY
            0x0000_0010,    // FILE_WRITE_EA
            0x0000_0040,    // FILE_DELETE_CHILD
            0x0000_0100,    // FILE_WRITE_ATTRIBUTES
            0x0001_0000,    // DELETE
            0x0004_0000,    // WRITE_DAC
            0x0008_0000,    // WRITE_OWNER
            0x1000_0000,    // GENERIC_ALL
            0x4000_0000,    // GENERIC_WRITE
        ];
        for bit in dir_write_bits {
            assert_ne!(
                DIR_WRITE_MASK & bit,
                0,
                "DIR_WRITE_MASK must contain {bit:#010x}"
            );
            assert_eq!(
                dir_open_grants(&[ace(SID_USERS, bit)], ME),
                vec![SID_USERS.to_string()],
                "DIR_SENSITIVE_MASK must flag dir write bit {bit:#010x}"
            );
        }
        for bit in [0x0000_0001u32, 0x8000_0000] {
            assert_ne!(
                DIR_READ_MASK & bit,
                0,
                "DIR_READ_MASK must contain {bit:#010x}"
            );
            assert_eq!(
                dir_open_grants(&[ace(SID_USERS, bit)], ME),
                vec![SID_USERS.to_string()],
                "DIR_SENSITIVE_MASK must flag dir read bit {bit:#010x}"
            );
        }
        assert!(dir_open_grants(&[ace(SID_USERS, 0x0010_00A0)], ME).is_empty()); // traverse-only

        let ancestor_bits = [
            0x0000_0040u32, // FILE_DELETE_CHILD
            0x0001_0000,    // DELETE
            0x0004_0000,    // WRITE_DAC
            0x0008_0000,    // WRITE_OWNER
            0x1000_0000,    // GENERIC_ALL
        ];
        for bit in ancestor_bits {
            assert_eq!(
                ancestor_unsafe_grants(&[ace(SID_USERS, bit)], ME, ANCESTOR_RENAME_MASK),
                vec![SID_USERS.to_string()],
                "ANCESTOR_RENAME_MASK must flag bit {bit:#010x}"
            );
        }

        let drive_root_bits = [
            0x0000_0040u32, // FILE_DELETE_CHILD
            0x0004_0000,    // WRITE_DAC
            0x0008_0000,    // WRITE_OWNER
            0x1000_0000,    // GENERIC_ALL
        ];
        for bit in drive_root_bits {
            assert_eq!(
                ancestor_unsafe_grants(&[ace(SID_USERS, bit)], ME, DRIVE_ROOT_UNSAFE_MASK),
                vec![SID_USERS.to_string()],
                "DRIVE_ROOT_UNSAFE_MASK must flag bit {bit:#010x}"
            );
        }
        assert!(
            ancestor_unsafe_grants(&[ace(SID_USERS, 0x0001_0000)], ME, DRIVE_ROOT_UNSAFE_MASK)
                .is_empty(),
            "DRIVE_ROOT_UNSAFE_MASK must exclude plain DELETE on drive root"
        );
    }

    #[test]
    fn ancestor_unsafe_grants_allows_owner_rights_and_creator_owner_case_insensitively() {
        let aces = [
            ace(ME, ANCESTOR_RENAME_MASK),
            ace(
                &SID_CREATOR_OWNER.to_ascii_lowercase(),
                ANCESTOR_RENAME_MASK,
            ),
            ace(&SID_OWNER_RIGHTS.to_ascii_lowercase(), ANCESTOR_RENAME_MASK),
            ace(SID_USERS, ANCESTOR_RENAME_MASK),
        ];
        assert_eq!(
            ancestor_unsafe_grants(&aces, ME, ANCESTOR_RENAME_MASK),
            vec![SID_USERS.to_string()]
        );
    }

    #[test]
    fn claim_warning_for_path_deduplicates_per_process() {
        let uniq = uuid::Uuid::new_v4();
        let p1 = std::env::temp_dir().join(format!("ox-claim-warn-a-{uniq}"));
        let p2 = std::env::temp_dir().join(format!("ox-claim-warn-b-{uniq}"));
        assert!(claim_warning_for_path(&p1), "first claim must return true");
        assert!(
            !claim_warning_for_path(&p1),
            "second claim for same path must return false"
        );
        assert!(
            claim_warning_for_path(&p2),
            "distinct path must independently return true"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::io::Write;
    use std::process::Command;

    #[test]
    fn the_temp_volume_keeps_permissions_and_a_missing_dir_uses_its_parent() {
        // Test temp directories live on NTFS (CI runners and developer machines); BUG-24.
        let dir = tempfile::tempdir().unwrap();
        let (fs_name, flags) = volume_info(dir.path()).unwrap();
        assert!(
            volume_keeps_permissions(flags),
            "{fs_name} flags {flags:#x}"
        );
        assert!(!fs_name.is_empty());
        let missing = dir.path().join("not").join("created");
        assert_eq!(volume_info(&missing).unwrap(), (fs_name, flags));
        assert!(!missing.exists(), "volume_info must not create anything");
        assert_eq!(
            ensure_volume_keeps_permissions(&missing, "state directory"),
            Ok(())
        );
    }

    /// A directory on a volume without permissions, when the developer names one
    /// (`OXIDESWARM_TEST_NO_ACL_DIR`, for example a folder on an exFAT USB stick). Skipped otherwise.
    #[test]
    fn a_no_acl_volume_is_refused_when_one_is_available() {
        let Some(dir) = std::env::var_os("OXIDESWARM_TEST_NO_ACL_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let (fs_name, flags) = volume_info(&dir).unwrap();
        assert!(
            !volume_keeps_permissions(flags),
            "{fs_name} keeps permissions"
        );
        let target = dir.join("oxideswarm-state-never-created");
        let err = ensure_volume_keeps_permissions(&target, "state directory").unwrap_err();
        assert!(err.contains(&format!("({fs_name})")), "{err}");
        assert!(!err.contains("icacls"), "{err}");
        assert!(!target.exists());
    }

    /// A temp directory whose DACL grants `Everyone` read with inheritance, like a home folder.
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

    fn allowed_set(user: &str) -> BTreeSet<String> {
        [user, SID_SYSTEM, SID_ADMINISTRATORS]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// Encodes a `S-1-<auth>-<sub0>-...` SID into its binary WinNT representation.
    fn encode_sid_bytes(authority: u8, subs: &[u32]) -> Vec<u8> {
        let mut out = vec![1u8, subs.len() as u8, 0, 0, 0, 0, 0, authority];
        for &sub in subs {
            out.extend_from_slice(&sub.to_le_bytes());
        }
        out
    }

    #[test]
    fn plain_file_in_an_open_parent_is_flagged() {
        let parent = open_parent();
        let path = parent.path().join("plain.txt");
        std::fs::write(&path, b"x").unwrap();
        let (aces, protected) = read_dacl(&path).unwrap();
        assert!(!protected);
        let user = current_user_sid().unwrap();
        let open = open_grants(&aces, &user);
        assert!(open.iter().any(|s| s == SID_EVERYONE), "{open:?}");
    }

    #[test]
    fn private_file_has_a_protected_three_entry_dacl() {
        let parent = open_parent();
        let path = parent.path().join("cluster.secret");
        let mut f = create_private_new(&path).unwrap();
        f.write_all(b"secret\n").unwrap();
        drop(f);

        let user = current_user_sid().unwrap();
        let (aces, protected) = read_dacl(&path).unwrap();
        assert!(protected, "the DACL must not inherit");
        let sids: BTreeSet<String> = aces.iter().map(|a| a.sid.clone()).collect();
        assert_eq!(sids, allowed_set(&user), "{aces:?}");
        assert_eq!(aces.len(), 3, "{aces:?}");
        assert!(!sids.contains(SID_EVERYONE) && !sids.contains(SID_USERS));
        assert!(open_grants(&aces, &user).is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"secret\n");
    }

    #[test]
    fn private_new_refuses_an_existing_file() {
        let parent = open_parent();
        let path = parent.path().join("exists");
        std::fs::write(&path, b"x").unwrap();
        let err = create_private_new(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
    }

    #[test]
    fn private_dir_and_missing_ancestors_are_protected_and_inherit_only_the_three() {
        let parent = open_parent();
        let ancestor = parent.path().join("a");
        let dir = ancestor.join(".oxideswarm");
        create_private_dir_all(&dir).unwrap();
        create_private_dir_all(&dir).unwrap();
        let user = current_user_sid().unwrap();

        for p in [&ancestor, &dir] {
            let (aces, protected) = read_dacl(p).unwrap();
            assert!(protected, "{} must have a protected DACL", p.display());
            let sids: BTreeSet<String> = aces.iter().map(|a| a.sid.clone()).collect();
            assert_eq!(sids, allowed_set(&user), "{p:?}: {aces:?}");
        }

        let inner = dir.join("inherits.txt");
        std::fs::write(&inner, b"x").unwrap();
        let (inner_aces, _) = read_dacl(&inner).unwrap();
        assert!(open_grants(&inner_aces, &user).is_empty(), "{inner_aces:?}");
    }

    #[test]
    fn write_private_replace_replaces_and_stays_private() {
        let parent = open_parent();
        let path = parent.path().join("ticket.txt");
        write_private_replace(&path, b"one").unwrap();
        write_private_replace(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        let user = current_user_sid().unwrap();
        let (aces, protected) = read_dacl(&path).unwrap();
        assert!(protected);
        assert!(open_grants(&aces, &user).is_empty());
    }

    #[test]
    fn write_private_replace_durable_replaces_syncs_and_stays_private() {
        let parent = open_parent();
        let path = parent.path().join("handover.json");
        write_private_replace_durable(&path, b"{\"epoch\":1}\n").unwrap();
        write_private_replace_durable(&path, b"{\"epoch\":2}\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"epoch\":2}\n");
        let user = current_user_sid().unwrap();
        let (aces, protected) = read_dacl(&path).unwrap();
        assert!(protected);
        assert!(open_grants(&aces, &user).is_empty());
    }

    #[test]
    fn parse_dacl_aces_extracts_all_five_windows_allow_ace_types() {
        use windows_sys::Win32::Security::{AddAce, InitializeAcl, ACL};

        let sid_everyone = encode_sid_bytes(1, &[0]); // S-1-1-0
        let sid_network = encode_sid_bytes(5, &[2]); // S-1-5-2
        let sid_anon = encode_sid_bytes(5, &[7]); // S-1-5-7
        let sid_system = encode_sid_bytes(5, &[18]); // S-1-5-18
        let sid_rdp = encode_sid_bytes(5, &[32, 555]); // S-1-5-32-555
        let sid_app_pkg = encode_sid_bytes(15, &[2, 1]); // S-1-15-2-1

        let make_header = |ace_type: u8, ace_flags: u8, total_len: usize| -> [u8; 4] {
            let size = (total_len as u16).to_le_bytes();
            [ace_type, ace_flags, size[0], size[1]]
        };

        // 1. ACCESS_ALLOWED_ACE_TYPE (0x00) for S-1-1-0 with OI|CI (0x03)
        let mut ace_std = Vec::new();
        ace_std.extend_from_slice(&make_header(0x00, 0x03, 8 + sid_everyone.len()));
        ace_std.extend_from_slice(&0x0012_00A9u32.to_le_bytes());
        ace_std.extend_from_slice(&sid_everyone);

        // 2. ACCESS_ALLOWED_CALLBACK_ACE_TYPE (0x09) for S-1-15-2-1 + 8 bytes condition data
        let mut ace_cb = Vec::new();
        ace_cb.extend_from_slice(&make_header(0x09, 0x00, 8 + sid_app_pkg.len() + 8));
        ace_cb.extend_from_slice(&0x0012_0089u32.to_le_bytes());
        ace_cb.extend_from_slice(&sid_app_pkg);
        ace_cb.extend_from_slice(&[0xAA; 8]);

        // 3. ACCESS_ALLOWED_COMPOUND_ACE_TYPE (0x04): server S-1-5-18 impersonating client S-1-5-2
        let mut ace_comp = Vec::new();
        ace_comp.extend_from_slice(&make_header(
            0x04,
            0x00,
            12 + sid_system.len() + sid_network.len(),
        ));
        ace_comp.extend_from_slice(&0x0013_01BFu32.to_le_bytes());
        ace_comp.extend_from_slice(&1u16.to_le_bytes()); // COMPOUND_ACE_IMPERSONATION
        ace_comp.extend_from_slice(&0u16.to_le_bytes()); // Reserved
        ace_comp.extend_from_slice(&sid_system);
        ace_comp.extend_from_slice(&sid_network);

        // 4. ACCESS_ALLOWED_OBJECT_ACE_TYPE (0x05) with 1 GUID (Flags = 0x1) for S-1-5-7
        let mut ace_obj1 = Vec::new();
        ace_obj1.extend_from_slice(&make_header(0x05, 0x08, 12 + 16 + sid_anon.len()));
        ace_obj1.extend_from_slice(&0x0000_0001u32.to_le_bytes());
        ace_obj1.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // ACE_OBJECT_TYPE_PRESENT
        ace_obj1.extend_from_slice(&[0x11; 16]);
        ace_obj1.extend_from_slice(&sid_anon);

        // 5. ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE (0x0B) with 2 GUIDs (Flags = 0x3) + callback
        let mut ace_cb_obj2 = Vec::new();
        ace_cb_obj2.extend_from_slice(&make_header(0x0B, 0x00, 12 + 32 + sid_rdp.len() + 4));
        ace_cb_obj2.extend_from_slice(&0x1000_0000u32.to_le_bytes());
        ace_cb_obj2.extend_from_slice(&0x0000_0003u32.to_le_bytes()); // both GUIDs present
        ace_cb_obj2.extend_from_slice(&[0x22; 32]);
        ace_cb_obj2.extend_from_slice(&sid_rdp);
        ace_cb_obj2.extend_from_slice(&[0xBB; 4]);

        // 6. ACCESS_DENIED_ACE_TYPE (0x01) must be ignored by `parse_dacl_aces`.
        let mut ace_deny = Vec::new();
        ace_deny.extend_from_slice(&make_header(0x01, 0x00, 8 + sid_everyone.len()));
        ace_deny.extend_from_slice(&0x001F_01FFu32.to_le_bytes());
        ace_deny.extend_from_slice(&sid_everyone);

        let mut all_raw = Vec::new();
        for a in [
            &ace_std,
            &ace_cb,
            &ace_comp,
            &ace_obj1,
            &ace_cb_obj2,
            &ace_deny,
        ] {
            all_raw.extend_from_slice(a);
        }

        // Build a real Win32 ACL (ACL_REVISION_DS = 4) and parse it via GetAclInformation/GetAce.
        let mut acl_buf = vec![0u32; 256];
        let acl_ptr = acl_buf.as_mut_ptr().cast::<ACL>();
        let acl_bytes = (acl_buf.len() * 4) as u32;
        // SAFETY: `acl_ptr` points to the live, DWORD-aligned 1024-byte `acl_buf`, and
        // `acl_bytes` is exactly its size.
        assert_ne!(unsafe { InitializeAcl(acl_ptr, acl_bytes, 4) }, 0);
        assert_ne!(
            // SAFETY: `acl_ptr` is the ACL just initialized in `acl_buf`; `all_raw` is a live
            // buffer passed with its own length, which `AddAce` only reads.
            unsafe {
                AddAce(
                    acl_ptr,
                    4,
                    u32::MAX,
                    all_raw.as_ptr().cast(),
                    all_raw.len() as u32,
                )
            },
            0
        );

        // SAFETY: `acl_ptr` points to the 1024-byte `acl_buf` initialized by `InitializeAcl`.
        let parsed = unsafe { win::parse_dacl_aces(acl_ptr) }.unwrap();
        assert_eq!(
            parsed,
            vec![
                DaclAce {
                    sid: SID_EVERYONE.to_string(),
                    mask: 0x0012_00A9,
                    flags: 0x03,
                },
                DaclAce {
                    sid: SID_ALL_APP_PACKAGES.to_string(),
                    mask: 0x0012_0089,
                    flags: 0x00,
                },
                DaclAce {
                    sid: SID_SYSTEM.to_string(),
                    mask: 0x0013_01BF,
                    flags: 0x00,
                },
                DaclAce {
                    sid: SID_NETWORK.to_string(),
                    mask: 0x0013_01BF,
                    flags: 0x00,
                },
                DaclAce {
                    sid: SID_ANONYMOUS_LOGON.to_string(),
                    mask: 0x0000_0001,
                    flags: 0x08,
                },
                DaclAce {
                    sid: SID_REMOTE_DESKTOP_USERS.to_string(),
                    mask: 0x1000_0000,
                    flags: 0x00,
                },
            ]
        );
        let offenders = dir_open_grants(&parsed, "S-1-5-21-1-2-3-1001");
        assert_eq!(
            offenders,
            vec![
                SID_EVERYONE.to_string(),
                SID_ALL_APP_PACKAGES.to_string(),
                SID_NETWORK.to_string(),
                SID_ANONYMOUS_LOGON.to_string(),
                SID_REMOTE_DESKTOP_USERS.to_string(),
            ]
        );

        // Truncated allow ACE is rejected rather than reading out of bounds.
        assert!(win::parse_ace_bytes(&ace_obj1[..18]).is_err());
    }

    #[test]
    fn parse_dacl_aces_rejects_malformed_acl_running_past_bounds_without_panic() {
        use windows_sys::Win32::Security::{AddAce, InitializeAcl, ACL};

        let sid_everyone = encode_sid_bytes(1, &[0]); // 12 bytes -> 20-byte standard ACE
        let mut ace = Vec::new();
        let ace_len = (8 + sid_everyone.len()) as u16; // 20
        ace.extend_from_slice(&[0x00, 0x00, ace_len as u8, (ace_len >> 8) as u8]);
        ace.extend_from_slice(&0x0012_00A9u32.to_le_bytes());
        ace.extend_from_slice(&sid_everyone);

        let mut two_aces = Vec::new();
        two_aces.extend_from_slice(&ace);
        two_aces.extend_from_slice(&ace);

        let mut aligned_acl = [0u32; 24]; // 96 bytes, DWORD-aligned for InitializeAcl / AddAce
        let aligned_ptr = aligned_acl.as_mut_ptr().cast::<ACL>();
        // SAFETY: `aligned_ptr` points to the live, DWORD-aligned 96-byte `aligned_acl`, and 96
        // is exactly its size.
        assert_ne!(unsafe { InitializeAcl(aligned_ptr, 96, 2) }, 0);
        assert_ne!(
            // SAFETY: `aligned_ptr` is the ACL just initialized in `aligned_acl`; `two_aces` is a
            // live buffer passed with its own length, which `AddAce` only reads.
            unsafe {
                AddAce(
                    aligned_ptr,
                    2,
                    u32::MAX,
                    two_aces.as_ptr().cast(),
                    two_aces.len() as u32,
                )
            },
            0
        );
        assert_eq!(
            // SAFETY: `aligned_ptr` points to the 96-byte `aligned_acl` initialized by
            // `InitializeAcl`.
            unsafe { win::parse_dacl_aces(aligned_ptr) }.unwrap().len(),
            2
        );

        // Copy into a 1-byte-misaligned slice to verify unaligned `ACE_HEADER` reads + bounds checks.
        let mut unaligned_buf = [0u8; 128];
        // SAFETY: `aligned_ptr` points to the 96 initialized bytes of `aligned_acl`, which is not
        // written while this shared slice is in use (only by the `copy_from_slice` below).
        let aligned_bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(aligned_ptr.cast::<u8>(), 96) };
        let acl_slice = &mut unaligned_buf[1..97];
        acl_slice.copy_from_slice(aligned_bytes);
        let unaligned_ptr = acl_slice.as_mut_ptr().cast::<ACL>();
        // 8-byte ACL header + two 20-byte ACEs = 48 bytes in use.
        assert_eq!(
            // SAFETY: `unaligned_ptr` points to the 96-byte `acl_slice` slice.
            unsafe { win::parse_dacl_aces_bounded(unaligned_ptr, 96, 2, 48) }
                .unwrap()
                .len(),
            2
        );

        // 1. Corrupt the second ACE's `AceSize` (at offset 8 + 20 + 2 = 30) to 24 bytes while
        //    `AclBytesInUse` is 40 (`8 + 20 + 12`): `ace_size (24) <= bytes_in_use (40)` would
        //    pass a naive size-only check, whereas `off + ace_size = 28 + 24 = 52 > 40` catches it.
        acl_slice[30..32].copy_from_slice(&24u16.to_le_bytes());
        let unaligned_ptr = acl_slice.as_mut_ptr().cast::<ACL>();
        assert!(
            // SAFETY: `unaligned_ptr` was just re-derived from the 96-byte `acl_slice` slice after the write above.
            unsafe { win::parse_dacl_aces_bounded(unaligned_ptr, 96, 2, 40) }.is_err(),
            "ACE running past AclBytesInUse must be refused"
        );

        // 2. Corrupt the second ACE's `AceSize` to 80 so `off + ace_size = 28 + 80 = 108 > AclSize (96)`
        //    on both the unaligned buffer and the aligned ACL passed to `parse_dacl_aces`.
        acl_slice[30..32].copy_from_slice(&80u16.to_le_bytes());
        let unaligned_ptr = acl_slice.as_mut_ptr().cast::<ACL>();
        assert!(
            // SAFETY: `unaligned_ptr` was just re-derived from the 96-byte `acl_slice` slice after the write above.
            unsafe { win::parse_dacl_aces_bounded(unaligned_ptr, 96, 2, 48) }.is_err(),
            "unaligned malformed ACL running past AclSize must be refused"
        );
        // SAFETY: `aligned_ptr` points to the 96 bytes of `aligned_acl`, which nothing else
        // accesses while this unique slice is in use; `aligned_bytes` is no longer used.
        let aligned_bytes_mut: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(aligned_ptr.cast::<u8>(), 96) };
        aligned_bytes_mut[30..32].copy_from_slice(&80u16.to_le_bytes());
        assert!(
            // SAFETY: `aligned_ptr` points to 96 readable bytes (`(*aligned_ptr).AclSize == 96`).
            unsafe { win::parse_dacl_aces(aligned_ptr) }.is_err(),
            "malformed ACL running past AclSize must be refused without panicking"
        );

        // 3. `ACE_HEADER` itself extending past `AclBytesInUse` (`off = 28, bytes_in_use = 30`).
        acl_slice[30..32].copy_from_slice(&20u16.to_le_bytes());
        let unaligned_ptr = acl_slice.as_mut_ptr().cast::<ACL>();
        assert!(
            // SAFETY: `unaligned_ptr` was just re-derived from the 96-byte `acl_slice` slice after the write above.
            unsafe { win::parse_dacl_aces_bounded(unaligned_ptr, 96, 2, 30) }.is_err(),
            "ACE header extending past AclBytesInUse must be refused"
        );
    }

    #[test]
    fn icacls_printed_remedies_remove_both_inherited_and_explicit_foreign_grants() {
        use std::os::windows::process::CommandExt;

        let parent = open_parent();
        let user = current_user_sid().unwrap();

        // 1. Directory with BOTH inherited (`Everyone`, `Users`) AND explicit (`NETWORK`,
        //    `ANONYMOUS LOGON`) grants: without `/remove:g`, `/inheritance:r /grant:r` alone would
        //    leave the explicit `NETWORK` and `ANONYMOUS LOGON` grants behind.
        let dir = parent.path().join("explicit_and_inherited_dir");
        std::fs::create_dir(&dir).unwrap();
        let status = Command::new("icacls")
            .arg(&dir)
            .args([
                "/grant",
                &format!("*{SID_NETWORK}:(OI)(CI)R"),
                &format!("*{SID_ANONYMOUS_LOGON}:(OI)(CI)R"),
            ])
            .status()
            .expect("icacls /grant");
        assert!(status.success());

        let (before_dir_aces, _) = read_dacl(&dir).unwrap();
        let dir_offenders = dir_open_grants(&before_dir_aces, &user);
        assert!(dir_offenders.contains(&SID_NETWORK.to_string()));
        assert!(dir_offenders.contains(&SID_EVERYONE.to_string()));

        let dir_warn = open_dir_acl_warning_for_aces(
            &dir,
            &before_dir_aces,
            &dir_offenders,
            &user,
            sid_is_resolvable,
        )
        .unwrap();
        let dir_cmd = dir_warn
            .split("to make it private run: ")
            .nth(1)
            .expect("remedy command in dir warning");
        let run_dir = Command::new("cmd")
            .arg("/C")
            .raw_arg(dir_cmd)
            .output()
            .expect("run printed dir icacls remedy");
        assert!(
            run_dir.status.success(),
            "dir remedy failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run_dir.stdout),
            String::from_utf8_lossy(&run_dir.stderr)
        );

        let (after_dir_aces, after_dir_prot) = read_dacl(&dir).unwrap();
        assert!(after_dir_prot);
        assert!(
            dir_open_grants(&after_dir_aces, &user).is_empty(),
            "printed dir remedy must leave zero foreign grants: {after_dir_aces:?}"
        );

        // 2. Private file with BOTH inherited AND explicit foreign grants (`open_acl_warning`).
        let secret = parent.path().join("cluster.secret");
        std::fs::write(&secret, b"secret").unwrap();
        let status_file = Command::new("icacls")
            .arg(&secret)
            .args(["/grant", &format!("*{SID_NETWORK}:R")])
            .status()
            .expect("icacls /grant file");
        assert!(status_file.success());

        let (before_file_aces, _) = read_dacl(&secret).unwrap();
        let file_offenders = open_grants(&before_file_aces, &user);
        assert!(file_offenders.contains(&SID_NETWORK.to_string()));

        let file_warn = open_acl_warning_for_aces(
            &secret,
            "cluster secret file",
            &before_file_aces,
            &file_offenders,
            &user,
            sid_is_resolvable,
        )
        .unwrap();
        let file_cmd = file_warn
            .split("to make it private run: ")
            .nth(1)
            .expect("remedy command in file warning");
        let run_file = Command::new("cmd")
            .arg("/C")
            .raw_arg(file_cmd)
            .output()
            .expect("run printed file icacls remedy");
        assert!(
            run_file.status.success(),
            "file remedy failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run_file.stdout),
            String::from_utf8_lossy(&run_file.stderr)
        );

        let (after_file_aces, after_file_prot) = read_dacl(&secret).unwrap();
        assert!(after_file_prot);
        assert!(
            open_grants(&after_file_aces, &user).is_empty(),
            "printed file remedy must leave zero foreign grants: {after_file_aces:?}"
        );
    }

    fn grant_synthetic_sid_via_powershell(path: &Path, sid: &str, dir: bool) {
        let inheritance = if dir {
            "'ContainerInherit, ObjectInherit', 'None'"
        } else {
            "'None', 'None'"
        };
        let ps_path = path.to_string_lossy().replace('\'', "''");
        let script = format!(
            "$item = Get-Item -LiteralPath '{ps_path}' -Force; \
             $acl = $item.GetAccessControl([System.Security.AccessControl.AccessControlSections]::Access); \
             $id = [Security.Principal.SecurityIdentifier]'{sid}'; \
             $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(\
                 $id, 'ReadAndExecute', {inheritance}, 'Allow'))); \
             $item.SetAccessControl($acl)"
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .expect("run powershell SetAccessControl");
        assert!(
            out.status.success(),
            "SetAccessControl failed for {sid} on {}: stdout={} stderr={}",
            path.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn icacls_printed_remedy_handles_inherited_and_explicit_unresolvable_sids() {
        use std::os::windows::process::CommandExt;

        const UNRES_INH: &str = "S-1-5-21-111111111-222222222-333333333-88888";
        const UNRES_EXP: &str = "S-1-5-21-111111111-222222222-333333333-99999";

        let root = tempfile::tempdir().unwrap();
        let user = current_user_sid().unwrap();

        assert!(!sid_is_resolvable(UNRES_INH));
        assert!(!sid_is_resolvable(UNRES_EXP));
        assert!(sid_is_resolvable(SID_EVERYONE));
        assert!(sid_is_resolvable(&user));

        // Case A: Inherited-only unresolvable SID from a parent folder (BUG-39).
        let inh_parent = root.path().join("inh_parent");
        create_private_dir_all(&inh_parent).unwrap();
        grant_synthetic_sid_via_powershell(&inh_parent, UNRES_INH, true);

        let inh_dir = inh_parent.join("child_dir");
        std::fs::create_dir(&inh_dir).unwrap();
        let (inh_dir_aces, _) = read_dacl(&inh_dir).unwrap();
        let inh_dir_offenders = dir_open_grants(&inh_dir_aces, &user);
        assert!(
            inh_dir_offenders.contains(&UNRES_INH.to_string()),
            "{inh_dir_offenders:?}"
        );
        let inh_dir_warn = open_dir_acl_warning_for_aces(
            &inh_dir,
            &inh_dir_aces,
            &inh_dir_offenders,
            &user,
            sid_is_resolvable,
        )
        .unwrap();
        let inh_dir_cmd = inh_dir_warn
            .split("to make it private run: ")
            .nth(1)
            .expect("remedy command in inherited dir warning");
        assert!(
            !inh_dir_cmd.contains("/remove:g") && !inh_dir_cmd.contains("/reset"),
            "inherited-only dir must omit /remove:g and /reset: {inh_dir_cmd}"
        );
        let run_inh_dir = Command::new("cmd")
            .arg("/C")
            .raw_arg(inh_dir_cmd)
            .output()
            .expect("run inherited dir remedy");
        assert!(
            run_inh_dir.status.success(),
            "inherited dir remedy failed (cmd={inh_dir_cmd}): stdout={} stderr={}",
            String::from_utf8_lossy(&run_inh_dir.stdout),
            String::from_utf8_lossy(&run_inh_dir.stderr)
        );
        let (after_inh_dir_aces, after_inh_dir_prot) = read_dacl(&inh_dir).unwrap();
        assert!(after_inh_dir_prot);
        assert!(
            dir_open_grants(&after_inh_dir_aces, &user).is_empty(),
            "{after_inh_dir_aces:?}"
        );

        let inh_file = inh_parent.join("cluster.secret");
        std::fs::write(&inh_file, b"secret").unwrap();
        let (inh_file_aces, _) = read_dacl(&inh_file).unwrap();
        let inh_file_offenders = open_grants(&inh_file_aces, &user);
        assert!(
            inh_file_offenders.contains(&UNRES_INH.to_string()),
            "{inh_file_offenders:?}"
        );
        let inh_file_warn = open_acl_warning_for_aces(
            &inh_file,
            "cluster secret file",
            &inh_file_aces,
            &inh_file_offenders,
            &user,
            sid_is_resolvable,
        )
        .unwrap();
        let inh_file_cmd = inh_file_warn
            .split("to make it private run: ")
            .nth(1)
            .expect("remedy command in inherited file warning");
        assert!(
            !inh_file_cmd.contains("/remove:g") && !inh_file_cmd.contains("/reset"),
            "inherited-only file must omit /remove:g and /reset: {inh_file_cmd}"
        );
        let run_inh_file = Command::new("cmd")
            .arg("/C")
            .raw_arg(inh_file_cmd)
            .output()
            .expect("run inherited file remedy");
        assert!(
            run_inh_file.status.success(),
            "inherited file remedy failed (cmd={inh_file_cmd}): stdout={} stderr={}",
            String::from_utf8_lossy(&run_inh_file.stdout),
            String::from_utf8_lossy(&run_inh_file.stderr)
        );
        let (after_inh_file_aces, after_inh_file_prot) = read_dacl(&inh_file).unwrap();
        assert!(after_inh_file_prot);
        assert!(
            open_grants(&after_inh_file_aces, &user).is_empty(),
            "{after_inh_file_aces:?}"
        );

        // Case B: Explicit unresolvable SID directly on dir and file (BUG-39).
        let exp_parent = root.path().join("exp_parent");
        create_private_dir_all(&exp_parent).unwrap();

        let exp_dir = exp_parent.join("explicit_dir");
        std::fs::create_dir(&exp_dir).unwrap();
        grant_synthetic_sid_via_powershell(&exp_dir, UNRES_EXP, true);
        let (exp_dir_aces, _) = read_dacl(&exp_dir).unwrap();
        let exp_dir_offenders = dir_open_grants(&exp_dir_aces, &user);
        assert!(
            exp_dir_offenders.contains(&UNRES_EXP.to_string()),
            "{exp_dir_offenders:?}"
        );
        let exp_dir_warn = open_dir_acl_warning_for_aces(
            &exp_dir,
            &exp_dir_aces,
            &exp_dir_offenders,
            &user,
            sid_is_resolvable,
        )
        .unwrap();
        let exp_dir_cmd = exp_dir_warn
            .split("to make it private run: ")
            .nth(1)
            .expect("remedy command in explicit dir warning");
        assert!(
            exp_dir_cmd.contains("/reset && icacls") && !exp_dir_cmd.contains("/remove:g"),
            "explicit unresolvable dir must use /reset chain: {exp_dir_cmd}"
        );
        let run_exp_dir = Command::new("cmd")
            .arg("/C")
            .raw_arg(exp_dir_cmd)
            .output()
            .expect("run explicit dir remedy");
        assert!(
            run_exp_dir.status.success(),
            "explicit dir remedy failed (cmd={exp_dir_cmd}): stdout={} stderr={}",
            String::from_utf8_lossy(&run_exp_dir.stdout),
            String::from_utf8_lossy(&run_exp_dir.stderr)
        );
        let (after_exp_dir_aces, after_exp_dir_prot) = read_dacl(&exp_dir).unwrap();
        assert!(after_exp_dir_prot);
        assert!(
            dir_open_grants(&after_exp_dir_aces, &user).is_empty(),
            "{after_exp_dir_aces:?}"
        );

        let exp_file = exp_parent.join("explicit.secret");
        std::fs::write(&exp_file, b"secret").unwrap();
        grant_synthetic_sid_via_powershell(&exp_file, UNRES_EXP, false);
        let (exp_file_aces, _) = read_dacl(&exp_file).unwrap();
        let exp_file_offenders = open_grants(&exp_file_aces, &user);
        assert!(
            exp_file_offenders.contains(&UNRES_EXP.to_string()),
            "{exp_file_offenders:?}"
        );
        let exp_file_warn = open_acl_warning_for_aces(
            &exp_file,
            "cluster secret file",
            &exp_file_aces,
            &exp_file_offenders,
            &user,
            sid_is_resolvable,
        )
        .unwrap();
        let exp_file_cmd = exp_file_warn
            .split("to make it private run: ")
            .nth(1)
            .expect("remedy command in explicit file warning");
        assert!(
            exp_file_cmd.contains("/reset && icacls") && !exp_file_cmd.contains("/remove:g"),
            "explicit unresolvable file must use /reset chain: {exp_file_cmd}"
        );
        let run_exp_file = Command::new("cmd")
            .arg("/C")
            .raw_arg(exp_file_cmd)
            .output()
            .expect("run explicit file remedy");
        assert!(
            run_exp_file.status.success(),
            "explicit file remedy failed (cmd={exp_file_cmd}): stdout={} stderr={}",
            String::from_utf8_lossy(&run_exp_file.stdout),
            String::from_utf8_lossy(&run_exp_file.stderr)
        );
        let (after_exp_file_aces, after_exp_file_prot) = read_dacl(&exp_file).unwrap();
        assert!(after_exp_file_prot);
        assert!(
            open_grants(&after_exp_file_aces, &user).is_empty(),
            "{after_exp_file_aces:?}"
        );
    }
}
