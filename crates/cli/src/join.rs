//! Join a machine to a cluster with one token (JOIN-1, design record
//! `docs/design/0048-join-token.md`).
//!
//! `oxideswarm secret join-token` (master side) prints one string that carries the master's address,
//! optionally its P2P ticket, and the cluster secret. `oxideswarm join` (new machine) reads that
//! string from standard input, stores the secret in `~/.oxideswarm/cluster.secret`, saves the
//! address (and ticket) in `~/.oxideswarm/rusty-grid.toml`, and runs the `doctor` checks.
//!
//! The token is as sensitive as the secret. Nothing in this module logs, prints or formats a token
//! or a secret: errors describe what is wrong, never the text.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use clap::Parser;
use serde::{Deserialize, Serialize};

use rusty_grid_core::cluster_auth::{ClusterSecret, ENV_SECRET, ENV_SECRET_FILE};
use rusty_grid_core::error::{GridError, GridResult};

use crate::config::{default_oxideswarm_dir, ConfigFile, SecretSection};
use crate::connect::{normalize_master_addr, AUTH_EXIT_CODE};
use crate::doctor::{run_doctor, DoctorOptions};
use crate::secret_cmd::SecretOpts;

/// Every join token starts with this prefix (`oxs1` = version 1 of the OxideSwarm secret formats).
pub const TOKEN_PREFIX: &str = "oxs1-join:";
/// Label of the integrity tag: `HMAC-SHA256(secret, TAG_LABEL || payload text)`.
const TAG_LABEL: &str = "oxs1-join-token:";
/// Bytes of the tag kept in the token (rendered as hex).
const TAG_BYTES: usize = 16;
/// The longest token `oxideswarm join` reads from standard input.
const MAX_TOKEN_BYTES: u64 = 8 * 1024;
/// Longest address or ticket a token may carry.
const MAX_FIELD_LEN: usize = 2048;
/// File the address is saved in, inside `~/.oxideswarm`.
const CONFIG_FILE_NAME: &str = "rusty-grid.toml";

/// What a token carries.
pub struct JoinToken {
    /// Address of the master's grid port (`host:port`), if the token has one.
    pub master: Option<String>,
    /// P2P connection ticket of the master, if the token has one.
    pub ticket: Option<String>,
    pub secret: ClusterSecret,
}

impl std::fmt::Debug for JoinToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinToken")
            .field("master", &self.master)
            .field("ticket", &self.ticket.as_ref().map(|_| "<present>"))
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct Payload {
    /// Master address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    m: Option<String>,
    /// P2P ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
    /// Secret as hex.
    s: String,
}

/// Why a token was refused. The texts never contain the token.
#[derive(Debug, PartialEq, Eq)]
pub enum TokenError {
    NotAToken,
    Corrupt,
    Invalid(&'static str),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::NotAToken => write!(f, "this is not a join token (it must start with {TOKEN_PREFIX})"),
            TokenError::Corrupt => f.write_str(
                "the join token is damaged: its integrity check failed (a character was changed, lost or added while copying). Create it again with `oxideswarm secret join-token` and copy it whole",
            ),
            TokenError::Invalid(why) => write!(f, "the join token is invalid: {why}"),
        }
    }
}

fn tag_of(secret: &ClusterSecret, payload_text: &str) -> String {
    let full = secret.derive(&format!("{TAG_LABEL}{payload_text}"));
    full[..TAG_BYTES]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn field_ok(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_FIELD_LEN && !value.chars().any(char::is_whitespace)
}

impl JoinToken {
    /// The token text: `oxs1-join:<base64url payload>.<hex tag>`.
    pub fn encode(&self) -> String {
        let payload = Payload {
            m: self.master.clone(),
            t: self.ticket.clone(),
            s: self.secret.to_hex(),
        };
        let json = serde_json::to_vec(&payload).expect("a payload of strings serializes");
        let text = URL_SAFE_NO_PAD.encode(json);
        let tag = tag_of(&self.secret, &text);
        format!("{TOKEN_PREFIX}{text}.{tag}")
    }

    /// Parses and verifies a token. Surrounding whitespace is ignored.
    pub fn decode(token: &str) -> Result<Self, TokenError> {
        let body = token
            .trim()
            .strip_prefix(TOKEN_PREFIX)
            .ok_or(TokenError::NotAToken)?;
        let (text, tag) = body.rsplit_once('.').ok_or(TokenError::Corrupt)?;
        let json = URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| TokenError::Corrupt)?;
        let payload: Payload = serde_json::from_slice(&json).map_err(|_| TokenError::Corrupt)?;
        let secret = ClusterSecret::from_hex(&payload.s).map_err(|_| TokenError::Corrupt)?;
        // Not a secret-dependent branch worth hiding (the key is inside the token), but compare
        // without early exit anyway.
        let expected = tag_of(&secret, text);
        let same = expected.len() == tag.len()
            && expected
                .bytes()
                .zip(tag.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0;
        if !same {
            return Err(TokenError::Corrupt);
        }
        if payload.m.is_none() && payload.t.is_none() {
            return Err(TokenError::Invalid(
                "it has neither a master address nor a P2P ticket",
            ));
        }
        if payload.m.as_deref().is_some_and(|m| !field_ok(m)) {
            return Err(TokenError::Invalid("the master address is malformed"));
        }
        if payload.t.as_deref().is_some_and(|t| !field_ok(t)) {
            return Err(TokenError::Invalid("the P2P ticket is malformed"));
        }
        Ok(Self {
            master: payload.m,
            ticket: payload.t,
            secret,
        })
    }
}

fn clean_token(text: &str) -> GridResult<String> {
    if text.len() as u64 > MAX_TOKEN_BYTES {
        return Err(GridError::Config(
            "the input is too long to be a join token".into(),
        ));
    }
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(GridError::Config(
            "the input is empty: pipe the join token into this command or paste it at the prompt"
                .into(),
        ));
    }
    if text.contains(['\n', '\r']) {
        return Err(GridError::Config(
            "the input contains multiple lines; pipe only the single-line join token or invite on standard input (the [y/N] confirmation is read from the terminal)"
                .into(),
        ));
    }
    Ok(text)
}

/// Prints a normalized enrollment rejection line without duplicating an existing
/// `"enrollment rejected:"` prefix sent by the master.
fn print_enrollment_rejected(message: &str) {
    let trimmed = message
        .get(..20)
        .filter(|prefix| prefix.eq_ignore_ascii_case("enrollment rejected:"))
        .map(|_| message[20..].trim_start())
        .unwrap_or(message);
    eprintln!("Enrollment rejected: {trimmed}");
}

/// Reads at most [`MAX_TOKEN_BYTES`] from `reader` (piped standard input) and returns the trimmed
/// text. Never echoes it.
pub fn read_token(reader: impl Read) -> GridResult<String> {
    let mut text = String::new();
    reader
        .take(MAX_TOKEN_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| {
            GridError::Config(format!(
                "cannot read the join token from standard input: {e}"
            ))
        })?;
    clean_token(&text)
}

/// Reads a single newline-terminated join credential line bounded by [`MAX_TOKEN_BYTES`].
///
/// Leaves any subsequent confirmation line (`[y/N]`) unread on `reader` only when the caller
/// reads that confirmation through the **same** buffered reader (for example `std::io::stdin()`
/// via `ConfirmationTerminal::Stdin`; a separate `dup(0)` descriptor bypasses `Stdin`'s
/// userspace buffer and sees EOF on a single-write pipe).
pub fn read_token_line(mut reader: impl Read) -> GridResult<String> {
    let max_bytes = usize::try_from(MAX_TOKEN_BYTES).unwrap_or(usize::MAX);
    let mut raw = zeroize::Zeroizing::new(Vec::with_capacity(256));
    let mut byte = [0u8; 1];
    while raw.len() <= max_bytes {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                raw.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(GridError::Config(format!(
                    "cannot read the join token from standard input: {e}"
                )));
            }
        }
    }
    if raw.len() > max_bytes {
        return Err(GridError::Config(format!(
            "join token is too long (maximum {MAX_TOKEN_BYTES} bytes)"
        )));
    }
    let text = String::from_utf8(raw.to_vec()).map_err(|_| {
        GridError::Config("cannot read the join token from standard input: invalid UTF-8".into())
    })?;
    clean_token(&text)
}

/// Switches the terminal behind a file descriptor (Unix) or console handle (Windows) to no-echo
/// and restores the previous mode when dropped. [`EchoOff::stdin`] also restores it when the
/// process is interrupted (SIGINT, SIGTERM, SIGHUP on Unix; Ctrl-C, Ctrl-Break and closing the
/// console on Windows) while the guard lives, and then lets the signal take its normal effect, so
/// the exit status is the conventional one and the terminal is not left without echo.
pub struct EchoOff {
    #[cfg(unix)]
    fd: std::os::fd::RawFd,
    #[cfg(unix)]
    saved: libc::termios,
    #[cfg(unix)]
    signals: Option<unix_signals::Guard>,
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    saved: u32,
    #[cfg(windows)]
    ctrl: Option<windows_ctrl::Guard>,
}

#[cfg(unix)]
mod unix_signals {
    use std::cell::UnsafeCell;
    use std::mem::MaybeUninit;
    use std::sync::atomic::{AtomicI32, Ordering};

    const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

    struct Saved(UnsafeCell<MaybeUninit<libc::termios>>);
    // `Guard::install` is reached only through `EchoOff::stdin`, whose two callers
    // (`read_token_hidden` and `read_invite_passphrase`) are on separate branches of
    // `oxideswarm join` and drop their guard before returning, so two guards never live at once.
    // SAFETY: written only while `FD` is -1 (before the handlers are installed) and read by the
    // handler only after `FD` was published with Release ordering.
    unsafe impl Sync for Saved {}

    static FD: AtomicI32 = AtomicI32::new(-1);
    static TERMIOS: Saved = Saved(UnsafeCell::new(MaybeUninit::uninit()));

    /// Async-signal-safe: restores the terminal, then re-raises the signal with its default action.
    extern "C" fn restore_and_die(sig: libc::c_int) {
        let fd = FD.load(Ordering::Acquire);
        if fd >= 0 {
            // SAFETY: `tcsetattr` is async-signal-safe; TERMIOS was initialised before FD was set.
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, (*TERMIOS.0.get()).as_ptr()) };
        }
        // SAFETY: `signal` and `raise` are async-signal-safe. The signal is blocked while this
        // handler runs, so the re-raised signal is delivered, with the default action (the
        // process ends with the conventional status of that signal), when the handler returns.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    /// The handlers installed for the lifetime of the guard; dropping it puts the old ones back.
    pub struct Guard {
        old: Vec<(libc::c_int, libc::sigaction)>,
    }

    impl Guard {
        pub fn install(fd: std::os::fd::RawFd, saved: &libc::termios) -> Self {
            // SAFETY: no handler can run yet (FD is -1), so nothing reads TERMIOS concurrently.
            unsafe { (*TERMIOS.0.get()).write(*saved) };
            FD.store(fd, Ordering::Release);
            let mut old = Vec::new();
            for sig in SIGNALS {
                // SAFETY: `sigaction` is plain data; the handler has the required signature.
                unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = restore_and_die as extern "C" fn(libc::c_int) as usize;
                    libc::sigemptyset(&mut action.sa_mask);
                    let mut previous: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(sig, &action, &mut previous) == 0 {
                        old.push((sig, previous));
                    }
                }
            }
            Self { old }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            for (sig, previous) in &self.old {
                // SAFETY: puts back the action that `sigaction` returned for this signal.
                unsafe { libc::sigaction(*sig, previous, std::ptr::null_mut()) };
            }
            FD.store(-1, Ordering::Release);
        }
    }
}

#[cfg(unix)]
impl EchoOff {
    /// Turns echo off on the terminal `fd` (the line stays canonical, so Enter still ends it).
    pub fn on_fd(fd: std::os::fd::RawFd) -> std::io::Result<Self> {
        // SAFETY: `termios` is plain data; `tcgetattr` fills it or fails.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `saved` is a live, writable `termios` that `tcgetattr` only writes to. `fd` is
        // passed by value: one that is not open or not a terminal makes the call fail.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: `quiet` is a live copy of the attributes `tcgetattr` filled; `tcsetattr` only
        // reads it.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            fd,
            saved,
            signals: None,
        })
    }

    /// Standard input, with the restore-on-signal handlers installed until the guard is dropped.
    pub fn stdin() -> std::io::Result<Self> {
        let mut guard = Self::on_fd(0)?;
        guard.signals = Some(unix_signals::Guard::install(0, &guard.saved));
        Ok(guard)
    }
}

