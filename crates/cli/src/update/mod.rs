//! Remote update CLI and core verification engine (`UPD-1`, `design 0118`).

use std::cmp::Ordering;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use rusty_grid_core::fs_safety::is_link_or_reparse;
use serde::{Deserialize, Serialize};

pub mod apply;
mod companions;
pub mod extract;
pub mod release;
pub mod test_server;
pub mod verify;

use apply::{apply_binary_swap, rollback_binary_swap, RestartAction};
use extract::{extract_verified_binary, smoke_check_binary};
use release::{
    download_to_file_and_hash, expected_asset_name, expected_exe_name, fetch_bytes,
    ReleaseMetadata, SemVer, UpdateHttpPolicy, ARCHIVE_TIMEOUT, MAX_ARCHIVE_BYTES,
    MAX_RELEASE_JSON_BYTES, MAX_SHA256SUMS_BYTES, MAX_SIG_BYTES, METADATA_TIMEOUT,
};
use verify::{
    lookup_expected_sha256, maybe_verify_gh_attestation, resolve_verifying_key,
    verify_sha256_equal, verify_sha256sums_signature,
};

/// Environment variable overriding the GitHub Releases API base URL (mirror or loopback test).
pub const UPDATE_BASE_URL_ENV: &str = "OXIDESWARM_UPDATE_BASE_URL";

/// Exit code when `oxideswarm update --check` detects a newer release.
pub const UPDATE_AVAILABLE_EXIT_CODE: u8 = 10;
/// Exit code on network/DNS/connect/timeout/HTTP 5xx transport failures (safe USB kit fallback).
pub const UPDATE_NETWORK_ERROR_EXIT_CODE: u8 = 20;
/// Exit code on signature, hash, downgrade, redirect-host, size-cap, or archive verification failure.
pub const UPDATE_VERIFY_ERROR_EXIT_CODE: u8 = 21;

/// CLI arguments for `oxideswarm update`.
#[derive(Args, Debug, Clone)]
pub struct UpdateArgs {
    /// Check for a newer release without modifying any files (exit 0 = up to date, 10 = available).
    #[arg(long, conflicts_with = "rollback")]
    pub check: bool,

    /// Target release version to install (e.g. `0.4.9`; downgrades are always refused).
    #[arg(long, value_name = "VERSION", conflicts_with = "rollback")]
    pub version: Option<String>,

    /// Proceed without interactive `[y/N]` confirmation.
    #[arg(long)]
    pub yes: bool,

    /// Restore the previous binary from `<exe>.previous`.
    #[arg(long)]
    pub rollback: bool,

    /// Skip automatic service/launcher restart after swap or rollback.
    #[arg(long)]
    pub no_restart: bool,

    /// Print machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Library-level options for running an update or check (used by CLI and tests).
#[derive(Debug, Clone)]
pub struct UpdateOptions {
    pub args: UpdateArgs,
    pub current_version: String,
    pub current_exe: Option<PathBuf>,
    pub base_url_override: Option<String>,
    pub pubkey_override: Option<[u8; 32]>,
}

/// Result report emitted by `oxideswarm update`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateReport {
    pub action: String,
    pub current_version: String,
    pub target_version: Option<String>,
    pub update_available: bool,
    pub asset_name: Option<String>,
    pub installed_path: Option<PathBuf>,
    pub previous_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_action: Option<RestartAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attestation: Option<String>,
    pub message: String,
}

/// Error categories mapped to design 0118 exit codes.
#[derive(Debug, Clone)]
pub enum UpdateError {
    Network(String),
    Verify(String),
    General(String),
}

impl UpdateError {
    pub fn exit_code(&self) -> u8 {
        match self {
            UpdateError::Network(_) => UPDATE_NETWORK_ERROR_EXIT_CODE,
            UpdateError::Verify(_) => UPDATE_VERIFY_ERROR_EXIT_CODE,
            UpdateError::General(_) => 1,
        }
    }
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::Network(m) | UpdateError::Verify(m) | UpdateError::General(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for UpdateError {}

/// Compiled target triple string matching GitHub release archive naming.
pub fn current_target_triple() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        "unknown"
    }
}

