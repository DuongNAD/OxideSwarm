//! Verified remote updates for `oxideswarm-tray` (`TRAY-2`, `design 0112` D2.2, `design 0118` `UPD-1`).
//!
//! Security and lifecycle invariants:
//! - Checking for updates (`oxideswarm update --check --json`) never downloads archives or modifies
//!   any files on disk.
//! - Downloading and applying an update (`oxideswarm update --yes --no-restart --json`) runs ONLY
//!   after explicit user confirmation and delegates all cryptographic verification (ed25519
//!   `SHA256SUMS.sig` + constant-time archive SHA-256 + anti-downgrade + pre-swap `--version` smoke
//!   check) to `UPD-1`.
//! - Exit code `21` (verification failure) always fails closed without replacing or restarting the
//!   worker.
//! - Child process stdout/stderr are capped (`MAX_CHILD_STREAM_BYTES`), stdin is closed, Windows
//!   subprocesses set `CREATE_NO_WINDOW`, and hung children are killed on timeout.

use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Exit code emitted by `oxideswarm update --check` when a newer release is available.
pub const UPDATE_AVAILABLE_EXIT_CODE: u8 = 10;
/// Exit code emitted by `oxideswarm update` on network/transport errors (offline, DNS, 5xx).
pub const UPDATE_NETWORK_ERROR_EXIT_CODE: u8 = 20;
/// Exit code emitted by `oxideswarm update` on cryptographic, checksum, or downgrade verification failures.
pub const UPDATE_VERIFY_ERROR_EXIT_CODE: u8 = 21;

/// Default timeout for `oxideswarm update --check --json`.
pub const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// Default timeout for `oxideswarm update --yes --no-restart --json`.
pub const DEFAULT_APPLY_TIMEOUT: Duration = Duration::from_secs(180);

/// Maximum bytes read from stdout or stderr of an `oxideswarm update` subprocess.
const MAX_CHILD_STREAM_BYTES: usize = 128 * 1024;
/// Maximum byte length of a validated target version string.
const MAX_VERSION_LEN: usize = 64;
/// Win32 `CREATE_NO_WINDOW` flag so background checks and dialogs never flash a console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Configuration for invoking `oxideswarm update` from `oxideswarm-tray`.
#[derive(Debug, Clone)]
pub struct UpdateExecConfig {
    /// Path to the `oxideswarm` executable.
    pub worker_bin: PathBuf,
    /// Optional `OXIDESWARM_HOME` passed to the child process so tests never touch `~/.oxideswarm`.
    pub oxideswarm_home: Option<PathBuf>,
    /// Timeout for `--check --json`.
    pub check_timeout: Duration,
    /// Timeout for `--yes --no-restart --json`.
    pub apply_timeout: Duration,
    /// Optional arguments prepended before `update ...` (used by fake-binary integration tests).
    #[doc(hidden)]
    pub extra_args_prefix: Vec<String>,
    /// Optional environment variables passed to the child process (used by integration tests).
    #[doc(hidden)]
    pub extra_env: Vec<(String, String)>,
}

impl UpdateExecConfig {
    /// Builds a production configuration targeting `worker_bin` and optional `oxideswarm_home`.
    pub fn for_cli(worker_bin: PathBuf, oxideswarm_home: Option<PathBuf>) -> Self {
        Self {
            worker_bin,
            oxideswarm_home,
            check_timeout: DEFAULT_CHECK_TIMEOUT,
            apply_timeout: DEFAULT_APPLY_TIMEOUT,
            extra_args_prefix: Vec::new(),
            extra_env: Vec::new(),
        }
    }
}

/// Structured result of `oxideswarm update --check --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateCheckOutcome {
    UpToDate {
        current_version: String,
        target_version: Option<String>,
        message: String,
    },
    Available {
        current_version: String,
        target_version: String,
        asset_name: Option<String>,
        message: String,
    },
    NetworkError {
        message: String,
    },
    VerifyFailed {
        message: String,
    },
    Failed {
        exit_code: Option<i32>,
        message: String,
    },
}