#[cfg(unix)]
impl Drop for EchoOff {
    fn drop(&mut self) {
        // SAFETY: restores the attributes read in `on_fd`.
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved) };
        self.signals = None; // puts the previous signal handlers back
    }
}

#[cfg(windows)]
mod windows_ctrl {
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, SetConsoleMode};

    static HANDLE_VALUE: AtomicUsize = AtomicUsize::new(0);
    static MODE: AtomicU32 = AtomicU32::new(0);

    /// Restores the console mode and returns FALSE, so the next handler (by default: end the
    /// process) still runs.
    ///
    /// # Safety
    ///
    /// None for the caller: the function reads two atomics and passes plain values to
    /// `SetConsoleMode`. It is an `unsafe extern "system" fn` only because that is the type
    /// `SetConsoleCtrlHandler` takes (`PHANDLER_ROUTINE`); the system calls it on a thread of its
    /// own.
    unsafe extern "system" fn restore(_ctrl_type: u32) -> i32 {
        let handle = HANDLE_VALUE.load(Ordering::Acquire);
        if handle != 0 {
            // SAFETY: restores the mode saved in `install` on the same handle.
            unsafe { SetConsoleMode(handle as HANDLE, MODE.load(Ordering::Acquire)) };
        }
        0
    }

    pub struct Guard;

    impl Guard {
        pub fn install(handle: HANDLE, mode: u32) -> Self {
            MODE.store(mode, Ordering::Release);
            HANDLE_VALUE.store(handle as usize, Ordering::Release);
            // SAFETY: registers a handler with the required signature.
            unsafe { SetConsoleCtrlHandler(Some(restore), 1) };
            Guard
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: removes the handler added in `install`.
            unsafe { SetConsoleCtrlHandler(Some(restore), 0) };
            HANDLE_VALUE.store(0, Ordering::Release);
        }
    }
}

#[cfg(windows)]
impl EchoOff {
    /// Standard input: clears `ENABLE_ECHO_INPUT` of the console mode.
    pub fn stdin() -> std::io::Result<Self> {
        use windows_sys::Win32::System::Console::{
            GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_ECHO_INPUT, STD_INPUT_HANDLE,
        };
        // SAFETY: plain Win32 calls on the process's own standard input handle.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            let mut saved = 0u32;
            if GetConsoleMode(handle, &mut saved) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if SetConsoleMode(handle, saved & !ENABLE_ECHO_INPUT) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                handle,
                saved,
                ctrl: Some(windows_ctrl::Guard::install(handle, saved)),
            })
        }
    }
}

#[cfg(windows)]
impl Drop for EchoOff {
    fn drop(&mut self) {
        // SAFETY: restores the mode read in `stdin`.
        unsafe { windows_sys::Win32::System::Console::SetConsoleMode(self.handle, self.saved) };
        self.ctrl = None; // removes the Ctrl-C handler
    }
}

/// Prompts on stderr and reads one line from the terminal on standard input with echo off, so a
/// pasted token is not shown on screen. Fails (rather than reading with echo) when echo cannot be
/// turned off.
#[cfg(any(unix, windows))]
pub fn read_token_hidden() -> GridResult<String> {
    use std::io::{BufRead, Write};
    let guard = EchoOff::stdin().map_err(|e| {
        GridError::Config(format!(
            "cannot turn off terminal echo ({e}); pipe the token in instead, for example `pbpaste | oxideswarm join`"
        ))
    })?;
    eprint!("Paste the join token (it will not be shown): ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .take(MAX_TOKEN_BYTES + 1)
        .read_line(&mut line);
    #[cfg(unix)]
    // SAFETY: `tcflush` takes descriptor 0 (standard input) and a constant by value and touches
    // no memory of this process; it fails harmlessly if standard input is not a terminal.
    unsafe {
        let _ = libc::tcflush(0, libc::TCIFLUSH);
    }
    #[cfg(windows)]
    // SAFETY: `GetStdHandle` takes a constant and `FlushConsoleInputBuffer` takes the handle it
    // returned by value; an invalid or non-console handle makes the flush fail, which is ignored.
    unsafe {
        use windows_sys::Win32::System::Console::{
            FlushConsoleInputBuffer, GetStdHandle, STD_INPUT_HANDLE,
        };
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        let _ = FlushConsoleInputBuffer(handle);
    }
    drop(guard);
    eprintln!();
    read.map_err(|e| GridError::Config(format!("cannot read the join token: {e}")))?;
    clean_token(&line)
}

#[cfg(not(any(unix, windows)))]
pub fn read_token_hidden() -> GridResult<String> {
    Err(GridError::Config(
        "reading from a terminal is not supported here; pipe the token in".into(),
    ))
}

/// The result of planning the edit of the config file.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ConfigPlan {
    /// The new text of the file (equal to the old text when nothing changes).
    pub text: String,
    /// The keys that are set or removed, as `[section].key` (never values).
    pub changes: Vec<String>,
    /// Keys that already hold a different master or ticket, as `[section].key`.
    pub conflicts: Vec<String>,
}

fn table_of<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    name: &str,
    path: &Path,
) -> GridResult<&'a mut toml_edit::Table> {
    if !doc.contains_key(name) {
        doc[name] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    doc[name].as_table_mut().ok_or_else(|| {
        GridError::Config(format!(
            "config file '{}' has a `{name}` key that is not a table; fix it by hand, then join again",
            path.display()
        ))
    })
}

/// Plans the edit of the config file text `existing` (`None`: no file yet) that saves the master
/// address and ticket. Only the keys below are touched; comments, order and formatting of
/// everything else are kept (`toml_edit`).
///
/// * `[worker] master`, `[submit] master` and `[status] master` get the address (when the token has
///   one).
/// * `[worker] p2p_ticket` gets the ticket. A token without a ticket removes an existing one,
///   because the worker prefers a ticket from the config file and an old one would win over the
///   new address.
///
/// A key that already holds a *different* value is a conflict, reported in `conflicts`; the caller
/// decides whether to go on (`--replace-master`).
pub fn plan_target(
    existing: Option<&str>,
    master: Option<&str>,
    ticket: Option<&str>,
    path: &Path,
) -> GridResult<ConfigPlan> {
    plan_target_with_master_key(existing, master, ticket, None, path)
}

/// Like [`plan_target`], and also sets `master_key` in `[worker]`, `[submit]`, and `[status]` when
/// `master_key` is `Some` (used when joining with an `oxs1-invite:` token).
pub fn plan_target_with_master_key(
    existing: Option<&str>,
    master: Option<&str>,
    ticket: Option<&str>,
    master_key: Option<&str>,
    path: &Path,
) -> GridResult<ConfigPlan> {
    let mut doc: toml_edit::DocumentMut = existing.unwrap_or("").parse().map_err(|e| {
        GridError::Config(format!(
            "config file '{}' is not valid TOML ({e}); fix or move it, then join again",
            path.display()
        ))
    })?;
    let mut plan = ConfigPlan::default();
    if let Some(master) = master {
        for name in ["worker", "submit", "status"] {
            let table = table_of(&mut doc, name, path)?;
            let current = table.get("master").and_then(|v| v.as_str());
            let current_normalized = current.map(normalize_master_addr);
            if current_normalized.as_deref() == Some(master) {
                continue;
            }
            if table.contains_key("master") {
                plan.conflicts.push(format!("[{name}].master"));
            }
            table["master"] = toml_edit::value(master);
            plan.changes.push(format!("[{name}].master"));
        }
    } else if let (Some(t), Some(_)) = (ticket, master_key) {
        // When an invite carries only a P2P ticket (no TCP master address), set `[submit].master`
        // and `[status].master` to the ticket so client commands also reach the master over P2P.
        for name in ["submit", "status"] {
            let table = table_of(&mut doc, name, path)?;
            let current = table.get("master").and_then(|v| v.as_str());
            if current == Some(t) {
                continue;
            }
            if table.contains_key("master") {
                plan.conflicts.push(format!("[{name}].master"));
            }
            table["master"] = toml_edit::value(t);
            plan.changes.push(format!("[{name}].master"));
        }
    }
    let worker = table_of(&mut doc, "worker", path)?;
    let current_ticket = worker
        .get("p2p_ticket")
        .map(|v| v.as_str().map(str::to_string));
    match (ticket, current_ticket) {
        (Some(t), Some(Some(cur))) if cur == t => {}
        (Some(t), current) => {
            if current.is_some() {
                plan.conflicts.push("[worker].p2p_ticket".into());
            }
            worker["p2p_ticket"] = toml_edit::value(t);
            plan.changes.push("[worker].p2p_ticket".into());
        }
        // Only a token that names an address replaces a ticket: a ticket-less, address-less token
        // cannot exist, but keep the rule explicit.
        (None, Some(_)) if master.is_some() => {
            plan.conflicts.push("[worker].p2p_ticket".into());
            worker.remove("p2p_ticket");
            plan.changes.push("[worker].p2p_ticket (removed)".into());
        }
        (None, _) => {}
    }
    if let Some(mk) = master_key {
        for name in ["worker", "submit", "status"] {
            let table = table_of(&mut doc, name, path)?;
            let current = table.get("master_key").and_then(|v| v.as_str());
            if current.is_some_and(|c| c.trim().eq_ignore_ascii_case(mk)) {
                continue;
            }
            if table.contains_key("master_key") {
                plan.conflicts.push(format!("[{name}].master_key"));
            }
            table["master_key"] = toml_edit::value(mk);
            plan.changes.push(format!("[{name}].master_key"));
        }
    }
    // An empty table that only this function created is not worth writing.
    for name in ["worker", "submit", "status"] {
        if doc
            .get(name)
            .and_then(|i| i.as_table())
            .is_some_and(|t| t.is_empty())
        {
            doc.remove(name);
        }
    }
    plan.text = if plan.changes.is_empty() {
        existing.unwrap_or("").to_string()
    } else {
        doc.to_string()
    };
    Ok(plan)
}

/// Reads the config file at `path` for planning: `None` when it does not exist. A symbolic link is
/// refused (writing through it would change a file somewhere else, and a rename would replace the
/// link).
pub fn read_config_for_plan(path: &Path) -> GridResult<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(GridError::Config(format!(
            "config file '{}' is a symbolic link; join does not edit through links. Replace it with a regular file or edit it by hand",
            path.display()
        ))),
        Ok(_) => std::fs::read_to_string(path).map(Some).map_err(|e| {
            GridError::Config(format!("cannot read config file '{}': {e}", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(GridError::Config(format!(
            "cannot read config file '{}': {e}",
            path.display()
        ))),
    }
}

/// Creates a file that only the owner can read (mode 600 on Unix, the protected DACL of design
/// 0047 on Windows) and fills it.
fn write_private_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(windows)]
    let mut file = rusty_grid_core::private_file::create_private_new(path)?;
    #[cfg(not(any(unix, windows)))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

/// Unix: gives `tmp` the mode of the file `path` it will replace (nothing if there is none).
#[cfg(unix)]
fn inherit_mode(tmp: &Path, path: &Path) -> std::io::Result<()> {
    match std::fs::metadata(path) {
        Ok(meta) => std::fs::set_permissions(tmp, meta.permissions()),
        Err(_) => Ok(()),
    }
}

/// Windows: the private temporary file keeps its protected owner-only DACL through the rename.
#[cfg(not(unix))]
fn inherit_mode(_tmp: &Path, _path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Writes the planned config file: a private backup `<name>.bak-<unix seconds>` of the old file
/// first (when there is one), then the new text through a temporary file and a rename. Returns the
/// backup path.
pub fn apply_plan(
    path: &Path,
    existing: Option<&str>,
    plan: &ConfigPlan,
) -> GridResult<Option<PathBuf>> {
    let err = |what: &str, e: &dyn std::fmt::Display| {
        GridError::Config(format!("{what} '{}': {e}", path.display()))
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| err("cannot create the directory of", &e))?;
    }
    let mut backup = None;
    if let Some(old) = existing {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| CONFIG_FILE_NAME.to_string());
        let mut candidate = path.with_file_name(format!("{name}.bak-{stamp}"));
        let mut n = 1;
        while candidate.exists() {
            candidate = path.with_file_name(format!("{name}.bak-{stamp}-{n}"));
            n += 1;
        }
        write_private_new(&candidate, old.as_bytes())
            .map_err(|e| err("cannot write a backup of", &e))?;
        backup = Some(candidate);
    }
    let tmp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    // The temporary file is private from its creation (mode 600; on Windows the protected owner-only
    // DACL, which the renamed file keeps). Only then, on Unix, does it take the mode the owner had
    // given the old file, so no moment exists at which the content is readable more widely than
    // the old file was.
    let result = write_private_new(&tmp, plan.text.as_bytes())
        .and_then(|()| inherit_mode(&tmp, path))
        .and_then(|()| std::fs::rename(&tmp, path));
    result.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        err("cannot write config file", &e)
    })?;
    Ok(backup)
}