/// Whether this binary was compiled with `--features gpu-wgpu`.
pub fn is_gpu_flavour() -> bool {
    cfg!(feature = "gpu-wgpu")
}

/// Executes `oxideswarm update` from CLI arguments.
pub async fn run_update(args: UpdateArgs) -> ExitCode {
    let json_mode = args.json;
    let base_url_override = std::env::var(UPDATE_BASE_URL_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    let opts = UpdateOptions {
        args,
        current_version: env!("CARGO_PKG_VERSION").to_string(),
        current_exe: None,
        base_url_override,
        pubkey_override: None,
    };
    match run_update_with_options(opts).await {
        Ok((report, code)) => {
            if json_mode {
                if let Ok(text) = serde_json::to_string_pretty(&report) {
                    println!("{text}");
                }
            } else {
                println!("{}", report.message);
                if let Some(RestartAction::ManualHint { command }) = &report.restart_action {
                    println!("Next step: {command}");
                }
            }
            ExitCode::from(code)
        }
        Err(err) => {
            let code = err.exit_code();
            if json_mode {
                let payload = serde_json::json!({
                    "action": "error",
                    "exit_code": code,
                    "error": err.to_string(),
                });
                println!("{payload}");
            } else {
                eprintln!("oxideswarm update failed (exit {code}): {err}");
            }
            ExitCode::from(code)
        }
    }
}

/// Executes an update operation with explicit options (library entry point for CLI and tests).
pub async fn run_update_with_options(
    opts: UpdateOptions,
) -> Result<(UpdateReport, u8), UpdateError> {
    if opts.args.rollback {
        return run_rollback(&opts).await;
    }

    let current_ver = SemVer::parse(&opts.current_version)?;
    let requested_ver = match opts.args.version.as_deref() {
        Some(v) => {
            let parsed = SemVer::parse(v)?;
            if parsed < current_ver {
                return Err(UpdateError::Verify(format!(
                    "refusing downgrade from {} to {} (use --rollback to restore the previous local binary)",
                    current_ver.normalized(),
                    parsed.normalized()
                )));
            }
            Some(parsed)
        }
        None => None,
    };

    let policy = UpdateHttpPolicy::from_override(opts.base_url_override.as_deref())?;
    let endpoint = policy.release_endpoint(requested_ver.as_ref());
    let json_bytes = fetch_bytes(
        &policy,
        &endpoint,
        MAX_RELEASE_JSON_BYTES,
        METADATA_TIMEOUT,
        "application/vnd.github+json",
        false,
    )
    .await?;
    let meta: ReleaseMetadata = serde_json::from_slice(&json_bytes)
        .map_err(|e| UpdateError::Verify(format!("invalid release metadata JSON: {e}")))?;

    let target_ver = SemVer::parse(&meta.tag_name)?;
    if let Some(ref requested) = requested_ver {
        if &target_ver != requested {
            return Err(UpdateError::Verify(format!(
                "release metadata tag '{}' ({}) does not match requested version '{}'",
                meta.tag_name,
                target_ver.normalized(),
                requested.normalized()
            )));
        }
    }
    let target_norm = target_ver.normalized();
    let current_norm = current_ver.normalized();
    let target_triple = current_target_triple();
    let asset_name = expected_asset_name(&target_norm, target_triple, is_gpu_flavour())?;

    match target_ver.cmp(&current_ver) {
        Ordering::Less => {
            if opts.args.check && opts.args.version.is_none() {
                return Ok((
                    UpdateReport {
                        action: "check".into(),
                        current_version: current_norm.clone(),
                        target_version: Some(target_norm.clone()),
                        update_available: false,
                        asset_name: Some(asset_name),
                        installed_path: None,
                        previous_path: None,
                        restart_action: None,
                        attestation: None,
                        message: format!(
                            "Current build ({current_norm}) is newer than latest release ({target_norm})."
                        ),
                    },
                    0,
                ));
            }
            return Err(UpdateError::Verify(format!(
                "refusing downgrade from {current_norm} to {target_norm}"
            )));
        }
        Ordering::Equal => {
            let stale = companions::stale_note(
                &resolve_current_exe(opts.current_exe.clone())?,
                &current_norm,
            )
            .await;
            return Ok((
                UpdateReport {
                    action: if opts.args.check {
                        "check"
                    } else {
                        "up_to_date"
                    }
                    .into(),
                    current_version: current_norm.clone(),
                    target_version: Some(target_norm),
                    update_available: false,
                    asset_name: Some(asset_name),
                    installed_path: None,
                    previous_path: None,
                    restart_action: None,
                    attestation: None,
                    message: format!("Already up to date ({current_norm}).{stale}"),
                },
                0,
            ));
        }
        Ordering::Greater => {}
    }

    if opts.args.check {
        return Ok((
            UpdateReport {
                action: "check".into(),
                current_version: current_norm.clone(),
                target_version: Some(target_norm.clone()),
                update_available: true,
                asset_name: Some(asset_name.clone()),
                installed_path: None,
                previous_path: None,
                restart_action: None,
                attestation: None,
                message: format!(
                    "Update available: {current_norm} -> {target_norm} (asset: {asset_name}). Run `oxideswarm update` to install."
                ),
            },
            UPDATE_AVAILABLE_EXIT_CODE,
        ));
    }

    // Require explicit consent (`--yes` or interactive `[y/N]` prompt).
    if !opts.args.yes {
        confirm_interactive(&format!(
            "Update oxideswarm from {current_norm} to {target_norm} ({asset_name})? [y/N]: "
        ))?;
    }

    // Fail closed immediately if verifying key is unconfigured or invalid.
    let pubkey = resolve_verifying_key(&policy, opts.pubkey_override)?;

    let sums_asset = find_unique_asset(
        &meta,
        "SHA256SUMS",
        &target_norm,
        &format!("release v{target_norm} is missing SHA256SUMS asset"),
    )?;
    let sig_asset = find_unique_asset(
        &meta,
        "SHA256SUMS.sig",
        &target_norm,
        &format!("release v{target_norm} is missing SHA256SUMS.sig asset"),
    )?;
    let pkg_asset = find_unique_asset(
        &meta,
        &asset_name,
        &target_norm,
        &format!("release v{target_norm} has no matching asset '{asset_name}'"),
    )?;

    // Signature-first: fetch and verify SHA256SUMS + SHA256SUMS.sig before downloading the archive.
    let sums_bytes = fetch_bytes(
        &policy,
        &sums_asset.browser_download_url,
        MAX_SHA256SUMS_BYTES,
        METADATA_TIMEOUT,
        "text/plain, */*",
        true,
    )
    .await?;
    let sig_bytes = fetch_bytes(
        &policy,
        &sig_asset.browser_download_url,
        MAX_SIG_BYTES,
        METADATA_TIMEOUT,
        "application/octet-stream, */*",
        true,
    )
    .await?;
    verify_sha256sums_signature(&pubkey, &sums_bytes, &sig_bytes)?;
    let expected_sha256 = lookup_expected_sha256(&sums_bytes, &asset_name)?;

    // Stage into a private temporary directory (mode 0700 on Unix; auto-cleaned on drop).
    let staging = create_private_staging_dir()?;
    let archive_path = staging.path().join(&asset_name);
    let actual_sha256 = download_to_file_and_hash(
        &policy,
        &pkg_asset.browser_download_url,
        &archive_path,
        MAX_ARCHIVE_BYTES,
        ARCHIVE_TIMEOUT,
    )
    .await?;
    verify_sha256_equal(&expected_sha256, &actual_sha256, &asset_name)?;

    let attestation = maybe_verify_gh_attestation(&policy, &archive_path).await?;

    let extract_dir = staging.path().join("extracted");
    std::fs::create_dir(&extract_dir)
        .map_err(|e| UpdateError::General(format!("failed creating extraction dir: {e}")))?;
    let exe_name = expected_exe_name(target_triple);
    let staged_exe = extract_verified_binary(&archive_path, &asset_name, &extract_dir, exe_name)?;

    // Run pre-swap `<staged_exe> --version` smoke check before touching the installed binary.
    smoke_check_binary(&staged_exe, &target_norm).await?;

    let current_exe = resolve_current_exe(opts.current_exe)?;
    // The other programs go first: the last step restarts a service, which may run one of them.
    let companions = companions::replace(
        &current_exe,
        &archive_path,
        &asset_name,
        &extract_dir,
        &target_norm,
    )
    .await;
    let swap = apply_binary_swap(&current_exe, &staged_exe, opts.args.no_restart)
        .inspect_err(|_| companions.undo())?;

    Ok((
        UpdateReport {
            action: "updated".into(),
            current_version: current_norm.clone(),
            target_version: Some(target_norm.clone()),
            update_available: false,
            asset_name: Some(asset_name),
            installed_path: Some(swap.installed_path.clone()),
            previous_path: Some(swap.previous_path.clone()),
            restart_action: Some(swap.restart),
            attestation,
            message: format!(
                "Updated oxideswarm {current_norm} -> {target_norm} at '{}' (backup: '{}').{}",
                swap.installed_path.display(),
                swap.previous_path.display(),
                companions.summary("updated")
            ),
        },
        0,
    ))
}

async fn run_rollback(opts: &UpdateOptions) -> Result<(UpdateReport, u8), UpdateError> {
    let current_exe = resolve_current_exe(opts.current_exe.clone())?;
    let prev_path = apply::previous_exe_path(&current_exe);
    if !opts.args.yes {
        confirm_interactive(&format!(
            "Restore previous oxideswarm binary from '{}' onto '{}'? [y/N]: ",
            prev_path.display(),
            current_exe.display()
        ))?;
    }
    let companions = companions::restore(&current_exe).await;
    let swap = rollback_binary_swap(&current_exe, opts.args.no_restart)?;
    Ok((
        UpdateReport {
            action: "rolled_back".into(),
            current_version: opts.current_version.clone(),
            target_version: None,
            update_available: false,
            asset_name: None,
            installed_path: Some(swap.installed_path.clone()),
            previous_path: Some(swap.previous_path.clone()),
            restart_action: Some(swap.restart),
            attestation: None,
            message: format!(
                "Rolled back '{}' from '{}'.{}",
                swap.installed_path.display(),
                swap.previous_path.display(),
                companions.summary("rolled back")
            ),
        },
        0,
    ))
}

fn resolve_current_exe(explicit: Option<PathBuf>) -> Result<PathBuf, UpdateError> {
    match explicit {
        Some(p) => Ok(p),
        None => std::env::current_exe().map_err(|e| {
            UpdateError::General(format!("failed to determine current executable path: {e}"))
        }),
    }
}

const MAX_CONFIRM_LINE_BYTES: usize = 1024;

fn find_unique_asset<'a>(
    meta: &'a ReleaseMetadata,
    name: &str,
    target_norm: &str,
    missing_msg: &str,
) -> Result<&'a release::ReleaseAsset, UpdateError> {
    let mut matched: Option<&'a release::ReleaseAsset> = None;
    for asset in meta.assets.iter().filter(|a| a.name == name) {
        if let Some(prev) = matched {
            if prev.browser_download_url != asset.browser_download_url {
                return Err(UpdateError::Verify(format!(
                    "release v{target_norm} has conflicting duplicate asset entries for '{name}'"
                )));
            }
        } else {
            matched = Some(asset);
        }
    }
    matched.ok_or_else(|| UpdateError::Verify(missing_msg.to_string()))
}

