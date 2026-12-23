//! AppContainer child process creation, restricted LUA token handling, and stdio pipes.

use super::acl::{alloc_aligned_win32_buf, checked_win32_struct_len, explicit_access, OwnedSid};
use super::WINDOWS_SPAWN_LOCK;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use windows_sys::Win32::Foundation::{
    CloseHandle, LocalFree, SetHandleInformation, ERROR_SUCCESS, HANDLE, HANDLE_FLAG_INHERIT,
    HLOCAL, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{SetEntriesInAclW, GRANT_ACCESS};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, DuplicateTokenEx, GetTokenInformation, SecurityImpersonation,
    SetTokenInformation, TokenDefaultDacl, TokenElevation, TokenOwner, TokenPrimary, ACL,
    LUA_TOKEN, NO_INHERITANCE, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL,
    TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_OWNER, TOKEN_QUERY,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

#[link(name = "kernel32")]
extern "system" {
    fn SetErrorMode(umode: u32) -> u32;
}

/// Logs once per worker process why an elevated worker refuses to use its own token.
fn log_elevated_token_refusal_once(message: &str) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        tracing::warn!("{message}");
    }
}

/// Returns `true` if the current worker process token is elevated (`TokenElevation != 0`).
pub fn is_process_elevated() -> bool {
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle;
    // `OpenProcessToken` yields an owned handle closed once below when non-null, and
    // `GetTokenInformation` writes `size_of::<TOKEN_ELEVATION>()` bytes into `elev`.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut needed: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut TOKEN_ELEVATION as *mut core::ffi::c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut needed,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

/// Sets `TokenOwner = user_sid` and merges an explicit `CurrentUser:(GENERIC_ALL | FILE_ALL_ACCESS)`
/// (`0x101F_01FF`, `NO_INHERITANCE`) allow ACE into `token`'s `TokenDefaultDacl` (never adding
/// `BUILTIN\Users` or `Everyone`).
///
/// # Safety
/// - `token` must be null (no-op) or a live handle to an opened process/restricted token with
///   `TOKEN_QUERY` and `TOKEN_ADJUST_DEFAULT` access.
/// - `user_sid` must point to a valid Win32 `SID` buffer that remains live for this call.
unsafe fn apply_current_user_owner_and_default_dacl(token: HANDLE, user_sid: PSID) {
    if token.is_null() {
        return;
    }
    let owner = TOKEN_OWNER { Owner: user_sid };
    let _ = SetTokenInformation(
        token,
        TokenOwner,
        &owner as *const TOKEN_OWNER as *const core::ffi::c_void,
        std::mem::size_of::<TOKEN_OWNER>() as u32,
    );

    let mut needed: u32 = 0;
    let _ = GetTokenInformation(
        token,
        TokenDefaultDacl,
        std::ptr::null_mut(),
        0,
        &mut needed,
    );
    if needed == 0 {
        return;
    }
    let mut buf = alloc_aligned_win32_buf(needed as usize);
    let buf_bytes = buf.len() * std::mem::size_of::<usize>();
    let Ok(cap_u32) = u32::try_from(buf_bytes) else {
        return;
    };
    if GetTokenInformation(
        token,
        TokenDefaultDacl,
        buf.as_mut_ptr() as *mut core::ffi::c_void,
        cap_u32,
        &mut needed,
    ) == 0
    {
        return;
    }
    if checked_win32_struct_len::<TOKEN_DEFAULT_DACL>(needed, buf_bytes, "TOKEN_DEFAULT_DACL")
        .is_err()
    {
        return;
    }
    let tdd = &*(buf.as_ptr() as *const TOKEN_DEFAULT_DACL);
    if tdd.DefaultDacl.is_null() {
        return;
    }
    const FULL_DEFAULT_MASK: u32 = 0x101F_01FF;
    let entry = explicit_access(user_sid, FULL_DEFAULT_MASK, GRANT_ACCESS, NO_INHERITANCE);
    let mut new_dacl: *mut ACL = std::ptr::null_mut();
    if SetEntriesInAclW(1, &entry, tdd.DefaultDacl, &mut new_dacl) == ERROR_SUCCESS
        && !new_dacl.is_null()
    {
        let new_tdd = TOKEN_DEFAULT_DACL {
            DefaultDacl: new_dacl,
        };
        let _ = SetTokenInformation(
            token,
            TokenDefaultDacl,
            &new_tdd as *const TOKEN_DEFAULT_DACL as *const core::ffi::c_void,
            std::mem::size_of::<TOKEN_DEFAULT_DACL>() as u32,
        );
        LocalFree(new_dacl as HLOCAL);
    }
}

/// Creates and caches a primary LUA-filtered child token (`CreateRestrictedToken` with
/// `LUA_TOKEN` + `DuplicateTokenEx` with `TokenPrimary`, `TokenOwner = CurrentUser`, and
/// `TokenDefaultDacl` granting `CurrentUser`, `SYSTEM`, and `Administrators` — never
/// `BUILTIN\Users` or `Everyone`) when the worker runs elevated (`is_process_elevated() == true`).
///
/// Note on elevated sessions (`runneradmin` on GitHub Actions `windows-latest`):
/// - `CreateProcessAsUserW` without `SeAssignPrimaryTokenPrivilege` is only permitted by
///   `ntoskrnl.exe!SeIsTokenAssignableToProcess` when the primary token is a restricted child
///   token sharing the calling process's `AuthenticationId` (`AdminLogonId`); a token with a
///   different `AuthenticationId` (such as `LogonUserW`) is rejected with
///   `ERROR_PRIVILEGE_NOT_HELD (os error 1314)`.
/// - Under an elevated split-token logon session, `\Sessions\<S>\DosDevices\<AdminLogonId>` is
///   created by the kernel before the worker starts with `TokenOwner = BUILTIN\Administrators`
///   (`O:BA D:(A;OICI;...;;;SY)(A;OICI;...;;;BA)`), which has no ACE for `CurrentUser`. Because
///   OxideSwarm never edits Object Manager DACLs (`\??`, `\GLOBAL??`, `\Device\Null`) or grants
///   broad SIDs, opening `\??\NUL` inside an AppContainer under an elevated runner returns
///   `ERROR_ACCESS_DENIED (5)`, whereas on normal non-elevated Windows workers
///   `\Sessions\<S>\DosDevices\<LogonId>` has `(A;;CCDCLCSWSDRCWDWO;;;<CurrentUser>)` and
///   `\??\NUL` works natively.
///
/// Returns `None` when the worker is not elevated.
fn get_or_init_worker_lua_token() -> Option<HANDLE> {
    static WORKER_LUA_TOKEN: OnceLock<Option<usize>> = OnceLock::new();
    WORKER_LUA_TOKEN
        .get_or_init(|| {
            if !is_process_elevated() {
                return None;
            }
            ensure_process_token_default_dacl_grants_current_user();
            let user_sid = OwnedSid::current_user().ok()?;
            // SAFETY: `proc_token` and `restricted_token` are closed once via `CloseHandle`; `user_sid`
            // borrows a live `OwnedSid` across `apply_current_user_owner_and_default_dacl`; and
            // `primary_token` stays open for the worker's lifetime in `WORKER_LUA_TOKEN`.
            unsafe {
                let mut proc_token: HANDLE = std::ptr::null_mut();
                if OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
                    &mut proc_token,
                ) == 0
                    || proc_token.is_null()
                {
                    return None;
                }
                let mut restricted_token: HANDLE = std::ptr::null_mut();
                let ok = CreateRestrictedToken(
                    proc_token,
                    LUA_TOKEN,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut restricted_token,
                );
                CloseHandle(proc_token);
                if ok == 0 || restricted_token.is_null() {
                    return None;
                }
                apply_current_user_owner_and_default_dacl(restricted_token, user_sid.as_psid());

                let mut primary_token: HANDLE = std::ptr::null_mut();
                let dup_ok = DuplicateTokenEx(
                    restricted_token,
                    TOKEN_ASSIGN_PRIMARY
                        | TOKEN_DUPLICATE
                        | TOKEN_QUERY
                        | TOKEN_ADJUST_DEFAULT
                        | TOKEN_ADJUST_SESSIONID,
                    std::ptr::null(),
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut primary_token,
                );
                CloseHandle(restricted_token);
                if dup_ok == 0 || primary_token.is_null() {
                    return None;
                }
                apply_current_user_owner_and_default_dacl(primary_token, user_sid.as_psid());
                Some(primary_token as usize)
            }
        })
        .map(|primary| primary as HANDLE)
}