/// What [`store_secret`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum SecretStored {
    Created,
    AlreadyPresent,
    /// The file held this secret but was readable by group or others (Unix); it is now mode 600.
    AlreadyPresentTightened,
    Replaced,
}

/// Puts `secret` into the secret file `path`. A different existing secret (or an unreadable file)
/// is replaced only with `replace`.
pub fn store_secret(
    path: &Path,
    secret: &ClusterSecret,
    replace: bool,
) -> GridResult<SecretStored> {
    if !path.exists() {
        secret.save_file(path, false)?;
        return Ok(SecretStored::Created);
    }
    if ClusterSecret::load_file(path).is_ok_and(|existing| existing.to_hex() == secret.to_hex()) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.permissions().mode() & 0o077 != 0 {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                        .map_err(|e| {
                            GridError::Config(format!(
                                "cannot set mode 600 on '{}': {e}; run `chmod 600` on it",
                                path.display()
                            ))
                        })?;
                    return Ok(SecretStored::AlreadyPresentTightened);
                }
            }
        }
        // On Windows `ClusterSecret::load_file` above already warned, with the `icacls` command
        // that fixes it, when the file's ACL grants anyone else access.
        return Ok(SecretStored::AlreadyPresent);
    }
    if !replace {
        return Err(GridError::Config(format!(
            "'{}' already holds a different cluster secret (or one that cannot be read). Joining would cut this machine off from the cluster it uses now. If that is what you want, run `oxideswarm join --replace-secret`",
            path.display()
        )));
    }
    secret.save_file(path, true)?;
    Ok(SecretStored::Replaced)
}

/// Looks for a cluster secret configured *outside* `cluster.secret` that outranks the file and
/// differs from the token's (`--secret`, `--secret-file`, `OXIDESWARM_SECRET`,
/// `OXIDESWARM_SECRET_FILE`, the `secret` / `secret_file` keys of the config file, resolved in the
/// order the CLI uses, for every section that `join` configures). Returns a message that names the
/// source and never a value. A source that cannot be read counts as a conflict too: the machine
/// would not use the token's secret either.
pub fn conflicting_secret_source(
    opts: &SecretOpts,
    config: Option<&ConfigFile>,
    env: &impl Fn(&str) -> Option<String>,
    token_secret: &ClusterSecret,
) -> Option<String> {
    let source = |section: SecretSection| -> String {
        if opts.value.is_some() {
            "the --secret flag".into()
        } else if opts.file.is_some() {
            "the --secret-file flag".into()
        } else if env(ENV_SECRET).is_some() {
            format!("the {ENV_SECRET} environment variable")
        } else if env(ENV_SECRET_FILE).is_some() {
            format!("the {ENV_SECRET_FILE} environment variable")
        } else {
            let name = match section {
                SecretSection::Master => "[master]",
                SecretSection::Worker => "[worker]",
                SecretSection::Submit => "[submit]",
                SecretSection::Status => "[status]",
            };
            let path = config
                .and_then(|c| c.source_path.0.as_ref())
                .map(|p| format!(" in {}", p.display()))
                .unwrap_or_default();
            format!(
                "the `secret` or `secret_file` key (top level or {name}) of the config file{path}"
            )
        }
    };
    for section in [
        SecretSection::Worker,
        SecretSection::Submit,
        SecretSection::Status,
        SecretSection::Master,
    ] {
        // The default file is withheld: it is the file this command writes.
        match opts.resolve_with(config, section, env, None) {
            Ok(None) => {}
            Ok(Some(found)) if found.to_hex() == token_secret.to_hex() => {}
            Ok(Some(_)) => {
                return Some(format!(
                    "{} sets a different cluster secret and outranks ~/.oxideswarm/cluster.secret, so this machine would keep using it and not the one in the token",
                    source(section)
                ))
            }
            Err(e) => {
                return Some(format!(
                    "{} names a cluster secret that cannot be used ({e})",
                    source(section)
                ))
            }
        }
    }
    None
}

/// `oxideswarm join`: reads a join token from standard input.
#[derive(Parser, Debug, Clone)]
pub struct JoinArgs {
    #[arg(
        long,
        help = "Replace a different cluster secret that this machine already has"
    )]
    pub replace_secret: bool,

    #[arg(
        long,
        help = "Replace a different master address or P2P ticket that the config file already names"
    )]
    pub replace_master: bool,

    #[arg(
        long,
        value_name = "N",
        default_value = "0",
        help = "The doctor check fails unless at least N workers are connected (default 0: this machine's worker usually starts after joining)"
    )]
    pub expect_workers: usize,

    #[arg(
        long,
        value_name = "CODE",
        help = "Pair with an inviting machine on the LAN using its short code (<N>-<word1>-<word2>)"
    )]
    pub code: Option<String>,

    #[arg(
        long,
        value_name = "HOST:PORT",
        requires = "code",
        help = "Connect directly to the inviter's pairing port instead of UDP broadcast discovery"
    )]
    pub pair_host: Option<String>,

    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["code", "pair_host"],
        help = "Read an encrypted USB setup kit invite (`invite.oxs`) from this file"
    )]
    pub invite_file: Option<PathBuf>,

    #[arg(
        long,
        help = "Save the secret and the address but do not run the doctor checks"
    )]
    pub no_doctor: bool,

    #[arg(
        long,
        conflicts_with_all = ["code", "pair_host", "invite_file"],
        help = "Read the join credential as the first line on stdin and the [y/N] confirmation as the second line (used by interactive desktop wrappers such as oxideswarm-tray)"
    )]
    pub confirm_on_stdin: bool,

    /// Catches a token typed as an argument so that it can be refused without being echoed back
    /// (clap would print an unexpected argument in its error message).
    #[arg(hide = true, num_args = 0.., value_name = "TOKEN")]
    pub refused_argument: Vec<String>,
}

/// Runs `oxideswarm join`.
pub async fn run_join(
    args: JoinArgs,
    secret_opts: &SecretOpts,
    config: Option<&ConfigFile>,
) -> ExitCode {
    if !args.refused_argument.is_empty() {
        eprintln!("A join token must not be given as an argument: it would stay in your shell history and be visible in the process list. Pipe it in instead, for example `pbpaste | oxideswarm join`, or `ssh master oxideswarm secret join-token | oxideswarm join`.");
        return ExitCode::FAILURE;
    }
    if args.code.is_some() {
        return crate::pair::run_join_code(args, secret_opts, config).await;
    }
    if let Some(invite_path) = args.invite_file.clone() {
        return run_join_invite_file(invite_path, &args, secret_opts, config).await;
    }
    let stdin = std::io::stdin();
    let stdin_is_terminal = stdin.is_terminal();
    let (read, confirm_via_stdin) = if stdin_is_terminal {
        (read_token_hidden(), true)
    } else if args.confirm_on_stdin {
        (read_token_line(stdin.lock()), true)
    } else {
        (read_token(stdin.lock()), false)
    };
    let text = match read {
        Ok(text) => text,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if text.starts_with(crate::members_cmd::INVITE_PREFIX) || text.starts_with("oxs1-invite") {
        return run_join_invite(args, secret_opts, config, text, confirm_via_stdin).await;
    }
    let token = match JoinToken::decode(&text) {
        Ok(token) => token,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    drop(text);

    // A secret configured elsewhere would outrank the file this command writes.
    let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
    if let Some(problem) = conflicting_secret_source(secret_opts, config, &env, &token.secret) {
        eprintln!(
            "{problem}. Remove or change it (or run join where it is not set), then join again; nothing was changed."
        );
        return ExitCode::FAILURE;
    }

    let Some(secret_path) = ClusterSecret::default_path() else {
        eprintln!("cannot determine the home directory for ~/.oxideswarm/cluster.secret");
        return ExitCode::FAILURE;
    };
    let config_path = default_oxideswarm_dir()
        .map(|d| d.join(CONFIG_FILE_NAME))
        .unwrap_or_else(|| PathBuf::from(CONFIG_FILE_NAME));
    let master = token.master.as_deref().map(normalize_master_addr);

    // Plan the config edit before anything is written: a refusal must leave the machine untouched.
    let existing = match read_config_for_plan(&config_path) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let plan = match plan_target(
        existing.as_deref(),
        master.as_deref(),
        token.ticket.as_deref(),
        &config_path,
    ) {
        Ok(plan) => plan,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if !plan.conflicts.is_empty() && !args.replace_master {
        eprintln!(
            "{} already names a different master or P2P ticket (keys: {}). Joining would point this machine at another cluster. If that is what you want, run `oxideswarm join --replace-master`; a backup of the file is kept.",
            config_path.display(),
            plan.conflicts.join(", ")
        );
        return ExitCode::FAILURE;
    }
    match store_secret(&secret_path, &token.secret, args.replace_secret) {
        Ok(SecretStored::Created) => println!("Cluster secret saved to {}", secret_path.display()),
        Ok(SecretStored::AlreadyPresent) => println!(
            "{} already holds this cluster's secret; left as it is",
            secret_path.display()
        ),
        Ok(SecretStored::AlreadyPresentTightened) => {
            println!(
                "{} already holds this cluster's secret; left as it is",
                secret_path.display()
            );
            eprintln!(
                "The file was readable by other users; its mode is now 600 (it held the secret before this join)."
            );
        }
        Ok(SecretStored::Replaced) => println!(
            "The cluster secret in {} was replaced",
            secret_path.display()
        ),
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    }
    if plan.changes.is_empty() {
        println!("{} already names this master", config_path.display());
    } else {
        match apply_plan(&config_path, existing.as_deref(), &plan) {
            Ok(backup) => {
                eprintln!(
                    "Changed in {}: {}",
                    config_path.display(),
                    plan.changes.join(", ")
                );
                if let Some(backup) = backup {
                    eprintln!("Previous file kept as {} (owner-only)", backup.display());
                }
            }
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(master) = &master {
        println!("Master: {master}");
    }
    if token.ticket.is_some() {
        println!("The master's P2P ticket was saved as the worker's `p2p_ticket`.");
    }
    println!("Start a worker here with: oxideswarm worker");

    let Some(master) = master else {
        println!(
            "The token has no master address, so the doctor checks were skipped (they need one)."
        );
        return ExitCode::SUCCESS;
    };
    if args.no_doctor {
        return ExitCode::SUCCESS;
    }
    println!("Checking the cluster ...");
    let options = DoctorOptions {
        expect_workers: args.expect_workers,
        probe_timeout: Duration::from_secs(60),
        ..DoctorOptions::default()
    };
    let report = run_doctor(&master, Some(&token.secret), &options).await;
    print!("{}", report.render());
    if report.auth_failed {
        ExitCode::from(AUTH_EXIT_CODE)
    } else if report.failed() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn sanitize_machine_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !rusty_grid_core::noise_auth::is_control_or_format_char(*c) || *c == ' ')
        .take(64)
        .collect();
    cleaned.trim().to_string()
}

fn default_machine_name() -> String {
    std::env::var("RUSTY_GRID_WORKER_NAME")
        .or_else(|_| std::env::var("RUSTY_GRID_NAME"))
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .map(|s| sanitize_machine_name(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("node-{}", std::env::consts::OS))
}

async fn open_enroll_stream(
    master: Option<&str>,
    ticket: Option<&str>,
) -> GridResult<rusty_grid_core::transport::GridStream> {
    let relay_url = crate::connect::active_client_relay_url();

    if let Some(m) = master {
        match crate::connect::open_raw_master_stream(m, None, relay_url.as_deref()).await {
            Ok((_label, stream, _via_p2p)) => return Ok(stream),
            Err(e) if ticket.is_none() => return Err(e),
            Err(_) => {
                // Fall back to P2P ticket below when TCP connect fails and a ticket is present.
            }
        }
    }

    if let Some(t) = ticket {
        let (_label, stream, _via_p2p) =
            crate::connect::open_raw_master_stream(t, None, relay_url.as_deref()).await?;
        return Ok(stream);
    }

    Err(GridError::Config(
        "the invite has neither a reachable master address nor a P2P ticket".into(),
    ))
}

pub(crate) fn parse_yes_no_confirmation(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

enum ConfirmationTerminal {
    Stdin,
    #[cfg(any(unix, windows))]
    File(std::fs::File),
}

/// Opens the controlling terminal handle used for the `[y/N]` confirmation check *before*
/// opening a network connection to the master so a non-interactive environment without a
/// controlling terminal fails immediately without sending an enrollment request.
fn open_confirmation_terminal(confirm_via_stdin: bool) -> GridResult<ConfirmationTerminal> {
    if confirm_via_stdin {
        // Only duplicate fd 0 when stdin is a real terminal (where `tcflush` on the duplicated
        // descriptor keeps a multi-line terminal paste `<invite>\ny\n` from auto-answering).
        // When stdin is a pipe (`--confirm-on-stdin`), `read_token_line(stdin.lock())` may
        // already have buffered the confirmation line inside `std::io::stdin()`, so return
        // `ConfirmationTerminal::Stdin` to share that buffer (`BUG-185`).
        #[cfg(unix)]
        if std::io::stdin().is_terminal() {
            use std::os::fd::FromRawFd;
            // SAFETY: `dup` takes descriptor 0 by value and returns a new descriptor or -1.
            let dup_fd = unsafe { libc::dup(0) };
            if dup_fd >= 0 {
                // SAFETY: `dup_fd` is the open descriptor `dup` just created; nothing else holds
                // it, so the `File` becomes its only owner and closes it once.
                let file = unsafe { std::fs::File::from_raw_fd(dup_fd) };
                return Ok(ConfirmationTerminal::File(file));
            }
        }
        return Ok(ConfirmationTerminal::Stdin);
    }
    #[cfg(unix)]
    {
        let tty = std::fs::File::open("/dev/tty").map_err(|e| {
            GridError::Config(format!(
                "cannot open /dev/tty to confirm the pairing code ({e}); run `oxideswarm join` from an interactive terminal"
            ))
        })?;
        Ok(ConfirmationTerminal::File(tty))
    }
    #[cfg(windows)]
    {
        let con = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .map_err(|e| {
                GridError::Config(format!(
                    "cannot open CONIN$ to confirm the pairing code ({e}); run `oxideswarm join` from an interactive console"
                ))
            })?;
        Ok(ConfirmationTerminal::File(con))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(GridError::Config(
            "cannot open controlling terminal to confirm the pairing code".into(),
        ))
    }
}

/// Discards any pending input bytes sitting in the terminal input queue before displaying the
/// `[y/N]` confirmation prompt (`Item 4`), so a multi-line paste at the token prompt
/// (`<invite>\ny\n`) cannot auto-answer `[y/N]`.
fn flush_confirmation_terminal(term: &ConfirmationTerminal) {
    match term {
        ConfirmationTerminal::Stdin => {
            #[cfg(unix)]
            // SAFETY: `tcflush` takes descriptor 0 (standard input) and a constant by value and
            // touches no memory of this process; it fails harmlessly on a non-terminal.
            unsafe {
                let _ = libc::tcflush(0, libc::TCIFLUSH);
            }
            #[cfg(windows)]
            // SAFETY: `GetStdHandle` takes a constant and `FlushConsoleInputBuffer` takes the
            // handle it returned by value; an invalid or non-console handle makes the flush fail.
            unsafe {
                use windows_sys::Win32::System::Console::{
                    FlushConsoleInputBuffer, GetStdHandle, STD_INPUT_HANDLE,
                };
                let handle = GetStdHandle(STD_INPUT_HANDLE);
                let _ = FlushConsoleInputBuffer(handle);
            }
        }
        #[cfg(any(unix, windows))]
        ConfirmationTerminal::File(file) => {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: the descriptor belongs to `file`, which is borrowed, so open, for the
                // whole call; `tcflush` takes it by value and touches no memory of this process.
                unsafe {
                    let _ = libc::tcflush(file.as_raw_fd(), libc::TCIFLUSH);
                }
            }
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Win32::System::Console::FlushConsoleInputBuffer;
                // SAFETY: the handle belongs to `file`, which is borrowed, so open, for the whole
                // call; `FlushConsoleInputBuffer` takes it by value.
                unsafe {
                    let _ = FlushConsoleInputBuffer(file.as_raw_handle());
                }
            }
        }
    }
}

/// Reads the joiner's `[y/N]` confirmation from the previously opened controlling terminal
/// after the pairing code and master fingerprint have been printed.
fn read_confirmation_from_terminal(term: ConfirmationTerminal) -> GridResult<bool> {
    use std::io::BufRead;
    let mut line = String::new();
    match term {
        ConfirmationTerminal::Stdin => {
            let n = std::io::stdin().lock().read_line(&mut line).map_err(|e| {
                GridError::Config(format!("cannot read confirmation from terminal: {e}"))
            })?;
            Ok(n > 0 && parse_yes_no_confirmation(&line))
        }
        #[cfg(any(unix, windows))]
        ConfirmationTerminal::File(file) => {
            let mut reader = std::io::BufReader::new(file);
            let n = reader.read_line(&mut line).map_err(|e| {
                GridError::Config(format!("cannot read confirmation from terminal: {e}"))
            })?;
            Ok(n > 0 && parse_yes_no_confirmation(&line))
        }
    }
}

/// Spawns a detached OS thread (not a `tokio::task::spawn_blocking` pool thread) to read the
/// `[y/N]` confirmation over a `oneshot` channel so that if the master rejects or closes the
/// enrollment connection, the process can return and exit immediately without hanging on `Enter`.
fn spawn_confirmation_prompt(
    term: ConfirmationTerminal,
) -> tokio::sync::oneshot::Receiver<GridResult<bool>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_confirmation_from_terminal(term));
    });
    rx
}

