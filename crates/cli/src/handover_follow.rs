//! CLI-side master handover support: signpost startup in `oxideswarm master` (D5), authenticated
//! client follow tracking & rate limiting (D6), and config/flag/env persistence helpers.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{info, warn};

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::handover::{
    ensure_blocking_snapshot_header, HandoverRole, HandoverState, HANDOVER_REQUEST_FILE,
};
use rusty_grid_master::reaper::{consume_state_dir_request, MAX_STATE_DIR_REQUEST_BYTES};
use rusty_grid_master::server::{AuthMode, ServerConfig};
use rusty_grid_master::store::{try_acquire_state_dir_lock, StateDirLockGuard};
use rusty_grid_master::{SignpostConfig, SignpostServer};
use rusty_grid_worker::{MasterHandoverCallback, MasterHandoverEvent};

pub use rusty_grid_control::handover::{
    reset_client_follow_state_for_testing, set_default_client_handover_callback,
    with_client_handover_callback, ClientHandoverCallback, ClientHandoverEvent,
};

use crate::config::{ConfigFile, SecretSection, CLIENT_MASTER_ENV_VARS};
use crate::connect::normalize_master_addr;

/// Provenance of the master TCP address used by a CLI command or worker (design 0127 D6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MasterAddrSource {
    /// Address came from `[worker]`/`[submit]`/`[status]` in this config file.
    ConfigFile { path: PathBuf },
    /// Address came from `--master` on the command line (in-process only; print 1 line).
    CliFlag,
    /// Address came from an environment variable (in-process only; print 1 line).
    EnvVar(String),
    /// Default fallback (`127.0.0.1:8088`).
    Default,
}

static DEFAULT_CLIENT_MASTER_SOURCE: Mutex<Option<MasterAddrSource>> = Mutex::new(None);

tokio::task_local! {
    static CLIENT_MASTER_SOURCE: MasterAddrSource;
}

/// Sets the process-wide default master-address source for client commands.
pub fn set_default_client_master_addr_source(source: MasterAddrSource) {
    if let Ok(mut guard) = DEFAULT_CLIENT_MASTER_SOURCE.lock() {
        *guard = Some(source);
    }
}

/// Scopes a [`MasterAddrSource`] across an async client call (useful in tests and library calls).
pub async fn with_client_master_addr_source<F>(source: MasterAddrSource, fut: F) -> F::Output
where
    F: std::future::Future,
{
    CLIENT_MASTER_SOURCE.scope(source, fut).await
}

/// Returns the active [`MasterAddrSource`] for client handover persistence.
pub fn active_client_master_addr_source() -> MasterAddrSource {
    if let Ok(src) = CLIENT_MASTER_SOURCE.try_with(Clone::clone) {
        return src;
    }
    DEFAULT_CLIENT_MASTER_SOURCE
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or(MasterAddrSource::Default)
}

/// Determines the provenance of `oxideswarm worker`'s master address.
pub fn determine_worker_master_source(
    cli_master_present: bool,
    config_file: Option<&ConfigFile>,
) -> MasterAddrSource {
    if cli_master_present {
        return MasterAddrSource::CliFlag;
    }
    for name in ["RUSTY_GRID_MASTER_ADDR", "RUSTY_GRID_MASTER"] {
        if std::env::var(name)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return MasterAddrSource::EnvVar(name.to_string());
        }
    }
    let has_cfg_master = config_file
        .and_then(|c| c.worker.as_ref())
        .and_then(|w| w.master.as_deref())
        .is_some_and(|m| !m.trim().is_empty());
    if has_cfg_master {
        if let Some(path) = config_file.and_then(|c| c.source_path.0.clone()) {
            return MasterAddrSource::ConfigFile { path };
        }
    }
    MasterAddrSource::Default
}

