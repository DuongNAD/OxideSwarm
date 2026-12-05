//! First-run cluster join from a join token, invite, or USB setup kit (`TRAY-2`/`TRAY-3`, `design 0112` D2.1).
//!
//! Security invariants (`design 0112`):
//! - Join tokens and invites are read once, never logged, never formatted in `Debug` or errors,
//!   and passed to `oxideswarm join` strictly via standard input (never CLI arguments or env vars).
//! - Membership detection and USB kit discovery fail closed on symlinks and oversized files.

use serde::Serialize;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Prefix of an OxideSwarm v2 join token (`crates/cli/src/join.rs`).
pub const JOIN_TOKEN_PREFIX: &str = "oxs1-join:";
/// Prefix of an OxideSwarm v3 enrollment invite (`crates/cli/src/members_cmd.rs`).
pub const INVITE_TOKEN_PREFIX: &str = "oxs1-invite:";
/// Maximum accepted length of a join token or invite (matches `MAX_TOKEN_BYTES` in `crates/cli/src/join.rs`).
pub const MAX_JOIN_TOKEN_BYTES: usize = 8 * 1024;
/// Maximum accepted size of an encrypted USB setup kit invite (`invite.oxs`).
pub const MAX_INVITE_FILE_BYTES: u64 = 64 * 1024;
/// Maximum accepted length of a USB setup kit passphrase (matches `read_invite_passphrase` in `crates/cli/src/join.rs`).
pub const MAX_PASSPHRASE_BYTES: usize = 1024;

/// Classification of a validated secret join credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinInputKind {
    JoinToken,
    Invite,
}

/// Validation errors for pasted or file-backed join credentials.
///
/// Error messages never echo any character of the candidate credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinInputError {
    Empty,
    TooLong,
    ContainsWhitespace,
    UnrecognizedPrefix,
}

impl fmt::Display for JoinInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JoinInputError::Empty => f.write_str("join credential is empty"),
            JoinInputError::TooLong => write!(
                f,
                "join credential exceeds the {MAX_JOIN_TOKEN_BYTES}-byte maximum"
            ),
            JoinInputError::ContainsWhitespace => {
                f.write_str("join credential must not contain internal whitespace")
            }
            JoinInputError::UnrecognizedPrefix => write!(
                f,
                "join credential must start with `{JOIN_TOKEN_PREFIX}` or `{INVITE_TOKEN_PREFIX}`"
            ),
        }
    }
}

/// In-memory holder for a validated join token or invite that never formats its contents
/// and zeroes its byte buffer on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedToken {
    inner: String,
    kind: JoinInputKind,
}

impl RedactedToken {
    /// Validates and wraps a raw join token or invite string (trimming surrounding whitespace).
    pub fn parse(raw: &str) -> Result<(Self, JoinInputKind), JoinInputError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(JoinInputError::Empty);
        }
        if trimmed.len() > MAX_JOIN_TOKEN_BYTES {
            return Err(JoinInputError::TooLong);
        }
        if trimmed.chars().any(char::is_whitespace) {
            return Err(JoinInputError::ContainsWhitespace);
        }
        let kind = if trimmed.starts_with(JOIN_TOKEN_PREFIX) {
            JoinInputKind::JoinToken
        } else if trimmed.starts_with(INVITE_TOKEN_PREFIX) {
            JoinInputKind::Invite
        } else {
            return Err(JoinInputError::UnrecognizedPrefix);
        };
        Ok((
            Self {
                inner: trimmed.to_string(),
                kind,
            },
            kind,
        ))
    }

    /// Returns whether this credential is a v2 join token or a v3 invite.
    pub fn kind(&self) -> JoinInputKind {
        self.kind
    }

    /// Exposes the raw credential strictly for writing to `oxideswarm join`'s standard input.
    pub(crate) fn expose_for_stdin(&self) -> &str {
        &self.inner
    }
}

impl fmt::Debug for RedactedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactedToken")
            .field("kind", &self.kind)
            .field("value", &"<redacted>")
            .finish()
    }
}

impl Drop for RedactedToken {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.inner).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
}

/// In-memory holder for a USB setup kit passphrase that never formats its contents
/// and zeroes its byte buffer on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedPassphrase {
    inner: String,
}