async fn run_worker_member_readonly_check(
    target: &str,
    node_key: rusty_grid_core::noise_auth::NodeKeypair,
    master_key: rusty_grid_core::noise_auth::PublicKey,
    expect_workers: usize,
) -> ExitCode {
    use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
    crate::connect::with_client_v3_auth(Some((node_key, master_key)), async move {
        let mut transport = match crate::connect::connect_master(target, None).await {
            Ok(t) => t,
            Err(e) => {
                return crate::connect::report_master_failure(
                    target,
                    true,
                    "Cluster check failed",
                    &e,
                );
            }
        };
        if let Err(e) = transport.send_msg(&ClientMessage::ClusterStatus).await {
            eprintln!("Cluster check failed: {e}");
            return ExitCode::FAILURE;
        }
        match transport.recv_msg::<ClientResponse>().await {
            Ok(Some(ClientResponse::ClusterStatus { .. })) => {}
            Ok(Some(ClientResponse::Error { message })) => {
                eprintln!("Cluster check failed: {message}");
                return ExitCode::FAILURE;
            }
            Ok(other) => {
                eprintln!("Cluster check failed: unexpected reply {other:?}");
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("Cluster check failed: {e}");
                return ExitCode::FAILURE;
            }
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Err(e) = transport.send_msg(&ClientMessage::ListWorkers).await {
                eprintln!("Cluster check failed: {e}");
                return ExitCode::FAILURE;
            }
            match transport.recv_msg::<ClientResponse>().await {
                Ok(Some(ClientResponse::WorkerList { workers })) => {
                    if workers.len() >= expect_workers {
                        println!(
                            "Cluster check passed (connected as enrolled member; {} worker(s) online).",
                            workers.len()
                        );
                        return ExitCode::SUCCESS;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!(
                            "Cluster check failed: expected at least {expect_workers} worker(s), found {}",
                            workers.len()
                        );
                        return ExitCode::FAILURE;
                    }
                }
                Ok(Some(ClientResponse::Error { message })) => {
                    eprintln!("Cluster check failed: {message}");
                    return ExitCode::FAILURE;
                }
                Ok(other) => {
                    eprintln!("Cluster check failed: unexpected reply {other:?}");
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    eprintln!("Cluster check failed: {e}");
                    return ExitCode::FAILURE;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
}

async fn run_join_invite_file(
    path: PathBuf,
    args: &JoinArgs,
    secret_opts: &SecretOpts,
    config: Option<&ConfigFile>,
) -> ExitCode {
    use crate::members_cmd::InviteToken;

    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("Cannot read invite file '{}': {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    #[cfg(windows)]
    let is_reparse = {
        use std::os::windows::fs::MetadataExt;
        meta.file_type().is_symlink() || (meta.file_attributes() & 0x0400) != 0
    };
    #[cfg(not(windows))]
    let is_reparse = meta.file_type().is_symlink();
    if is_reparse || !meta.is_file() {
        eprintln!(
            "Refusing invite file '{}': must be a regular file (not a symbolic link)",
            path.display()
        );
        return ExitCode::FAILURE;
    }

    let mut file = match std::fs::OpenOptions::new().read(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Cannot open invite file '{}': {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let cap = (crate::usb_kit::INVITE_OXS_MAX_FILE_BYTES + 1) as u64;
    let mut bytes = Vec::new();
    if let Err(e) = (&mut file).take(cap).read_to_end(&mut bytes) {
        eprintln!("Failed to read invite file '{}': {e}", path.display());
        return ExitCode::FAILURE;
    }
    if let Err(e) = crate::usb_kit::validate_invite_oxs_header(&bytes) {
        eprintln!("Invalid invite file '{}': {e}", path.display());
        return ExitCode::FAILURE;
    }

    let passphrase = match read_invite_passphrase() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Failed to read USB kit passphrase: {e}");
            return ExitCode::FAILURE;
        }
    };
    let decrypted = match crate::usb_kit::decrypt_invite_oxs(&bytes, &passphrase) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Cannot unlock '{}': {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let trimmed = decrypted.trim().to_string();
    drop(decrypted);
    if let Err(e) = InviteToken::decode(&trimmed) {
        eprintln!("Decrypted invite file '{}' is invalid: {e}", path.display());
        return ExitCode::FAILURE;
    }
    run_join_invite_with_pair(args.clone(), secret_opts, config, trimmed, true, None).await
}

fn read_invite_passphrase_from(mut reader: impl Read) -> GridResult<zeroize::Zeroizing<String>> {
    let mut raw = zeroize::Zeroizing::new(Vec::with_capacity(128));
    let mut byte = [0u8; 1];
    while raw.len() < 1024 {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                raw.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(GridError::Io(e)),
        }
    }
    if raw.len() >= 1024 && byte[0] != b'\n' {
        return Err(GridError::Config(
            "passphrase input exceeds 1024 bytes".into(),
        ));
    }
    while raw.last() == Some(&b'\r') {
        raw.pop();
    }
    let pass = String::from_utf8(raw.to_vec())
        .map_err(|_| GridError::Config("passphrase is not valid UTF-8".into()))?;
    if pass.is_empty() {
        return Err(GridError::Config("passphrase cannot be empty".into()));
    }
    Ok(zeroize::Zeroizing::new(pass))
}

fn read_invite_passphrase() -> GridResult<zeroize::Zeroizing<String>> {
    use std::io::{IsTerminal, Write};
    let is_tty = std::io::stdin().is_terminal();
    let _echo = if is_tty {
        Some(EchoOff::stdin().map_err(|e| {
            GridError::Io(std::io::Error::new(
                e.kind(),
                format!("failed to disable terminal echo: {e}"),
            ))
        })?)
    } else {
        None
    };
    eprint!("USB kit passphrase: ");
    let _ = std::io::stderr().flush();

    let result = read_invite_passphrase_from(std::io::stdin());
    drop(_echo);
    if is_tty {
        eprintln!();
    }
    result
}

async fn run_join_invite(
    args: JoinArgs,
    secret_opts: &SecretOpts,
    config: Option<&ConfigFile>,
    text: String,
    stdin_is_terminal: bool,
) -> ExitCode {
    run_join_invite_with_pair(args, secret_opts, config, text, stdin_is_terminal, None).await
}

struct PreparedJoinInvite {
    token: crate::members_cmd::InviteToken,
    node_key_path: PathBuf,
    config_path: PathBuf,
    master: Option<String>,
    existing: Option<String>,
    plan: ConfigPlan,
    node_key: rusty_grid_core::noise_auth::NodeKeypair,
    node_key_is_new: bool,
    codec: rusty_grid_core::protocol::WireCodec,
}

fn prepare_join_invite_context(
    args: &JoinArgs,
    text: String,
) -> Result<PreparedJoinInvite, ExitCode> {
    use rusty_grid_core::noise_auth::{default_node_key_path, NodeKeypair, ENV_MASTER_KEY};

    let token = match crate::members_cmd::InviteToken::decode(&text) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return Err(ExitCode::FAILURE);
        }
    };
    drop(text);

    if token.is_expired() {
        eprintln!(
            "the invite has expired; ask the cluster admin for a new `oxideswarm invite` (nothing was written)"
        );
        return Err(ExitCode::FAILURE);
    }

    let master_key_hex = token.master_key.to_hex();
    if let Some(flag_mk) = crate::connect::cli_master_key_flag() {
        if !flag_mk.trim().eq_ignore_ascii_case(&master_key_hex) {
            eprintln!(
                "the --master-key flag sets a different master public key and outranks the config file; remove it, then join again; nothing was changed."
            );
            return Err(ExitCode::FAILURE);
        }
    }
    if let Ok(env_mk) = std::env::var(ENV_MASTER_KEY) {
        if !env_mk.trim().is_empty() && !env_mk.trim().eq_ignore_ascii_case(&master_key_hex) {
            eprintln!(
                "the {ENV_MASTER_KEY} environment variable sets a different master public key and outranks the config file; unset it, then join again; nothing was changed."
            );
            return Err(ExitCode::FAILURE);
        }
    }

    let Some(node_key_path) = default_node_key_path() else {
        eprintln!("cannot determine the home directory for ~/.oxideswarm/node.key");
        return Err(ExitCode::FAILURE);
    };
    let config_path = default_oxideswarm_dir()
        .map(|d| d.join(CONFIG_FILE_NAME))
        .unwrap_or_else(|| PathBuf::from(CONFIG_FILE_NAME));
    let master = token.master.as_deref().map(normalize_master_addr);

    // Plan the config edit before network or disk writes so a conflict leaves the machine untouched.
    let existing = match read_config_for_plan(&config_path) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("{e}");
            return Err(ExitCode::FAILURE);
        }
    };
    let plan = match plan_target_with_master_key(
        existing.as_deref(),
        master.as_deref(),
        token.ticket.as_deref(),
        Some(&master_key_hex),
        &config_path,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return Err(ExitCode::FAILURE);
        }
    };
    if !plan.conflicts.is_empty() && !args.replace_master {
        eprintln!(
            "{} already names a different master, P2P ticket or master_key (keys: {}). Joining would point this machine at another cluster. If that is what you want, run `oxideswarm join --replace-master`; a backup of the file is kept.",
            config_path.display(),
            plan.conflicts.join(", ")
        );
        return Err(ExitCode::FAILURE);
    }

    // Load an existing node.key if present, or generate one in memory (never written to disk
    // until both master approval and user confirmation succeed).
    let (node_key, node_key_is_new) = if node_key_path.exists() {
        match NodeKeypair::load_file(&node_key_path) {
            Ok(kp) => (kp, false),
            Err(e) => {
                eprintln!("{e}");
                return Err(ExitCode::FAILURE);
            }
        }
    } else {
        match NodeKeypair::generate() {
            Ok(kp) => (kp, true),
            Err(e) => {
                eprintln!("{e}");
                return Err(ExitCode::FAILURE);
            }
        }
    };

    let codec = match crate::connect::resolve_client_wire_codec() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return Err(ExitCode::FAILURE);
        }
    };

    Ok(PreparedJoinInvite {
        token,
        node_key_path,
        config_path,
        master,
        existing,
        plan,
        node_key,
        node_key_is_new,
        codec,
    })
}

