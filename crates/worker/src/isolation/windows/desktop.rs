//! Isolated per-task Windows Window Station and Desktop creation.

use super::acl::{checked_acl_entry_count, explicit_access, OwnedSid};
use super::path::to_wide;
use super::spawn::ensure_process_token_default_dacl_grants_current_user;
use super::WINDOWS_SPAWN_LOCK;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{
    LocalFree, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_SUCCESS, HANDLE, HLOCAL,
};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SetEntriesInAclW, SetSecurityInfo, EXPLICIT_ACCESS_W, GRANT_ACCESS,
    SET_ACCESS, SE_WINDOW_OBJECT,
};
use windows_sys::Win32::Security::{
    WinBuiltinAdministratorsSid, WinLocalSystemSid, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};

#[link(name = "user32")]
extern "system" {
    fn GetProcessWindowStation() -> HANDLE;
    fn CreateWindowStationW(
        lpwinsta: *const u16,
        dwflags: u32,
        dwdesiredaccess: u32,
        lpsa: *const SECURITY_ATTRIBUTES,
    ) -> HANDLE;
    fn CloseWindowStation(hwinsta: HANDLE) -> i32;
    fn SetProcessWindowStation(hwinsta: HANDLE) -> i32;
    fn CreateDesktopW(
        lpszdesktop: *const u16,
        lpszdevice: *const u16,
        pdevmode: *const core::ffi::c_void,
        dwflags: u32,
        dwdesiredaccess: u32,
        lpsa: *const SECURITY_ATTRIBUTES,
    ) -> HANDLE;
    fn OpenDesktopW(
        lpszdesktop: *const u16,
        dwflags: u32,
        finherit: i32,
        dwdesiredaccess: u32,
    ) -> HANDLE;
    pub(super) fn CloseDesktop(hdesktop: HANDLE) -> i32;
    fn GetUserObjectInformationW(
        hobj: HANDLE,
        nindex: i32,
        pvinfo: *mut core::ffi::c_void,
        nlength: u32,
        lpnlengthneeded: *mut u32,
    ) -> i32;
}

/// RAII guard for Win32 USER handles (`HWINSTA` / `HDESK`) that must be closed with
/// `CloseWindowStation` / `CloseDesktop` rather than `CloseHandle`.
pub(super) struct ScopedWin32Handle {
    raw: HANDLE,
    closer: fn(HANDLE),
}

impl ScopedWin32Handle {
    pub(super) fn new(raw: HANDLE, closer: fn(HANDLE)) -> Self {
        Self { raw, closer }
    }

    pub(super) fn as_raw(&self) -> HANDLE {
        self.raw
    }

    pub(super) fn into_raw(mut self) -> HANDLE {
        let raw = self.raw;
        self.raw = std::ptr::null_mut();
        raw
    }
}

impl Drop for ScopedWin32Handle {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            (self.closer)(self.raw);
            self.raw = std::ptr::null_mut();
        }
    }
}

fn close_window_station(handle: HANDLE) {
    // SAFETY: `handle` is an owned non-null `HWINSTA` from `CreateWindowStationW` closed once.
    unsafe {
        let _ = CloseWindowStation(handle);
    }
}

fn close_desktop(handle: HANDLE) {
    // SAFETY: `handle` is an owned non-null `HDESK` from `CreateDesktopW` closed once.
    unsafe {
        let _ = CloseDesktop(handle);
    }
}

/// RAII guard that restores the process Window Station on drop so no early return can leave
/// the worker attached to the non-interactive Window Station.
struct WindowStationRestoreGuard(HANDLE);

impl Drop for WindowStationRestoreGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is the process's original `HWINSTA` from `GetProcessWindowStation`.
            unsafe {
                let _ = SetProcessWindowStation(self.0);
            }
        }
    }
}

fn validate_non_interactive_winsta_name(winsta_name: &str) -> Result<(), String> {
    if winsta_name.is_empty() || winsta_name.eq_ignore_ascii_case("WinSta0") {
        return Err(format!(
            "refusing to modify or spawn isolated tasks on interactive/unnamed Window Station '{winsta_name}'"
        ));
    }
    Ok(())
}