/// When the worker process runs under an elevated Administrator token (such as `runneradmin`
/// on GitHub Actions `windows-latest`, where Windows sets `TokenOwner = BUILTIN\Administrators`
/// and `TokenDefaultDacl = D:(A;;GA;;;BA)(A;;GA;;;SY)` with no ACE for `TokenUser`), sets
/// `TokenOwner = CurrentUser` and adds `CurrentUser` (never `BUILTIN\Users` or `Everyone`) to
/// the elevated worker token's `TokenDefaultDacl`. Does nothing when the worker process is not
/// elevated.
pub(super) fn ensure_process_token_default_dacl_grants_current_user() {
    static DONE: OnceLock<()> = OnceLock::new();
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle; `token` is
    // closed once via `CloseHandle`; and `user_sid` borrows a live `OwnedSid` during
    // `apply_current_user_owner_and_default_dacl`.
    DONE.get_or_init(|| unsafe {
        if !is_process_elevated() {
            return;
        }
        let Ok(user_sid) = OwnedSid::current_user() else {
            return;
        };
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
            &mut token,
        ) != 0
            && !token.is_null()
        {
            apply_current_user_owner_and_default_dacl(token, user_sid.as_psid());
            CloseHandle(token);
        }
    });
}

struct WinProcessHandle(HANDLE);
// SAFETY: `WinProcessHandle` solely owns an OS process handle that is safe to transfer
// across threads and only closed once in `Drop`.
unsafe impl Send for WinProcessHandle {}
// SAFETY: `&WinProcessHandle` only exposes the raw handle for synchronized Win32 waits and
// termination (`WaitForSingleObject`, `GetExitCodeProcess`, `TerminateProcess`).
unsafe impl Sync for WinProcessHandle {}

impl Drop for WinProcessHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned non-null child process handle closed once on drop.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// A child process spawned inside a Windows AppContainer via `CreateProcessW` +
/// `STARTUPINFOEXW` (`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`).
pub struct AppContainerChild {
    process: Arc<WinProcessHandle>,
    pid: u32,
    pub stdin: Option<tokio::fs::File>,
    pub stdout: Option<tokio::fs::File>,
    pub stderr: Option<tokio::fs::File>,
    exited: bool,
}

impl AppContainerChild {
    pub fn id(&self) -> Option<u32> {
        if self.exited {
            None
        } else {
            Some(self.pid)
        }
    }

    pub fn raw_handle(&self) -> Option<*mut core::ffi::c_void> {
        if self.exited {
            None
        } else {
            Some(self.process.0)
        }
    }

    pub fn start_kill(&mut self) -> io::Result<()> {
        if !self.exited {
            // SAFETY: While `!self.exited`, `self.process` retains an open process handle (`self.0`).
            unsafe {
                let _ = TerminateProcess(self.process.0, 1);
            }
        }
        Ok(())
    }

    pub async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        drop(self.stdin.take());
        let proc_handle = Arc::clone(&self.process);
        // SAFETY: `proc_handle` holds an `Arc<WinProcessHandle>` keeping `proc_handle.0` open
        // across blocking `WaitForSingleObject` and `GetExitCodeProcess(&mut code)`.
        let status = tokio::task::spawn_blocking(move || unsafe {
            let wait_rc = WaitForSingleObject(proc_handle.0, INFINITE);
            if wait_rc != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }
            let mut code: u32 = 1;
            if GetExitCodeProcess(proc_handle.0, &mut code) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(std::process::ExitStatus::from_raw(code))
        })
        .await
        .map_err(|e| io::Error::other(format!("AppContainer wait join error: {e}")))??;
        self.exited = true;
        Ok(status)
    }
}

impl Drop for AppContainerChild {
    fn drop(&mut self) {
        if !self.exited {
            // SAFETY: `self.process` still keeps the OS process handle open before drop cleanup.
            unsafe {
                let _ = TerminateProcess(self.process.0, 1);
            }
        }
    }
}

