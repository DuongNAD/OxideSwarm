//! Remote update CLI and core verification engine (`UPD-1`, `design 0118`).

use std::cmp::Ordering;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use serde::{Deserialize, Serialize};

pub mod apply;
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
        return run_rollback(&opts);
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
                    message: format!("Already up to date ({current_norm})."),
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

    let sums_asset = meta.find_asset("SHA256SUMS").ok_or_else(|| {
        UpdateError::Verify(format!(
            "release v{target_norm} is missing SHA256SUMS asset"
        ))
    })?;
    let sig_asset = meta.find_asset("SHA256SUMS.sig").ok_or_else(|| {
        UpdateError::Verify(format!(
            "release v{target_norm} is missing SHA256SUMS.sig asset"
        ))
    })?;
    let pkg_asset = meta.find_asset(&asset_name).ok_or_else(|| {
        UpdateError::Verify(format!(
            "release v{target_norm} has no matching asset '{asset_name}'"
        ))
    })?;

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
    let swap = apply_binary_swap(&current_exe, &staged_exe, opts.args.no_restart)?;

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
                "Updated oxideswarm {current_norm} -> {target_norm} at '{}' (backup: '{}').",
                swap.installed_path.display(),
                swap.previous_path.display()
            ),
        },
        0,
    ))
}

fn run_rollback(opts: &UpdateOptions) -> Result<(UpdateReport, u8), UpdateError> {
    let current_exe = resolve_current_exe(opts.current_exe.clone())?;
    let prev_path = apply::previous_exe_path(&current_exe);
    if !opts.args.yes {
        confirm_interactive(&format!(
            "Restore previous oxideswarm binary from '{}' onto '{}'? [y/N]: ",
            prev_path.display(),
            current_exe.display()
        ))?;
    }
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
                "Rolled back '{}' from '{}'.",
                swap.installed_path.display(),
                swap.previous_path.display()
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

struct StagingDir(PathBuf);

impl StagingDir {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_private_staging_dir() -> Result<StagingDir, UpdateError> {
    use ring::rand::{SecureRandom, SystemRandom};

    let rng = SystemRandom::new();
    let mut nonce = [0u8; 16];
    rng.fill(&mut nonce)
        .map_err(|_| UpdateError::General("failed generating random staging dir name".into()))?;
    let mut hex = String::with_capacity(32);
    for b in nonce {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    let path = std::env::temp_dir().join(format!("oxideswarm-update-{}-{hex}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| {
                UpdateError::General(format!(
                    "failed creating private staging directory '{}': {e}",
                    path.display()
                ))
            })?;
    }
    #[cfg(windows)]
    {
        rusty_grid_core::private_file::create_private_dir_all(&path).map_err(|e| {
            UpdateError::General(format!(
                "failed creating private staging directory '{}': {e}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::DirBuilder::new().create(&path).map_err(|e| {
            UpdateError::General(format!(
                "failed creating private staging directory '{}': {e}",
                path.display()
            ))
        })?;
    }
    Ok(StagingDir(path))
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
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| UpdateError::General(format!("failed reading confirmation: {e}")))?;
    let ans = line.trim().to_ascii_lowercase();
    if ans == "y" || ans == "yes" {
        Ok(())
    } else {
        Err(UpdateError::General("update cancelled by user".into()))
    }
}