fn set_window_object_protected_dacl(
    handle: HANDLE,
    entries: &[EXPLICIT_ACCESS_W],
) -> io::Result<()> {
    if handle.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "null window object handle",
        ));
    }
    let entry_count = checked_acl_entry_count(entries.len())?;
    let mut new_dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `entries.as_ptr()` points to `entry_count` initialized `EXPLICIT_ACCESS_W` values
    // borrowing live SIDs for the duration of this call; on success `new_dacl` receives a
    // `LocalAlloc` ACL freed via `LocalFree` below.
    let rc = unsafe {
        SetEntriesInAclW(
            entry_count,
            entries.as_ptr(),
            std::ptr::null(),
            &mut new_dacl,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    if new_dacl.is_null() {
        return Err(io::Error::other("SetEntriesInAclW succeeded with null ACL"));
    }
    // SAFETY: `handle` was checked non-null above and identifies a live Window Station or Desktop
    // opened by this process, and `new_dacl` is the non-null ACL allocated by `SetEntriesInAclW`.
    let set_rc = unsafe {
        SetSecurityInfo(
            handle,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_dacl,
            std::ptr::null(),
        )
    };
    // SAFETY: `new_dacl` is a non-null heap buffer allocated by `SetEntriesInAclW`, no longer
    // referenced after `SetSecurityInfo` returns, and freed once here.
    unsafe {
        LocalFree(new_dacl as HLOCAL);
    }
    if set_rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(set_rc as i32));
    }
    Ok(())
}

fn grant_sid_on_window_object(handle: HANDLE, sid: PSID, access_mask: u32) -> io::Result<()> {
    if handle.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "null window object handle",
        ));
    }
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut old_dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `handle` was checked non-null above and refers to a live window object; `old_dacl`
    // and `sd` are valid out-pointers (`sd` owns the descriptor memory freed via `LocalFree` below).
    let rc = unsafe {
        GetSecurityInfo(
            handle,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut old_dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let ea = explicit_access(sid, access_mask, GRANT_ACCESS, NO_INHERITANCE);
    let mut new_dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `&ea` points to one initialized `EXPLICIT_ACCESS_W` borrowing a valid `sid`;
    // `old_dacl` is either null or points into the still-live `sd` allocation from `GetSecurityInfo`.
    let rc2 = unsafe { SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl) };
    let mut set_rc = rc2;
    if rc2 == ERROR_SUCCESS && !new_dacl.is_null() {
        // SAFETY: `new_dacl` is the valid non-null ACL returned by `SetEntriesInAclW`, live for
        // `SetSecurityInfo(handle, ...)` and then freed once via `LocalFree`.
        unsafe {
            set_rc = SetSecurityInfo(
                handle,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new_dacl,
                std::ptr::null(),
            );
            LocalFree(new_dacl as HLOCAL);
        }
    }
    if !sd.is_null() {
        // SAFETY: `sd` is non-null, allocated by `GetSecurityInfo`, no longer borrowed by
        // `old_dacl` after `SetEntriesInAclW`, and freed once here.
        unsafe {
            LocalFree(sd as HLOCAL);
        }
    }
    if set_rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(set_rc as i32));
    }
    Ok(())
}