/// Determines the provenance of a CLI client command's master address.
pub fn determine_client_master_source(
    config_file: Option<&ConfigFile>,
    section: SecretSection,
    master_addr: &str,
) -> MasterAddrSource {
    let cli_has_master = std::env::args_os().any(|arg| {
        let s = arg.to_string_lossy();
        s == "--master" || s.starts_with("--master=")
    });
    if cli_has_master {
        return MasterAddrSource::CliFlag;
    }
    for name in CLIENT_MASTER_ENV_VARS {
        if std::env::var(name)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            return MasterAddrSource::EnvVar((*name).to_string());
        }
    }
    let cfg_master = config_file.and_then(|c| match section {
        SecretSection::Submit => c.submit.as_ref().and_then(|s| s.target_master()),
        SecretSection::Status => c.status.as_ref().and_then(|s| s.target_master()),
        SecretSection::Worker => c.worker.as_ref().and_then(|w| w.master.clone()),
        SecretSection::Master => None,
    });
    if let Some(cm) = cfg_master {
        if normalize_master_addr(&cm) == normalize_master_addr(master_addr) {
            if let Some(path) = config_file.and_then(|c| c.source_path.0.clone()) {
                return MasterAddrSource::ConfigFile { path };
            }
        }
    }
    MasterAddrSource::Default
}

/// Builds the worker handover callback for `oxideswarm worker` (design 0127 D6).
pub fn worker_handover_callback(source: MasterAddrSource) -> MasterHandoverCallback {
    MasterHandoverCallback(Arc::new(move |ev: &MasterHandoverEvent| {
        persist_or_announce_moved_master(
            &source,
            &ev.old_master_addr,
            &ev.new_master_addr,
            ev.epoch,
        );
    }))
}

/// Updates `[worker]`, `[submit]`, and `[status]` entries matching `old_addr` in the config file
/// when `source` is [`MasterAddrSource::ConfigFile`], or prints a single actionable line when the
/// address came from a CLI flag or environment variable (design 0127 D6).
pub fn persist_or_announce_moved_master(
    source: &MasterAddrSource,
    old_addr: &str,
    new_addr: &str,
    epoch: u64,
) {
    match source {
        MasterAddrSource::ConfigFile { path } => {
            match update_config_file_master_addr(path, old_addr, new_addr) {
                Ok(true) => {
                    eprintln!(
                        "Master moved to {new_addr} (epoch {epoch}); updated {}",
                        path.display()
                    );
                }
                Ok(false) => {
                    info!(
                        master = %new_addr,
                        epoch,
                        path = %path.display(),
                        "Config file already points to moved master (or had no matching section)"
                    );
                }
                Err(e) => {
                    warn!(
                        master = %new_addr,
                        epoch,
                        path = %path.display(),
                        error = %e,
                        "Could not update config file after master move"
                    );
                    eprintln!(
                        "Master moved to {new_addr} (epoch {epoch}); could not update {} ({e}). Update master = \"{new_addr}\" by hand.",
                        path.display()
                    );
                }
            }
        }
        MasterAddrSource::CliFlag => {
            eprintln!(
                "Master moved to {new_addr} (epoch {epoch}); using it for this process. Update --master {new_addr} for future runs."
            );
        }
        MasterAddrSource::EnvVar(var) => {
            eprintln!(
                "Master moved to {new_addr} (epoch {epoch}); using it for this process. Update {var}={new_addr} for future runs."
            );
        }
        MasterAddrSource::Default => {
            eprintln!(
                "Master moved to {new_addr} (epoch {epoch}); using it for this process. Pass --master {new_addr} or update your config for future runs."
            );
        }
    }
}

/// Re-reads `path` and updates ONLY `[worker].master`, `[submit].master`, and `[status].master`
/// entries whose normalized address equals `old_addr`, replacing them with `new_addr` while never
/// touching `master_key`, `p2p_ticket`, or sections belonging to other clusters (design 0127 D6).
///
/// Returns `Ok(true)` if the file was updated, `Ok(false)` if no matching entry needed a change.
pub fn update_config_file_master_addr(
    path: &Path,
    old_addr: &str,
    new_addr: &str,
) -> rusty_grid_core::GridResult<bool> {
    let old_norm = normalize_master_addr(old_addr);
    let new_norm = normalize_master_addr(new_addr);
    if old_norm == new_norm {
        return Ok(false);
    }
    let Some(existing) = crate::join::read_config_for_plan(path)? else {
        return Ok(false);
    };
    let mut doc = existing.parse::<toml_edit::DocumentMut>().map_err(|e| {
        rusty_grid_core::GridError::Config(format!(
            "cannot parse config file '{}': {e}",
            path.display()
        ))
    })?;
    let mut changes = Vec::new();
    for section in ["worker", "submit", "status"] {
        let Some(table) = doc.get_mut(section).and_then(|v| v.as_table_mut()) else {
            continue;
        };
        let matches_old = table
            .get("master")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|current| normalize_master_addr(current) == old_norm);
        if matches_old {
            table["master"] = toml_edit::value(new_addr);
            changes.push(format!("[{section}].master"));
        }
    }
    if changes.is_empty() {
        return Ok(false);
    }
    let plan = crate::join::ConfigPlan {
        text: doc.to_string(),
        changes,
        conflicts: Vec::new(),
    };
    let _ = crate::join::apply_plan(path, Some(&existing), &plan)?;
    Ok(true)
}