impl RedactedPassphrase {
    /// Validates and wraps a single-line passphrase (stripping trailing CR/LF).
    ///
    /// Error messages never echo any character of the candidate passphrase.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let stripped = raw.trim_end_matches(['\r', '\n']);
        if stripped.is_empty() {
            return Err("USB kit passphrase cannot be empty".to_string());
        }
        if stripped.len() > MAX_PASSPHRASE_BYTES {
            return Err(format!(
                "USB kit passphrase exceeds the {MAX_PASSPHRASE_BYTES}-byte maximum"
            ));
        }
        if stripped.contains('\n') || stripped.contains('\r') {
            return Err("USB kit passphrase must be a single line".to_string());
        }
        Ok(Self {
            inner: stripped.to_string(),
        })
    }

    pub(crate) fn expose_for_stdin(&self) -> &str {
        &self.inner
    }
}

impl fmt::Debug for RedactedPassphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactedPassphrase")
            .field("value", &"<redacted>")
            .finish()
    }
}

impl Drop for RedactedPassphrase {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.inner).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
}

fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "<redacted>")
    }
}

/// Replaces any accidental occurrence of `token` in text with `<redacted>`.
pub fn scrub_token(text: &str, token: &RedactedToken) -> String {
    scrub_secret(text, token.expose_for_stdin())
}

/// Replaces any accidental occurrence of `passphrase` in text with `<redacted>`.
pub fn scrub_passphrase(text: &str, passphrase: &RedactedPassphrase) -> String {
    scrub_secret(text, passphrase.expose_for_stdin())
}

/// Whether this machine already holds local cluster membership credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MembershipStatus {
    pub joined: bool,
    pub has_cluster_secret: bool,
    pub has_node_key: bool,
    pub has_config: bool,
    pub explicit_worker_override: bool,
    pub oxideswarm_home: Option<PathBuf>,
}

fn is_nonempty_regular_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0
}

fn worker_args_supply_explicit_auth(worker_args: &[String]) -> bool {
    worker_args.iter().any(|arg| {
        matches!(arg.as_str(), "--secret" | "--secret-file" | "--node-key")
            || arg.starts_with("--secret=")
            || arg.starts_with("--secret-file=")
            || arg.starts_with("--node-key=")
    })
}

/// Process environment variables recognized by `oxideswarm` as explicit cluster secret overrides.
pub const EXPLICIT_AUTH_ENV_VARS: &[&str] = &["OXIDESWARM_SECRET", "OXIDESWARM_SECRET_FILE"];

fn env_supplies_explicit_auth() -> bool {
    EXPLICIT_AUTH_ENV_VARS
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

/// Checks whether `oxideswarm_home` (or explicit worker CLI/env overrides) has cluster membership.
///
/// Refuses symlinks on `cluster.secret`, `node.key`, and `rusty-grid.toml`.
pub fn detect_membership_in(
    oxideswarm_home: Option<&Path>,
    worker_args: &[String],
    check_process_env: bool,
) -> MembershipStatus {
    let explicit_worker_override = worker_args_supply_explicit_auth(worker_args)
        || (check_process_env && env_supplies_explicit_auth());
    let (has_cluster_secret, has_node_key, has_config) = match oxideswarm_home {
        Some(dir) => (
            is_nonempty_regular_file(&dir.join("cluster.secret")),
            is_nonempty_regular_file(&dir.join("node.key")),
            is_nonempty_regular_file(&dir.join("rusty-grid.toml")),
        ),
        None => (false, false, false),
    };
    MembershipStatus {
        joined: has_cluster_secret || has_node_key || explicit_worker_override,
        has_cluster_secret,
        has_node_key,
        has_config,
        explicit_worker_override,
        oxideswarm_home: oxideswarm_home.map(Path::to_path_buf),
    }
}

/// Kind of join credential found on a mounted USB setup kit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbKitSourceKind {
    EncryptedInviteFile,
    JoinTokenFile,
}

/// A discovered USB setup kit credential file (path only; contents are never read during discovery).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsbKitSource {
    pub kind: UsbKitSourceKind,
    pub path: PathBuf,
}

