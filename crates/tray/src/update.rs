//! Verified remote update check and click-to-install orchestration for `oxideswarm-tray`
//! (`TRAY-2`, `design 0112` D2.2, `design 0118` `UPD-1`).
//!
//! Security invariants (`design 0112` & `design 0118`):
//! - Checking for updates (`oxideswarm update --check --json`) is strictly read-only and never
//!   downloads or modifies binaries.
//! - Downloading and swapping (`oxideswarm update --yes --no-restart --version <VER> --json`) runs
//!   **only** after an explicit second user click on `"Install update v<VER>..."` and pins the
//!   exact validated version string.
//! - Verification refusals (exit code `21`: signature, SHA-256, downgrade, host-allowlist, or
//!   archive validation failures) always fail closed and never fall back to an unverified download.
//! - Child stdout/stderr streams are strictly bounded and hung child processes are killed on timeout.

use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Exit code emitted by `oxideswarm update --check` when a newer release is available (`design 0118`).
pub const UPDATE_AVAILABLE_EXIT_CODE: i32 = 10;
/// Exit code emitted by `oxideswarm update` on network/DNS/HTTP 5xx failures (`design 0118`).
pub const UPDATE_NETWORK_ERROR_EXIT_CODE: i32 = 20;
/// Exit code emitted by `oxideswarm update` on signature/checksum/policy refusal (`design 0118`).
pub const UPDATE_VERIFY_ERROR_EXIT_CODE: i32 = 21;

/// Maximum bytes buffered from stdout or stderr of an `oxideswarm update` child process.
const MAX_CHILD_STREAM_BYTES: usize = 128 * 1024;
/// Maximum accepted length of a pinned target version string.
const MAX_VERSION_LEN: usize = 64;
/// Default timeout for `oxideswarm update --check` or `--yes` invocations.
pub const DEFAULT_UPDATE_TIMEOUT: Duration = Duration::from_secs(120);

/// Configuration for invoking the sibling `oxideswarm` binary to check or apply verified updates.
#[derive(Debug, Clone)]
pub struct UpdateExecConfig {
    pub oxideswarm_bin: PathBuf,
    pub base_url_override: Option<String>,
    pub timeout: Duration,
    /// Optional prefix args inserted before `update ...` (used by offline T2 fake-CLI tests).
    pub extra_args_prefix: Vec<String>,
    /// Optional extra environment variables passed to the child (used by offline T2 tests).
    pub extra_env: Vec<(String, String)>,
}

impl UpdateExecConfig {
    pub fn new(oxideswarm_bin: PathBuf) -> Self {
        Self {
            oxideswarm_bin,
            base_url_override: None,
            timeout: DEFAULT_UPDATE_TIMEOUT,
            extra_args_prefix: Vec::new(),
            extra_env: Vec::new(),
        }
    }
}

/// Subset of `oxideswarm update --json` output consumed by the tray app.
#[derive(Debug, Clone, Deserialize)]
struct CliUpdateReport {
    current_version: String,
    #[serde(default)]
    target_version: Option<String>,
    #[serde(default)]
    update_available: bool,
    #[serde(default)]
    asset_name: Option<String>,
    #[serde(default)]
    installed_path: Option<PathBuf>,
    #[serde(default)]
    previous_path: Option<PathBuf>,
    #[serde(default)]
    attestation: Option<String>,
    #[serde(default)]
    message: String,
}

/// Classified outcome of a read-only `oxideswarm update --check --json` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TrayUpdateCheckOutcome {
    UpToDate {
        current_version: String,
        message: String,
    },
    UpdateAvailable {
        current_version: String,
        target_version: String,
        asset_name: Option<String>,
        message: String,
    },
    NetworkUnavailable(String),
    VerificationRefused(String),
}

/// Classified outcome of a user-confirmed `oxideswarm update --yes --no-restart --version <VER> --json` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TrayUpdateApplyOutcome {
    Applied {
        current_version: String,
        target_version: String,
        installed_path: Option<PathBuf>,
        previous_path: Option<PathBuf>,
        attestation: Option<String>,
        message: String,
    },
    AlreadyUpToDate {
        current_version: String,
        message: String,
    },
    NetworkUnavailable(String),
    VerificationRefused(String),
}

/// Tray UI state machine enforcing the two-step click flow (check first, install only on explicit click).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TrayUpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        current_version: String,
    },
    Available {
        current_version: String,
        target_version: String,
        asset_name: Option<String>,
    },
    Installing {
        target_version: String,
    },
    Installed {
        target_version: String,
    },
    Error(String),
}

impl TrayUpdateState {
    /// Menu item label shown in the native tray menu.
    pub fn menu_label(&self) -> String {
        match self {
            TrayUpdateState::Idle => "Check for updates...".to_string(),
            TrayUpdateState::Checking => "Checking for updates...".to_string(),
            TrayUpdateState::UpToDate { current_version } => {
                format!("Up to date (v{current_version}) — Check again")
            }
            TrayUpdateState::Available { target_version, .. } => {
                format!("Install update v{target_version}...")
            }
            TrayUpdateState::Installing { target_version } => {
                format!("Installing update v{target_version}...")
            }
            TrayUpdateState::Installed { target_version } => {
                format!("Updated to v{target_version} — Check again")
            }
            TrayUpdateState::Error(_) => "Update check failed — Retry...".to_string(),
        }
    }