async fn confirm_no_approval_fingerprint(
    term: ConfirmationTerminal,
    fp: &str,
) -> Result<(), ExitCode> {
    use std::io::Write;

    flush_confirmation_terminal(&term);
    println!("Master key fingerprint: {fp}");
    println!(
        "WARNING: Joining a cluster gives that cluster's master and clients code execution on this machine (use `oxideswarm worker --isolation fs` where supported)."
    );
    print!(
        "Confirm that this master key fingerprint ({fp}) matches the cluster you intend to join [y/N]: "
    );
    let _ = std::io::stdout().flush();

    let confirm_rx = spawn_confirmation_prompt(term);
    match confirm_rx.await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) | Err(_) => {
            eprintln!("Confirmation declined; nothing was written.");
            Err(ExitCode::FAILURE)
        }
        Ok(Err(e)) => {
            eprintln!("{e}; nothing was written.");
            Err(ExitCode::FAILURE)
        }
    }
}

async fn connect_and_submit_enroll(
    prepared: &PreparedJoinInvite,
    config: Option<&ConfigFile>,
) -> Result<
    (
        rusty_grid_core::protocol::MessageTransport<rusty_grid_core::transport::GridStream>,
        [u8; 32],
        rusty_grid_core::protocol::ClientResponse,
    ),
    ExitCode,
> {
    use rusty_grid_core::noise_auth::{
        compute_enroll_proof, v3_client_handshake_with_hash, HandshakePurpose,
    };
    use rusty_grid_core::protocol::{
        ClientMessage, ClientResponse, EndpointRole, MessageTransport,
    };

    let stream = match open_enroll_stream(
        prepared.master.as_deref(),
        prepared.token.ticket.as_deref(),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return Err(ExitCode::FAILURE);
        }
    };
    let mut transport = MessageTransport::with_codec(stream, prepared.codec);
    let hs_res = tokio::time::timeout(
        crate::connect::AUTH_TIMEOUT,
        v3_client_handshake_with_hash(
            &mut transport,
            &prepared.node_key,
            &prepared.token.master_key,
            HandshakePurpose::Enroll,
        ),
    )
    .await;
    let (session_key, handshake_hash) = match hs_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            eprintln!("Enrollment handshake failed: {e}");
            return Err(ExitCode::from(AUTH_EXIT_CODE));
        }
        Err(_) => {
            eprintln!(
                "Enrollment handshake timed out after {}s",
                crate::connect::AUTH_TIMEOUT.as_secs()
            );
            return Err(ExitCode::FAILURE);
        }
    };
    transport.enable_encryption(&session_key, EndpointRole::Client);

    let proof = compute_enroll_proof(prepared.token.invite_secret.as_bytes(), &handshake_hash);
    let machine_name = config
        .and_then(|c| c.worker.as_ref())
        .and_then(|w| w.name.as_deref())
        .map(sanitize_machine_name)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_machine_name);

    if let Err(e) = transport
        .send_msg(&ClientMessage::Enroll {
            invite_id: prepared.token.invite_id.clone(),
            proof,
            name: machine_name,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        })
        .await
    {
        eprintln!("Failed to send enrollment request: {e}");
        return Err(ExitCode::FAILURE);
    }

    let first_reply = match tokio::time::timeout(
        crate::connect::AUTH_TIMEOUT,
        transport.recv_msg::<ClientResponse>(),
    )
    .await
    {
        Ok(Ok(Some(reply))) => reply,
        Ok(Ok(None)) => {
            eprintln!("Master closed connection during enrollment");
            return Err(ExitCode::from(AUTH_EXIT_CODE));
        }
        Ok(Err(e)) => {
            eprintln!("Failed to read enrollment reply: {e}");
            return Err(ExitCode::FAILURE);
        }
        Err(_) => {
            eprintln!("Timed out waiting for enrollment reply from Master");
            return Err(ExitCode::FAILURE);
        }
    };

    Ok((transport, handshake_hash, first_reply))
}

fn handle_approval_enroll_message(
    msg_res: std::result::Result<
        Option<rusty_grid_core::protocol::ClientResponse>,
        rusty_grid_core::protocol::ProtocolError,
    >,
    leading_newline: bool,
) -> Result<Option<(String, Vec<rusty_grid_core::noise_auth::MemberRole>)>, ExitCode> {
    use rusty_grid_core::protocol::ClientResponse;

    match msg_res {
        Ok(Some(ClientResponse::EnrollKeepalive)) => Ok(None),
        Ok(Some(ClientResponse::Enrolled { member_id, roles })) => {
            let notice = crate::members_cmd::enroll_confirm_deadline_notice(
                chrono::Local::now(),
                rusty_grid_master::server::ENROLL_CONFIRM_TIMEOUT_SECS,
                true,
            );
            if leading_newline {
                println!("\n{notice}");
            } else {
                println!("{notice}");
            }
            Ok(Some((member_id, roles)))
        }
        Ok(Some(ClientResponse::EnrollRejected { message }))
        | Ok(Some(ClientResponse::Error { message })) => {
            print_enrollment_rejected(&message);
            Err(ExitCode::from(AUTH_EXIT_CODE))
        }
        Ok(Some(other)) => {
            eprintln!("Unexpected enrollment message from Master: {other:?}");
            Err(ExitCode::FAILURE)
        }
        Ok(None) => {
            eprintln!("Connection closed by Master before enrollment was approved");
            Err(ExitCode::FAILURE)
        }
        Err(e) => {
            eprintln!("Connection error while awaiting approval: {e}");
            Err(ExitCode::FAILURE)
        }
    }
}

async fn send_reject_enrollment_and_drop(
    mut transport: rusty_grid_core::protocol::MessageTransport<
        rusty_grid_core::transport::GridStream,
    >,
    err_msg: String,
) -> ExitCode {
    use rusty_grid_core::protocol::{ClientMessage, ClientResponse};

    let _ = transport
        .send_msg(&ClientMessage::RejectEnrollment {
            pending_id: String::new(),
        })
        .await;
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        transport.recv_msg::<ClientResponse>(),
    )
    .await;
    drop(transport);
    eprintln!("{err_msg}");
    ExitCode::FAILURE
}

async fn send_enrollment_commit_hello(
    transport: &mut rusty_grid_core::protocol::MessageTransport<
        rusty_grid_core::transport::GridStream,
    >,
) -> Result<(), ExitCode> {
    use rusty_grid_core::protocol::{ClientMessage, ClientResponse};

    // Send post-approval confirmation (`ClientMessage::Hello`) so the master commits the
    // approved enrollment instead of rolling it back on disconnect.
    if let Err(e) = transport.send_msg(&ClientMessage::Hello).await {
        eprintln!("Failed to send enrollment confirmation to Master: {e}");
        return Err(ExitCode::FAILURE);
    }
    match tokio::time::timeout(
        crate::connect::AUTH_TIMEOUT,
        transport.recv_msg::<ClientResponse>(),
    )
    .await
    {
        Ok(Ok(Some(ClientResponse::Hello { .. }))) => Ok(()),
        Ok(Ok(Some(ClientResponse::EnrollRejected { message })))
        | Ok(Ok(Some(ClientResponse::Error { message }))) => {
            print_enrollment_rejected(&message);
            Err(ExitCode::from(AUTH_EXIT_CODE))
        }
        Ok(Ok(other)) => {
            eprintln!("Unexpected enrollment confirmation reply from Master: {other:?}");
            Err(ExitCode::FAILURE)
        }
        Ok(Err(e)) => {
            eprintln!("Failed to read enrollment confirmation reply: {e}");
            Err(ExitCode::FAILURE)
        }
        Err(_) => {
            eprintln!("Timed out waiting for enrollment confirmation reply from Master");
            Err(ExitCode::FAILURE)
        }
    }
}