impl UpdateCheckOutcome {
    /// Maps this outcome to the design 0118 CLI exit code (`0`, `10`, `20`, `21`, or `1`).
    pub fn exit_code(&self) -> u8 {
        match self {
            UpdateCheckOutcome::UpToDate { .. } => 0,
            UpdateCheckOutcome::Available { .. } => UPDATE_AVAILABLE_EXIT_CODE,
            UpdateCheckOutcome::NetworkError { .. } => UPDATE_NETWORK_ERROR_EXIT_CODE,
            UpdateCheckOutcome::VerifyFailed { .. } => UPDATE_VERIFY_ERROR_EXIT_CODE,
            UpdateCheckOutcome::Failed { .. } => 1,
        }
    }

    /// Returns a concise human-readable summary suitable for logs, CLI output, or tray notices.
    pub fn summary(&self) -> String {
        match self {
            UpdateCheckOutcome::UpToDate { message, .. }
            | UpdateCheckOutcome::Available { message, .. }
            | UpdateCheckOutcome::NetworkError { message }
            | UpdateCheckOutcome::VerifyFailed { message }
            | UpdateCheckOutcome::Failed { message, .. } => message.clone(),
        }
    }
}

/// Structured result of `oxideswarm update --yes --no-restart --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateApplyOutcome {
    Applied {
        current_version: String,
        target_version: String,
        previous_path: Option<PathBuf>,
        message: String,
    },
    UpToDate {
        current_version: String,
        message: String,
    },
    NetworkError {
        message: String,
    },
    VerifyFailed {
        message: String,
    },
    Failed {
        exit_code: Option<i32>,
        message: String,
    },
}

impl UpdateApplyOutcome {
    /// Maps this outcome to the design 0118 CLI exit code (`0`, `20`, `21`, or `1`).
    pub fn exit_code(&self) -> u8 {
        match self {
            UpdateApplyOutcome::Applied { .. } | UpdateApplyOutcome::UpToDate { .. } => 0,
            UpdateApplyOutcome::NetworkError { .. } => UPDATE_NETWORK_ERROR_EXIT_CODE,
            UpdateApplyOutcome::VerifyFailed { .. } => UPDATE_VERIFY_ERROR_EXIT_CODE,
            UpdateApplyOutcome::Failed { .. } => 1,
        }
    }

    /// Returns `true` only when a verified binary swap succeeded and the supervised worker should
    /// restart onto the new binary.
    pub fn should_restart_worker(&self) -> bool {
        matches!(self, UpdateApplyOutcome::Applied { .. })
    }

    /// Returns a concise human-readable summary suitable for logs, CLI output, or tray notices.
    pub fn summary(&self) -> String {
        match self {
            UpdateApplyOutcome::Applied { message, .. }
            | UpdateApplyOutcome::UpToDate { message, .. }
            | UpdateApplyOutcome::NetworkError { message }
            | UpdateApplyOutcome::VerifyFailed { message }
            | UpdateApplyOutcome::Failed { message, .. } => message.clone(),
        }
    }
}

/// Validates a semantic version argument before passing it to `oxideswarm update --version`.
///
/// Rejects empty strings, leading `-` (flag injection), whitespace, control characters, oversized
/// values, and non-`X.Y.Z` prefixes.
pub fn validate_target_version(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target version must not be empty".to_string());
    }
    if trimmed.len() > MAX_VERSION_LEN {
        return Err(format!(
            "target version exceeds {MAX_VERSION_LEN}-byte limit"
        ));
    }
    if trimmed.starts_with('-') {
        return Err("target version must not start with '-'".to_string());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err("target version contains invalid characters".to_string());
    }
    let core = trimmed.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.');
    let valid_core = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(maj), Some(min), Some(pat), None) => {
            !maj.is_empty()
                && !min.is_empty()
                && !pat.is_empty()
                && maj.bytes().all(|b| b.is_ascii_digit())
                && min.bytes().all(|b| b.is_ascii_digit())
                && pat.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    };
    if !valid_core {
        return Err(format!(
            "target version '{trimmed}' must start with numeric MAJOR.MINOR.PATCH"
        ));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Deserialize)]
struct CliUpdateReport {
    action: Option<String>,
    current_version: Option<String>,
    target_version: Option<String>,
    update_available: Option<bool>,
    asset_name: Option<String>,
    previous_path: Option<PathBuf>,
    message: Option<String>,
    error: Option<String>,
}