    /// Whether clicking the menu item is currently enabled.
    pub fn is_clickable(&self) -> bool {
        !matches!(
            self,
            TrayUpdateState::Checking | TrayUpdateState::Installing { .. }
        )
    }

    /// Returns the validated target version only when a check found a newer release awaiting user click.
    pub fn pending_install_version(&self) -> Option<&str> {
        match self {
            TrayUpdateState::Available { target_version, .. } => Some(target_version.as_str()),
            _ => None,
        }
    }
}

/// Validates and normalizes a release version string before passing it to `--version`.
///
/// Strips an optional leading `v`/`V` and requires ASCII semver characters (`0-9`, `A-Z`, `a-z`,
/// `.`, `-`, `+`), starting with an ASCII digit, with no `..`, whitespace, path separators, or
/// leading `-` (preventing flag injection).
pub fn validate_target_version(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("target version must not contain whitespace or control characters".to_string());
    }
    let normalized = raw.strip_prefix(['v', 'V']).unwrap_or(raw);
    if normalized.is_empty() || normalized.len() > MAX_VERSION_LEN {
        return Err(format!(
            "target version must be 1..={MAX_VERSION_LEN} characters"
        ));
    }
    if !normalized.as_bytes()[0].is_ascii_digit() {
        return Err("target version must start with a digit".to_string());
    }
    if normalized.contains("..") {
        return Err("target version must not contain '..'".to_string());
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err("target version contains invalid characters".to_string());
    }
    Ok(normalized.to_string())
}

/// Builds the argument list for a read-only update check (`oxideswarm update --check --json`).
pub fn build_check_args() -> Vec<String> {
    vec![
        "update".to_string(),
        "--check".to_string(),
        "--json".to_string(),
    ]
}

/// Builds the argument list for a user-confirmed verified update apply pinning `target_version`.
///
/// Always passes `--no-restart` so the tray's own [`crate::supervisor::WorkerSupervisor`]
/// performs the clean stop/restart of its supervised worker child.
pub fn build_apply_args(target_version: &str) -> Result<Vec<String>, String> {
    let ver = validate_target_version(target_version)?;
    Ok(vec![
        "update".to_string(),
        "--yes".to_string(),
        "--no-restart".to_string(),
        "--version".to_string(),
        ver,
        "--json".to_string(),
    ])
}

struct ChildOutput {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn spawn_bounded_reader<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut out = Vec::new();
        let _ = reader
            .by_ref()
            .take(MAX_CHILD_STREAM_BYTES as u64)
            .read_to_end(&mut out);
        // Drain any remaining bytes without buffering so the child cannot block on a full pipe.
        let mut sink = [0u8; 4096];
        while let Ok(n) = reader.read(&mut sink) {
            if n == 0 {
                break;
            }
        }
        out
    })
}

fn run_update_child(cfg: &UpdateExecConfig, sub_args: &[String]) -> Result<ChildOutput, String> {
    let mut cmd = Command::new(&cfg.oxideswarm_bin);
    cmd.args(&cfg.extra_args_prefix)
        .args(sub_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(url) = &cfg.base_url_override {
        cmd.env("OXIDESWARM_UPDATE_BASE_URL", url);
    }
    for (k, v) in &cfg.extra_env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "failed to launch '{}' for update: {e}",
            cfg.oxideswarm_bin.display()
        )
    })?;

    let stdout_handle = child.stdout.take().map(spawn_bounded_reader);
    let stderr_handle = child.stderr.take().map(spawn_bounded_reader);

    let deadline = Instant::now() + cfg.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(format!(
                        "update command timed out after {} ms",
                        cfg.timeout.as_millis()
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting on update child: {err}"));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok(ChildOutput {
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

fn parse_update_report(stdout: &[u8]) -> Result<CliUpdateReport, String> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| "update output was not valid UTF-8".to_string())?
        .trim();
    if text.is_empty() {
        return Err("update command emitted empty JSON output".to_string());
    }
    if let Ok(report) = serde_json::from_str::<CliUpdateReport>(text) {
        return Ok(report);
    }
    // Support `--nocapture` test harnesses that emit a JSON object line alongside harness output.
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(report) = serde_json::from_str::<CliUpdateReport>(trimmed) {
                return Ok(report);
            }
        }
    }
    Err("failed to parse JSON report from `oxideswarm update`".to_string())
}

fn summarize_error(stderr: &[u8], stdout: &[u8], fallback: &str) -> String {
    let err_txt = String::from_utf8_lossy(stderr).trim().to_string();
    if !err_txt.is_empty() {
        return err_txt.chars().take(400).collect();
    }
    let out_txt = String::from_utf8_lossy(stdout).trim().to_string();
    if !out_txt.is_empty() {
        return out_txt.chars().take(400).collect();
    }
    fallback.to_string()
}