fn append_windows_quoted_arg(cmd: &mut Vec<u16>, arg: &OsStr, force_quotes: bool) {
    let wide: Vec<u16> = arg.encode_wide().collect();
    let needs_quotes = force_quotes
        || wide.is_empty()
        || wide.iter().any(|&c| {
            c == b' ' as u16
                || c == b'\t' as u16
                || c == b'\n' as u16
                || c == 0x0b
                || c == b'"' as u16
        });
    if !needs_quotes {
        cmd.extend_from_slice(&wide);
        return;
    }
    cmd.push(b'"' as u16);
    let mut backslashes = 0usize;
    for &ch in &wide {
        if ch == b'\\' as u16 {
            backslashes += 1;
        } else if ch == b'"' as u16 {
            for _ in 0..(backslashes * 2 + 1) {
                cmd.push(b'\\' as u16);
            }
            cmd.push(b'"' as u16);
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                cmd.push(b'\\' as u16);
            }
            backslashes = 0;
            cmd.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        cmd.push(b'\\' as u16);
    }
    cmd.push(b'"' as u16);
}

fn wide_eq_ascii_ignore_case(wide: &[u16], ascii: &[u8]) -> bool {
    wide.len() == ascii.len()
        && wide
            .iter()
            .zip(ascii.iter())
            .all(|(&w, &a)| u8::try_from(w).is_ok_and(|b| b.eq_ignore_ascii_case(&a)))
}

/// Returns `true` when `path` refers to a Windows `.bat` or `.cmd` script, accounting for
/// Windows path normalization that strips trailing ASCII dots and spaces from file names.
fn is_batch_script_path(path: &Path) -> bool {
    let raw_wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if matches!(raw_wide.last().copied(), Some(c) if c == b'\\' as u16 || c == b'/' as u16) {
        return false;
    }
    let Some(file_name) = path.file_name() else {
        return false;
    };
    let mut wide: Vec<u16> = file_name.encode_wide().collect();
    while matches!(wide.last().copied(), Some(c) if c == b'.' as u16 || c == b' ' as u16) {
        wide.pop();
    }
    let Some(dot_pos) = wide.iter().rposition(|&c| c == b'.' as u16) else {
        return false;
    };
    let ext = &wide[dot_pos + 1..];
    wide_eq_ascii_ignore_case(ext, b"bat") || wide_eq_ascii_ignore_case(ext, b"cmd")
}

/// Appends one path or argument for `cmd.exe /d /v:OFF /s /c "..."`, quoting whitespace and
/// `cmd.exe` metacharacters and refusing characters (`NUL`, `CR`, `LF`, `"`, `%`) that `cmd.exe`
/// cannot pass literally to a batch script.
fn append_windows_bat_quoted_arg(
    cmd: &mut Vec<u16>,
    arg: &OsStr,
    force_quotes: bool,
) -> io::Result<()> {
    let wide: Vec<u16> = arg.encode_wide().collect();
    for &c in &wide {
        if c == 0 || c == b'\r' as u16 || c == b'\n' as u16 || c == b'"' as u16 || c == b'%' as u16
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to spawn Windows batch script with unsupported character (NUL, CR, LF, '\"', or '%') in path or argument",
            ));
        }
    }
    let needs_quotes = force_quotes
        || wide.is_empty()
        || wide.iter().any(|&c| {
            c == b' ' as u16
                || c == b'\t' as u16
                || c == 0x0b
                || c == 0x0c
                || c == b'&' as u16
                || c == b'|' as u16
                || c == b'<' as u16
                || c == b'>' as u16
                || c == b'(' as u16
                || c == b')' as u16
                || c == b'^' as u16
                || c == b'!' as u16
                || c == b';' as u16
                || c == b',' as u16
                || c == b'=' as u16
                || c == b'\'' as u16
                || c == b'`' as u16
        });
    if !needs_quotes {
        cmd.extend_from_slice(&wide);
        return Ok(());
    }
    cmd.push(b'"' as u16);
    cmd.extend_from_slice(&wide);
    cmd.push(b'"' as u16);
    Ok(())
}

fn build_windows_bat_command_line(
    cmd_exe: &Path,
    std_cmd: &std::process::Command,
) -> io::Result<Vec<u16>> {
    let mut wrapped_cmd = Vec::new();
    append_windows_quoted_arg(&mut wrapped_cmd, cmd_exe.as_os_str(), true);
    wrapped_cmd.extend(" /d /v:OFF /s /c \"".encode_utf16());
    append_windows_bat_quoted_arg(&mut wrapped_cmd, std_cmd.get_program(), true)?;
    for arg in std_cmd.get_args() {
        wrapped_cmd.push(b' ' as u16);
        append_windows_bat_quoted_arg(&mut wrapped_cmd, arg, false)?;
    }
    wrapped_cmd.push(b'"' as u16);
    wrapped_cmd.push(0);
    Ok(wrapped_cmd)
}

fn to_wide_checked(s: &OsStr, label: &str) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = s.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to spawn AppContainer process with embedded NUL in {label}"),
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn build_windows_command_line(std_cmd: &std::process::Command) -> io::Result<Vec<u16>> {
    let mut cmdline = Vec::new();
    let prog = std_cmd.get_program();
    if prog.encode_wide().any(|c| c == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to spawn AppContainer process with embedded NUL in program path",
        ));
    }
    let is_cmd_exe = Path::new(prog)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("cmd"));
    append_windows_quoted_arg(&mut cmdline, prog, true);
    let args: Vec<&OsStr> = std_cmd.get_args().collect();
    for arg in &args {
        if arg.encode_wide().any(|c| c == 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to spawn AppContainer process with embedded NUL in argument",
            ));
        }
    }
    if is_cmd_exe && args.len() == 2 && args[0].eq_ignore_ascii_case("/C") {
        cmdline.extend_from_slice(&[
            b' ' as u16,
            b'/' as u16,
            b'C' as u16,
            b' ' as u16,
            b'"' as u16,
        ]);
        cmdline.extend(args[1].encode_wide());
        cmdline.push(b'"' as u16);
    } else {
        for arg in args {
            cmdline.push(b' ' as u16);
            append_windows_quoted_arg(&mut cmdline, arg, false);
        }
    }
    cmdline.push(0);
    Ok(cmdline)
}