/// Checks `<state_dir>/handover.json` before `oxideswarm master` opens `TaskStore` or starts
/// P2P/discovery/dashboard (design 0127 D5).
///
/// - `role: active` (or missing file / no `--state-dir`): returns `None` so normal master startup
///   proceeds.
/// - `role: incoming`: prints guidance naming `oxideswarm handover take --finish` and returns
///   `Some(ExitCode::FAILURE)`.
/// - `role: moved`: runs the TCP-only [`SignpostServer`] until shutdown signal and returns
///   `Some(ExitCode::SUCCESS)` (or `FAILURE` if bind/load fails).
pub(crate) async fn maybe_run_master_handover_guard(
    state_dir: Option<&Path>,
    server_config: &ServerConfig,
    secret: Option<&ClusterSecret>,
    auth_mode: AuthMode,
    shutdown_signals: &mut crate::cli_app::ShutdownSignals,
) -> Option<ExitCode> {
    let dir = state_dir?;
    let state = match HandoverState::load(dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Refusing to start the master: cannot load handover.json: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    match state.role {
        HandoverRole::Active => None,
        HandoverRole::Incoming => {
            eprintln!(
                "Refusing to start master on '{}': handover is incomplete (role: incoming, epoch {}).\n\
                 Run `oxideswarm handover take --finish` only if the old master showed committed or will never run as a master again.",
                dir.display(),
                state.epoch
            );
            Some(ExitCode::FAILURE)
        }
        HandoverRole::Moved => Some(
            run_moved_signpost_with_signals(
                dir,
                &state,
                server_config,
                secret,
                auth_mode,
                shutdown_signals,
            )
            .await,
        ),
    }
}

/// Runs the HAND-3 TCP-only [`SignpostServer`] on `server_config.bind_addr` for a committed
/// `role: moved` state directory until a shutdown signal arrives or a move-back commits on this
/// machine (design 0127 D5, design 0131 D6a).
///
/// Holds `<dir>/store.lock` while listening and polls `<dir>/handover.request` (same file and
/// safety checks as a running master). On a local `handover.request`, stops the signpost and
/// frees both the TCP port and `store.lock`, waits while `handover take` holds its sibling lock,
/// then either exits cleanly when `handover.json` is `active` or restarts the signpost when the
/// move-back failed before commit.
pub(crate) async fn run_moved_signpost_with_signals(
    dir: &Path,
    _initial_state: &HandoverState,
    server_config: &ServerConfig,
    secret: Option<&ClusterSecret>,
    auth_mode: AuthMode,
    shutdown_signals: &mut crate::cli_app::ShutdownSignals,
) -> ExitCode {
    loop {
        let state = match HandoverState::load(dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Refusing to start handover signpost: cannot load handover.json: {e}");
                return ExitCode::FAILURE;
            }
        };
        match state.role {
            HandoverRole::Active => {
                println!(
                    "Master moved back to this machine (epoch {}); stopping handover signpost.",
                    state.epoch
                );
                return ExitCode::SUCCESS;
            }
            HandoverRole::Incoming => {
                eprintln!(
                    "Refusing to start handover signpost on '{}': handover is incomplete (role: incoming, epoch {}).",
                    dir.display(),
                    state.epoch
                );
                return ExitCode::FAILURE;
            }
            HandoverRole::Moved => {}
        }

        // D5 crash-recovery window between commit steps (2) and (3): if the process crashed after
        // writing `handover.json = moved` and before writing the `0xFFFF_FFFF` blocking header into
        // `snapshot.bin`, finish writing and syncing the blocking header now.
        match ensure_blocking_snapshot_header(dir, state.epoch) {
            Ok(true) => {
                info!(
                    state_dir = %dir.display(),
                    epoch = state.epoch,
                    "Completed D5 handover recovery: wrote blocking 0xFFFF_FFFF header into snapshot.bin"
                );
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!(
                    "Refusing to start handover signpost: could not write blocking snapshot.bin header: {e}"
                );
                return ExitCode::FAILURE;
            }
        }

        let store_lock = match acquire_signpost_store_lock(dir, shutdown_signals).await {
            Some(Ok(guard)) => guard,
            Some(Err(e)) => {
                eprintln!("Failed to acquire state directory lock for handover signpost: {e}");
                return ExitCode::FAILURE;
            }
            None => return ExitCode::SUCCESS,
        };

        let mut signpost_cfg = match SignpostConfig::from_moved_state_dir(
            server_config.bind_addr,
            dir,
            secret.cloned(),
            auth_mode,
        ) {
            Ok(cfg) => cfg,
            Err(e) => {
                drop(store_lock);
                eprintln!("Failed to initialize handover signpost: {e}");
                return ExitCode::FAILURE;
            }
        };
        signpost_cfg.port_file = server_config.port_file.clone();
        signpost_cfg.wire_codec = server_config.wire_codec;
        signpost_cfg.max_connections = server_config.max_connections;
        signpost_cfg.max_pending_handshakes = server_config.max_pending_handshakes;

        let handle = match spawn_signpost_retrying_addr_in_use(signpost_cfg, shutdown_signals).await
        {
            Some(Ok(h)) => h,
            Some(Err(e)) => {
                drop(store_lock);
                eprintln!("Failed to start handover signpost: {e}");
                return ExitCode::FAILURE;
            }
            None => {
                drop(store_lock);
                return ExitCode::SUCCESS;
            }
        };
        println!(
            "This master moved to {} (epoch {}). Running handover signpost on {} (P2P, discovery, and queue disabled).",
            state.moved_to.join(", "),
            state.epoch,
            handle.local_addr()
        );
        println!("Run `oxideswarm handover retire` on this machine once all peers have moved.");

        let stop_for_handover_request =
            await_signpost_stop_or_handover_request(dir, shutdown_signals).await;
        handle.stop().await;
        drop(store_lock);

        if !stop_for_handover_request {
            return ExitCode::SUCCESS;
        }
        println!(
            "Handover signpost stopped cleanly for move-back; waiting for handover take to finish..."
        );
        if !wait_for_handover_take_lock_cycle(dir, shutdown_signals).await {
            return ExitCode::SUCCESS;
        }
        if HandoverState::load(dir).is_ok_and(|s| s.role == HandoverRole::Moved) {
            println!(
                "Move-back did not commit; restarting handover signpost on {}...",
                server_config.bind_addr
            );
        }
    }
}