fn inspect_kit_dir(dir: &Path, out: &mut Vec<UsbKitSource>) {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return;
    }

    let invite_path = dir.join("invite.oxs");
    if let Ok(meta) = fs::symlink_metadata(&invite_path) {
        if !meta.file_type().is_symlink()
            && meta.is_file()
            && meta.len() > 0
            && meta.len() <= MAX_INVITE_FILE_BYTES
        {
            out.push(UsbKitSource {
                kind: UsbKitSourceKind::EncryptedInviteFile,
                path: invite_path,
            });
        }
    }

    let token_path = dir.join("join.token");
    if let Ok(meta) = fs::symlink_metadata(&token_path) {
        if !meta.file_type().is_symlink()
            && meta.is_file()
            && meta.len() > 0
            && meta.len() <= MAX_JOIN_TOKEN_BYTES as u64
        {
            out.push(UsbKitSource {
                kind: UsbKitSourceKind::JoinTokenFile,
                path: token_path,
            });
        }
    }
}

/// Scans `search_roots` (both directly and one subdirectory deep, for mount roots like `/Volumes`)
/// for regular, non-symlink, size-bounded USB setup kit `invite.oxs` and `join.token` files.
///
/// Results are sorted deterministically with encrypted `invite.oxs` files ahead of plaintext
/// `join.token` files.
pub fn discover_usb_kit_sources(search_roots: &[PathBuf]) -> Vec<UsbKitSource> {
    let mut found = Vec::new();
    for root in search_roots {
        inspect_kit_dir(root, &mut found);
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if !meta.file_type().is_symlink() && meta.is_dir() {
                        inspect_kit_dir(&path, &mut found);
                    }
                }
            }
        }
    }
    found.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.path.cmp(&b.path)));
    found.dedup_by(|a, b| a.path == b.path);
    found
}

/// Returns standard OS mount roots where removable USB setup kits appear.
pub fn default_usb_mount_roots() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        vec![PathBuf::from("/Volumes")]
    }
    #[cfg(target_os = "linux")]
    {
        let mut roots = vec![PathBuf::from("/mnt")];
        if let Some(user) = std::env::var_os("USER").filter(|u| !u.is_empty()) {
            let user_str = user.to_string_lossy();
            roots.push(PathBuf::from("/run/media").join(user_str.as_ref()));
            roots.push(PathBuf::from("/media").join(user_str.as_ref()));
        }
        roots
    }
    #[cfg(target_os = "windows")]
    {
        let mut roots = Vec::new();
        for letter in b'D'..=b'Z' {
            let drive = PathBuf::from(format!("{}:\\", letter as char));
            if drive.is_dir() {
                roots.push(drive);
            }
        }
        roots
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Reads and validates a plaintext `join.token` file once, refusing symlinks and oversized files.
pub fn read_join_token_file(path: &Path) -> Result<(RedactedToken, JoinInputKind), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to inspect {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "refusing non-regular or symlinked token file {}",
            path.display()
        ));
    }
    if meta.len() > MAX_JOIN_TOKEN_BYTES as u64 {
        return Err(format!(
            "token file {} exceeds {MAX_JOIN_TOKEN_BYTES} bytes",
            path.display()
        ));
    }
    let file = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    read_join_token_from_reader(file)
}

