//! First-run cluster join from a join token, invite, or USB setup kit (`TRAY-2`/`TRAY-3`, `design 0112` D2.1).
//!
//! Security invariants (`design 0112`):
//! - Join tokens and invites are read once, never logged, never formatted in `Debug` or errors,
//!   and passed to `oxideswarm join` strictly via standard input (never CLI arguments or env vars).
//! - Membership detection and USB kit discovery fail closed on symlinks and oversized files.

use rusty_grid_core::blob::open_regular_file_nofollow;
use rusty_grid_core::fs_safety::is_link_or_reparse;
use serde::Serialize;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

/// Maximum bytes buffered from a `join` child's stdout or stderr stream.
const MAX_CHILD_STREAM_BYTES: usize = 128 * 1024;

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
    !is_link_or_reparse(&meta) && meta.is_file() && meta.len() > 0
}

fn is_real_directory(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !is_link_or_reparse(&meta) && meta.is_dir()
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
        Some(dir) if is_real_directory(dir) => (
            is_nonempty_regular_file(&dir.join("cluster.secret")),
            is_nonempty_regular_file(&dir.join("node.key")),
            is_nonempty_regular_file(&dir.join("rusty-grid.toml")),
        ),
        _ => (false, false, false),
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

fn inspect_kit_dir(dir: &Path, out: &mut Vec<UsbKitSource>) -> bool {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if is_link_or_reparse(&dir_meta) || !dir_meta.is_dir() {
        return false;
    }

    let invite_path = dir.join("invite.oxs");
    if let Ok(meta) = fs::symlink_metadata(&invite_path) {
        if !is_link_or_reparse(&meta)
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
        if !is_link_or_reparse(&meta)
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
    true
}

/// Scans `search_roots` (both directly and one subdirectory deep, for mount roots like `/Volumes`)
/// for regular, non-symlink, size-bounded USB setup kit `invite.oxs` and `join.token` files.
///
/// Results are sorted deterministically with encrypted `invite.oxs` files ahead of plaintext
/// `join.token` files.
pub fn discover_usb_kit_sources(search_roots: &[PathBuf]) -> Vec<UsbKitSource> {
    let mut found = Vec::new();
    for root in search_roots {
        if !inspect_kit_dir(root, &mut found) {
            continue;
        }
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if !is_link_or_reparse(&meta) && meta.is_dir() {
                        let _ = inspect_kit_dir(&path, &mut found);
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

/// Reads and validates a plaintext `join.token` file once, refusing symlinks, reparse points,
/// non-regular files, and oversized files without a symlink-follow TOCTOU gap.
pub fn read_join_token_file(path: &Path) -> Result<(RedactedToken, JoinInputKind), String> {
    let (file, meta) = open_regular_file_nofollow(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidInput {
            format!(
                "refusing non-regular or symlinked token file {}: {e}",
                path.display()
            )
        } else {
            format!("failed to open {}: {e}", path.display())
        }
    })?;
    if meta.len() > MAX_JOIN_TOKEN_BYTES as u64 {
        return Err(format!(
            "token file {} exceeds {MAX_JOIN_TOKEN_BYTES} bytes",
            path.display()
        ));
    }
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

/// Reads a single newline-terminated USB setup kit passphrase from `reader` without echoing it.
pub fn read_passphrase_from_reader<R: Read>(mut reader: R) -> Result<RedactedPassphrase, String> {
    let mut buf = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    while buf.len() <= MAX_PASSPHRASE_BYTES {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                buf.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                buf.fill(0);
                std::hint::black_box(&buf);
                return Err(format!("failed reading USB kit passphrase: {e}"));
            }
        }
    }
    if buf.len() > MAX_PASSPHRASE_BYTES {
        buf.fill(0);
        std::hint::black_box(&buf);
        return Err(format!(
            "USB kit passphrase exceeds maximum length of {MAX_PASSPHRASE_BYTES} bytes"
        ));
    }
    while buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let text = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(err) => {
            let mut raw = err.into_bytes();
            raw.fill(0);
            std::hint::black_box(&raw);
            return Err("USB kit passphrase must be valid UTF-8".to_string());
        }
    };
    let parsed = RedactedPassphrase::parse(&text);
    let mut wipe = text.into_bytes();
    wipe.fill(0);
    std::hint::black_box(&wipe);
    parsed
}

/// Parsed OXS-AUTH v3 fingerprint/pairing confirmation prompt emitted by `oxideswarm join`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinConfirmationPrompt {
    pub fingerprint: String,
    pub pairing_code: Option<String>,
    pub pending_id: Option<String>,
}

/// Policy governing how `oxideswarm-tray` answers an interactive v3 `[y/N]:` confirmation prompt.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum JoinConfirmMode {
    /// Display a native desktop confirmation alert showing the exact master fingerprint (and any
    /// 6-digit pairing code / pending ID) with `Cancel` as the default button.
    GuiPrompt,
    /// Approve automatically ONLY when the printed `Master key fingerprint` matches this pinned
    /// value (case-insensitively) and no admin-approval pairing code is required.
    ExpectedFingerprint(String),
    /// Decline immediately (`n\n`) without hanging when running non-interactively without a pinned
    /// fingerprint.
    #[default]
    DeclineNonInteractive,
}