struct StagingDir(PathBuf);

impl StagingDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.0) {
            if !is_link_or_reparse(&meta) && meta.is_dir() {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}

fn strip_trailing_seps(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn validate_real_staging_base(base_dir: &Path) -> Result<PathBuf, UpdateError> {
    if base_dir.as_os_str().is_empty() {
        return Err(UpdateError::General(
            "refusing empty staging base directory path".into(),
        ));
    }
    let normalized = {
        let stripped = strip_trailing_seps(base_dir);
        #[cfg(target_os = "macos")]
        if stripped == Path::new("/tmp") {
            PathBuf::from("/private/tmp")
        } else {
            stripped
        }
        #[cfg(not(target_os = "macos"))]
        {
            stripped
        }
    };
    let meta = std::fs::symlink_metadata(&normalized).map_err(|e| {
        UpdateError::General(format!(
            "failed inspecting staging base directory '{}': {e}",
            normalized.display()
        ))
    })?;
    if is_link_or_reparse(&meta) {
        return Err(UpdateError::General(format!(
            "refusing symbolic link or reparse point staging base directory '{}'",
            normalized.display()
        )));
    }
    if !meta.is_dir() {
        return Err(UpdateError::General(format!(
            "staging base path '{}' is not a directory",
            normalized.display()
        )));
    }
    Ok(normalized)
}

fn create_private_staging_dir_at(path: &Path) -> Result<StagingDir, UpdateError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|e| {
                UpdateError::General(format!(
                    "failed creating private staging directory '{}': {e}",
                    path.display()
                ))
            })?;
    }
    #[cfg(windows)]
    {
        use rusty_grid_core::private_file::{create_or_open_private_dir_all, PrivateDirOutcome};
        let outcome = create_or_open_private_dir_all(path).map_err(|e| {
            UpdateError::General(format!(
                "failed creating private staging directory '{}': {e}",
                path.display()
            ))
        })?;
        if outcome != PrivateDirOutcome::Created {
            return Err(UpdateError::General(format!(
                "refusing pre-existing staging directory '{}'",
                path.display()
            )));
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::DirBuilder::new().create(path).map_err(|e| {
            UpdateError::General(format!(
                "failed creating private staging directory '{}': {e}",
                path.display()
            ))
        })?;
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        UpdateError::General(format!(
            "failed verifying created staging directory '{}': {e}",
            path.display()
        ))
    })?;
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return Err(UpdateError::General(format!(
            "staging directory '{}' is not a real directory",
            path.display()
        )));
    }
    Ok(StagingDir(path.to_path_buf()))
}