/// Creates a dedicated non-interactive Window Station for the worker and a unique per-task
/// private Desktop (`ox_desk_<pid>_<run_token>`) for each task (N7, design 0033 D4.7).
///
/// Security properties:
/// - Never modifies the user's interactive Window Station (`WinSta0`) or `Default` desktop.
/// - Holds `WINDOWS_SPAWN_LOCK` around `SetProcessWindowStation(alt_winsta)` ->
///   `CreateDesktopW` -> `SetProcessWindowStation(orig_winsta)` and switches back immediately
///   before any other spawn can observe it.
/// - On the non-interactive Window Station, grants `WINSTA_TASK_MASK` (`0x00020123`) to
///   `oxideswarm.toolchain`, omitting `WINSTA_ACCESSCLIPBOARD (0x0004)`,
///   `WINSTA_CREATEDESKTOP (0x0008)`, `WINSTA_WRITEATTRIBUTES (0x0010)`,
///   `WINSTA_EXITWINDOWS (0x0040)`, and `WINSTA_READSCREEN (0x0200)`.
/// - On the per-task Desktop, sets a protected DACL granting `DESKTOP_TASK_MASK` (`0x000200C7`)
///   ONLY to `CurrentUser`, `SYSTEM`, `Administrators`, and this task's specific
///   `app_container_sid` (NOT `oxideswarm.toolchain`), so one task cannot open another task's
///   desktop or send window messages to another task's windows.
/// - Returns `Err(...)` if Window Station or Desktop creation fails so the task fails rather
///   than inheriting the worker's desktop.
pub(super) fn create_per_task_desktop(
    app_container_sid: PSID,
    run_token: uuid::Uuid,
) -> io::Result<(ScopedWin32Handle, Vec<u16>)> {
    static WORKER_WINSTA: OnceLock<Result<(usize, String), String>> = OnceLock::new();

    ensure_process_token_default_dacl_grants_current_user();
    let _spawn_guard = WINDOWS_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let winsta_res = WORKER_WINSTA.get_or_init(|| {
        let toolchain_sid = OwnedSid::oxideswarm_toolchain().map_err(|e| e.to_string())?;
        let user_sid = OwnedSid::current_user().map_err(|e| e.to_string())?;
        let system_sid = OwnedSid::from_well_known(WinLocalSystemSid).map_err(|e| e.to_string())?;
        let admins_sid =
            OwnedSid::from_well_known(WinBuiltinAdministratorsSid).map_err(|e| e.to_string())?;
        // SAFETY: Under `WINDOWS_SPAWN_LOCK`, `alt_winsta` is wrapped in `ScopedWin32Handle` so
        // any early failure closes it via `CloseWindowStation`, `buf` (`512` B) backs
        // `GetUserObjectInformationW`, `wide_default` is NUL-terminated, `orig_winsta` is
        // restored, `default_desk` is closed via `ScopedWin32Handle(CloseDesktop)`, and on
        // success `alt_winsta.into_raw()` transfers ownership to `WORKER_WINSTA` for process life.
        unsafe {
            // Open/create the logon session's built-in non-interactive Window Station
            // (`NULL` -> `Service-0x0-<LogonId>$`).
            let alt_winsta_raw =
                CreateWindowStationW(std::ptr::null(), 0, 0x000F_037F, std::ptr::null());
            if alt_winsta_raw.is_null() {
                return Err(format!(
                    "CreateWindowStationW failed: {}",
                    io::Error::last_os_error()
                ));
            }
            let alt_winsta = ScopedWin32Handle::new(alt_winsta_raw, close_window_station);

            let mut buf = vec![0u16; 256];
            let mut needed: u32 = 0;
            if GetUserObjectInformationW(
                alt_winsta.as_raw(),
                2,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                (buf.len() * 2) as u32,
                &mut needed,
            ) == 0
            {
                return Err(format!(
                    "GetUserObjectInformationW(UOI_NAME) failed: {}",
                    io::Error::last_os_error()
                ));
            }
            let mut len = 0usize;
            while len < buf.len() && buf[len] != 0 {
                len += 1;
            }
            let winsta_name = OsString::from_wide(&buf[..len])
                .to_string_lossy()
                .into_owned();
            validate_non_interactive_winsta_name(&winsta_name)?;

            const WINSTA_TASK_MASK: u32 = 0x0002_0123;
            grant_sid_on_window_object(alt_winsta.as_raw(), user_sid.as_psid(), 0x000F_037F)
                .map_err(|e| format!("grant user_sid on Window Station failed: {e}"))?;
            grant_sid_on_window_object(alt_winsta.as_raw(), system_sid.as_psid(), 0x000F_037F)
                .map_err(|e| format!("grant system_sid on Window Station failed: {e}"))?;
            grant_sid_on_window_object(alt_winsta.as_raw(), admins_sid.as_psid(), 0x000F_037F)
                .map_err(|e| format!("grant admins_sid on Window Station failed: {e}"))?;
            grant_sid_on_window_object(
                alt_winsta.as_raw(),
                toolchain_sid.as_psid(),
                WINSTA_TASK_MASK,
            )
            .map_err(|e| format!("grant toolchain_sid on Window Station failed: {e}"))?;

            // When `alt_winsta` is a non-interactive Window Station (e.g.
            // `Service-0x0-<LogonId>$` on `windows-latest`), console processes such as
            // `cargo.exe` (which do not link `user32.dll`, so `Win32Process == NULL`) spawn
            // grandchildren (`rustc.exe -vV`) via `std::process::Command::spawn()` with
            // `si.lpDesktop == NULL`. When `si.lpDesktop == NULL` and `Win32Process == NULL`,
            // Windows resolves the `"Default"` desktop of the process Window Station
            // (`Service-0x0-<LogonId>$\Default`). Grant `user_sid` and `toolchain_sid`
            // (`DESKTOP_TASK_MASK`) on `Service-0x0-<LogonId>$\Default` (never touching
            // `WinSta0` or `WinSta0\Default`, N7) so grandchild console processes do not fail
            // with `STATUS_ACCESS_DENIED (os error 5)`.
            if !winsta_name.eq_ignore_ascii_case("WinSta0") {
                let orig_winsta = GetProcessWindowStation();
                if !orig_winsta.is_null() && SetProcessWindowStation(alt_winsta.as_raw()) != 0 {
                    let _restore_winsta = WindowStationRestoreGuard(orig_winsta);
                    let wide_default = to_wide(OsStr::new("Default"));
                    let default_desk_raw = CreateDesktopW(
                        wide_default.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        0,
                        0x000F_01FF,
                        std::ptr::null(),
                    );
                    drop(_restore_winsta);
                    if !default_desk_raw.is_null() {
                        let default_desk = ScopedWin32Handle::new(default_desk_raw, close_desktop);
                        const DESKTOP_TASK_MASK: u32 = 0x0002_00C7;
                        let _ = grant_sid_on_window_object(
                            default_desk.as_raw(),
                            user_sid.as_psid(),
                            0x000F_01FF,
                        );
                        let _ = grant_sid_on_window_object(
                            default_desk.as_raw(),
                            system_sid.as_psid(),
                            0x000F_01FF,
                        );
                        let _ = grant_sid_on_window_object(
                            default_desk.as_raw(),
                            admins_sid.as_psid(),
                            0x000F_01FF,
                        );
                        let _ = grant_sid_on_window_object(
                            default_desk.as_raw(),
                            toolchain_sid.as_psid(),
                            DESKTOP_TASK_MASK,
                        );
                    }
                }
            }

            Ok((alt_winsta.into_raw() as usize, winsta_name))
        }
    });

    let (alt_winsta_raw, winsta_name) = match winsta_res {
        Ok(v) => (v.0 as HANDLE, v.1.as_str()),
        Err(msg) => return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg.clone())),
    };

    let user_sid = OwnedSid::current_user()?;
    let system_sid = OwnedSid::from_well_known(WinLocalSystemSid)?;
    let admins_sid = OwnedSid::from_well_known(WinBuiltinAdministratorsSid)?;

    let desk_name = format!("ox_desk_{}_{}", std::process::id(), run_token.simple());
    let wide_desk_name = to_wide(OsStr::new(&desk_name));

    // SAFETY: Under `WINDOWS_SPAWN_LOCK`, `alt_winsta_raw` comes from `WORKER_WINSTA`,
    // `wide_desk_name` is NUL-terminated for `CreateDesktopW`, `WindowStationRestoreGuard`
    // restores `orig_winsta` on every exit path, and the returned desktop handle is wrapped in
    // `ScopedWin32Handle(CloseDesktop)` immediately.
    let alt_desk = unsafe {
        let orig_winsta = GetProcessWindowStation();
        if orig_winsta.is_null() {
            return Err(io::Error::last_os_error());
        }
        if SetProcessWindowStation(alt_winsta_raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _restore_winsta = WindowStationRestoreGuard(orig_winsta);
        // `CreateDesktopW` opens an existing desktop silently without setting
        // `ERROR_ALREADY_EXISTS`, so probe with `OpenDesktopW` first under `WINDOWS_SPAWN_LOCK`
        // and proceed only when the desktop does not exist (`ERROR_FILE_NOT_FOUND`).
        const DESKTOP_READOBJECTS: u32 = 0x0001;
        SetLastError(0);
        let existing_desk = OpenDesktopW(wide_desk_name.as_ptr(), 0, 0, DESKTOP_READOBJECTS);
        if !existing_desk.is_null() {
            let _ = CloseDesktop(existing_desk);
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to share already-existing private desktop '{desk_name}'"),
            ));
        }
        let open_err = io::Error::last_os_error();
        if open_err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to open inaccessible existing private desktop '{desk_name}'"),
            ));
        }
        if open_err.raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32) {
            return Err(open_err);
        }

        SetLastError(0);
        let desk = CreateDesktopW(
            wide_desk_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            0x000F_01FF,
            std::ptr::null(),
        );
        let create_last_err = io::Error::last_os_error();
        drop(_restore_winsta);
        if desk.is_null() {
            return Err(create_last_err);
        }
        let scoped = ScopedWin32Handle::new(desk, close_desktop);
        if create_last_err.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to share already-existing private desktop '{desk_name}'"),
            ));
        }
        scoped
    };

    const DESKTOP_TASK_MASK: u32 = 0x0002_00C7;
    let desk_entries = [
        explicit_access(user_sid.as_psid(), 0x000F_01FF, SET_ACCESS, NO_INHERITANCE),
        explicit_access(
            system_sid.as_psid(),
            0x000F_01FF,
            SET_ACCESS,
            NO_INHERITANCE,
        ),
        explicit_access(
            admins_sid.as_psid(),
            0x000F_01FF,
            SET_ACCESS,
            NO_INHERITANCE,
        ),
        explicit_access(
            app_container_sid,
            DESKTOP_TASK_MASK,
            SET_ACCESS,
            NO_INHERITANCE,
        ),
    ];
    set_window_object_protected_dacl(alt_desk.as_raw(), &desk_entries)?;

    let full_desktop = format!("{winsta_name}\\{desk_name}");
    Ok((alt_desk, to_wide(OsStr::new(&full_desktop))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static CLOSED_COUNT: AtomicUsize = AtomicUsize::new(0);

    fn count_close(_h: HANDLE) {
        CLOSED_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn d6_scoped_window_handle_closes_on_drop_and_disarms_on_into_raw() {
        CLOSED_COUNT.store(0, Ordering::SeqCst);
        let dummy = 0x1234usize as HANDLE;

        {
            let guard = ScopedWin32Handle::new(dummy, count_close);
            assert_eq!(guard.as_raw(), dummy);
        }
        assert_eq!(
            CLOSED_COUNT.load(Ordering::SeqCst),
            1,
            "dropping ScopedWin32Handle must invoke closer once"
        );

        let transferred = {
            let guard = ScopedWin32Handle::new(dummy, count_close);
            guard.into_raw()
        };
        assert_eq!(transferred, dummy);
        assert_eq!(
            CLOSED_COUNT.load(Ordering::SeqCst),
            1,
            "into_raw must disarm Drop so transferred handle is not double-closed"
        );

        // Null handle must be a no-op on drop.
        {
            let _guard = ScopedWin32Handle::new(std::ptr::null_mut(), count_close);
        }
        assert_eq!(CLOSED_COUNT.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_bug124_create_per_task_desktop_refuses_reusing_live_desktop_name() {
        assert!(validate_non_interactive_winsta_name("WinSta0").is_err());
        assert!(validate_non_interactive_winsta_name("winsta0").is_err());
        assert!(validate_non_interactive_winsta_name("").is_err());
        assert!(validate_non_interactive_winsta_name("Service-0x0-3e7$").is_ok());

        let user_sid = OwnedSid::current_user().expect("current_user");
        let run_token = uuid::Uuid::new_v4();
        let (first_desk, first_wide) =
            create_per_task_desktop(user_sid.as_psid(), run_token).expect("first desktop");
        let full_name = OsString::from_wide(&first_wide[..first_wide.len().saturating_sub(1)])
            .to_string_lossy()
            .into_owned();
        assert!(
            !full_name.to_ascii_lowercase().starts_with("winsta0\\"),
            "private desktop must never reside on interactive WinSta0: {full_name}"
        );
        assert!(
            full_name.contains(&format!("ox_desk_{}_", std::process::id())),
            "unexpected private desktop name: {full_name}"
        );

        let dup_res = create_per_task_desktop(user_sid.as_psid(), run_token);
        drop(first_desk);
        let err = match dup_res {
            Err(e) => e,
            Ok((dup_desk, _)) => {
                drop(dup_desk);
                panic!(
                    "BUG-124: create_per_task_desktop must refuse reusing a live desktop name instead of silently sharing it"
                );
            }
        };
        assert_eq!(
            err.kind(),
            io::ErrorKind::AlreadyExists,
            "expected AlreadyExists when desktop name already exists, got {err:?}"
        );
    }
}