struct ChildCapture {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stdout_truncated: bool,
    stderr: Vec<u8>,
    timed_out: bool,
}

fn read_capped<R: Read>(mut reader: R) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let _ = reader
        .by_ref()
        .take((MAX_CHILD_STREAM_BYTES + 1) as u64)
        .read_to_end(&mut buf);
    let truncated = buf.len() > MAX_CHILD_STREAM_BYTES;
    if truncated {
        buf.truncate(MAX_CHILD_STREAM_BYTES);
    }
    // Drain any remaining bytes without buffering so the child cannot block on a full pipe.
    let mut sink = [0u8; 4096];
    while let Ok(n) = reader.read(&mut sink) {
        if n == 0 {
            break;
        }
    }
    (buf, truncated)
}

fn run_update_subprocess(
    cfg: &UpdateExecConfig,
    update_args: &[String],
    timeout: Duration,
) -> Result<ChildCapture, String> {
    let mut cmd = Command::new(&cfg.worker_bin);
    cmd.args(&cfg.extra_args_prefix);
    cmd.arg("update");
    cmd.args(update_args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(ref home) = cfg.oxideswarm_home {
        cmd.env("OXIDESWARM_HOME", home);
    }
    for (k, v) in &cfg.extra_env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start '{}': {e}", cfg.worker_bin.display()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_thread = thread::spawn(move || {
        stdout_pipe
            .map(read_capped)
            .unwrap_or_else(|| (Vec::new(), false))
    });
    let err_thread = thread::spawn(move || {
        stderr_pipe
            .map(read_capped)
            .unwrap_or_else(|| (Vec::new(), false))
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(format!("failed waiting on update subprocess: {err}"));
            }
        }
    };

    let (stdout, stdout_truncated) = out_thread.join().unwrap_or_else(|_| (Vec::new(), false));
    let (stderr, _) = err_thread.join().unwrap_or_else(|_| (Vec::new(), false));

    Ok(ChildCapture {
        exit_code: status.and_then(|s| s.code()),
        stdout,
        stdout_truncated,
        stderr,
        timed_out,
    })
}

fn parse_cli_json_report(stdout: &[u8]) -> Result<CliUpdateReport, serde_json::Error> {
    if let Ok(report) = serde_json::from_slice::<CliUpdateReport>(stdout) {
        return Ok(report);
    }
    if let Ok(text) = std::str::from_utf8(stdout) {
        if let Some(pos) = text.find("\n{") {
            return serde_json::from_str::<CliUpdateReport>(&text[pos + 1..]);
        }
    }
    serde_json::from_slice::<CliUpdateReport>(stdout)
}