/// Runs a read-only verified release check via `oxideswarm update --check --json`.
pub fn run_update_check(cfg: &UpdateExecConfig) -> Result<TrayUpdateCheckOutcome, String> {
    let args = build_check_args();
    let out = run_update_child(cfg, &args)?;
    match out.exit_code {
        Some(UPDATE_NETWORK_ERROR_EXIT_CODE) => {
            Ok(TrayUpdateCheckOutcome::NetworkUnavailable(summarize_error(
                &out.stderr,
                &out.stdout,
                "network unavailable while checking for updates",
            )))
        }
        Some(UPDATE_VERIFY_ERROR_EXIT_CODE) => Ok(TrayUpdateCheckOutcome::VerificationRefused(
            summarize_error(
                &out.stderr,
                &out.stdout,
                "update check refused by verification policy",
            ),
        )),
        Some(0) | Some(UPDATE_AVAILABLE_EXIT_CODE) => {
            let report = parse_update_report(&out.stdout)?;
            let available =
                out.exit_code == Some(UPDATE_AVAILABLE_EXIT_CODE) || report.update_available;
            if available {
                let raw_target = report.target_version.ok_or_else(|| {
                    "update check reported available update without target_version".to_string()
                })?;
                let target_version = validate_target_version(&raw_target)?;
                Ok(TrayUpdateCheckOutcome::UpdateAvailable {
                    current_version: report.current_version,
                    target_version,
                    asset_name: report.asset_name,
                    message: report.message,
                })
            } else {
                Ok(TrayUpdateCheckOutcome::UpToDate {
                    current_version: report.current_version,
                    message: report.message,
                })
            }
        }
        other => Err(format!(
            "oxideswarm update --check failed (exit {:?}): {}",
            other,
            summarize_error(&out.stderr, &out.stdout, "unknown error")
        )),
    }
}

/// Runs a user-confirmed verified update apply (`oxideswarm update --yes --no-restart --version <VER> --json`).
pub fn run_update_apply(
    cfg: &UpdateExecConfig,
    target_version: &str,
) -> Result<TrayUpdateApplyOutcome, String> {
    let args = build_apply_args(target_version)?;
    let validated = validate_target_version(target_version)?;
    let out = run_update_child(cfg, &args)?;
    match out.exit_code {
        Some(UPDATE_NETWORK_ERROR_EXIT_CODE) => {
            Ok(TrayUpdateApplyOutcome::NetworkUnavailable(summarize_error(
                &out.stderr,
                &out.stdout,
                "network unavailable while downloading update",
            )))
        }
        Some(UPDATE_VERIFY_ERROR_EXIT_CODE) => Ok(TrayUpdateApplyOutcome::VerificationRefused(
            summarize_error(
                &out.stderr,
                &out.stdout,
                "update refused: signature or checksum verification failed",
            ),
        )),
        Some(0) => {
            let report = parse_update_report(&out.stdout)?;
            if !report.update_available && report.installed_path.is_none() {
                return Ok(TrayUpdateApplyOutcome::AlreadyUpToDate {
                    current_version: report.current_version,
                    message: report.message,
                });
            }
            let installed_ver = report
                .target_version
                .as_deref()
                .map(validate_target_version)
                .transpose()?
                .unwrap_or(validated);
            Ok(TrayUpdateApplyOutcome::Applied {
                current_version: report.current_version,
                target_version: installed_ver,
                installed_path: report.installed_path,
                previous_path: report.previous_path,
                attestation: report.attestation,
                message: report.message,
            })
        }
        other => Err(format!(
            "oxideswarm update apply failed (exit {:?}): {}",
            other,
            summarize_error(&out.stderr, &out.stdout, "unknown error")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_update_report_handles_direct_and_trailing_json_and_rejects_garbage() {
        let raw = br#"{"action":"check","current_version":"0.4.8","target_version":"0.4.9","update_available":true,"message":"new"}"#;
        let parsed = parse_update_report(raw).unwrap();
        assert_eq!(parsed.current_version, "0.4.8");
        assert_eq!(parsed.target_version.as_deref(), Some("0.4.9"));
        assert!(parsed.update_available);

        let wrapped = b"running 1 test\n{\"action\":\"check\",\"current_version\":\"0.4.8\",\"update_available\":false,\"message\":\"ok\"}\ntest result: ok";
        let parsed2 = parse_update_report(wrapped).unwrap();
        assert!(!parsed2.update_available);

        assert!(parse_update_report(b"").is_err());
        assert!(parse_update_report(b"not-json").is_err());
        assert!(parse_update_report(&[0xff, 0xfe]).is_err());
    }

    #[test]
    fn state_clickability_disables_while_busy() {
        assert!(TrayUpdateState::Idle.is_clickable());
        assert!(!TrayUpdateState::Checking.is_clickable());
        assert!(TrayUpdateState::Available {
            current_version: "0.4.8".into(),
            target_version: "0.4.9".into(),
            asset_name: None,
        }
        .is_clickable());
        assert!(!TrayUpdateState::Installing {
            target_version: "0.4.9".into(),
        }
        .is_clickable());
        assert!(TrayUpdateState::Error("net".into()).is_clickable());
    }
}