/// Parses an interactive v3 confirmation prompt from accumulated `oxideswarm join` stdout.
///
/// Returns `Some` only once the child has emitted `[y/N]:` and a syntactically valid
/// `Master key fingerprint` (ASCII hex and dashes only).
pub fn parse_confirmation_prompt(stdout: &str) -> Option<JoinConfirmationPrompt> {
    if !stdout.contains("[y/N]:") {
        return None;
    }
    let after_fp = stdout.rsplit_once("Master key fingerprint: ")?.1;
    let fingerprint: String = after_fp
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
        .collect();
    let hex_count = fingerprint
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .count();
    if fingerprint.is_empty() || fingerprint.len() > 64 || hex_count < 8 {
        return None;
    }

    let pairing_code = stdout.rsplit_once("Pairing code: ").and_then(|(_, rest)| {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        (digits.len() == 6).then_some(digits)
    });

    let pending_id = stdout
        .rsplit_once("Pending enrollment ID: ")
        .and_then(|(_, rest)| {
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            (!id.is_empty() && id.len() <= 64).then_some(id)
        });

    Some(JoinConfirmationPrompt {
        fingerprint,
        pairing_code,
        pending_id,
    })
}

/// Shows a native macOS confirmation dialog displaying the validated master key fingerprint (and
/// optional pairing code / pending ID) before approving an OXS-AUTH v3 enrollment.
///
/// Arguments are passed strictly via `osascript` `argv` (never interpolated into script text) and
/// `Cancel` is the default button so accidental `Return` cannot approve a cluster.
pub fn prompt_confirmation_dialog(prompt: &JoinConfirmationPrompt) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        const SCRIPT: &str = r#"on run argv
set fp to item 1 of argv
set pairingCode to item 2 of argv
set pendingId to item 3 of argv
set msg to "Master key fingerprint: " & fp
if pairingCode is not "" then
  set msg to msg & return & "Pairing code: " & pairingCode
end if
if pendingId is not "" then
  set msg to msg & return & "Pending enrollment ID: " & pendingId
end if
set msg to msg & return & return & "WARNING: Joining a cluster lets that cluster's master and clients run tasks on this machine. Confirm that this fingerprint matches the cluster you intend to join."
display dialog msg with title "Confirm OxideSwarm Cluster Fingerprint" buttons {"Cancel", "Trust & Join"} default button "Cancel" cancel button "Cancel"
return button returned of result
end run"#;
        let out = Command::new("osascript")
            .arg("-e")
            .arg(SCRIPT)
            .arg("--")
            .arg(&prompt.fingerprint)
            .arg(prompt.pairing_code.as_deref().unwrap_or(""))
            .arg(prompt.pending_id.as_deref().unwrap_or(""))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("failed to launch macOS fingerprint confirmation dialog: {e}"))?;
        if !out.status.success() {
            return Ok(false);
        }
        let chosen = String::from_utf8_lossy(&out.stdout);
        Ok(chosen.trim() == "Trust & Join")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = prompt;
        Err(
            "interactive GUI fingerprint confirmation dialog is currently available on macOS; use `--join-confirm-fingerprint <FP>` or `oxideswarm join` in a terminal"
                .to_string(),
        )
    }
}