fn build_windows_env_block(std_cmd: &std::process::Command) -> io::Result<Vec<u16>> {
    let mut env_map: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (k, v_opt) in std_cmd.get_envs() {
        let upper = k.to_string_lossy().to_uppercase();
        match v_opt {
            Some(v) => {
                let mut key_empty = true;
                for c in k.encode_wide() {
                    key_empty = false;
                    if c == 0 || c == b'=' as u16 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "refusing to spawn AppContainer process with invalid character ('=' or NUL) in environment key",
                        ));
                    }
                }
                if key_empty {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to spawn AppContainer process with empty environment key",
                    ));
                }
                if v.encode_wide().any(|c| c == 0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to spawn AppContainer process with embedded NUL in environment value",
                    ));
                }
                env_map.insert(upper, (k.to_os_string(), v.to_os_string()));
            }
            None => {
                env_map.remove(&upper);
            }
        }
    }
    // `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` calls
    // `KernelBase!BasepAppContainerEnvironmentExtension`, which fails with
    // `ERROR_ENVVAR_NOT_FOUND` (203) if `LOCALAPPDATA` or `SystemRoot` is absent from the
    // child's environment block.
    for req in ["SystemRoot", "LOCALAPPDATA"] {
        let upper = req.to_uppercase();
        if let std::collections::btree_map::Entry::Vacant(e) = env_map.entry(upper) {
            if let Some(val) = std::env::var_os(req) {
                if val.encode_wide().any(|c| c == 0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to spawn AppContainer process with embedded NUL in {req}"
                        ),
                    ));
                }
                e.insert((OsString::from(req), val));
            }
        }
    }
    let mut block = Vec::new();
    for (_, (k, v)) in env_map {
        block.extend(k.encode_wide());
        block.push(b'=' as u16);
        block.extend(v.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// Creates an anonymous pipe pair with `bInheritHandle = 0` so neither end is inheritable by
/// concurrent `CreateProcess` calls on other threads before `WINDOWS_SPAWN_LOCK` is acquired
/// (M2).
fn create_non_inheritable_pipe_pair() -> io::Result<(HANDLE, HANDLE)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 0,
    };
    let mut read_pipe: HANDLE = std::ptr::null_mut();
    let mut write_pipe: HANDLE = std::ptr::null_mut();
    // SAFETY: `sa.nLength` equals `size_of::<SECURITY_ATTRIBUTES>()`, `lpSecurityDescriptor` is
    // null, and `read_pipe`/`write_pipe` receive newly created handles closed or wrapped by callers.
    let ok = unsafe { CreatePipe(&mut read_pipe, &mut write_pipe, &sa, 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((read_pipe, write_pipe))
}

pub(super) fn spawn_with_security_capabilities(
    std_cmd: &std::process::Command,
    sc: &SECURITY_CAPABILITIES,
    desktop_name_wide: &[u16],
    creation_flags: u32,
) -> io::Result<AppContainerChild> {
    ensure_process_token_default_dacl_grants_current_user();
    if desktop_name_wide.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to spawn AppContainer task without a private desktop",
        ));
    }
    if desktop_name_wide.len() < 2
        || desktop_name_wide.last() != Some(&0)
        || desktop_name_wide[..desktop_name_wide.len() - 1].contains(&0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to spawn AppContainer task with malformed desktop name",
        ));
    }
    let prog_path = Path::new(std_cmd.get_program());
    if !prog_path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to spawn non-absolute program path '{}' inside AppContainer",
                prog_path.display()
            ),
        ));
    }
    let (app_name_wide, mut cmdline) = if is_batch_script_path(prog_path) {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let cmd_exe = sys_root.join("System32").join("cmd.exe");
        let cmd_exe_wide = to_wide_checked(cmd_exe.as_os_str(), "cmd.exe path")?;
        let wrapped_cmd = build_windows_bat_command_line(&cmd_exe, std_cmd)?;
        (cmd_exe_wide, wrapped_cmd)
    } else {
        (
            to_wide_checked(prog_path.as_os_str(), "program path")?,
            build_windows_command_line(std_cmd)?,
        )
    };
    let env_block = build_windows_env_block(std_cmd)?;
    let cwd_wide = std_cmd
        .get_current_dir()
        .map(|p| to_wide_checked(p.as_os_str(), "working directory"))
        .transpose()?;
    let (stdin_read, stdin_write) = create_non_inheritable_pipe_pair()?;
    let (stdout_read, stdout_write) = match create_non_inheritable_pipe_pair() {
        Ok(p) => p,
        Err(e) => {
            // SAFETY: `stdin_read` and `stdin_write` are newly opened pipe handles closed once here.
            unsafe {
                CloseHandle(stdin_read);
                CloseHandle(stdin_write);
            }
            return Err(e);
        }
    };
    let (stderr_read, stderr_write) = match create_non_inheritable_pipe_pair() {
        Ok(p) => p,
        Err(e) => {
            // SAFETY: All four pipe handles created above are still open and closed once here.
            unsafe {
                CloseHandle(stdin_read);
                CloseHandle(stdin_write);
                CloseHandle(stdout_read);
                CloseHandle(stdout_write);
            }
            return Err(e);
        }
    };
    let cwd_ptr = cwd_wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr());

    // SAFETY: `PROCESS_INFORMATION` is a plain Win32 C struct for which zero-initialization is valid.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = creation_flags
        | EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT
        | CREATE_NO_WINDOW;

    // Hold `WINDOWS_SPAWN_LOCK` around marking the 3 child pipe ends inheritable,
    // calling `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, AND closing the 3
    // child pipe ends in the parent (M2, M5).
    let spawn_err = {
        let _spawn_guard = WINDOWS_SPAWN_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let mut inherited_handles: [HANDLE; 3] = [stdin_read, stdout_write, stderr_write];
        let mut inherit_ok = true;
        for &h in &inherited_handles {
            // SAFETY: Each `h` in `inherited_handles` is a live pipe handle created above and not yet closed.
            if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
                inherit_ok = false;
                break;
            }
        }

        let res = if !inherit_ok {
            Some(io::Error::last_os_error())
        } else {
            let mut attr_size: usize = 0;
            // SAFETY: Win32 size query with null list pointer writes required byte count into `attr_size`.
            unsafe {
                let _ =
                    InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut attr_size);
            }
            let mut attr_buf = alloc_aligned_win32_buf(attr_size.max(64));
            attr_size = attr_buf.len() * std::mem::size_of::<usize>();
            let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            // SAFETY: `attr_buf` is `usize`-aligned with `attr_size` writable bytes (at least
            // the queried size and >= 64 bytes), and `attr_list` is freed via
            // `DeleteProcThreadAttributeList` below.
            if unsafe { InitializeProcThreadAttributeList(attr_list, 2, 0, &mut attr_size) } == 0 {
                Some(io::Error::last_os_error())
            } else {
                // SAFETY: `attr_list` was initialized above, and `sc` (size `size_of::<SECURITY_CAPABILITIES>()`
                // plus its inner capability arrays) borrows from `WindowsAppContainerGuard` across launch.
                let sc_ok = unsafe {
                    UpdateProcThreadAttribute(
                        attr_list,
                        0,
                        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                        sc as *const SECURITY_CAPABILITIES as *const core::ffi::c_void,
                        std::mem::size_of::<SECURITY_CAPABILITIES>(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    )
                };
                let hl_ok = if sc_ok != 0 {
                    // SAFETY: `attr_list` was initialized above and `inherited_handles` stays live until
                    // `CreateProcessW`/`CreateProcessAsUserW` returns (`3 * size_of::<HANDLE>()` bytes).
                    unsafe {
                        UpdateProcThreadAttribute(
                            attr_list,
                            0,
                            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                            inherited_handles.as_mut_ptr() as *const core::ffi::c_void,
                            inherited_handles.len() * std::mem::size_of::<HANDLE>(),
                            std::ptr::null_mut(),
                            std::ptr::null(),
                        )
                    }
                } else {
                    0
                };

                let inner_res = if sc_ok == 0 || hl_ok == 0 {
                    Some(io::Error::last_os_error())
                } else {
                    let mut desktop_wide = desktop_name_wide.to_vec();
                    // SAFETY: `STARTUPINFOEXW` is a plain Win32 C struct for which all-zero bytes are valid.
                    let mut si_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
                    si_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
                    si_ex.StartupInfo.lpDesktop = desktop_wide.as_mut_ptr();
                    si_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
                    si_ex.StartupInfo.hStdInput = stdin_read;
                    si_ex.StartupInfo.hStdOutput = stdout_write;
                    si_ex.StartupInfo.hStdError = stderr_write;
                    si_ex.lpAttributeList = attr_list;

                    // Suppress any Windows hard-error modal dialog (`SEM_FAILCRITICALERRORS |
                    // SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX = 0x8003`) so a child
                    // initialization failure exits immediately with a non-zero status instead
                    // of blocking inside `csrss.exe` waiting for an interactive "OK" click.
                    // SAFETY: `SetErrorMode` takes a bitmask of valid `SEM_*` flags (`0x8003`).
                    unsafe {
                        let _ = SetErrorMode(0x8003);
                    }

                    // When the worker runs elevated (`is_process_elevated() == true`, e.g.
                    // `runneradmin` on GitHub Actions `windows-latest`), start the
                    // AppContainer child from a primary LUA-filtered token
                    // (`CreateRestrictedToken` with `LUA_TOKEN` + `DuplicateTokenEx` with
                    // `TokenPrimary` + `CreateProcessAsUserW` with the same
                    // `SECURITY_CAPABILITIES`) so the child never inherits administrative
                    // elevation. Clone `cmdline` before `CreateProcessAsUserW` because Win32
                    // `CreateProcessAsUserW` may mutate `lpCommandLine` in place.
                    #[cfg(test)]
                    let hook_mode = lua_test_hook::mode();
                    #[cfg(test)]
                    let elevated = is_process_elevated() || hook_mode != lua_test_hook::OFF;
                    #[cfg(not(test))]
                    let elevated = is_process_elevated();
                    #[cfg(test)]
                    let lua_token = match hook_mode {
                        lua_test_hook::NO_TOKEN => None,
                        // An invalid handle makes `CreateProcessAsUserW` fail for real.
                        lua_test_hook::BAD_TOKEN => Some(usize::MAX as HANDLE),
                        _ => get_or_init_worker_lua_token(),
                    };
                    #[cfg(not(test))]
                    let lua_token = get_or_init_worker_lua_token();
                    let mut refusal: Option<io::Error> = None;
                    // SAFETY: Under `WINDOWS_SPAWN_LOCK`, `app_name_wide`, `cmdline`/`lua_cmdline`,
                    // double-NUL `env_block`, `cwd_wide`, `desktop_wide`, `si_ex` (`attr_list` + `sc` +
                    // `inherited_handles`), `&mut pi`, and `lua_token` stay live through launch.
                    let spawned = unsafe {
                        match crate::isolation::plan_token_spawn(elevated, lua_token.is_some()) {
                            crate::isolation::TokenSpawnPlan::Lua => {
                                let mut lua_cmdline = cmdline.clone();
                                let res = CreateProcessAsUserW(
                                    lua_token.expect("plan Lua implies a token"),
                                    app_name_wide.as_ptr(),
                                    lua_cmdline.as_mut_ptr(),
                                    std::ptr::null(),
                                    std::ptr::null(),
                                    1,
                                    flags,
                                    env_block.as_ptr() as *const core::ffi::c_void,
                                    cwd_ptr,
                                    &si_ex.StartupInfo,
                                    &mut pi,
                                );
                                if res == 0 {
                                    let code =
                                        io::Error::last_os_error().raw_os_error().unwrap_or(0)
                                            as u32;
                                    if let Some(msg) =
                                        crate::isolation::after_lua_spawn_failure(elevated, code)
                                    {
                                        log_elevated_token_refusal_once(&msg);
                                        refusal = Some(io::Error::new(
                                            io::ErrorKind::PermissionDenied,
                                            msg,
                                        ));
                                        // Not 0: the error is carried in `refusal`.
                                        1
                                    } else {
                                        CreateProcessW(
                                            app_name_wide.as_ptr(),
                                            cmdline.as_mut_ptr(),
                                            std::ptr::null(),
                                            std::ptr::null(),
                                            1,
                                            flags,
                                            env_block.as_ptr() as *const core::ffi::c_void,
                                            cwd_ptr,
                                            &si_ex.StartupInfo,
                                            &mut pi,
                                        )
                                    }
                                } else {
                                    res
                                }
                            }
                            crate::isolation::TokenSpawnPlan::RefuseNoLuaToken => {
                                let msg = crate::isolation::elevated_token_refusal_message(
                                    "the restricted (LUA) token could not be created",
                                    None,
                                );
                                log_elevated_token_refusal_once(&msg);
                                refusal =
                                    Some(io::Error::new(io::ErrorKind::PermissionDenied, msg));
                                1
                            }
                            crate::isolation::TokenSpawnPlan::Plain => CreateProcessW(
                                app_name_wide.as_ptr(),
                                cmdline.as_mut_ptr(),
                                std::ptr::null(),
                                std::ptr::null(),
                                1,
                                flags,
                                env_block.as_ptr() as *const core::ffi::c_void,
                                cwd_ptr,
                                &si_ex.StartupInfo,
                                &mut pi,
                            ),
                        }
                    };
                    if let Some(err) = refusal {
                        Some(err)
                    } else if spawned == 0 {
                        Some(io::Error::last_os_error())
                    } else {
                        None
                    }
                };
                // SAFETY: `attr_list` was initialized by `InitializeProcThreadAttributeList` above
                // while `attr_buf` is still live, is no longer referenced, and is destroyed once here.
                unsafe {
                    DeleteProcThreadAttributeList(attr_list);
                }
                inner_res
            }
        };

        // SAFETY: The three child pipe ends are owned solely by this function and closed once in
        // the parent while `WINDOWS_SPAWN_LOCK` is held.
        unsafe {
            CloseHandle(stdin_read);
            CloseHandle(stdout_write);
            CloseHandle(stderr_write);
        }

        res
    };

    if let Some(err) = spawn_err {
        // SAFETY: On spawn failure the three parent pipe ends are not wrapped into `File`s and
        // are closed once here.
        unsafe {
            CloseHandle(stdin_write);
            CloseHandle(stdout_read);
            CloseHandle(stderr_read);
        }
        return Err(err);
    }

    // SAFETY: Spawn succeeded, so `pi.hThread` is a valid thread handle closed once here.
    unsafe {
        CloseHandle(pi.hThread);
    }

    // SAFETY: On success `stdin_write` is a live parent pipe handle whose sole ownership
    // transfers to `std::fs::File` here.
    let stdin_file =
        unsafe { tokio::fs::File::from_std(std::fs::File::from_raw_handle(stdin_write as _)) };
    // SAFETY: `stdout_read` is an open parent pipe handle whose sole ownership transfers here.
    let stdout_file =
        unsafe { tokio::fs::File::from_std(std::fs::File::from_raw_handle(stdout_read as _)) };
    // SAFETY: `stderr_read` is an open parent pipe handle whose sole ownership transfers here.
    let stderr_file =
        unsafe { tokio::fs::File::from_std(std::fs::File::from_raw_handle(stderr_read as _)) };

    Ok(AppContainerChild {
        process: Arc::new(WinProcessHandle(pi.hProcess)),
        pid: pi.dwProcessId,
        stdin: Some(stdin_file),
        stdout: Some(stdout_file),
        stderr: Some(stderr_file),
        exited: false,
    })
}