/// Reads a bounded join token or invite from any `Read` source (such as `stdin`).
pub fn read_join_token_from_reader<R: Read>(
    reader: R,
) -> Result<(RedactedToken, JoinInputKind), String> {
    let mut buf = Vec::new();
    reader
        .take((MAX_JOIN_TOKEN_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading join credential: {e}"))?;
    if buf.len() > MAX_JOIN_TOKEN_BYTES {
        buf.fill(0);
        std::hint::black_box(&buf);
        return Err(JoinInputError::TooLong.to_string());
    }
    let text = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(err) => {
            let mut raw = err.into_bytes();
            raw.fill(0);
            std::hint::black_box(&raw);
            return Err("join credential must be valid UTF-8".to_string());
        }
    };
    let parsed = RedactedToken::parse(&text).map_err(|e| e.to_string());
    let mut wipe = text.into_bytes();
    wipe.fill(0);
    std::hint::black_box(&wipe);
    parsed
}

/// Execution parameters for invoking `oxideswarm join`.
#[derive(Debug, Clone)]
pub struct JoinExecConfig {
    pub cli_bin: PathBuf,
    pub prepend_join_subcommand: bool,
    pub extra_prefix_args: Vec<String>,
    pub extra_env: Vec<(String, String)>,
    pub oxideswarm_home: Option<PathBuf>,
    pub no_doctor: bool,
    pub replace_secret: bool,
    pub replace_master: bool,
}

impl JoinExecConfig {
    /// Creates a production config targeting `oxideswarm join`.
    pub fn for_cli(cli_bin: PathBuf, oxideswarm_home: Option<PathBuf>) -> Self {
        Self {
            cli_bin,
            prepend_join_subcommand: true,
            extra_prefix_args: Vec::new(),
            extra_env: Vec::new(),
            oxideswarm_home,
            no_doctor: false,
            replace_secret: false,
            replace_master: false,
        }
    }
}

/// Sanitized result of running `oxideswarm join`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JoinOutcome {
    pub kind: JoinInputKind,
    pub source: String,
    pub summary: String,
}

/// Builds the argument list passed to `oxideswarm` for `join`.
pub fn build_join_args(cfg: &JoinExecConfig, invite_file: Option<&Path>) -> Vec<String> {
    let mut args = cfg.extra_prefix_args.clone();
    if cfg.prepend_join_subcommand {
        args.push("join".to_string());
        if cfg.no_doctor {
            args.push("--no-doctor".to_string());
        }
        if cfg.replace_secret {
            args.push("--replace-secret".to_string());
        }
        if cfg.replace_master {
            args.push("--replace-master".to_string());
        }
        if let Some(path) = invite_file {
            args.push("--invite-file".to_string());
            args.push(path.to_string_lossy().into_owned());
        }
    } else if let Some(path) = invite_file {
        args.push("--".to_string());
        args.push("--invite-file".to_string());
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn build_join_command(cfg: &JoinExecConfig, invite_file: Option<&Path>) -> Command {
    let mut cmd = Command::new(&cfg.cli_bin);
    cmd.args(build_join_args(cfg, invite_file));
    if let Some(home) = &cfg.oxideswarm_home {
        cmd.env("OXIDESWARM_HOME", home);
    }
    for (k, v) in &cfg.extra_env {
        cmd.env(k, v);
    }
    cmd
}

/// Prompts the user on macOS for a join token or invite via a hidden-answer native dialog.
///
/// The static AppleScript never interpolates runtime values, and stdout is wiped after parsing.
/// Returns `Ok(None)` when the user cancels the dialog.
pub fn prompt_hidden_token_dialog() -> Result<Option<(RedactedToken, JoinInputKind)>, String> {
    #[cfg(target_os = "macos")]
    {
        const SCRIPT: &str = r#"display dialog "Paste an OxideSwarm join token (oxs1-join:...) or invite (oxs1-invite:...):" default answer "" with title "Join OxideSwarm Cluster" with hidden answer buttons {"Cancel", "Join"} default button "Join"
text returned of result"#;
        let out = Command::new("osascript")
            .args(["-e", SCRIPT])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("failed to launch macOS join prompt: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("-128") || stderr.to_ascii_lowercase().contains("cancel") {
                return Ok(None);
            }
            return Err("join prompt was cancelled or unavailable".to_string());
        }
        let mut raw_bytes = out.stdout;
        let parsed = read_join_token_from_reader(&raw_bytes[..]);
        raw_bytes.fill(0);
        std::hint::black_box(&raw_bytes);
        parsed.map(Some)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(
            "interactive hidden token dialog is currently available on macOS; use `oxideswarm-tray --join-stdin` or `oxideswarm join`"
                .to_string(),
        )
    }
}

/// Prompts the user on macOS for a USB setup kit passphrase via a hidden-answer native dialog.
///
/// The static AppleScript never interpolates runtime values, and stdout is wiped after parsing.
/// Returns `Ok(None)` when the user cancels the dialog.
pub fn prompt_hidden_passphrase_dialog() -> Result<Option<RedactedPassphrase>, String> {
    #[cfg(target_os = "macos")]
    {
        const SCRIPT: &str = r#"display dialog "Enter the passphrase to unlock the OxideSwarm USB setup kit (invite.oxs):" default answer "" with title "Unlock USB Setup Kit" with hidden answer buttons {"Cancel", "Unlock"} default button "Unlock"
text returned of result"#;
        let out = Command::new("osascript")
            .args(["-e", SCRIPT])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("failed to launch macOS passphrase prompt: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("-128") || stderr.to_ascii_lowercase().contains("cancel") {
                return Ok(None);
            }
            return Err("USB kit passphrase prompt was cancelled or unavailable".to_string());
        }
        let mut raw_bytes = out.stdout;
        let parsed = match String::from_utf8(raw_bytes.clone()) {
            Ok(mut text) => {
                let res = RedactedPassphrase::parse(&text);
                let mut wipe = std::mem::take(&mut text).into_bytes();
                wipe.fill(0);
                std::hint::black_box(&wipe);
                res
            }
            Err(_) => Err("USB kit passphrase must be valid UTF-8".to_string()),
        };
        raw_bytes.fill(0);
        std::hint::black_box(&raw_bytes);
        parsed.map(Some)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(
            "interactive hidden passphrase dialog is currently available on macOS; run `oxideswarm join --invite-file <path>` in a terminal"
                .to_string(),
        )
    }
}