fn evaluate_confirmation(
    mode: &JoinConfirmMode,
    prompt: &JoinConfirmationPrompt,
) -> (bool, Option<String>) {
    match mode {
        JoinConfirmMode::GuiPrompt => match prompt_confirmation_dialog(prompt) {
            Ok(true) => (true, None),
            Ok(false) => (
                false,
                Some(format!(
                    "user declined cluster fingerprint confirmation ({})",
                    prompt.fingerprint
                )),
            ),
            Err(err) => (false, Some(err)),
        },
        JoinConfirmMode::ExpectedFingerprint(expected) => {
            if let Some(code) = &prompt.pairing_code {
                (
                    false,
                    Some(format!(
                        "invite requires interactive pairing-code approval (pairing code {code}, fingerprint {}); run interactively instead of `--join-confirm-fingerprint`",
                        prompt.fingerprint
                    )),
                )
            } else if prompt
                .fingerprint
                .eq_ignore_ascii_case(expected.trim())
            {
                (true, None)
            } else {
                (
                    false,
                    Some(format!(
                        "master key fingerprint mismatch: expected `{}`, cluster presented `{}`",
                        expected.trim(),
                        prompt.fingerprint
                    )),
                )
            }
        }
        JoinConfirmMode::DeclineNonInteractive => (
            false,
            Some(format!(
                "cluster requires confirmation for Master key fingerprint `{}`; re-run with `--join-confirm-fingerprint {}` or run `oxideswarm join` in an interactive terminal",
                prompt.fingerprint, prompt.fingerprint
            )),
        ),
    }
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
    build_join_args_with_confirm(cfg, invite_file, false)
}