async fn acquire_signpost_store_lock(
    dir: &Path,
    shutdown_signals: &mut crate::cli_app::ShutdownSignals,
) -> Option<rusty_grid_core::GridResult<StateDirLockGuard>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match try_acquire_state_dir_lock(dir) {
            Ok(Some(guard)) => return Some(Ok(guard)),
            Ok(None) if Instant::now() < deadline => {
                tokio::select! {
                    biased;
                    _ = shutdown_signals.wait() => return None,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
            Ok(None) => {
                return Some(Err(rusty_grid_core::GridError::Config(format!(
                    "state directory '{}' is locked by another process (store.lock)",
                    dir.display()
                ))));
            }
            Err(e) => return Some(Err(e)),
        }
    }
}

async fn await_signpost_stop_or_handover_request(
    dir: &Path,
    shutdown_signals: &mut crate::cli_app::ShutdownSignals,
) -> bool {
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = shutdown_signals.wait() => return false,
            _ = poll.tick() => {
                let dir_owned = dir.to_path_buf();
                let res = tokio::task::spawn_blocking(move || {
                    consume_state_dir_request(
                        &dir_owned,
                        HANDOVER_REQUEST_FILE,
                        MAX_STATE_DIR_REQUEST_BYTES,
                    )
                })
                .await;
                match res {
                    Ok(Ok(Some(_))) => {
                        info!(
                            state_dir = %dir.display(),
                            request_file = HANDOVER_REQUEST_FILE,
                            "Signpost received local handover.request; freeing port and store.lock"
                        );
                        return true;
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(e)) => {
                        warn!(
                            state_dir = %dir.display(),
                            request_file = HANDOVER_REQUEST_FILE,
                            error = %e,
                            "Ignoring invalid handover.request in moved state directory"
                        );
                    }
                    Err(e) => {
                        warn!(error = %e, "Signpost handover.request poll task panicked");
                    }
                }
            }
        }
    }
}