fn extract_error_message(cap: &ChildCapture, fallback: &str) -> String {
    if let Ok(parsed) = parse_cli_json_report(&cap.stdout) {
        if let Some(err) = parsed.error.filter(|s| !s.trim().is_empty()) {
            return err;
        }
        if let Some(msg) = parsed.message.filter(|s| !s.trim().is_empty()) {
            return msg;
        }
    }
    let stderr = String::from_utf8_lossy(&cap.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(&cap.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    fallback.to_string()
}

/// Runs `oxideswarm update --check --json` without downloading or modifying any binary.
pub fn check_for_updates(cfg: &UpdateExecConfig) -> UpdateCheckOutcome {
    let args = vec!["--check".to_string(), "--json".to_string()];
    let cap = match run_update_subprocess(cfg, &args, cfg.check_timeout) {
        Ok(c) => c,
        Err(message) => {
            return UpdateCheckOutcome::Failed {
                exit_code: None,
                message,
            };
        }
    };

    if cap.timed_out {
        return UpdateCheckOutcome::Failed {
            exit_code: None,
            message: format!(
                "update check timed out after {}s",
                cfg.check_timeout.as_secs()
            ),
        };
    }

    if cap.stdout_truncated {
        return UpdateCheckOutcome::Failed {
            exit_code: cap.exit_code,
            message: format!(
                "update check output exceeded {MAX_CHILD_STREAM_BYTES}-byte safety limit"
            ),
        };
    }

    match cap.exit_code {
        Some(c) if c == i32::from(UPDATE_NETWORK_ERROR_EXIT_CODE) => {
            UpdateCheckOutcome::NetworkError {
                message: extract_error_message(&cap, "network error checking for updates"),
            }
        }
        Some(c) if c == i32::from(UPDATE_VERIFY_ERROR_EXIT_CODE) => {
            UpdateCheckOutcome::VerifyFailed {
                message: extract_error_message(&cap, "update verification failed"),
            }
        }
        Some(0) => match parse_cli_json_report(&cap.stdout) {
            Ok(report) if !report.update_available.unwrap_or(false) => {
                let current_version = report
                    .current_version
                    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
                let message = report
                    .message
                    .unwrap_or_else(|| format!("Already up to date ({current_version})."));
                UpdateCheckOutcome::UpToDate {
                    current_version,
                    target_version: report.target_version,
                    message,
                }
            }
            Ok(_) => UpdateCheckOutcome::Failed {
                exit_code: Some(0),
                message: "inconsistent update check report: exit 0 with update_available=true"
                    .to_string(),
            },
            Err(err) => UpdateCheckOutcome::Failed {
                exit_code: Some(0),
                message: format!("invalid JSON from `oxideswarm update --check --json`: {err}"),
            },
        },
        Some(c) if c == i32::from(UPDATE_AVAILABLE_EXIT_CODE) => {
            match parse_cli_json_report(&cap.stdout) {
                Ok(report) => {
                    let Some(raw_target) = report.target_version else {
                        return UpdateCheckOutcome::Failed {
                            exit_code: Some(c),
                            message: "update check reported exit 10 without target_version"
                                .to_string(),
                        };
                    };
                    let target_version = match validate_target_version(&raw_target) {
                        Ok(v) => v,
                        Err(err) => {
                            return UpdateCheckOutcome::Failed {
                                exit_code: Some(c),
                                message: format!("invalid target_version in check report: {err}"),
                            };
                        }
                    };
                    let current_version = report
                        .current_version
                        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
                    let message = report.message.unwrap_or_else(|| {
                        format!("Update available: {current_version} -> {target_version}.")
                    });
                    UpdateCheckOutcome::Available {
                        current_version,
                        target_version,
                        asset_name: report.asset_name,
                        message,
                    }
                }
                Err(err) => UpdateCheckOutcome::Failed {
                    exit_code: Some(c),
                    message: format!("invalid JSON from `oxideswarm update --check --json`: {err}"),
                },
            }
        }
        other => UpdateCheckOutcome::Failed {
            exit_code: other,
            message: extract_error_message(&cap, "update check failed"),
        },
    }
}

/// Runs `oxideswarm update --yes --no-restart --json [--version <VER>]` after explicit user click.
///
/// Passes `--no-restart` so `oxideswarm-tray` restarts its own supervised worker cleanly once the
/// verified swap completes. Verification failures (exit `21`) always fail closed.
pub fn apply_verified_update(
    cfg: &UpdateExecConfig,
    target_version: Option<&str>,
) -> UpdateApplyOutcome {
    let mut args = vec![
        "--yes".to_string(),
        "--no-restart".to_string(),
        "--json".to_string(),
    ];
    if let Some(raw_ver) = target_version {
        match validate_target_version(raw_ver) {
            Ok(ver) => {
                args.push("--version".to_string());
                args.push(ver);
            }
            Err(message) => {
                return UpdateApplyOutcome::Failed {
                    exit_code: None,
                    message,
                };
            }
        }
    }

    let cap = match run_update_subprocess(cfg, &args, cfg.apply_timeout) {
        Ok(c) => c,
        Err(message) => {
            return UpdateApplyOutcome::Failed {
                exit_code: None,
                message,
            };
        }
    };

    if cap.timed_out {
        return UpdateApplyOutcome::Failed {
            exit_code: None,
            message: format!(
                "verified update timed out after {}s",
                cfg.apply_timeout.as_secs()
            ),
        };
    }

    if cap.stdout_truncated {
        return UpdateApplyOutcome::Failed {
            exit_code: cap.exit_code,
            message: format!("update output exceeded {MAX_CHILD_STREAM_BYTES}-byte safety limit"),
        };
    }

    match cap.exit_code {
        Some(c) if c == i32::from(UPDATE_NETWORK_ERROR_EXIT_CODE) => {
            UpdateApplyOutcome::NetworkError {
                message: extract_error_message(&cap, "network error downloading update"),
            }
        }
        Some(c) if c == i32::from(UPDATE_VERIFY_ERROR_EXIT_CODE) => {
            UpdateApplyOutcome::VerifyFailed {
                message: extract_error_message(
                    &cap,
                    "update verification failed; previous binary untouched",
                ),
            }
        }
        Some(0) => match parse_cli_json_report(&cap.stdout) {
            Ok(report) => {
                let current_version = report
                    .current_version
                    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
                let action = report.action.as_deref().unwrap_or("");
                if action == "check" || !report.update_available.unwrap_or(true) {
                    let message = report
                        .message
                        .unwrap_or_else(|| format!("Already up to date ({current_version})."));
                    return UpdateApplyOutcome::UpToDate {
                        current_version,
                        message,
                    };
                }
                let Some(raw_target) = report.target_version else {
                    return UpdateApplyOutcome::Failed {
                        exit_code: Some(0),
                        message: "update report missing target_version after exit 0".to_string(),
                    };
                };
                let target_version = match validate_target_version(&raw_target) {
                    Ok(v) => v,
                    Err(err) => {
                        return UpdateApplyOutcome::Failed {
                            exit_code: Some(0),
                            message: format!("invalid target_version in update report: {err}"),
                        };
                    }
                };
                let message = report.message.unwrap_or_else(|| {
                    format!("Updated OxideSwarm from {current_version} to {target_version}.")
                });
                UpdateApplyOutcome::Applied {
                    current_version,
                    target_version,
                    previous_path: report.previous_path,
                    message,
                }
            }
            Err(err) => UpdateApplyOutcome::Failed {
                exit_code: Some(0),
                message: format!("invalid JSON from `oxideswarm update --yes --json`: {err}"),
            },
        },
        other => UpdateApplyOutcome::Failed {
            exit_code: other,
            message: extract_error_message(&cap, "verified update failed"),
        },
    }
}

/// Strips ASCII control characters (keeping newlines/spaces) before displaying OS dialog text.
fn sanitize_dialog_text(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    for ch in raw.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch == '\n' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

/// Resolves Windows PowerShell from `%SystemRoot%\System32` so dialog helpers never follow `PATH`.
#[cfg(target_os = "windows")]
fn system32_powershell() -> PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("powershell.exe")
}

/// Prompts the user to confirm downloading and installing a verified update (`design 0112` D2.2).
///
/// Fails closed (`false`) on headless platforms or any dialog error so an update is never
/// downloaded or swapped without explicit user confirmation.
pub fn prompt_confirm_update(
    current_version: &str,
    target_version: &str,
    asset_name: Option<&str>,
) -> bool {
    let asset_line = asset_name
        .map(|a| format!("\nPackage: {}", sanitize_dialog_text(a, 128)))
        .unwrap_or_default();
    let title = "OxideSwarm Update Available";
    let body = format!(
        "A newer OxideSwarm release is available: {} -> {}.{}{}\n\n\
         OxideSwarm will verify the release signature (SHA256SUMS.sig) and SHA-256 checksum \
         before replacing the binary and restarting the local worker.\n\
         (Upgrade your cluster master first if moving to a newer protocol.)\n\n\
         Download and install this update now?",
        sanitize_dialog_text(current_version, 64),
        sanitize_dialog_text(target_version, 64),
        asset_line,
        ""
    );

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let script = concat!(
            "Add-Type -AssemblyName System.Windows.Forms; ",
            "$r = [System.Windows.Forms.MessageBox]::Show(",
            "$env:OXIDESWARM_DIALOG_BODY, $env:OXIDESWARM_DIALOG_TITLE, ",
            "[System.Windows.Forms.MessageBoxButtons]::YesNo, ",
            "[System.Windows.Forms.MessageBoxIcon]::Question); ",
            "if ($r -eq [System.Windows.Forms.DialogResult]::Yes) { exit 0 } else { exit 1 }"
        );
        Command::new(system32_powershell())
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("OXIDESWARM_DIALOG_TITLE", title)
            .env("OXIDESWARM_DIALOG_BODY", &body)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(target_os = "macos")]
    {
        let script = concat!(
            "on run argv\n",
            "  set dlgTitle to item 1 of argv\n",
            "  set dlgBody to item 2 of argv\n",
            "  display dialog dlgBody with title dlgTitle buttons {\"Cancel\", \"Update\"} default button \"Update\"\n",
            "end run\n"
        );
        Command::new("osascript")
            .args(["-e", script, "--", title, &body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (title, body);
        false
    }
}

/// Displays a concise status notice for a completed or failed tray update check/apply.
pub fn show_update_notice(title: &str, body: &str, is_error: bool) {
    let clean_title = sanitize_dialog_text(title, 96);
    let clean_body = sanitize_dialog_text(body, 512);
    if is_error {
        tracing::warn!("{clean_title}: {clean_body}");
    } else {
        tracing::info!("{clean_title}: {clean_body}");
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let icon = if is_error { "Warning" } else { "Information" };
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             [void][System.Windows.Forms.MessageBox]::Show(\
             $env:OXIDESWARM_DIALOG_BODY, $env:OXIDESWARM_DIALOG_TITLE, \
             [System.Windows.Forms.MessageBoxButtons]::OK, \
             [System.Windows.Forms.MessageBoxIcon]::{icon})"
        );
        let _ = Command::new(system32_powershell())
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .env("OXIDESWARM_DIALOG_TITLE", &clean_title)
            .env("OXIDESWARM_DIALOG_BODY", &clean_body)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(target_os = "macos")]
    {
        let script = concat!(
            "on run argv\n",
            "  set dlgTitle to item 1 of argv\n",
            "  set dlgBody to item 2 of argv\n",
            "  display dialog dlgBody with title dlgTitle buttons {\"OK\"} default button \"OK\"\n",
            "end run\n"
        );
        let _ = Command::new("osascript")
            .args(["-e", script, "--", &clean_title, &clean_body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_dialog_text_strips_control_chars_and_bounds_length() {
        let dirty = "hello\x00\x1b[31m\nworld\r\t!";
        assert_eq!(sanitize_dialog_text(dirty, 64), "hello[31m\nworld!");
        assert_eq!(sanitize_dialog_text("abcdef", 3), "abc");
    }

    #[test]
    fn parse_cli_json_report_handles_clean_json_leading_line_and_rejects_garbage() {
        let clean = br#"{"action":"check","current_version":"0.4.9","update_available":false}"#;
        let parsed = parse_cli_json_report(clean).unwrap();
        assert_eq!(parsed.current_version.as_deref(), Some("0.4.9"));

        let prefixed = b"notice: preamble\n{\"action\":\"check\",\"update_available\":false}\n";
        assert!(parse_cli_json_report(prefixed).is_ok());

        assert!(parse_cli_json_report(b"not json at all").is_err());
        assert!(parse_cli_json_report(b"{\"action\":\"check\"} trailing").is_err());
    }

    #[test]
    fn outcome_exit_codes_and_restart_flag_match_design_0118() {
        assert_eq!(
            UpdateCheckOutcome::UpToDate {
                current_version: "0.4.9".into(),
                target_version: None,
                message: "ok".into(),
            }
            .exit_code(),
            0
        );
        assert_eq!(
            UpdateCheckOutcome::Available {
                current_version: "0.4.8".into(),
                target_version: "0.4.9".into(),
                asset_name: None,
                message: "avail".into(),
            }
            .exit_code(),
            10
        );
        assert_eq!(
            UpdateCheckOutcome::NetworkError {
                message: "offline".into(),
            }
            .exit_code(),
            20
        );
        assert_eq!(
            UpdateCheckOutcome::VerifyFailed {
                message: "bad sig".into(),
            }
            .exit_code(),
            21
        );
        assert_eq!(
            UpdateCheckOutcome::Failed {
                exit_code: Some(2),
                message: "err".into(),
            }
            .exit_code(),
            1
        );

        let applied = UpdateApplyOutcome::Applied {
            current_version: "0.4.8".into(),
            target_version: "0.4.9".into(),
            previous_path: None,
            message: "ok".into(),
        };
        assert_eq!(applied.exit_code(), 0);
        assert!(applied.should_restart_worker());

        let verify_fail = UpdateApplyOutcome::VerifyFailed {
            message: "bad sig".into(),
        };
        assert_eq!(verify_fail.exit_code(), 21);
        assert!(!verify_fail.should_restart_worker());
    }
}