async fn complete_approval_enrollment(
    mut transport: rusty_grid_core::protocol::MessageTransport<
        rusty_grid_core::transport::GridStream,
    >,
    first_reply: rusty_grid_core::protocol::ClientResponse,
    handshake_hash: &[u8; 32],
    confirm_term: ConfirmationTerminal,
    fp: &str,
    mut pair_pending_tx: Option<tokio::sync::oneshot::Sender<crate::pair::PairPendingNotice>>,
) -> Result<(String, Vec<rusty_grid_core::noise_auth::MemberRole>), ExitCode> {
    use rusty_grid_core::noise_auth::{derive_pairing_code, MemberRole};
    use rusty_grid_core::protocol::ClientResponse;
    use std::io::Write;

    let pairing_code = derive_pairing_code(handshake_hash);
    let mut approved: Option<(String, Vec<MemberRole>)> = match first_reply {
        ClientResponse::EnrollRejected { message } | ClientResponse::Error { message } => {
            print_enrollment_rejected(&message);
            return Err(ExitCode::from(AUTH_EXIT_CODE));
        }
        ClientResponse::EnrollPending { pending_id } => {
            if let Some(tx) = pair_pending_tx.take() {
                let _ = tx.send(crate::pair::PairPendingNotice {
                    pending_id: pending_id.clone(),
                    pairing_code: pairing_code.as_str().to_string(),
                    master_fingerprint: fp.to_string(),
                });
            }
            println!(
                "Pairing code: {}  (Master key fingerprint: {fp})",
                pairing_code.as_str()
            );
            println!(
                "Pending enrollment ID: {pending_id} (waiting for admin approval: `oxideswarm members approve {pending_id} --code {} --fingerprint {fp}`)",
                pairing_code.as_str()
            );
            None
        }
        ClientResponse::Enrolled { member_id, roles } => {
            println!(
                "Pairing code: {}  (Master key fingerprint: {fp})",
                pairing_code.as_str()
            );
            println!(
                "{}",
                crate::members_cmd::enroll_confirm_deadline_notice(
                    chrono::Local::now(),
                    rusty_grid_master::server::ENROLL_CONFIRM_TIMEOUT_SECS,
                    true
                )
            );
            Some((member_id, roles))
        }
        other => {
            eprintln!("Unexpected enrollment reply from Master: {other:?}");
            return Err(ExitCode::FAILURE);
        }
    };

    flush_confirmation_terminal(&confirm_term);
    println!(
        "WARNING: Joining a cluster gives that cluster's master and clients code execution on this machine (use `oxideswarm worker --isolation fs` where supported)."
    );
    print!(
        "Confirm that the cluster admin's master shows this pairing code and fingerprint [y/N]: "
    );
    let _ = std::io::stdout().flush();

    let mut confirm_rx = spawn_confirmation_prompt(confirm_term);
    let mut confirmed: Option<bool> = None;

    while approved.is_none() || confirmed.is_none() {
        if approved.is_none() && confirmed.is_none() {
            tokio::select! {
                conf_res = &mut confirm_rx => {
                    match conf_res {
                        Ok(Ok(true)) => {
                            confirmed = Some(true);
                        }
                        Ok(Ok(false)) | Err(_) => {
                            drop(transport);
                            eprintln!("Confirmation declined; nothing was written.");
                            return Err(ExitCode::FAILURE);
                        }
                        Ok(Err(e)) => {
                            drop(transport);
                            eprintln!("{e}; nothing was written.");
                            return Err(ExitCode::FAILURE);
                        }
                    }
                }
                msg_res = transport.recv_msg::<ClientResponse>() => {
                    if let Some(pair) = handle_approval_enroll_message(msg_res, true)? {
                        approved = Some(pair);
                    }
                }
            }
        } else if confirmed.is_none() {
            match (&mut confirm_rx).await {
                Ok(Ok(true)) => {
                    confirmed = Some(true);
                }
                Ok(Ok(false)) | Err(_) => {
                    return Err(send_reject_enrollment_and_drop(
                        transport,
                        "Confirmation declined; nothing was written.".to_string(),
                    )
                    .await);
                }
                Ok(Err(e)) => {
                    return Err(send_reject_enrollment_and_drop(
                        transport,
                        format!("{e}; nothing was written."),
                    )
                    .await);
                }
            }
        } else if let Some(pair) =
            handle_approval_enroll_message(transport.recv_msg::<ClientResponse>().await, false)?
        {
            approved = Some(pair);
        }
    }

    send_enrollment_commit_hello(&mut transport).await?;
    drop(transport);
    Ok(approved.expect("approved is Some after loop"))
}