/// Builds the argument list passed to `oxideswarm` for `join`, optionally enabling
/// `--confirm-on-stdin` for OXS-AUTH v3 `oxs1-invite:` stdin joins.
pub fn build_join_args_with_confirm(
    cfg: &JoinExecConfig,
    invite_file: Option<&Path>,
    confirm_on_stdin: bool,
) -> Vec<String> {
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
        } else if confirm_on_stdin {
            args.push("--confirm-on-stdin".to_string());
        }
    } else if let Some(path) = invite_file {
        args.push("--".to_string());
        args.push("--invite-file".to_string());
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn build_join_command(
    cfg: &JoinExecConfig,
    invite_file: Option<&Path>,
    confirm_on_stdin: bool,
) -> Command {
    let mut cmd = Command::new(&cfg.cli_bin);
    cmd.args(build_join_args_with_confirm(
        cfg,
        invite_file,
        confirm_on_stdin,
    ));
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
        let parsed = read_passphrase_from_reader(&raw_bytes[..]);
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

fn run_streaming_join_child(
    mut cmd: Command,
    secret_line: &str,
    secret_label: &str,
    confirm_mode: &JoinConfirmMode,
    expect_confirmation_stream: bool,
) -> Result<(std::process::ExitStatus, String, String, Option<String>), String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch `{}` for join: {e}", secret_label))?;

    let mut child_stdin = child.stdin.take();
    if let Some(stdin) = child_stdin.as_mut() {
        if let Err(err) = stdin
            .write_all(secret_line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
        {
            drop(child_stdin);
            let _ = child.wait();
            return Err(format!(
                "failed writing {secret_label} to child stdin: {err}"
            ));
        }
    }

    if !expect_confirmation_stream {
        drop(child_stdin);
        let output = child
            .wait_with_output()
            .map_err(|e| format!("failed waiting for join child process: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Ok((output.status, stdout, stderr, None));
    }

    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "join child stdout pipe unavailable".to_string())?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| "join child stderr pipe unavailable".to_string())?;

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let stdout_handle = thread::spawn(move || {
        let mut reader = child_stdout;
        let mut buf = [0u8; 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let stderr_handle = thread::spawn(move || {
        let mut reader = child_stderr;
        let mut collected = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let remaining = MAX_CHILD_STREAM_BYTES.saturating_sub(collected.len());
                    if remaining > 0 {
                        collected.extend_from_slice(&buf[..n.min(remaining)]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        collected
    });

    let mut stdout_bytes = Vec::new();
    let mut decline_note: Option<String> = None;
    for chunk in rx {
        let remaining = MAX_CHILD_STREAM_BYTES.saturating_sub(stdout_bytes.len());
        if remaining > 0 {
            stdout_bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        }
        if child_stdin.is_some() {
            let text = String::from_utf8_lossy(&stdout_bytes);
            if let Some(prompt) = parse_confirmation_prompt(&text) {
                let (approved, note) = evaluate_confirmation(confirm_mode, &prompt);
                decline_note = note;
                if let Some(mut stdin) = child_stdin.take() {
                    let reply: &[u8] = if approved { b"y\n" } else { b"n\n" };
                    let _ = stdin.write_all(reply).and_then(|()| stdin.flush());
                }
            } else if text.contains("[y/N]:") {
                decline_note = Some(
                    "declined join confirmation: child emitted an unrecognized `[y/N]:` prompt without a parseable master key fingerprint"
                        .to_string(),
                );
                if let Some(mut stdin) = child_stdin.take() {
                    let _ = stdin.write_all(b"n\n").and_then(|()| stdin.flush());
                }
            }
        }
    }

    drop(child_stdin);
    let _ = stdout_handle.join();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for join child process: {e}"))?;

    Ok((
        status,
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        String::from_utf8_lossy(&stderr_bytes).into_owned(),
        decline_note,
    ))
}

/// Runs `oxideswarm join` piping `token` strictly over `stdin`, never argv, and scrubbing any
/// accidental secret echo from stdout/stderr before returning.
pub fn run_join_with_token(
    cfg: &JoinExecConfig,
    token: &RedactedToken,
) -> Result<JoinOutcome, String> {
    run_join_with_token_and_confirm(cfg, token, &JoinConfirmMode::DeclineNonInteractive)
}

/// Runs `oxideswarm join` piping `token` strictly over `stdin`, handling interactive OXS-AUTH v3
/// fingerprint/pairing confirmations according to `confirm_mode`.
pub fn run_join_with_token_and_confirm(
    cfg: &JoinExecConfig,
    token: &RedactedToken,
    confirm_mode: &JoinConfirmMode,
) -> Result<JoinOutcome, String> {
    let is_v3_invite = token.kind() == JoinInputKind::Invite;
    let cmd = build_join_command(cfg, None, is_v3_invite);
    let (status, raw_stdout, raw_stderr, decline_note) = run_streaming_join_child(
        cmd,
        token.expose_for_stdin(),
        "join credential",
        confirm_mode,
        is_v3_invite,
    )?;

    let stdout = scrub_token(&raw_stdout, token);
    let stderr = scrub_token(&raw_stderr, token);

    if status.success() {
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
        let detail = if let Some(note) = decline_note {
            note
        } else if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("exit status {status}")
        };
        Err(format!("oxideswarm join failed: {detail}"))
    }
}

/// Runs `oxideswarm join --invite-file <path>` for an encrypted USB setup kit `invite.oxs`.
///
/// When `passphrase` is `Some`, it is piped strictly over child `stdin` (never argv) and scrubbed
/// from any child stdout/stderr output. When `None`, the child inherits `stdin`/`stdout`/`stderr`
/// so an interactive terminal user can enter the passphrase and `[y/N]` confirmation directly.
pub fn run_join_with_invite_file(
    cfg: &JoinExecConfig,
    invite_path: &Path,
    passphrase: Option<&RedactedPassphrase>,
) -> Result<JoinOutcome, String> {
    run_join_with_invite_file_and_confirm(
        cfg,
        invite_path,
        passphrase,
        &JoinConfirmMode::DeclineNonInteractive,
    )
}

/// Runs `oxideswarm join --invite-file <path>` with explicit v3 confirmation handling.
pub fn run_join_with_invite_file_and_confirm(
    cfg: &JoinExecConfig,
    invite_path: &Path,
    passphrase: Option<&RedactedPassphrase>,
    confirm_mode: &JoinConfirmMode,
) -> Result<JoinOutcome, String> {
    let meta = fs::symlink_metadata(invite_path).map_err(|e| {
        format!(
            "failed to inspect invite file {}: {e}",
            invite_path.display()
        )
    })?;
    if is_link_or_reparse(&meta) || !meta.is_file() {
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

    let mut cmd = build_join_command(cfg, Some(invite_path), false);

    if let Some(pass) = passphrase {
        let (status, raw_stdout, raw_stderr, decline_note) = run_streaming_join_child(
            cmd,
            pass.expose_for_stdin(),
            "USB kit passphrase",
            confirm_mode,
            true,
        )?;
        let stdout = scrub_passphrase(&raw_stdout, pass).trim().to_string();
        let stderr = scrub_passphrase(&raw_stderr, pass).trim().to_string();

        if status.success() {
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
            let detail = if let Some(note) = decline_note {
                note
            } else if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("exit status {status}")
            };
            Err(format!("oxideswarm join --invite-file failed: {detail}"))
        }
    } else {
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| {
                format!(
                    "failed to launch `{}` for USB invite join: {e}",
                    cfg.cli_bin.display()
                )
            })?;
        if status.success() {
            Ok(JoinOutcome {
                kind: JoinInputKind::Invite,
                source: format!("usb_invite:{}", invite_path.display()),
                summary: "joined cluster from encrypted USB invite".to_string(),
            })
        } else {
            Err(format!(
                "oxideswarm join --invite-file failed: exit status {status}"
            ))
        }
    }
}

/// Executes first-run join from a discovered USB kit source (`invite.oxs` or `join.token`).
pub fn run_join_from_usb_source(
    cfg: &JoinExecConfig,
    source: &UsbKitSource,
    passphrase: Option<&RedactedPassphrase>,
) -> Result<JoinOutcome, String> {
    run_join_from_usb_source_with_confirm(
        cfg,
        source,
        passphrase,
        &JoinConfirmMode::DeclineNonInteractive,
    )
}

/// Executes first-run join from a discovered USB kit source with explicit v3 confirmation policy.
pub fn run_join_from_usb_source_with_confirm(
    cfg: &JoinExecConfig,
    source: &UsbKitSource,
    passphrase: Option<&RedactedPassphrase>,
    confirm_mode: &JoinConfirmMode,
) -> Result<JoinOutcome, String> {
    match source.kind {
        UsbKitSourceKind::EncryptedInviteFile => {
            run_join_with_invite_file_and_confirm(cfg, &source.path, passphrase, confirm_mode)
        }
        UsbKitSourceKind::JoinTokenFile => {
            let (token, _) = read_join_token_file(&source.path)?;
            let mut outcome = run_join_with_token_and_confirm(cfg, &token, confirm_mode)?;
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
        let confirm_args = build_join_args_with_confirm(&cfg, None, true);
        assert_eq!(
            confirm_args,
            vec![
                "join",
                "--no-doctor",
                "--replace-secret",
                "--replace-master",
                "--confirm-on-stdin"
            ]
        );
    }

    #[test]
    fn parse_confirmation_prompt_handles_no_approval_and_pairing_prompts() {
        assert!(
            parse_confirmation_prompt("Master key fingerprint: 03bb-5a72-005f-b1e0\n").is_none()
        );

        let no_approval = "Master key fingerprint: 03bb-5a72-005f-b1e0\nWARNING: ...\nConfirm that this master key fingerprint (03bb-5a72-005f-b1e0) matches the cluster you intend to join [y/N]: ";
        let parsed = parse_confirmation_prompt(no_approval).expect("parse no-approval prompt");
        assert_eq!(parsed.fingerprint, "03bb-5a72-005f-b1e0");
        assert_eq!(parsed.pairing_code, None);
        assert_eq!(parsed.pending_id, None);

        let approval = "Pairing code: 482910  (Master key fingerprint: 03bb-5a72-005f-b1e0)\nPending enrollment ID: req-abc123 (waiting for admin approval)\nConfirm that the cluster admin's master shows this pairing code and fingerprint [y/N]: ";
        let parsed = parse_confirmation_prompt(approval).expect("parse approval prompt");
        assert_eq!(parsed.fingerprint, "03bb-5a72-005f-b1e0");
        assert_eq!(parsed.pairing_code.as_deref(), Some("482910"));
        assert_eq!(parsed.pending_id.as_deref(), Some("req-abc123"));
    }

    fn create_dir_link_for_test(target: &Path, link: &Path) {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).expect("create unix dir symlink");
        }
        #[cfg(windows)]
        {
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
    }

    #[test]
    fn bug78_discover_usb_kit_sources_refuses_linked_search_root_and_subdirs() {
        let base = std::env::temp_dir().join(format!("ox-tray-bug78-usb-{}", uuid::Uuid::new_v4()));
        let real_root = base.join("real_root");
        let nested = real_root.join("kit");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("join.token"), "oxs1-join:abc.def\n").unwrap();
        fs::write(nested.join("invite.oxs"), "encrypted-payload").unwrap();

        let linked_root = base.join("linked_root");
        create_dir_link_for_test(&real_root, &linked_root);

        let found = discover_usb_kit_sources(std::slice::from_ref(&linked_root));
        let _ = fs::remove_dir_all(&base);
        assert!(
            found.is_empty(),
            "linked search root must not be traversed into child subdirs; found: {found:?}"
        );
    }

    #[test]
    fn bug78_detect_membership_refuses_linked_oxideswarm_home() {
        let base =
            std::env::temp_dir().join(format!("ox-tray-bug78-home-{}", uuid::Uuid::new_v4()));
        let real_home = base.join("real_home");
        fs::create_dir_all(&real_home).unwrap();
        fs::write(real_home.join("cluster.secret"), "secret-value\n").unwrap();
        fs::write(real_home.join("node.key"), "node-key-value\n").unwrap();
        fs::write(real_home.join("rusty-grid.toml"), "ok = true\n").unwrap();

        let linked_home = base.join("linked_home");
        create_dir_link_for_test(&real_home, &linked_home);

        let status = detect_membership_in(Some(&linked_home), &[], false);
        let _ = fs::remove_dir_all(&base);
        assert!(
            !status.joined
                && !status.has_cluster_secret
                && !status.has_node_key
                && !status.has_config,
            "linked oxideswarm_home must fail closed: {status:?}"
        );
    }

    #[test]
    fn bug78_read_join_token_file_uses_nofollow_and_enforces_size_limit() {
        let base = std::env::temp_dir().join(format!("ox-tray-bug78-tok-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();

        let dir_as_token = base.join("dir_token");
        fs::create_dir_all(&dir_as_token).unwrap();
        let dir_err = read_join_token_file(&dir_as_token).unwrap_err();
        assert!(
            dir_err.contains("non-regular") || dir_err.contains("symlink"),
            "unexpected dir error: {dir_err}"
        );

        let oversized = base.join("oversized.token");
        fs::write(
            &oversized,
            format!("oxs1-join:{}", "a".repeat(MAX_JOIN_TOKEN_BYTES + 8)),
        )
        .unwrap();
        let size_err = read_join_token_file(&oversized).unwrap_err();
        assert!(
            size_err.contains("exceeds"),
            "unexpected size error: {size_err}"
        );

        let valid = base.join("valid.token");
        fs::write(&valid, "oxs1-join:abc123.deadbeef\n").unwrap();
        let (_, kind) = read_join_token_file(&valid).expect("valid token file");
        assert_eq!(kind, JoinInputKind::JoinToken);

        #[cfg(unix)]
        {
            let link = base.join("link.token");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            let link_err = read_join_token_file(&link).unwrap_err();
            assert!(
                link_err.contains("symlink") || link_err.contains("non-regular"),
                "unexpected symlink error: {link_err}"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }
}