async fn wait_for_handover_take_lock_cycle(
    dir: &Path,
    shutdown_signals: &mut crate::cli_app::ShutdownSignals,
) -> bool {
    let acquire_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut saw_take_lock = false;

    while tokio::time::Instant::now() < acquire_deadline {
        if crate::handover::try_probe_take_lock_held(dir) {
            saw_take_lock = true;
            break;
        }
        if HandoverState::load(dir).is_ok_and(|s| s.role != HandoverRole::Moved) {
            return true;
        }
        tokio::select! {
            biased;
            _ = shutdown_signals.wait() => return false,
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }

    if saw_take_lock || crate::handover::try_probe_take_lock_held(dir) {
        loop {
            if !crate::handover::try_probe_take_lock_held(dir) {
                break;
            }
            tokio::select! {
                biased;
                _ = shutdown_signals.wait() => return false,
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    }
    true
}

async fn spawn_signpost_retrying_addr_in_use(
    cfg: SignpostConfig,
    shutdown_signals: &mut crate::cli_app::ShutdownSignals,
) -> Option<rusty_grid_core::GridResult<rusty_grid_master::SignpostHandle>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match SignpostServer::spawn(cfg.clone()).await {
            Ok(h) => return Some(Ok(h)),
            Err(rusty_grid_core::GridError::Io(ref io_err))
                if io_err.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline =>
            {
                tokio::select! {
                    biased;
                    _ = shutdown_signals.wait() => return None,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
            Err(e) => return Some(Err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_config_file_preserves_p2p_ticket_master_key_and_other_clusters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("oxideswarm.toml");
        let mk_a = "aa".repeat(32);
        let mk_b = "bb".repeat(32);
        // Cluster A in [worker] (bare host -> normalized to :8088) and [status];
        // Cluster B in [submit] with its own master address and master_key.
        let initial = format!(
            "[worker]\nmaster = \"192.0.2.1\"\np2p_ticket = \"node1keepme\"\nmaster_key = \"{mk_a}\"\n\n\
             [submit]\nmaster = \"198.51.100.9:8088\"\nmaster_key = \"{mk_b}\"\n\n\
             [status]\nmaster = \"192.0.2.1:8088\"\nmaster_key = \"{mk_a}\"\n"
        );
        std::fs::write(&cfg_path, initial).expect("write initial");

        let changed =
            update_config_file_master_addr(&cfg_path, "192.0.2.1:8088", "192.0.2.10:8088")
                .expect("update config");
        assert!(changed);

        let updated = std::fs::read_to_string(&cfg_path).expect("read updated");
        let doc = updated
            .parse::<toml_edit::DocumentMut>()
            .expect("valid toml");
        assert_eq!(doc["worker"]["master"].as_str(), Some("192.0.2.10:8088"));
        assert_eq!(doc["worker"]["p2p_ticket"].as_str(), Some("node1keepme"));
        assert_eq!(doc["worker"]["master_key"].as_str(), Some(mk_a.as_str()));
        assert_eq!(doc["status"]["master"].as_str(), Some("192.0.2.10:8088"));
        assert_eq!(doc["status"]["master_key"].as_str(), Some(mk_a.as_str()));
        // Cluster B's [submit] entry and master_key must be completely untouched.
        assert_eq!(doc["submit"]["master"].as_str(), Some("198.51.100.9:8088"));
        assert_eq!(doc["submit"]["master_key"].as_str(), Some(mk_b.as_str()));

        // Idempotent second call makes no further change.
        assert!(
            !update_config_file_master_addr(&cfg_path, "192.0.2.1:8088", "192.0.2.10:8088")
                .expect("idempotent")
        );
    }
}