fn create_private_staging_dir_in(base_dir: &Path) -> Result<StagingDir, UpdateError> {
    use ring::rand::{SecureRandom, SystemRandom};

    let base = validate_real_staging_base(base_dir)?;
    let rng = SystemRandom::new();
    let mut nonce = [0u8; 16];
    rng.fill(&mut nonce)
        .map_err(|_| UpdateError::General("failed generating random staging dir name".into()))?;
    let mut hex = String::with_capacity(32);
    for b in nonce {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    let path = base.join(format!("oxideswarm-update-{}-{hex}", std::process::id()));
    create_private_staging_dir_at(&path)
}

fn create_private_staging_dir() -> Result<StagingDir, UpdateError> {
    create_private_staging_dir_in(&std::env::temp_dir())
}

fn parse_confirmation_from<R: BufRead>(reader: &mut R) -> Result<(), UpdateError> {
    let mut line = String::new();
    let n = reader
        .take((MAX_CONFIRM_LINE_BYTES + 1) as u64)
        .read_line(&mut line)
        .map_err(|e| UpdateError::General(format!("failed reading confirmation: {e}")))?;
    if n > MAX_CONFIRM_LINE_BYTES {
        return Err(UpdateError::General(
            "confirmation input exceeds maximum line length".into(),
        ));
    }
    let ans = line.trim().to_ascii_lowercase();
    if ans == "y" || ans == "yes" {
        Ok(())
    } else {
        Err(UpdateError::General("update cancelled by user".into()))
    }
}

fn confirm_interactive(prompt: &str) -> Result<(), UpdateError> {
    if !io::stdin().is_terminal() {
        return Err(UpdateError::General(
            "refusing to modify binaries without an interactive terminal; re-run with `--yes`"
                .into(),
        ));
    }
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut stdin = io::stdin().lock();
    parse_confirmation_from(&mut stdin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_static_release_json(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn bug133_pinned_version_rejects_mismatched_release_tag() {
        let base_url =
            serve_static_release_json(r#"{"tag_name":"v0.4.11","html_url":"","assets":[]}"#).await;

        // 1. User pins `--version 0.4.10` from `0.4.9`, but server returns `tag_name: "v0.4.11"`.
        let err_check = run_update_with_options(UpdateOptions {
            args: UpdateArgs {
                check: true,
                version: Some("0.4.10".into()),
                yes: true,
                rollback: false,
                no_restart: true,
                json: false,
            },
            current_version: "0.4.9".into(),
            current_exe: None,
            base_url_override: Some(base_url.clone()),
            pubkey_override: Some([0x42u8; 32]),
        })
        .await
        .expect_err("pinned --version 0.4.10 must refuse release metadata for v0.4.11");
        assert_eq!(err_check.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);

        // 2. User pins `--version 0.4.12` from `0.4.11`, but server returns `tag_name: "v0.4.11"`.
        // Must fail with Verify error instead of silently reporting "Already up to date".
        let err_stale = run_update_with_options(UpdateOptions {
            args: UpdateArgs {
                check: false,
                version: Some("0.4.12".into()),
                yes: true,
                rollback: false,
                no_restart: true,
                json: false,
            },
            current_version: "0.4.11".into(),
            current_exe: None,
            base_url_override: Some(base_url),
            pubkey_override: Some([0x42u8; 32]),
        })
        .await
        .expect_err("pinned --version 0.4.12 must refuse stale release metadata for v0.4.11");
        assert_eq!(err_stale.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
    }

    #[test]
    fn bug133_find_unique_asset_rejects_conflicting_duplicate_urls() {
        let conflicting = ReleaseMetadata {
            tag_name: "v0.4.11".into(),
            html_url: String::new(),
            assets: vec![
                release::ReleaseAsset {
                    name: "SHA256SUMS".into(),
                    browser_download_url: "https://github.com/a/SHA256SUMS".into(),
                },
                release::ReleaseAsset {
                    name: "SHA256SUMS".into(),
                    browser_download_url: "https://github.com/b/SHA256SUMS".into(),
                },
            ],
        };
        let err = find_unique_asset(&conflicting, "SHA256SUMS", "0.4.11", "missing").unwrap_err();
        assert_eq!(err.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
        assert!(err.to_string().contains("conflicting duplicate"), "{err}");

        let identical = ReleaseMetadata {
            tag_name: "v0.4.11".into(),
            html_url: String::new(),
            assets: vec![
                release::ReleaseAsset {
                    name: "SHA256SUMS".into(),
                    browser_download_url: "https://github.com/a/SHA256SUMS".into(),
                },
                release::ReleaseAsset {
                    name: "SHA256SUMS".into(),
                    browser_download_url: "https://github.com/a/SHA256SUMS".into(),
                },
            ],
        };
        let ok = find_unique_asset(&identical, "SHA256SUMS", "0.4.11", "missing").unwrap();
        assert_eq!(ok.browser_download_url, "https://github.com/a/SHA256SUMS");
    }

    #[test]
    fn bug133_staging_dir_refuses_preexisting_nondir_and_link_or_junction_base() {
        let root = tempfile::tempdir().unwrap();
        let real_base = root.path().join("real_tmp");
        std::fs::create_dir(&real_base).unwrap();

        // 1. Happy path creates a fresh directory and cleans it up on drop.
        let created_path = {
            let staging = create_private_staging_dir_in(&real_base).unwrap();
            assert!(staging.path().is_dir());
            staging.path().to_path_buf()
        };
        assert!(!created_path.exists());

        // 2. Trailing separator on a real base directory still works cleanly.
        let trailing_real = PathBuf::from(format!("{}/", real_base.display()));
        let staging_trailing = create_private_staging_dir_in(&trailing_real).unwrap();
        assert!(staging_trailing.path().is_dir());
        drop(staging_trailing);

        // 3. Pre-existing directory at exact target path must be refused (not reused).
        let preexisting = real_base.join("preexisting_stage");
        std::fs::create_dir(&preexisting).unwrap();
        let err_existing = create_private_staging_dir_at(&preexisting)
            .err()
            .expect("pre-existing staging directory must be refused");
        assert!(
            !err_existing.to_string().is_empty(),
            "expected error for pre-existing staging dir"
        );

        // 4. Non-directory file as staging base must be refused.
        let regular_file = real_base.join("not_a_dir");
        std::fs::write(&regular_file, b"file").unwrap();
        let err_file = create_private_staging_dir_in(&regular_file)
            .err()
            .expect("file staging base must be refused");
        assert!(
            err_file.to_string().contains("not a directory"),
            "{err_file}"
        );

        // 5. Symlink (Unix) / NTFS junction (Windows) staging base (with and without trailing sep)
        // must be refused.
        #[cfg(unix)]
        {
            let link_base = root.path().join("link_tmp");
            std::os::unix::fs::symlink(&real_base, &link_base).unwrap();
            let err_link = create_private_staging_dir_in(&link_base)
                .err()
                .expect("symlink staging base must be refused");
            assert!(err_link.to_string().contains("symbolic link"), "{err_link}");
            let link_trailing = PathBuf::from(format!("{}/", link_base.display()));
            let err_trailing = create_private_staging_dir_in(&link_trailing)
                .err()
                .expect("trailing-sep symlink staging base must be refused");
            assert!(
                err_trailing.to_string().contains("symbolic link"),
                "{err_trailing}"
            );
        }

        #[cfg(windows)]
        {
            let junc_base = root.path().join("junc_tmp");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junc_base)
                .arg(&real_base)
                .status()
                .expect("spawn mklink /J");
            assert!(status.success(), "mklink /J must succeed on NTFS temp");
            let err_junc = create_private_staging_dir_in(&junc_base)
                .err()
                .expect("NTFS junction staging base must be refused");
            assert!(
                err_junc.to_string().contains("reparse")
                    || err_junc.to_string().contains("symbolic link"),
                "{err_junc}"
            );
            let junc_trailing = PathBuf::from(format!("{}\\", junc_base.display()));
            let err_trailing = create_private_staging_dir_in(&junc_trailing)
                .err()
                .expect("trailing-sep NTFS junction staging base must be refused");
            assert!(
                err_trailing.to_string().contains("reparse")
                    || err_trailing.to_string().contains("symbolic link"),
                "{err_trailing}"
            );
            let err_target_junc = create_private_staging_dir_at(&junc_base)
                .err()
                .expect("pre-existing NTFS junction staging target must be refused");
            assert!(!err_target_junc.to_string().is_empty());
        }
    }

    #[test]
    fn bug133_parse_confirmation_from_bounds_input_and_validates_answers() {
        let mut yes_lower = io::Cursor::new(b"y\n".as_slice());
        assert!(parse_confirmation_from(&mut yes_lower).is_ok());
        let mut yes_upper = io::Cursor::new(b"  YES \r\n".as_slice());
        assert!(parse_confirmation_from(&mut yes_upper).is_ok());

        for rejected in [b"n\n".as_slice(), b"\n".as_slice(), b"yep\n".as_slice()] {
            let mut cur = io::Cursor::new(rejected);
            assert!(parse_confirmation_from(&mut cur).is_err());
        }

        let oversized = vec![b'y'; MAX_CONFIRM_LINE_BYTES + 16];
        let mut cur = io::Cursor::new(oversized.as_slice());
        let err = parse_confirmation_from(&mut cur).unwrap_err();
        assert!(
            err.to_string().contains("maximum line length"),
            "oversized confirmation input must fail cleanly: {err}"
        );
    }
}