/// Runs `oxideswarm join` piping `token` strictly over `stdin`, never argv, and scrubbing any
/// accidental secret echo from stdout/stderr before returning.
pub fn run_join_with_token(
    cfg: &JoinExecConfig,
    token: &RedactedToken,
) -> Result<JoinOutcome, String> {
    let mut cmd = build_join_command(cfg, None);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch `{}` for join: {e}", cfg.cli_bin.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
        let mut write_err = None;
        if let Err(err) = stdin
            .write_all(token.expose_for_stdin().as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
        {
            write_err = Some(err);
        }
        drop(stdin);
        if let Some(err) = write_err {
            let _ = child.wait();
            return Err(format!(
                "failed writing join credential to child stdin: {err}"
            ));
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed waiting for join child process: {e}"))?;
    let stdout = scrub_token(&String::from_utf8_lossy(&output.stdout), token);
    let stderr = scrub_token(&String::from_utf8_lossy(&output.stderr), token);

    if output.status.success() {
        let summary = stdout.trim().to_string();
        Ok(JoinOutcome {
            kind: token.kind(),
            source: "stdin".to_string(),
            summary: if summary.is_empty() {
                "joined cluster".to_string()
            } else {
                summary
            },
        })
    } else {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("exit status {}", output.status)
        };
        Err(format!("oxideswarm join failed: {detail}"))
    }
}

/// Runs `oxideswarm join --invite-file <path>` for an encrypted USB setup kit `invite.oxs`.
///
/// When `passphrase` is `Some`, it is piped strictly over child `stdin` (never argv) and scrubbed
/// from any child stdout/stderr output. When `None`, the child inherits `stdin` so interactive or
/// piped CLI invocations can supply the passphrase directly to `oxideswarm join --invite-file`.
pub fn run_join_with_invite_file(
    cfg: &JoinExecConfig,
    invite_path: &Path,
    passphrase: Option<&RedactedPassphrase>,
) -> Result<JoinOutcome, String> {
    let meta = fs::symlink_metadata(invite_path).map_err(|e| {
        format!(
            "failed to inspect invite file {}: {e}",
            invite_path.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "refusing non-regular or symlinked invite file {}",
            invite_path.display()
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_INVITE_FILE_BYTES {
        return Err(format!(
            "invite file {} has invalid size {} bytes",
            invite_path.display(),
            meta.len()
        ));
    }

    let mut cmd = build_join_command(cfg, Some(invite_path));
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let output = if let Some(pass) = passphrase {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to launch `{}` for USB invite join: {e}",
                cfg.cli_bin.display()
            )
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            let mut write_err = None;
            if let Err(err) = stdin
                .write_all(pass.expose_for_stdin().as_bytes())
                .and_then(|()| stdin.write_all(b"\n"))
                .and_then(|()| stdin.flush())
            {
                write_err = Some(err);
            }
            drop(stdin);
            if let Some(err) = write_err {
                let _ = child.wait();
                return Err(format!(
                    "failed writing USB kit passphrase to child stdin: {err}"
                ));
            }
        }
        child
            .wait_with_output()
            .map_err(|e| format!("failed waiting for USB invite join child process: {e}"))?
    } else {
        cmd.stdin(Stdio::inherit());
        cmd.output().map_err(|e| {
            format!(
                "failed to launch `{}` for USB invite join: {e}",
                cfg.cli_bin.display()
            )
        })?
    };

    let raw_stdout = String::from_utf8_lossy(&output.stdout);
    let raw_stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = match passphrase {
        Some(pass) => scrub_passphrase(&raw_stdout, pass),
        None => raw_stdout.into_owned(),
    }
    .trim()
    .to_string();
    let stderr = match passphrase {
        Some(pass) => scrub_passphrase(&raw_stderr, pass),
        None => raw_stderr.into_owned(),
    }
    .trim()
    .to_string();

    if output.status.success() {
        Ok(JoinOutcome {
            kind: JoinInputKind::Invite,
            source: format!("usb_invite:{}", invite_path.display()),
            summary: if stdout.is_empty() {
                "joined cluster from encrypted USB invite".to_string()
            } else {
                stdout
            },
        })
    } else {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        Err(format!("oxideswarm join --invite-file failed: {detail}"))
    }
}

/// Executes first-run join from a discovered USB kit source (`invite.oxs` or `join.token`).
pub fn run_join_from_usb_source(
    cfg: &JoinExecConfig,
    source: &UsbKitSource,
    passphrase: Option<&RedactedPassphrase>,
) -> Result<JoinOutcome, String> {
    match source.kind {
        UsbKitSourceKind::EncryptedInviteFile => {
            run_join_with_invite_file(cfg, &source.path, passphrase)
        }
        UsbKitSourceKind::JoinTokenFile => {
            let (token, _) = read_join_token_file(&source.path)?;
            let mut outcome = run_join_with_token(cfg, &token)?;
            outcome.source = format!("usb_token:{}", source.path.display());
            Ok(outcome)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_token_removes_all_occurrences() {
        let (tok, _) = RedactedToken::parse("oxs1-join:abc123.deadbeef").unwrap();
        let scrubbed = scrub_token(
            "error: oxs1-join:abc123.deadbeef and again oxs1-join:abc123.deadbeef",
            &tok,
        );
        assert_eq!(scrubbed, "error: <redacted> and again <redacted>");
    }

    #[test]
    fn reader_rejects_oversized_and_invalid_utf8_without_echoing() {
        let huge = format!("oxs1-join:{}", "z".repeat(MAX_JOIN_TOKEN_BYTES + 1));
        let err = read_join_token_from_reader(huge.as_bytes()).unwrap_err();
        assert!(err.contains("maximum"));
        assert!(!err.contains("zzzz"));

        let bad_utf8 = [0xff_u8, 0xfe, 0xfd];
        let err = read_join_token_from_reader(&bad_utf8[..]).unwrap_err();
        assert!(err.contains("UTF-8"));
    }

    #[test]
    fn worker_args_explicit_auth_flags_detected() {
        assert!(worker_args_supply_explicit_auth(&[
            "--secret-file=/tmp/s".to_string()
        ]));
        assert!(worker_args_supply_explicit_auth(&[
            "--node-key".to_string(),
            "/tmp/k".to_string()
        ]));
        assert!(!worker_args_supply_explicit_auth(&[
            "--isolation".to_string(),
            "fs".to_string()
        ]));
    }

    #[test]
    fn build_join_args_forwards_production_flags_without_token() {
        let mut cfg = JoinExecConfig::for_cli(PathBuf::from("oxideswarm"), None);
        cfg.no_doctor = true;
        cfg.replace_secret = true;
        cfg.replace_master = true;
        let args = build_join_args(&cfg, Some(Path::new("/Volumes/OXS/invite.oxs")));
        assert_eq!(
            args,
            vec![
                "join",
                "--no-doctor",
                "--replace-secret",
                "--replace-master",
                "--invite-file",
                "/Volumes/OXS/invite.oxs"
            ]
        );
    }
}