async fn finalize_enrolled_join(
    args: &JoinArgs,
    prepared: PreparedJoinInvite,
    member_id: String,
    roles: Vec<rusty_grid_core::noise_auth::MemberRole>,
) -> ExitCode {
    use rusty_grid_core::noise_auth::MemberRole;

    if prepared.node_key_is_new {
        if let Err(e) = prepared.node_key.save_file(&prepared.node_key_path, false) {
            eprintln!(
                "Failed to save node key to {}: {e}",
                prepared.node_key_path.display()
            );
            return ExitCode::FAILURE;
        }
        println!("Node key saved to {}", prepared.node_key_path.display());
    } else {
        println!(
            "Using existing node key at {}",
            prepared.node_key_path.display()
        );
    }

    if prepared.plan.changes.is_empty() {
        println!(
            "{} already names this master and key",
            prepared.config_path.display()
        );
    } else {
        match apply_plan(
            &prepared.config_path,
            prepared.existing.as_deref(),
            &prepared.plan,
        ) {
            Ok(backup) => {
                eprintln!(
                    "Changed in {}: {}",
                    prepared.config_path.display(),
                    prepared.plan.changes.join(", ")
                );
                if let Some(backup) = backup {
                    eprintln!("Previous file kept as {} (owner-only)", backup.display());
                }
            }
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    }

    println!(
        "Enrolled as member {} (roles: {})",
        member_id,
        crate::members_cmd::format_roles(&roles)
    );
    if let Some(ref m) = prepared.master {
        println!("Master: {m}");
    }
    if prepared.token.ticket.is_some() {
        println!("The master's P2P ticket was saved as the worker's `p2p_ticket`.");
    }
    println!("Start a worker here with: oxideswarm worker");

    if args.no_doctor {
        return ExitCode::SUCCESS;
    }
    let Some(check_target) = prepared
        .master
        .as_deref()
        .or(prepared.token.ticket.as_deref())
    else {
        return ExitCode::SUCCESS;
    };

    println!("Checking the cluster ...");
    let has_client_role = roles.contains(&MemberRole::Client) || roles.contains(&MemberRole::Admin);
    if has_client_role {
        let options = DoctorOptions {
            expect_workers: args.expect_workers,
            probe_timeout: Duration::from_secs(60),
            ..DoctorOptions::default()
        };
        let report = crate::connect::with_client_v3_auth(
            Some((prepared.node_key, prepared.token.master_key)),
            run_doctor(check_target, None, &options),
        )
        .await;
        print!("{}", report.render());
        if report.auth_failed {
            ExitCode::from(AUTH_EXIT_CODE)
        } else if report.failed() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    } else {
        run_worker_member_readonly_check(
            check_target,
            prepared.node_key,
            prepared.token.master_key,
            args.expect_workers,
        )
        .await
    }
}

pub(crate) async fn run_join_invite_with_pair(
    args: JoinArgs,
    _secret_opts: &SecretOpts,
    config: Option<&ConfigFile>,
    text: String,
    confirm_via_stdin: bool,
    pair_pending_tx: Option<tokio::sync::oneshot::Sender<crate::pair::PairPendingNotice>>,
) -> ExitCode {
    use rusty_grid_core::protocol::ClientResponse;

    let prepared = match prepare_join_invite_context(&args, text) {
        Ok(ctx) => ctx,
        Err(code) => return code,
    };

    // Open the controlling terminal for `[y/N]` confirmation BEFORE connecting to the master so a
    // headless invocation without `/dev/tty` or `CONIN$` fails without touching the master.
    let mut confirm_term = match open_confirmation_terminal(confirm_via_stdin) {
        Ok(t) => Some(t),
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let fp = prepared.token.master_key.fingerprint();

    // `--no-approval` invite: prompt `[y/N]` on the pinned master key fingerprint BEFORE opening
    // any connection to the master. The fingerprint comes from the `master_key` in the invite and
    // the Noise IK handshake proves that exact static key, so prompting first needs nothing from
    // the session, keeps the 5 s handshake watchdog intact without pre-auth waiter slots, and
    // omits the pairing code nobody compares.
    if !prepared.token.require_approval {
        let term = confirm_term
            .take()
            .expect("confirm_term available for --no-approval invite");
        if let Err(code) = confirm_no_approval_fingerprint(term, &fp).await {
            return code;
        }
    }

    let (transport, handshake_hash, first_reply) =
        match connect_and_submit_enroll(&prepared, config).await {
            Ok(res) => res,
            Err(code) => return code,
        };

    let (member_id, roles) = if !prepared.token.require_approval {
        let res = match first_reply {
            ClientResponse::EnrollRejected { message } | ClientResponse::Error { message } => {
                print_enrollment_rejected(&message);
                return ExitCode::from(AUTH_EXIT_CODE);
            }
            ClientResponse::Enrolled { member_id, roles } => (member_id, roles),
            other => {
                eprintln!("Unexpected enrollment reply from Master: {other:?}");
                return ExitCode::FAILURE;
            }
        };
        drop(transport);
        res
    } else {
        let term = confirm_term
            .take()
            .expect("confirm_term available for approval invite");
        match complete_approval_enrollment(
            transport,
            first_reply,
            &handshake_hash,
            term,
            &fp,
            pair_pending_tx,
        )
        .await
        {
            Ok(res) => res,
            Err(code) => return code,
        }
    };

    finalize_enrolled_join(&args, prepared, member_id, roles).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> ClusterSecret {
        ClusterSecret::from_hex(&"ab".repeat(32)).unwrap()
    }

    fn token() -> JoinToken {
        JoinToken {
            master: Some("192.168.1.5:8088".into()),
            ticket: Some("ticketvalue".into()),
            secret: secret(),
        }
    }

    #[test]
    fn test_round_trip_keeps_every_field() {
        let text = token().encode();
        assert!(text.starts_with(TOKEN_PREFIX));
        assert!(
            !text.contains(&secret().to_hex()),
            "the hex is not visible in the token"
        );
        let back = JoinToken::decode(&format!("  {text}\n")).unwrap();
        assert_eq!(back.master.as_deref(), Some("192.168.1.5:8088"));
        assert_eq!(back.ticket.as_deref(), Some("ticketvalue"));
        assert_eq!(back.secret.to_hex(), secret().to_hex());
    }

    #[test]
    fn test_every_single_character_change_is_refused() {
        let text = token().encode();
        let start = TOKEN_PREFIX.len();
        for i in 0..text.len() {
            let mut bytes = text.clone().into_bytes();
            bytes[i] = if bytes[i] == b'A' { b'B' } else { b'A' };
            let changed = String::from_utf8(bytes).unwrap();
            let result = JoinToken::decode(&changed);
            if i < start {
                assert_eq!(result.err(), Some(TokenError::NotAToken), "position {i}");
            } else {
                assert!(result.is_err(), "a change at position {i} was accepted");
            }
        }
        assert!(
            JoinToken::decode(&text[..text.len() - 1]).is_err(),
            "truncated"
        );
        assert!(JoinToken::decode(&format!("{text}0")).is_err(), "extended");
    }

    #[test]
    fn test_a_token_without_a_target_or_with_a_bad_field_is_invalid() {
        let mut t = token();
        t.master = None;
        t.ticket = None;
        assert!(matches!(
            JoinToken::decode(&t.encode()),
            Err(TokenError::Invalid(_))
        ));
        let mut t = token();
        t.master = Some("has space:8088".into());
        assert!(matches!(
            JoinToken::decode(&t.encode()),
            Err(TokenError::Invalid(_))
        ));
        let mut t = token();
        t.master = None;
        assert!(
            JoinToken::decode(&t.encode()).is_ok(),
            "a ticket alone is a target"
        );
    }

    #[test]
    fn test_errors_and_debug_never_show_the_token_or_secret() {
        let text = token().encode();
        let shown = format!("{:?}", token());
        assert!(!shown.contains(&secret().to_hex()) && !shown.contains("ticketvalue"));
        let mut changed = text.clone().into_bytes();
        let last = changed.len() - 1;
        changed[last] = if changed[last] == b'0' { b'1' } else { b'0' };
        let err = JoinToken::decode(&String::from_utf8(changed).unwrap())
            .unwrap_err()
            .to_string();
        assert!(!err.contains(&text[TOKEN_PREFIX.len()..]) && !err.contains(&secret().to_hex()));
    }

    #[test]
    fn test_read_token_trims_and_bounds_its_input() {
        assert_eq!(read_token("  abc\n".as_bytes()).unwrap(), "abc");
        assert!(read_token("  \n".as_bytes()).is_err());
        let long = "x".repeat(MAX_TOKEN_BYTES as usize + 1);
        assert!(read_token(long.as_bytes()).is_err());
        let multiline_err = read_token("oxs1invite_example\ny\n".as_bytes())
            .unwrap_err()
            .to_string();
        assert!(
            multiline_err.contains("multiple lines"),
            "expected multi-line input error, got: {multiline_err}"
        );
    }

    #[test]
    fn test_store_secret_creates_keeps_and_refuses_to_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("cluster.secret");
        assert_eq!(
            store_secret(&path, &secret(), false).unwrap(),
            SecretStored::Created
        );
        assert_eq!(
            store_secret(&path, &secret(), false).unwrap(),
            SecretStored::AlreadyPresent
        );
        let other = ClusterSecret::from_hex(&"cd".repeat(32)).unwrap();
        let err = store_secret(&path, &other, false).unwrap_err().to_string();
        assert!(err.contains("--replace-secret"));
        assert_eq!(
            ClusterSecret::load_file(&path).unwrap().to_hex(),
            secret().to_hex()
        );
        assert_eq!(
            store_secret(&path, &other, true).unwrap(),
            SecretStored::Replaced
        );
        assert_eq!(
            ClusterSecret::load_file(&path).unwrap().to_hex(),
            other.to_hex()
        );
    }

    fn plan(existing: Option<&str>, master: Option<&str>, ticket: Option<&str>) -> ConfigPlan {
        plan_target(existing, master, ticket, Path::new("rusty-grid.toml")).unwrap()
    }

    #[test]
    fn test_plan_keeps_comments_and_order_and_touches_only_its_keys() {
        let old = "# my cluster\n[worker]\nname = \"box\"  # keep me\n\n[master]\nlisten = \"0.0.0.0:8088\"\n";
        let p = plan(Some(old), Some("10.0.0.2:8088"), None);
        assert!(p.conflicts.is_empty());
        assert_eq!(
            p.changes,
            ["[worker].master", "[submit].master", "[status].master"]
        );
        assert!(p.text.contains("# my cluster"));
        assert!(p.text.contains("name = \"box\"  # keep me"));
        assert!(p.text.contains("listen = \"0.0.0.0:8088\""));
        let cfg: crate::config::ConfigFile = toml::from_str(&p.text).unwrap();
        assert_eq!(cfg.worker.unwrap().master.as_deref(), Some("10.0.0.2:8088"));
        assert_eq!(cfg.submit.unwrap().master.as_deref(), Some("10.0.0.2:8088"));
        assert_eq!(cfg.status.unwrap().master.as_deref(), Some("10.0.0.2:8088"));
        // Planning again on the result changes nothing and leaves the text as it is.
        let again = plan(Some(&p.text), Some("10.0.0.2:8088"), None);
        assert!(again.changes.is_empty() && again.conflicts.is_empty());
        assert_eq!(again.text, p.text);
    }

    #[test]
    fn test_plan_reports_a_different_master_or_ticket_as_a_conflict() {
        let old = "[worker]\nmaster = \"10.0.0.9:8088\"\np2p_ticket = \"old\"\n";
        let p = plan(Some(old), Some("10.0.0.2:8088"), None);
        assert!(p.conflicts.contains(&"[worker].master".to_string()));
        assert!(p.conflicts.contains(&"[worker].p2p_ticket".to_string()));
        assert!(!p.text.contains("p2p_ticket"), "removed in the plan");
        assert!(p
            .changes
            .contains(&"[worker].p2p_ticket (removed)".to_string()));
        // A bare host in the file equals the normalised address of the token.
        let same = plan(
            Some("[worker]\nmaster = \"10.0.0.2\"\n"),
            Some("10.0.0.2:8088"),
            None,
        );
        assert!(same.conflicts.iter().all(|c| !c.starts_with("[worker]")));
        // A different ticket is a conflict, the same ticket is not.
        let t = plan(Some("[worker]\np2p_ticket = \"a\"\n"), None, Some("b"));
        assert_eq!(t.conflicts, ["[worker].p2p_ticket"]);
        let t = plan(Some("[worker]\np2p_ticket = \"a\"\n"), None, Some("a"));
        assert!(t.changes.is_empty());
    }

    #[test]
    fn test_plan_refuses_a_file_that_is_not_toml_or_has_a_non_table_section() {
        assert!(plan_target(
            Some("this is = = not toml"),
            Some("h:1"),
            None,
            Path::new("c")
        )
        .is_err());
        assert!(plan_target(Some("worker = 3\n"), Some("h:1"), None, Path::new("c")).is_err());
    }

    #[test]
    fn test_apply_plan_backs_up_privately_and_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rusty-grid.toml");
        let old = "# keep\n[worker]\nname = \"x\"\n";
        std::fs::write(&path, old).unwrap();
        let p = plan(Some(old), Some("10.0.0.2:8088"), None);
        let backup = apply_plan(&path, Some(old), &p).unwrap().expect("a backup");
        assert!(backup
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("rusty-grid.toml.bak-"));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), old);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), p.text);
        // A second backup never overwrites the first.
        let again = apply_plan(&path, Some(old), &p).unwrap().unwrap();
        assert_ne!(again, backup);
        // A new file has nothing to back up.
        let fresh = dir.path().join("sub").join("rusty-grid.toml");
        assert!(apply_plan(&fresh, None, &plan(None, Some("h:8088"), None))
            .unwrap()
            .is_none());
        assert!(fresh.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn test_a_symbolic_link_config_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("rusty-grid.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_config_for_plan(&link)
            .unwrap_err()
            .to_string()
            .contains("symbolic link"));
        assert_eq!(
            read_config_for_plan(&dir.path().join("none.toml")).unwrap(),
            None
        );
        assert_eq!(read_config_for_plan(&real).unwrap().as_deref(), Some(""));
    }

    #[cfg(unix)]
    #[test]
    fn test_echo_off_clears_echo_and_restores_it_on_a_terminal() {
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills both descriptors on success; they are closed below.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty");
        let echo = |fd| {
            // SAFETY: `termios` is plain data, for which all-zero bytes are a valid value.
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: `t` is a live, writable `termios` that `tcgetattr` only writes to.
            assert_eq!(unsafe { libc::tcgetattr(fd, &mut t) }, 0);
            t.c_lflag & libc::ECHO != 0
        };
        assert!(echo(slave), "a new terminal echoes");
        {
            let _guard = EchoOff::on_fd(slave).unwrap();
            assert!(!echo(slave), "echo is off while the guard lives");
        }
        assert!(echo(slave), "echo is back after the guard");
        // A descriptor that is not a terminal is an error, not a silent echo.
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("f")).unwrap();
        use std::os::fd::AsRawFd;
        assert!(EchoOff::on_fd(file.as_raw_fd()).is_err());
        // SAFETY: `master` and `slave` are the descriptors `openpty` opened above; no Rust object
        // owns them, the guard that borrowed `slave` is gone, and each is closed once here.
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    #[test]
    fn test_a_secret_configured_elsewhere_that_differs_is_a_conflict() {
        let token_secret = secret();
        let other_hex = "cd".repeat(32);
        let none_env = |_: &str| None::<String>;
        let opts = SecretOpts::default();
        assert_eq!(
            conflicting_secret_source(&opts, None, &none_env, &token_secret),
            None
        );

        // The environment.
        let env = |name: &str| (name == ENV_SECRET).then(|| other_hex.clone());
        let msg = conflicting_secret_source(&opts, None, &env, &token_secret).unwrap();
        assert!(msg.contains("OXIDESWARM_SECRET") && !msg.contains(&other_hex));
        // The same secret in the environment is fine.
        let same = |name: &str| (name == ENV_SECRET).then(|| token_secret.to_hex());
        assert_eq!(
            conflicting_secret_source(&opts, None, &same, &token_secret),
            None
        );

        // A key of the config file.
        let cfg: ConfigFile =
            toml::from_str(&format!("[worker]\nsecret = \"{other_hex}\"\n")).unwrap();
        let msg = conflicting_secret_source(&opts, Some(&cfg), &none_env, &token_secret).unwrap();
        assert!(msg.contains("config file") && !msg.contains(&other_hex));
        let cfg: ConfigFile =
            toml::from_str(&format!("secret = \"{}\"\n", token_secret.to_hex())).unwrap();
        assert_eq!(
            conflicting_secret_source(&opts, Some(&cfg), &none_env, &token_secret),
            None
        );

        // A secret file, and an unreadable one.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("other.secret");
        std::fs::write(&file, format!("{other_hex}\n")).unwrap();
        let by_flag = SecretOpts {
            value: None,
            file: Some(file),
        };
        let msg = conflicting_secret_source(&by_flag, None, &none_env, &token_secret).unwrap();
        assert!(msg.contains("--secret-file") && !msg.contains(&other_hex));
        let missing = SecretOpts {
            value: None,
            file: Some(dir.path().join("missing")),
        };
        assert!(conflicting_secret_source(&missing, None, &none_env, &token_secret).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn test_an_existing_secret_file_with_loose_permissions_is_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cluster.secret");
        std::fs::write(&path, format!("{}\n", secret().to_hex())).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store_secret(&path, &secret(), false).unwrap(),
            SecretStored::AlreadyPresentTightened
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            store_secret(&path, &secret(), false).unwrap(),
            SecretStored::AlreadyPresent
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_the_temporary_config_is_private_from_the_start_and_the_old_mode_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rusty-grid.toml");
        std::fs::write(&path, "[worker]\nname = \"x\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let old = std::fs::read_to_string(&path).unwrap();
        let p = plan(Some(&old), Some("h:8088"), None);
        apply_plan(&path, Some(&old), &p).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        // A new file is private.
        let fresh = dir.path().join("new.toml");
        apply_plan(&fresh, None, &plan(None, Some("h:8088"), None)).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn join_args_code_pair_host_and_positional_secret_rules() {
        let ok = JoinArgs::try_parse_from([
            "join",
            "--code",
            "7-rocket-violin",
            "--pair-host",
            "192.168.1.5:51234",
        ])
        .unwrap();
        assert_eq!(ok.code.as_deref(), Some("7-rocket-violin"));
        assert_eq!(ok.pair_host.as_deref(), Some("192.168.1.5:51234"));
        assert!(ok.refused_argument.is_empty());

        // `--pair-host` without `--code` is rejected by clap.
        assert!(JoinArgs::try_parse_from(["join", "--pair-host", "192.168.1.5:51234"]).is_err());

        // A positional secret alongside `--code` is captured in `refused_argument` rather than
        // being echoed back by clap.
        let with_secret =
            JoinArgs::try_parse_from(["join", "--code", "7-rocket-violin", "oxs1-secret-value"])
                .unwrap();
        assert_eq!(with_secret.refused_argument, vec!["oxs1-secret-value"]);

        // `--invite-file` parses cleanly and conflicts with `--code` and `--pair-host`.
        let with_file = JoinArgs::try_parse_from(["join", "--invite-file", "invite.oxs"]).unwrap();
        assert_eq!(
            with_file.invite_file.as_deref(),
            Some(Path::new("invite.oxs"))
        );
        assert!(JoinArgs::try_parse_from([
            "join",
            "--invite-file",
            "invite.oxs",
            "--code",
            "7-rocket-violin"
        ])
        .is_err());
        assert!(JoinArgs::try_parse_from([
            "join",
            "--invite-file",
            "invite.oxs",
            "--pair-host",
            "127.0.0.1:8088"
        ])
        .is_err());

        // `--confirm-on-stdin` parses cleanly and conflicts with `--invite-file` and `--code`.
        let with_confirm = JoinArgs::try_parse_from(["join", "--confirm-on-stdin"]).unwrap();
        assert!(with_confirm.confirm_on_stdin);
        assert!(JoinArgs::try_parse_from([
            "join",
            "--confirm-on-stdin",
            "--invite-file",
            "invite.oxs"
        ])
        .is_err());
        assert!(JoinArgs::try_parse_from([
            "join",
            "--confirm-on-stdin",
            "--code",
            "7-rocket-violin"
        ])
        .is_err());
    }

    #[test]
    fn read_token_line_stops_at_newline_leaving_confirmation_line_unread() {
        let mut cursor = std::io::Cursor::new(b"oxs1-invite:abc.123\ny\n".to_vec());
        let line1 = read_token_line(&mut cursor).expect("line 1 token");
        assert_eq!(line1, "oxs1-invite:abc.123");
        let mut rest = String::new();
        cursor.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "y\n");
    }

    #[test]
    fn plan_target_with_master_key_pinning_ticket_fallback_and_conflicts() {
        let path = Path::new("oxideswarm.toml");
        let mk_a = "aa".repeat(32);
        let mk_b = "bb".repeat(32);

        // 1. Fresh plan with master + master_key pins all three client/worker sections cleanly.
        let p1 = plan_target_with_master_key(None, Some("10.0.0.10:8088"), None, Some(&mk_a), path)
            .unwrap();
        assert!(p1.conflicts.is_empty(), "{:?}", p1.conflicts);
        assert!(p1.changes.contains(&"[worker].master_key".to_string()));
        assert!(p1.changes.contains(&"[submit].master_key".to_string()));
        assert!(p1.changes.contains(&"[status].master_key".to_string()));

        // 2. Re-applying with equivalent uppercase master_key reports zero changes & zero conflicts.
        let p2 = plan_target_with_master_key(
            Some(&p1.text),
            Some("10.0.0.10:8088"),
            None,
            Some(&mk_a.to_ascii_uppercase()),
            path,
        )
        .unwrap();
        assert!(p2.conflicts.is_empty(), "{:?}", p2.conflicts);
        assert!(p2.changes.is_empty(), "{:?}", p2.changes);

        // 3. Different master_key flags conflicts on all three sections (anti-MITM pin guard).
        let p3 = plan_target_with_master_key(
            Some(&p1.text),
            Some("10.0.0.10:8088"),
            None,
            Some(&mk_b),
            path,
        )
        .unwrap();
        assert_eq!(
            p3.conflicts,
            vec![
                "[worker].master_key",
                "[submit].master_key",
                "[status].master_key"
            ]
        );

        // 4. Ticket-only invite sets [submit].master, [status].master, [worker].p2p_ticket, and master_key.
        let p4 =
            plan_target_with_master_key(None, None, Some("node1ticketonly"), Some(&mk_a), path)
                .unwrap();
        assert!(p4.conflicts.is_empty(), "{:?}", p4.conflicts);
        assert!(p4.text.contains("master = \"node1ticketonly\""));
        assert!(p4.text.contains("p2p_ticket = \"node1ticketonly\""));

        // 5. Replacing a ticket-only config with a different ticket reports conflicts on submit/status/worker.
        let p5 = plan_target_with_master_key(
            Some(&p4.text),
            None,
            Some("node1other"),
            Some(&mk_a),
            path,
        )
        .unwrap();
        assert!(p5.conflicts.contains(&"[submit].master".to_string()));
        assert!(p5.conflicts.contains(&"[status].master".to_string()));
        assert!(p5.conflicts.contains(&"[worker].p2p_ticket".to_string()));

        // 6. Switching from ticket-only back to a concrete address removes [worker].p2p_ticket as a conflict.
        let p6 = plan_target_with_master_key(
            Some(&p4.text),
            Some("10.0.0.10:8088"),
            None,
            Some(&mk_a),
            path,
        )
        .unwrap();
        assert!(p6.conflicts.contains(&"[worker].p2p_ticket".to_string()));
        assert!(p6
            .changes
            .contains(&"[worker].p2p_ticket (removed)".to_string()));
        assert!(!p6.text.contains("p2p_ticket"));
    }

    #[test]
    fn read_token_line_bounds_invalid_utf8_crlf_and_clean_token_multiline() {
        // Oversized line exceeds MAX_TOKEN_BYTES and fails closed.
        let oversized = vec![b'a'; usize::try_from(MAX_TOKEN_BYTES).unwrap() + 1];
        let err = read_token_line(std::io::Cursor::new(oversized)).unwrap_err();
        assert!(
            matches!(&err, GridError::Config(msg) if msg.contains("too long")),
            "expected too-long error, got {err:?}"
        );

        // Invalid UTF-8 bytes fail cleanly without echoing raw bytes.
        let err = read_token_line(std::io::Cursor::new(vec![0xFF, 0xFE, b'\n'])).unwrap_err();
        assert!(
            matches!(&err, GridError::Config(msg) if msg.contains("invalid UTF-8")),
            "expected invalid UTF-8 error, got {err:?}"
        );

        // Empty / whitespace-only line rejected.
        let err = read_token_line(std::io::Cursor::new(b"   \r\n".to_vec())).unwrap_err();
        assert!(
            matches!(&err, GridError::Config(msg) if msg.contains("input is empty")),
            "expected empty input error, got {err:?}"
        );

        // CRLF line trimmed cleanly, leaving subsequent confirmation input untouched.
        let mut crlf_cursor = std::io::Cursor::new(b"  oxs1-invite:tok.chk\r\ny\r\n".to_vec());
        assert_eq!(
            read_token_line(&mut crlf_cursor).unwrap(),
            "oxs1-invite:tok.chk"
        );
        let mut tail = String::new();
        crlf_cursor.read_to_string(&mut tail).unwrap();
        assert_eq!(tail, "y\r\n");

        // Multi-line piped read_token refuses ambiguous input so confirmation never mixes with token.
        let err =
            read_token(std::io::Cursor::new(b"oxs1-invite:tok.chk\ny\n".to_vec())).unwrap_err();
        assert!(
            matches!(&err, GridError::Config(msg) if msg.contains("multiple lines")),
            "expected multi-line rejection, got {err:?}"
        );
    }

    #[test]
    fn parse_yes_no_confirmation_and_sanitize_machine_name_security_bounds() {
        for yes in ["y", "Y", "yes", "YES", "  YeS \r\n"] {
            assert!(
                parse_yes_no_confirmation(yes),
                "expected {yes:?} to confirm"
            );
        }
        for no in [
            "", "   ", "n", "no", "NO", "ye", "yess", "true", "1", "yes!",
        ] {
            assert!(
                !parse_yes_no_confirmation(no),
                "expected {no:?} to fail closed"
            );
        }

        assert_eq!(
            sanitize_machine_name("  dell\0-lap\ntop\u{202E} 01  "),
            "dell-laptop 01"
        );
        let long_name = "x".repeat(100);
        assert_eq!(sanitize_machine_name(&long_name).chars().count(), 64);
    }

    struct FaultyReader {
        errors_first: std::collections::VecDeque<std::io::ErrorKind>,
        tail: std::io::Cursor<Vec<u8>>,
    }

    impl FaultyReader {
        fn new(errors: &[std::io::ErrorKind], data: &[u8]) -> Self {
            Self {
                errors_first: errors.iter().copied().collect(),
                tail: std::io::Cursor::new(data.to_vec()),
            }
        }
    }

    impl std::io::Read for FaultyReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(kind) = self.errors_first.pop_front() {
                return Err(std::io::Error::new(kind, "injected"));
            }
            self.tail.read(buf)
        }
    }

    #[test]
    fn clean_token_and_read_token_line_exact_bounds_and_interrupted_handling() {
        let max_len = usize::try_from(MAX_TOKEN_BYTES).unwrap();
        let exact = "t".repeat(max_len);
        assert_eq!(clean_token(&exact).unwrap(), exact);
        assert!(clean_token(&format!("{exact}x")).is_err());

        // Exact MAX_TOKEN_BYTES + newline succeeds; MAX_TOKEN_BYTES + 1 fails with size cap.
        let exact_line = format!("{exact}\nsecond-line\n");
        let mut cursor = std::io::Cursor::new(exact_line.as_bytes());
        assert_eq!(read_token_line(&mut cursor).unwrap(), exact);

        let too_long_line = format!("{exact}x\n");
        let err_long = read_token_line(std::io::Cursor::new(too_long_line.as_bytes())).unwrap_err();
        assert!(
            matches!(&err_long, GridError::Config(m) if m.contains("too long")),
            "expected too-long error, got {err_long:?}"
        );

        // EINTR retries cleanly, while non-Interrupted I/O errors fail immediately.
        let r_eintr = FaultyReader::new(&[std::io::ErrorKind::Interrupted], b"tok-after-eintr\n");
        assert_eq!(read_token_line(r_eintr).unwrap(), "tok-after-eintr");

        let r_denied = FaultyReader::new(&[std::io::ErrorKind::PermissionDenied], b"unused\n");
        let err_io = read_token_line(r_denied).unwrap_err();
        assert!(
            matches!(&err_io, GridError::Config(m) if m.contains("cannot read the join token")),
            "expected I/O config error, got {err_io:?}"
        );
    }

    #[test]
    fn read_invite_passphrase_from_enforces_1024_cap_crlf_eintr_and_empty_rejection() {
        // Basic EOF without newline and CRLF stripping.
        assert_eq!(
            read_invite_passphrase_from(std::io::Cursor::new(b"secret-eof"))
                .unwrap()
                .as_str(),
            "secret-eof"
        );
        assert_eq!(
            read_invite_passphrase_from(std::io::Cursor::new(b"secret-crlf\r\nignored\n"))
                .unwrap()
                .as_str(),
            "secret-crlf"
        );

        // Exact 1023 bytes + newline succeeds; 1024 bytes + newline hits the 1024-byte cap.
        let max_ok = "p".repeat(1023);
        let max_ok_line = format!("{max_ok}\n");
        assert_eq!(
            read_invite_passphrase_from(std::io::Cursor::new(max_ok_line.as_bytes()))
                .unwrap()
                .as_str(),
            max_ok
        );
        let over_line = format!("{}\n", "p".repeat(1024));
        let err_over =
            read_invite_passphrase_from(std::io::Cursor::new(over_line.as_bytes())).unwrap_err();
        assert!(
            matches!(&err_over, GridError::Config(m) if m.contains("exceeds 1024 bytes")),
            "expected 1024-byte cap error, got {err_over:?}"
        );

        // EINTR retries cleanly, while non-Interrupted I/O errors propagate as GridError::Io.
        let r_eintr = FaultyReader::new(&[std::io::ErrorKind::Interrupted], b"pass-eintr\n");
        assert_eq!(
            read_invite_passphrase_from(r_eintr).unwrap().as_str(),
            "pass-eintr"
        );
        let r_denied = FaultyReader::new(&[std::io::ErrorKind::PermissionDenied], b"unused\n");
        assert!(matches!(
            read_invite_passphrase_from(r_denied),
            Err(GridError::Io(_))
        ));

        // Empty / CR-only passphrase is rejected.
        assert!(matches!(
            read_invite_passphrase_from(std::io::Cursor::new(b"\r\n")),
            Err(GridError::Config(m)) if m.contains("cannot be empty")
        ));
    }

    #[test]
    fn ma3_join_token_decode_rejects_structural_and_semantic_errors() {
        // Missing prefix -> NotAToken.
        for not_tok in ["", "   \n\t ", "oxs1-invite:abc.def", "OXS1-JOIN:abc.def"] {
            assert_eq!(
                JoinToken::decode(not_tok).unwrap_err(),
                TokenError::NotAToken
            );
        }

        // Structural corruption -> Corrupt.
        let s = secret();
        let bad_hex_json = serde_json::to_vec(&Payload {
            m: Some("10.0.0.1:8088".into()),
            t: None,
            s: "not-hex-secret".into(),
        })
        .unwrap();
        let bad_hex_b64 = URL_SAFE_NO_PAD.encode(&bad_hex_json);
        let bad_hex_tag = tag_of(&s, &bad_hex_b64);

        let non_json_b64 = URL_SAFE_NO_PAD.encode(b"not json at all");
        let non_json_tag = tag_of(&s, &non_json_b64);

        let missing_s_b64 = URL_SAFE_NO_PAD.encode(br#"{"m":"10.0.0.1:8088"}"#);
        let missing_s_tag = tag_of(&s, &missing_s_b64);

        let valid_encoded = token().encode();
        let (valid_prefix_payload, valid_tag) = valid_encoded.rsplit_once('.').unwrap();
        let upper_tag_tok = format!("{valid_prefix_payload}.{}", valid_tag.to_ascii_uppercase());

        for corrupt in [
            format!("{TOKEN_PREFIX}no_dot_separator"),
            format!("{TOKEN_PREFIX}!!!not_base64!!!.{}", "00".repeat(TAG_BYTES)),
            format!("{TOKEN_PREFIX}{non_json_b64}.{non_json_tag}"),
            format!("{TOKEN_PREFIX}{missing_s_b64}.{missing_s_tag}"),
            format!("{TOKEN_PREFIX}{bad_hex_b64}.{bad_hex_tag}"),
            format!("{valid_prefix_payload}."),
            format!("{valid_prefix_payload}.deadbeef"),
            upper_tag_tok,
        ] {
            assert_eq!(
                JoinToken::decode(&corrupt).unwrap_err(),
                TokenError::Corrupt,
                "corrupt token must fail as Corrupt"
            );
        }

        // Surrounding whitespace on a valid token is accepted.
        let padded = format!("  \t{valid_encoded}\r\n ");
        assert_eq!(JoinToken::decode(&padded).unwrap().master, token().master);

        // Semantic field validation errors (empty/oversized/whitespace master or ticket) -> Invalid.
        let oversized = "a".repeat(MAX_FIELD_LEN + 1);
        for (master, ticket, expected_substr) in [
            (Some(String::new()), None, "master address"),
            (Some(oversized.clone()), None, "master address"),
            (None, Some(String::new()), "P2P ticket"),
            (None, Some("ticket\twith\ttab".into()), "P2P ticket"),
            (None, Some(oversized), "P2P ticket"),
        ] {
            let t = JoinToken {
                master,
                ticket,
                secret: secret(),
            };
            let err = JoinToken::decode(&t.encode()).unwrap_err();
            assert!(
                matches!(err, TokenError::Invalid(why) if why.contains(expected_substr)),
                "expected TokenError::Invalid containing {expected_substr:?}, got {err:?}"
            );
        }
    }
}