/// Test-only failure injection for the LUA spawn path (SEC-11). Never compiled into a
/// release build.
#[cfg(test)]
pub(crate) mod lua_test_hook {
    use std::cell::Cell;
    pub(crate) const OFF: u8 = 0;
    /// Behave as an elevated worker whose LUA token could not be created.
    pub(crate) const NO_TOKEN: u8 = 1;
    /// Behave as an elevated worker whose `CreateProcessAsUserW` fails (invalid token).
    pub(crate) const BAD_TOKEN: u8 = 2;
    // Per thread, so a test that injects a failure cannot affect tests running in parallel.
    thread_local! {
        pub(crate) static MODE: Cell<u8> = const { Cell::new(OFF) };
    }
    pub(crate) fn mode() -> u8 {
        MODE.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::super::path::to_wide;
    use super::*;
    use std::os::windows::ffi::OsStringExt;

    fn decode_wide_no_nul(wide: &[u16]) -> String {
        assert_eq!(
            wide.last().copied(),
            Some(0),
            "Win32 wide command line must be NUL-terminated"
        );
        OsString::from_wide(&wide[..wide.len() - 1])
            .to_string_lossy()
            .into_owned()
    }

    fn decode_env_block(block: &[u16]) -> Vec<String> {
        assert!(
            block.len() >= 2 && block[block.len() - 1] == 0 && block[block.len() - 2] == 0,
            "Win32 Unicode env block must end with double NUL"
        );
        let mut entries = Vec::new();
        let mut start = 0usize;
        while start < block.len() {
            let end = block[start..]
                .iter()
                .position(|&c| c == 0)
                .map(|off| start + off)
                .unwrap_or(block.len());
            if end == start {
                break;
            }
            entries.push(
                OsString::from_wide(&block[start..end])
                    .to_string_lossy()
                    .into_owned(),
            );
            start = end + 1;
        }
        entries
    }

    #[test]
    fn test_append_windows_quoted_arg_escapes_spaces_quotes_and_backslashes() {
        let quote = |s: &str, force: bool| -> String {
            let mut buf = Vec::new();
            append_windows_quoted_arg(&mut buf, OsStr::new(s), force);
            OsString::from_wide(&buf).to_string_lossy().into_owned()
        };

        assert_eq!(quote("plain", false), "plain");
        assert_eq!(quote("plain", true), "\"plain\"");
        assert_eq!(quote("", false), "\"\"");
        assert_eq!(quote("a b", false), "\"a b\"");
        assert_eq!(quote("a\tb", false), "\"a\tb\"");
        assert_eq!(quote("a\nb", false), "\"a\nb\"");
        assert_eq!(quote("a\x0bb", false), "\"a\x0bb\"");
        assert_eq!(quote(r#"a"b"#, false), r#""a\"b""#);
        // Two backslashes before a quote become 2*2 + 1 = 5 backslashes before `"`.
        assert_eq!(quote(r#"a\\"b"#, false), r#""a\\\\\"b""#);
        // Trailing backslashes inside a quoted arg double so they do not escape the closing quote.
        assert_eq!(quote(r"C:\dir\", true), r#""C:\dir\\""#);
        assert_eq!(quote(r"C:\my dir\\", false), r#""C:\my dir\\\\""#);
        // Backslashes not preceding a quote or closing quote are preserved verbatim.
        assert_eq!(
            quote(r"C:\my dir\file.txt", false),
            r#""C:\my dir\file.txt""#
        );
    }

    #[test]
    fn test_build_windows_command_line_handles_normal_and_cmd_c_special_case() {
        let mut normal = std::process::Command::new(r"C:\Program Files\tool.exe");
        normal.args(["--flag", "two words", r#"say "hi""#]);
        assert_eq!(
            decode_wide_no_nul(&build_windows_command_line(&normal).unwrap()),
            r#""C:\Program Files\tool.exe" --flag "two words" "say \"hi\"""#
        );

        // `cmd.exe /C <payload>` wraps payload verbatim inside quotes without double-escaping.
        let mut cmd_c = std::process::Command::new(r"C:\Windows\System32\CMD.EXE");
        cmd_c.args(["/c", r#"echo "hello world""#]);
        assert_eq!(
            decode_wide_no_nul(&build_windows_command_line(&cmd_c).unwrap()),
            r#""C:\Windows\System32\CMD.EXE" /C "echo "hello world"""#
        );

        // Non-`/C` or 3-argument `cmd.exe` falls back to standard per-arg quoting.
        let mut cmd_k = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
        cmd_k.args(["/K", "echo hi"]);
        assert_eq!(
            decode_wide_no_nul(&build_windows_command_line(&cmd_k).unwrap()),
            r#""C:\Windows\System32\cmd.exe" /K "echo hi""#
        );

        let mut cmd_three = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
        cmd_three.args(["/C", "echo", "extra"]);
        assert_eq!(
            decode_wide_no_nul(&build_windows_command_line(&cmd_three).unwrap()),
            r#""C:\Windows\System32\cmd.exe" /C echo extra"#
        );
    }

    #[test]
    fn test_build_windows_env_block_dedups_case_insensitively_and_preserves_required_vars() {
        let mut cmd = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
        cmd.env_clear()
            .env("zeta", "1")
            .env("Path", r"C:\old")
            .env("PATH", r"C:\new")
            .env("RemoveMe", "secret")
            .env_remove("REMOVEME")
            .env("LOCALAPPDATA", r"C:\sandbox\localappdata");

        let entries = decode_env_block(&build_windows_env_block(&cmd).unwrap());

        let path_entries: Vec<&str> = entries
            .iter()
            .map(String::as_str)
            .filter(|e| e.to_ascii_uppercase().starts_with("PATH="))
            .collect();
        assert_eq!(
            path_entries.len(),
            1,
            "Path/PATH must deduplicate case-insensitively: {entries:?}"
        );
        assert!(
            path_entries[0].ends_with(r"=C:\new"),
            "later PATH value must win over earlier Path: {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|e| e.to_ascii_uppercase().starts_with("REMOVEME=")),
            "case-insensitive env_remove must drop RemoveMe: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e == r"LOCALAPPDATA=C:\sandbox\localappdata"),
            "explicit sandbox LOCALAPPDATA override must be preserved: {entries:?}"
        );
        if std::env::var_os("SystemRoot").is_some() {
            assert!(
                entries
                    .iter()
                    .any(|e| e.to_ascii_uppercase().starts_with("SYSTEMROOT=")),
                "missing SystemRoot must be backfilled for AppContainer spawn: {entries:?}"
            );
        }
        // Entries must be sorted by uppercase key.
        let keys: Vec<String> = entries
            .iter()
            .map(|e| e.split_once('=').expect("k=v").0.to_ascii_uppercase())
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "env block must be sorted by uppercase key");
    }

    #[test]
    fn test_spawn_with_security_capabilities_refuses_empty_desktop_and_relative_program() {
        let sc = SECURITY_CAPABILITIES {
            AppContainerSid: std::ptr::null_mut(),
            Capabilities: std::ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };

        let abs_cmd = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
        let err_desktop = match spawn_with_security_capabilities(&abs_cmd, &sc, &[], 0) {
            Err(err) => err,
            Ok(_) => panic!("empty desktop name must be refused"),
        };
        assert_eq!(err_desktop.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            err_desktop.to_string().contains("private desktop"),
            "unexpected error: {err_desktop}"
        );

        let desktop = to_wide(OsStr::new(r"ox_winsta\ox_desk"));
        for rel in ["cmd.exe", r"sub\tool.exe"] {
            let rel_cmd = std::process::Command::new(rel);
            let err_rel = match spawn_with_security_capabilities(&rel_cmd, &sc, &desktop, 0) {
                Err(err) => err,
                Ok(_) => panic!("relative program {rel} must be refused"),
            };
            assert_eq!(err_rel.kind(), io::ErrorKind::InvalidInput);
            assert!(
                err_rel.to_string().contains("non-absolute program path"),
                "unexpected error for {rel}: {err_rel}"
            );
        }
    }

    #[test]
    fn test_spawn_with_security_capabilities_rejects_invalid_batch_args_before_spawn() {
        let sc = SECURITY_CAPABILITIES {
            AppContainerSid: std::ptr::null_mut(),
            Capabilities: std::ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };
        let desktop = to_wide(OsStr::new(r"ox_winsta\ox_desk"));

        for (prog, bad_arg) in [
            (r"C:\sandbox\run.bat", r#"a"&echo extra"#),
            (r"C:\sandbox\run.cmd", "%SystemRoot%"),
            (r"C:\sandbox\run.bat", "line1\nline2"),
            (r"C:\sandbox\run.bat", "line1\rline2"),
            (r"C:\sandbox\run.bat.", r#"a"&echo extra"#),
            (r"C:\sandbox\run.cmd ", "%PATH%"),
        ] {
            let mut cmd = std::process::Command::new(prog);
            cmd.arg(bad_arg);
            let err = match spawn_with_security_capabilities(&cmd, &sc, &desktop, 0) {
                Err(err) => err,
                Ok(_) => panic!("batch spawn with {prog} / {bad_arg:?} must be refused"),
            };
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {prog} with arg {bad_arg:?}, got {err:?}"
            );
            assert!(
                err.raw_os_error().is_none() && err.to_string().contains("batch"),
                "expected pre-spawn batch validation error (no OS error) for {prog} with arg {bad_arg:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn test_is_batch_script_path_handles_case_and_trailing_dots_and_spaces() {
        for yes in [
            r"C:\dir\run.bat",
            r"C:\dir\RUN.CMD",
            r"C:\dir\run.bat.",
            r"C:\dir\run.bat ",
            r"C:\dir\run.cmd. . ",
            r"C:\dir with space\run me.BaT..",
        ] {
            assert!(
                is_batch_script_path(Path::new(yes)),
                "expected batch script: {yes}"
            );
        }
        for no in [
            r"C:\dir\tool.exe",
            r"C:\dir\notes.txt",
            r"C:\dir\my.bat\tool.exe",
            r"C:\dir\run.bat\",
            r"C:\dir\run.batch",
            r"C:\dir\bat",
        ] {
            assert!(
                !is_batch_script_path(Path::new(no)),
                "expected non-batch path: {no}"
            );
        }
    }

    #[test]
    fn test_build_windows_bat_command_line_quotes_metacharacters_and_rejects_invalid_chars() {
        let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
        let mut cmd = std::process::Command::new(r"C:\dir with space\run me.bat");
        cmd.args([
            "--flag",
            "hello world",
            "a&b",
            "x|y",
            "(1)",
            "a^b",
            "a!b",
            "k=v",
            "a;b",
            "a,b",
            "",
        ]);
        let line = decode_wide_no_nul(
            &build_windows_bat_command_line(cmd_exe, &cmd).expect("valid batch cmdline"),
        );
        assert_eq!(
            line,
            r#""C:\Windows\System32\cmd.exe" /d /v:OFF /s /c ""C:\dir with space\run me.bat" --flag "hello world" "a&b" "x|y" "(1)" "a^b" "a!b" "k=v" "a;b" "a,b" """"#
        );

        for bad_arg in [
            r#"a"b"#,
            "%SystemRoot%",
            "a\nb",
            "a\rb",
            "a\0b",
            r#"foo"&echo extra"#,
        ] {
            let mut bad = std::process::Command::new(r"C:\sandbox\run.bat");
            bad.arg(bad_arg);
            let err = build_windows_bat_command_line(cmd_exe, &bad)
                .expect_err("unsupported batch arg must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }

        for bad_prog in [
            r#"C:\sandbox\bad"name.bat"#,
            r"C:\sandbox\%TEMP%\run.bat",
            "C:\\sandbox\\line\nbreak.bat",
            "C:\\sandbox\\nul\0.bat",
        ] {
            let bad = std::process::Command::new(bad_prog);
            let err = build_windows_bat_command_line(cmd_exe, &bad)
                .expect_err("unsupported batch path must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn test_build_windows_bat_command_line_live_cmd_exe_preserves_metacharacters_literally() {
        use std::os::windows::process::CommandExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("dir with space");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let script = dir.join("run me.bat");
        std::fs::write(&script, "@echo off\r\necho ARG=%1\r\n").expect("write bat");
        let marker = tmp.path().join("should_not_exist.txt");

        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let cmd_exe = sys_root.join("System32").join("cmd.exe");
        let prefix = format!("\"{}\" ", cmd_exe.display());

        for arg in [
            "hello world".to_string(),
            format!("a&echo EXTRA>{}", marker.display()),
            format!("a|echo EXTRA>{}", marker.display()),
        ] {
            let mut target = std::process::Command::new(&script);
            target.arg(&arg);
            let full = decode_wide_no_nul(
                &build_windows_bat_command_line(&cmd_exe, &target).expect("build bat line"),
            );
            let tail = full
                .strip_prefix(&prefix)
                .expect("cmdline must begin with quoted cmd.exe");
            let out = std::process::Command::new(&cmd_exe)
                .raw_arg(tail)
                .output()
                .expect("run cmd.exe");
            assert!(
                out.status.success(),
                "cmd.exe failed for {arg:?}: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains(&format!("ARG=\"{arg}\"")),
                "expected literal quoted arg {arg:?} in stdout, got {stdout:?}"
            );
            assert!(
                !marker.exists(),
                "metacharacter arg {arg:?} unexpectedly created {}",
                marker.display()
            );
        }
    }

    #[test]
    fn test_spawn_with_security_capabilities_rejects_nul_and_invalid_env_keys_before_spawn() {
        let sc = SECURITY_CAPABILITIES {
            AppContainerSid: std::ptr::null_mut(),
            Capabilities: std::ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };
        let desktop = to_wide(OsStr::new(r"ox_winsta\ox_desk"));
        let expect_invalid = |cmd: &std::process::Command, desk: &[u16], label: &str| {
            let err = match spawn_with_security_capabilities(cmd, &sc, desk, 0) {
                Err(e) => e,
                Ok(_) => panic!("{label}: spawn must be refused"),
            };
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "{label}: expected InvalidInput, got {err:?}"
            );
            assert!(
                err.raw_os_error().is_none(),
                "{label}: expected pre-spawn validation error (no OS error), got {err:?}"
            );
        };

        // 1. Interior NUL in desktop name (before terminating NUL) or missing trailing NUL.
        let mut bad_desktop = to_wide(OsStr::new(r"ox_winsta"));
        bad_desktop.extend_from_slice(&to_wide(OsStr::new(r"ox_desk")));
        let abs_cmd = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
        expect_invalid(&abs_cmd, &bad_desktop, "interior NUL in desktop");

        let unterminated_desktop: Vec<u16> = "ox_winsta\\ox_desk".encode_utf16().collect();
        expect_invalid(&abs_cmd, &unterminated_desktop, "unterminated desktop");

        // 2. Embedded NUL in program path, normal arg, cmd /C arg, and current_dir.
        let bad_prog = std::process::Command::new("C:\\Windows\\System32\\cmd.exe\0extra");
        expect_invalid(&bad_prog, &desktop, "NUL in program path");

        let mut bad_arg = std::process::Command::new(r"C:\Program Files\tool.exe");
        bad_arg.arg("ok\0truncated");
        expect_invalid(&bad_arg, &desktop, "NUL in argument");

        let mut bad_cmd_c = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
        bad_cmd_c.args(["/C", "echo ok\0extra"]);
        expect_invalid(&bad_cmd_c, &desktop, "NUL in cmd /C payload");

        let mut bad_cwd = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
        bad_cwd.current_dir("C:\\sandbox\0extra");
        expect_invalid(&bad_cwd, &desktop, "NUL in current_dir");

        // 3. Empty env key, '=' in env key, NUL in env key, and NUL in env value.
        for (k, v) in [
            ("", "val"),
            ("BAD=KEY", "val"),
            ("BAD\0KEY", "val"),
            ("GOOD_KEY", "val\0EXTRA=1"),
        ] {
            let mut bad_env = std::process::Command::new(r"C:\Windows\System32\cmd.exe");
            bad_env.env_clear().env(k, v);
            expect_invalid(&bad_env, &desktop, &format!("env ({k:?}, {v:?})"));
        }
    }
}
