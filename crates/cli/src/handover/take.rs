//! `oxideswarm handover take` and `oxideswarm handover take --finish` (design 0127 D1–D5).

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::handover::{
    incoming_state_dir_path, now_unix_secs, validate_target_addr, HandoverNotice, HandoverRole,
    HandoverState, HANDOVER_REQUEST_FILE, HANDOVER_STATE_FILE,
};
use rusty_grid_core::noise_auth::{default_node_key_path, NodeKeypair, PublicKey};
use rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT;
use rusty_grid_master::server::members::{AuthMode, MEMBERS_FILE_NAME};
use rusty_grid_master::store::{
    peek_state_dir_snapshot, write_handover_snapshot_and_empty_journal, MIN_STORE_FORMAT_VERSION,
    STORE_FORMAT_VERSION,
};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use zeroize::Zeroize;

use crate::wordlist::PairCode;

use super::bundle::{
    apply_master_settings_to_config, available_disk_bytes, check_taker_config_state_dir,
    cold_result_path, member_store_from_bytes, prepare_members_for_taker, probe_cluster_endpoint,
    raw_bytes_blake3_hex, read_optional_regular, resolve_absolute_path, secret_bytes_blake3_hex,
    write_private_durable, TempAuthListener, TempListenerMode,
};
use super::channel::{
    connect_encrypted_data_channel, create_private_dir, discover_giver_control_addr,
    handover_bind_ip, handover_udp_port, normalize_ip, receive_blobs_until_control, recv_data_msg,
    run_taker_spake2, send_data_msg,
};
use super::protocol::{
    DataMessage, FaultInjection, FaultSide, GiverControlReply, HandoverBundle,
    HandoverMasterSettings, TakerHello, HANDOVER_CONTROL_STEP_TIMEOUT, HANDOVER_DATA_STEP_TIMEOUT,
    HANDOVER_DISCOVERY_TIMEOUT, HANDOVER_PROTOCOL_VERSION,
};

/// Internal staged metadata stored inside `<state_dir>.incoming-<epoch>` until promotion so
/// `handover take --finish` can also install `master_key.bin`, `cluster.secret`, and settings.
const STAGED_META_FILE: &str = "handover.staged_meta.json";

#[derive(Serialize, Deserialize)]
struct StagedExtraMeta {
    epoch: u64,
    p2p_key_bytes: Option<Vec<u8>>,
    cluster_secret_bytes: Option<Vec<u8>>,
    master_settings: Option<HandoverMasterSettings>,
    /// Old master's grid `host:port` persisted so `handover take --finish` can probe it first
    /// (confirming `"moved, epoch N"` automatically or refusing while active / `"moving"`).
    #[serde(default)]
    old_master_probe_addr: Option<String>,
    /// Proved grid bind address used by step 5 so `take --finish` starts the master on it.
    #[serde(default)]
    listen_addr: Option<String>,
}

impl Drop for StagedExtraMeta {
    fn drop(&mut self) {
        if let Some(ref mut v) = self.p2p_key_bytes {
            v.zeroize();
        }
        if let Some(ref mut v) = self.cluster_secret_bytes {
            v.zeroize();
        }
    }
}

/// Options controlling `handover take` (CLI and library/test entrypoints).
#[derive(Debug, Clone)]
pub struct TakeOptions {
    pub state_dir: PathBuf,
    pub p2p_key_path: Option<PathBuf>,
    pub secret_file_path: Option<PathBuf>,
    pub node_key_path: Option<PathBuf>,
    /// Optional TOML config file path where non-path `[master]` settings are persisted (D1).
    pub config_path: Option<PathBuf>,
    /// Optional explicit giver `HOST:PORT` bypassing UDP discovery.
    pub host: Option<String>,
    /// Grid listen address the new master will serve on (used in step 5 verification).
    pub listen_addr: SocketAddr,
    /// Optional explicit `HOST:PORT` to advertise to the giver for step-5 verification instead of
    /// deriving it from `listen_addr` / local socket IP.
    pub advertise_addr: Option<String>,
    /// Allow replacing an existing master state directory (renames old dir, never deletes).
    pub replace: bool,
    /// Optional explicit bind IP for UDP discovery.
    pub bind_ip_override: Option<IpAddr>,
    /// Optional explicit UDP discovery port.
    pub udp_port_override: Option<u16>,
    /// Optional explicit free-disk override (used by unit tests for step-2 disk refusal).
    pub free_disk_override: Option<u64>,
    /// How long step 7 polls the old master's port when `"committed"` does not arrive.
    pub commit_poll_timeout: Duration,
    /// Interval between step 7 fallback polls to the old master's port (D3: 1 s in CLI).
    pub commit_poll_interval: Duration,
    /// Test-only deterministic fault injection.
    pub fault: Option<FaultInjection>,
}

/// Result of a completed `handover take` (or `take --finish`).
#[derive(Debug, Clone)]
pub struct TakeOutcome {
    pub epoch: u64,
    pub state_dir: PathBuf,
    pub replaced_backup: Option<PathBuf>,
    /// Home-level cluster key files (`cluster.secret`, `master_key.bin`) renamed aside on `--replace`.
    pub replaced_key_backups: Vec<PathBuf>,
    /// Concrete local bind address proved in step 5 (or persisted for `--finish`), used to start
    /// the new master in the same process.
    pub proved_listen_addr: SocketAddr,
    #[allow(dead_code)]
    pub verified_addrs: Vec<String>,
    #[allow(dead_code)]
    pub recovered_via_old_port_poll: bool,
    pub master_settings: Option<HandoverMasterSettings>,
    /// Config file updated with `[master].state_dir` and `[master].listen`, if any.
    pub config_written: Option<PathBuf>,
}

/// Runs `handover take <code>` end-to-end (design 0127 D1–D5).
pub(crate) async fn run_take_with_hooks<OnCheck>(
    code: &PairCode,
    opts: TakeOptions,
    mut on_check_digits: OnCheck,
) -> GridResult<TakeOutcome>
where
    OnCheck: FnMut(&str),
{
    check_taker_target_state_dir(&opts.state_dir, opts.replace)?;
    check_taker_config_state_dir(opts.config_path.as_deref(), &opts.state_dir, opts.replace)?;

    let node_key = load_or_create_taker_node_key(opts.node_key_path.as_deref())?;
    let bind_ip = match opts.bind_ip_override {
        Some(ip) => ip,
        None => handover_bind_ip().map_err(GridError::Config)?,
    };
    let udp_port = match opts.udp_port_override {
        Some(p) => p,
        None => handover_udp_port().map_err(GridError::Config)?,
    };

    let ctrl_addr_str = discover_giver_control_addr(
        code,
        opts.host.as_deref(),
        udp_port,
        bind_ip,
        HANDOVER_DISCOVERY_TIMEOUT,
    )
    .await?;
    let ctrl_stream = tokio::time::timeout(
        HANDOVER_CONTROL_STEP_TIMEOUT,
        TcpStream::connect(&ctrl_addr_str),
    )
    .await
    .map_err(|_| GridError::Timeout {
        operation: format!("connect to handover giver {ctrl_addr_str}"),
        duration_secs: HANDOVER_CONTROL_STEP_TIMEOUT.as_secs(),
    })?
    .map_err(GridError::Io)?;

    if opts.fault.is_some_and(|f| f.matches(1, FaultSide::Taker)) {
        return Err(GridError::ConnectionClosed);
    }

    let local_ctrl_ip = normalize_ip(ctrl_stream.local_addr().map_err(GridError::Io)?.ip());
    let advertised = if let Some(ref explicit) = opts.advertise_addr {
        validate_target_addr(explicit).map_err(|e| GridError::Config(e.to_string()))?;
        vec![explicit.clone()]
    } else {
        build_taker_advertised_addrs(opts.listen_addr, local_ctrl_ip)
    };
    let (existing_secret_blake3, existing_p2p_key_blake3) = compute_existing_taker_key_hashes(
        opts.secret_file_path.as_deref(),
        opts.p2p_key_path.as_deref(),
    )?;
    let free_disk = opts
        .free_disk_override
        .unwrap_or_else(|| available_disk_bytes(&opts.state_dir));
    let hello = TakerHello {
        version: HANDOVER_PROTOCOL_VERSION,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        store_format_version: STORE_FORMAT_VERSION,
        min_store_format_version: MIN_STORE_FORMAT_VERSION,
        free_disk_bytes: free_disk,
        hostname: sysinfo::System::host_name().unwrap_or_else(|_| "new-master".to_string()),
        node_public_key_hex: Some(node_key.public_key().to_hex()),
        advertised_addrs: advertised,
        existing_secret_blake3,
        existing_p2p_key_blake3,
        replace: opts.replace,
        os: Some(std::env::consts::OS.to_string()),
    };

    // Step 1 & 2: SPAKE2 + receive single 32-byte handover secret after giver confirms `[y/N]`.
    let (reply, giver_ip) = run_taker_spake2(
        ctrl_stream,
        code,
        &hello,
        HANDOVER_CONTROL_STEP_TIMEOUT,
        Duration::from_secs(600),
        |digits| on_check_digits(digits),
    )
    .await?;

    if opts.fault.is_some_and(|f| f.matches(2, FaultSide::Taker)) {
        return Err(GridError::ConnectionClosed);
    }

    let (handover_secret, data_port, next_epoch, old_master_probe_addr) = match reply {
        GiverControlReply::Accepted {
            handover_secret_hex,
            data_port,
            next_epoch,
            old_master_probe_addr,
        } => {
            let sec = ClusterSecret::from_hex(&handover_secret_hex.0)?;
            (sec, data_port, next_epoch, old_master_probe_addr)
        }
        GiverControlReply::Refused { reason } => {
            return Err(GridError::Config(format!("handover refused: {reason}")));
        }
    };

    // Create `<state_dir>.incoming-<epoch>` staging directory (D3 step 3).
    let incoming_dir = incoming_state_dir_path(&opts.state_dir, next_epoch).ok_or_else(|| {
        GridError::Config(format!(
            "cannot determine staging directory for {}",
            opts.state_dir.display()
        ))
    })?;
    prepare_incoming_dir(&incoming_dir, next_epoch)?;

    let _take_lock = if opts.replace && is_moved_state_dir(&opts.state_dir) {
        Some(TakeLockGuard::acquire(&opts.state_dir)?)
    } else {
        None
    };

    let res = run_taker_data_steps(
        SocketAddr::new(giver_ip, data_port),
        &handover_secret,
        &opts,
        &incoming_dir,
        next_epoch,
        &node_key,
        old_master_probe_addr.as_deref(),
        false,
    )
    .await;

    match res {
        Ok(outcome) => Ok(outcome),
        Err(TakerStepError::CleanupIncoming(err)) => {
            let _ = fs::remove_dir_all(&incoming_dir);
            Err(err)
        }
        Err(TakerStepError::KeepIncomingForFinish(err)) => Err(err),
    }
}

/// Runs `handover take` steps 2–7 using a pre-shared 32-byte handover secret delivered via
/// `MasterMessage::PrepareTakeover` and piped on stdin (design 0131 D6, D6a).
///
/// Reuses `run_taker_data_steps_on_channel` directly (no second handover implementation).
/// Connects the encrypted data channel first so any local pre-flight refusal (non-empty state
/// directory, config mismatch, staging failure) is sent back immediately via `DataMessage::Abort`
/// instead of letting the giver wait out its 60 s accept timeout.
pub(crate) async fn run_take_with_preshared_secret(
    giver_data_addr: &str,
    handover_secret: &ClusterSecret,
    next_epoch: u64,
    old_master_probe_addr: Option<&str>,
    expected_master_pubkey: Option<PublicKey>,
    opts: TakeOptions,
) -> GridResult<TakeOutcome> {
    let data_addr = tokio::net::lookup_host(giver_data_addr)
        .await
        .map_err(GridError::Io)?
        .next()
        .ok_or_else(|| {
            GridError::Config(format!(
                "could not resolve handover giver address '{giver_data_addr}'"
            ))
        })?;

    if opts.fault.is_some_and(|f| f.matches(1, FaultSide::Taker)) {
        return Err(GridError::ConnectionClosed);
    }

    let (mut data_tx, local_data_ip) =
        connect_encrypted_data_channel(data_addr, handover_secret, HANDOVER_DATA_STEP_TIMEOUT)
            .await?;

    if opts.fault.is_some_and(|f| f.matches(2, FaultSide::Taker)) {
        return Err(GridError::ConnectionClosed);
    }

    let (node_key, hello, incoming_dir, auto_replace_moved, _take_lock) =
        match prepare_remote_taker_preflight(
            &opts,
            local_data_ip,
            next_epoch,
            expected_master_pubkey,
        ) {
            Ok(prepared) => prepared,
            Err(err) => {
                let _ = send_data_msg(
                    &mut data_tx,
                    &DataMessage::Abort {
                        reason: unwrap_error_sentence(&err),
                    },
                    HANDOVER_DATA_STEP_TIMEOUT,
                )
                .await;
                return Err(err);
            }
        };

    if let Err(err) = send_data_msg(
        &mut data_tx,
        &DataMessage::RemoteTakerHello(Box::new(hello)),
        HANDOVER_DATA_STEP_TIMEOUT,
    )
    .await
    {
        let _ = fs::remove_dir_all(&incoming_dir);
        return Err(err);
    }

    let res = run_taker_data_steps_on_channel(
        data_tx,
        local_data_ip,
        &opts,
        &incoming_dir,
        next_epoch,
        &node_key,
        old_master_probe_addr,
        auto_replace_moved,
    )
    .await;

    match res {
        Ok(outcome) => Ok(outcome),
        Err(TakerStepError::CleanupIncoming(err)) => {
            let _ = fs::remove_dir_all(&incoming_dir);
            Err(err)
        }
        Err(TakerStepError::KeepIncomingForFinish(err)) => Err(err),
    }
}

fn prepare_remote_taker_preflight(
    opts: &TakeOptions,
    local_data_ip: IpAddr,
    next_epoch: u64,
    expected_master_pubkey: Option<PublicKey>,
) -> GridResult<(
    NodeKeypair,
    TakerHello,
    PathBuf,
    bool,
    Option<TakeLockGuard>,
)> {
    let auto_replace_moved = evaluate_remote_target_state_dir(
        &opts.state_dir,
        next_epoch,
        expected_master_pubkey,
        opts.replace,
    )?;
    if check_taker_config_state_dir(opts.config_path.as_deref(), &opts.state_dir, opts.replace)
        .is_err()
    {
        return Err(GridError::Config(format!(
            "the config file on this machine points [master].state_dir to another folder; \
             update or clear [master].state_dir there before moving ({})",
            opts.state_dir.display()
        )));
    }
    let node_key = load_or_create_taker_node_key(opts.node_key_path.as_deref())?;
    let advertised = if let Some(ref explicit) = opts.advertise_addr {
        validate_target_addr(explicit).map_err(|e| GridError::Config(e.to_string()))?;
        vec![explicit.clone()]
    } else {
        build_taker_advertised_addrs(opts.listen_addr, local_data_ip)
    };
    let (existing_secret_blake3, existing_p2p_key_blake3) = compute_existing_taker_key_hashes(
        opts.secret_file_path.as_deref(),
        opts.p2p_key_path.as_deref(),
    )?;
    let free_disk = opts
        .free_disk_override
        .unwrap_or_else(|| available_disk_bytes(&opts.state_dir));
    let hello = TakerHello {
        version: HANDOVER_PROTOCOL_VERSION,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        store_format_version: STORE_FORMAT_VERSION,
        min_store_format_version: MIN_STORE_FORMAT_VERSION,
        free_disk_bytes: free_disk,
        hostname: sysinfo::System::host_name().unwrap_or_else(|_| "new-master".to_string()),
        node_public_key_hex: Some(node_key.public_key().to_hex()),
        advertised_addrs: advertised,
        existing_secret_blake3,
        existing_p2p_key_blake3,
        replace: opts.replace,
        os: Some(std::env::consts::OS.to_string()),
    };
    let take_lock = if auto_replace_moved || (opts.replace && is_moved_state_dir(&opts.state_dir)) {
        Some(TakeLockGuard::acquire(&opts.state_dir)?)
    } else {
        None
    };
    let incoming_dir = incoming_state_dir_path(&opts.state_dir, next_epoch).ok_or_else(|| {
        GridError::Config(format!(
            "cannot determine staging directory for {}",
            opts.state_dir.display()
        ))
    })?;
    prepare_incoming_dir(&incoming_dir, next_epoch)?;
    Ok((node_key, hello, incoming_dir, auto_replace_moved, take_lock))
}

enum TakerStepError {
    /// Failed before step 6 commit (or giver explicitly aborted): remove `<state_dir>.incoming-<epoch>`.
    CleanupIncoming(GridError),
    /// Connection lost after step 5 (`ReadyToVerify` sent): old master MAY have committed; keep
    /// `incoming` intact so operator can inspect and run `handover take --finish` (D3).
    KeepIncomingForFinish(GridError),
}

#[allow(clippy::too_many_arguments)]
async fn run_taker_data_steps(
    data_addr: SocketAddr,
    handover_secret: &ClusterSecret,
    opts: &TakeOptions,
    incoming_dir: &Path,
    next_epoch: u64,
    node_key: &NodeKeypair,
    old_master_probe_addr: Option<&str>,
    auto_replace_moved: bool,
) -> Result<TakeOutcome, TakerStepError> {
    let (data_tx, local_data_ip) =
        connect_encrypted_data_channel(data_addr, handover_secret, HANDOVER_DATA_STEP_TIMEOUT)
            .await
            .map_err(TakerStepError::CleanupIncoming)?;
    run_taker_data_steps_on_channel(
        data_tx,
        local_data_ip,
        opts,
        incoming_dir,
        next_epoch,
        node_key,
        old_master_probe_addr,
        auto_replace_moved,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_taker_data_steps_on_channel(
    mut data_tx: rusty_grid_core::protocol::MessageTransport<TcpStream>,
    local_data_ip: IpAddr,
    opts: &TakeOptions,
    incoming_dir: &Path,
    next_epoch: u64,
    node_key: &NodeKeypair,
    old_master_probe_addr: Option<&str>,
    auto_replace_moved: bool,
) -> Result<TakeOutcome, TakerStepError> {
    let incoming_blobs = incoming_dir.join("blobs");

    // Step 3: receive pre-copy blobs while old master keeps running.
    if opts.fault.is_some_and(|f| f.matches(3, FaultSide::Taker)) {
        return Err(TakerStepError::CleanupIncoming(GridError::ConnectionClosed));
    }
    match receive_blobs_until_control(&mut data_tx, &incoming_blobs, HANDOVER_DATA_STEP_TIMEOUT)
        .await
        .map_err(TakerStepError::CleanupIncoming)?
    {
        DataMessage::PreCopyDone => {}
        DataMessage::Abort { reason } => {
            return Err(TakerStepError::CleanupIncoming(GridError::Config(reason)));
        }
        _ => {
            return Err(TakerStepError::CleanupIncoming(GridError::HandshakeFailed(
                "expected PreCopyDone from giver".into(),
            )));
        }
    }

    // Step 4: receive delta blobs + final compacted HandoverBundle.
    if opts.fault.is_some_and(|f| f.matches(4, FaultSide::Taker)) {
        return Err(TakerStepError::CleanupIncoming(GridError::ConnectionClosed));
    }
    let bundle = match receive_blobs_until_control(
        &mut data_tx,
        &incoming_blobs,
        HANDOVER_DATA_STEP_TIMEOUT,
    )
    .await
    .map_err(TakerStepError::CleanupIncoming)?
    {
        DataMessage::InstallBundle(b) => *b,
        DataMessage::Abort { reason } => {
            return Err(TakerStepError::CleanupIncoming(GridError::Config(reason)));
        }
        _ => {
            return Err(TakerStepError::CleanupIncoming(GridError::HandshakeFailed(
                "expected InstallBundle from giver".into(),
            )));
        }
    };

    // Stage snapshot, cold results, action_cache, renamed members.json, keys, and verify store.
    let staged_creds = stage_bundle_into_incoming(incoming_dir, &bundle, node_key)
        .map_err(TakerStepError::CleanupIncoming)?;

    let allowed_v3_peer = bundle
        .step5_verify_pubkey_hex
        .as_deref()
        .map(PublicKey::from_hex)
        .transpose()
        .map_err(TakerStepError::CleanupIncoming)?;

    let replace_state_dir = opts.replace || auto_replace_moved;
    // Design 0131 D6a rule 2: if moving back onto a moved state directory whose signpost is still
    // running, ask the signpost to stop cleanly via `<state_dir>/handover.request` and wait until
    // both `store.lock` and the grid port are free before binding the step-5 verify listener.
    if replace_state_dir && is_moved_state_dir(&opts.state_dir) {
        stop_moved_signpost_if_running(&opts.state_dir, Duration::from_secs(15))
            .await
            .map_err(TakerStepError::CleanupIncoming)?;
    }

    // Bind Step 5 verify-only listener on the taker's grid port (accepts ONLY giver's probe key).
    let mut verify_listener = bind_verify_listener_stopping_signpost(
        opts.listen_addr,
        &opts.state_dir,
        replace_state_dir,
        allowed_v3_peer,
        &staged_creds,
    )
    .await
    .map_err(TakerStepError::CleanupIncoming)?;

    let bound_addr = verify_listener.addr();
    // Persist staged home-level keys, settings, old-master probe address, and concrete listen
    // address now so `handover take --finish` has everything needed even if step 6/7 disconnects.
    let staged_meta = StagedExtraMeta {
        epoch: bundle.epoch,
        p2p_key_bytes: bundle.p2p_key_bytes.clone(),
        cluster_secret_bytes: bundle.cluster_secret_bytes.clone(),
        master_settings: bundle.master_settings.clone(),
        old_master_probe_addr: old_master_probe_addr.map(str::to_string),
        listen_addr: Some(bound_addr.to_string()),
    };
    let meta_bytes = serde_json::to_vec(&staged_meta)
        .map_err(|e| TakerStepError::CleanupIncoming(GridError::from(e)))?;
    write_private_durable(&incoming_dir.join(STAGED_META_FILE), &meta_bytes)
        .map_err(|e| TakerStepError::CleanupIncoming(GridError::Io(e)))?;

    let verify_addrs = if let Some(ref explicit) = opts.advertise_addr {
        vec![explicit.clone()]
    } else {
        build_taker_advertised_addrs(bound_addr, local_data_ip)
    };

    if opts.fault.is_some_and(|f| f.matches(5, FaultSide::Taker)) {
        verify_listener.stop().await;
        return Err(TakerStepError::CleanupIncoming(GridError::ConnectionClosed));
    }

    send_data_msg(
        &mut data_tx,
        &DataMessage::ReadyToVerify {
            verify_addrs: verify_addrs.clone(),
        },
        HANDOVER_DATA_STEP_TIMEOUT,
    )
    .await
    .map_err(TakerStepError::CleanupIncoming)?;

    // From here on, the giver may commit at step 6: do NOT delete `incoming_dir` on ambiguous
    // network drop (D3: poll old port every second, or leave for `handover take --finish`).
    if opts.fault.is_some_and(|f| f.matches(6, FaultSide::Taker)) {
        // Wait until the giver's step-5 identity probe has completed so step-6 taker crash
        // deterministically exercises post-verify giver commit + taker `--finish` recovery.
        let _ = verify_listener
            .wait_for_verified(Duration::from_secs(5))
            .await;
        verify_listener.stop().await;
        return Err(TakerStepError::KeepIncomingForFinish(
            GridError::ConnectionClosed,
        ));
    }

    let mut recovered_via_poll = false;
    match recv_data_msg(&mut data_tx, HANDOVER_DATA_STEP_TIMEOUT).await {
        Ok(DataMessage::Committed { epoch }) if epoch == next_epoch => {
            if opts.fault.is_some_and(|f| f.matches(7, FaultSide::Taker)) {
                verify_listener.stop().await;
                return Err(TakerStepError::KeepIncomingForFinish(
                    GridError::ConnectionClosed,
                ));
            }
            let _ = send_data_msg(
                &mut data_tx,
                &DataMessage::AckCommitted,
                Duration::from_secs(2),
            )
            .await;
        }
        Ok(DataMessage::Abort { reason }) => {
            verify_listener.stop().await;
            let reason = if cfg!(windows)
                && reason.contains("does not answer on port")
                && !reason.contains("Windows Defender Firewall")
            {
                reason.replace("in its firewall", "in Windows Defender Firewall")
            } else {
                reason
            };
            return Err(TakerStepError::CleanupIncoming(
                GridError::ConnectionFailed(reason),
            ));
        }
        Ok(_) => {
            verify_listener.stop().await;
            return Err(TakerStepError::KeepIncomingForFinish(
                GridError::HandshakeFailed("unexpected message waiting for handover commit".into()),
            ));
        }
        Err(_) => {
            // D3: `"committed"` did not arrive; must not guess — poll the old port every second
            // for `"moved, epoch n"`.
            let confirmed = poll_old_master_for_commit(
                old_master_probe_addr,
                next_epoch,
                staged_creds
                    .master_noise_key
                    .as_ref()
                    .map(NodeKeypair::public_key),
                Some(node_key),
                staged_creds.cluster_secret.as_ref(),
                opts.commit_poll_timeout,
                opts.commit_poll_interval,
            )
            .await;
            if confirmed {
                recovered_via_poll = true;
            } else {
                verify_listener.stop().await;
                return Err(TakerStepError::KeepIncomingForFinish(GridError::Config(
                    format!(
                        "lost contact with the old master after verification; state is staged at {}. \
                         Check the old machine: if it showed 'committed' (or will never run as a master again), \
                         run `oxideswarm handover take --finish`; otherwise run `oxideswarm handover cancel`",
                        incoming_dir.display()
                    ),
                )));
            }
        }
    }

    verify_listener.stop().await;

    let promoted = promote_incoming_dir_to_active(
        incoming_dir,
        &opts.state_dir,
        bound_addr,
        next_epoch,
        replace_state_dir,
        opts.replace,
        opts.p2p_key_path.as_deref(),
        opts.secret_file_path.as_deref(),
        opts.config_path.as_deref(),
    )
    .map_err(TakerStepError::KeepIncomingForFinish)?;

    Ok(TakeOutcome {
        epoch: next_epoch,
        state_dir: promoted.abs_state_dir,
        replaced_backup: promoted.replaced_backup,
        replaced_key_backups: promoted.replaced_key_backups,
        proved_listen_addr: bound_addr,
        verified_addrs: verify_addrs,
        recovered_via_old_port_poll: recovered_via_poll,
        master_settings: promoted.master_settings,
        config_written: promoted.config_written,
    })
}

/// Promotes an interrupted `<state_dir>.incoming-<epoch>` (or in-place `role: incoming` directory)
/// (`oxideswarm handover take --finish`, design 0127 D3).
///
/// Probes the persisted `old_master_probe_addr` first when present:
/// - `"moved, epoch N"` -> proceeds without asking.
/// - Running active master or `"moving"` -> refuses (never starts a second master).
/// - Unreachable (or no address recorded) -> asks the operator `[y/N]` before promoting.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_take_finish<Confirm>(
    state_dir: &Path,
    replace: bool,
    p2p_key_path: Option<&Path>,
    secret_file_path: Option<&Path>,
    node_key_path: Option<&Path>,
    config_path: Option<&Path>,
    listen_override: Option<SocketAddr>,
    mut confirm: Confirm,
) -> GridResult<TakeOutcome>
where
    Confirm: FnMut(&str) -> GridResult<bool>,
{
    check_taker_config_state_dir(config_path, state_dir, replace)?;
    let (incoming_dir, epoch) = find_incoming_handover_dir(state_dir)?;
    let meta = read_staged_extra_meta_strict(&incoming_dir)?;

    let mut recovered_via_poll = false;
    let mut needs_confirm = true;
    if let Some(old_addr) = meta
        .as_ref()
        .and_then(|m| m.old_master_probe_addr.as_deref())
    {
        let master_noise_pub = NodeKeypair::load_file(&incoming_dir.join("master_noise.key"))
            .ok()
            .map(|kp| *kp.public_key());
        let node_key = load_taker_node_key_if_present(node_key_path);
        let cluster_secret = meta
            .as_ref()
            .and_then(|m| m.cluster_secret_bytes.as_deref())
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .and_then(|s| ClusterSecret::from_hex(s.trim()).ok());

        match probe_cluster_endpoint(
            old_addr,
            master_noise_pub.as_ref(),
            node_key.as_ref(),
            cluster_secret.as_ref(),
            Duration::from_secs(3),
        )
        .await
        {
            Ok(Some(HandoverNotice::Moved(notice))) if notice.epoch == epoch => {
                recovered_via_poll = true;
                needs_confirm = false;
            }
            Ok(Some(HandoverNotice::Moved(notice))) => {
                return Err(GridError::Config(format!(
                    "old master at {old_addr} reports moved at epoch {}, which does not match staged epoch {epoch}; refusing --finish",
                    notice.epoch
                )));
            }
            Ok(Some(HandoverNotice::Moving)) => {
                return Err(GridError::Config(format!(
                    "old master at {old_addr} is still mid-handover (`moving`); refusing --finish to prevent two masters"
                )));
            }
            Ok(None) => {
                return Err(GridError::Config(format!(
                    "old master at {old_addr} is still running as an active master; refusing --finish to prevent split-brain (two masters). Run `oxideswarm handover cancel` to discard the staged state."
                )));
            }
            Err(_) => {
                // Old master is unreachable: fall through to operator confirmation.
            }
        }
    }

    if needs_confirm {
        let prompt = format!(
            "Finish staged handover at {} (epoch {epoch})?\n  \
             Only continue if the old machine showed 'committed', or it will never run as a master again.\n  \
             Continue? [y/N] ",
            incoming_dir.display()
        );
        if !confirm(&prompt)? {
            return Err(GridError::Config(
                "handover take --finish cancelled by operator".into(),
            ));
        }
    }

    let persisted_listen = listen_override
        .filter(|sa| sa.port() != 0)
        .or_else(|| {
            meta.as_ref()
                .and_then(|m| m.listen_addr.as_deref())
                .and_then(|s| s.parse::<SocketAddr>().ok())
                .filter(|sa| sa.port() != 0)
        })
        .unwrap_or_else(|| "0.0.0.0:8088".parse().expect("valid default socket addr"));

    let _take_lock = if replace && is_moved_state_dir(state_dir) {
        let guard = TakeLockGuard::acquire(state_dir)?;
        stop_moved_signpost_if_running(state_dir, Duration::from_secs(15)).await?;
        Some(guard)
    } else {
        None
    };

    let promoted = promote_incoming_dir_to_active(
        &incoming_dir,
        state_dir,
        persisted_listen,
        epoch,
        replace,
        replace,
        p2p_key_path,
        secret_file_path,
        config_path,
    )?;

    Ok(TakeOutcome {
        epoch,
        state_dir: promoted.abs_state_dir,
        replaced_backup: promoted.replaced_backup,
        replaced_key_backups: promoted.replaced_key_backups,
        proved_listen_addr: persisted_listen,
        verified_addrs: Vec::new(),
        recovered_via_old_port_poll: recovered_via_poll,
        master_settings: promoted.master_settings,
        config_written: promoted.config_written,
    })
}

/// Locates either an in-place `role: incoming` state directory or the newest sibling
/// `<state_dir>.incoming-<epoch>` directory.
pub(crate) fn find_incoming_handover_dir(state_dir: &Path) -> GridResult<(PathBuf, u64)> {
    if state_dir.is_dir() {
        if let Ok(st) = HandoverState::load(state_dir) {
            if st.role == HandoverRole::Incoming {
                return Ok((state_dir.to_path_buf(), st.epoch));
            }
        }
    }
    let dirs = list_sibling_incoming_dirs(state_dir)?;
    dirs.into_iter().max_by_key(|(_, ep)| *ep).ok_or_else(|| {
        GridError::Config(format!(
            "no staged incoming handover found for {}",
            state_dir.display()
        ))
    })
}

/// Lists all sibling `<name>.incoming-<epoch>` directories beside `state_dir`.
pub(crate) fn list_sibling_incoming_dirs(state_dir: &Path) -> GridResult<Vec<(PathBuf, u64)>> {
    let Some(name) = state_dir.file_name().map(|n| n.to_string_lossy()) else {
        return Ok(Vec::new());
    };
    let parent = state_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let prefix = format!("{name}.incoming-");
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(parent) else {
        return Ok(found);
    };
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if let Some(rest) = fname.strip_prefix(&prefix) {
            if let Ok(epoch) = rest.parse::<u64>() {
                let p = entry.path();
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if !is_link_or_reparse(&m) && m.is_dir() {
                        found.push((p, epoch));
                    }
                }
            }
        }
    }
    Ok(found)
}

fn unwrap_error_sentence(err: &GridError) -> String {
    let raw = err.to_string();
    let mut s = raw.trim();
    const PREFIXES: &[&str] = &[
        "Error: ",
        "Configuration error: ",
        "Connection failed: ",
        "Storage error: ",
        "Authentication failed: ",
        "Handshake failed: ",
    ];
    loop {
        let mut stripped = false;
        for prefix in PREFIXES {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim_start();
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }
    s.to_string()
}

pub(crate) fn handover_take_lock_path(state_dir: &Path) -> Option<PathBuf> {
    let name = state_dir.file_name()?.to_string_lossy();
    if name.is_empty() {
        return None;
    }
    let parent = state_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Some(parent.join(format!("{name}.take.lock")))
}

/// Exclusive sibling lock `<state_dir_name>.take.lock` held outside both `state_dir` and
/// `incoming_dir` so neither directory has open handles during Windows `fs::rename` while a
/// stepped-aside signpost waits for `handover take` to finish or roll back (design 0131 D6a).
struct TakeLockGuard {
    file: Option<fs::File>,
    path: PathBuf,
}

impl TakeLockGuard {
    fn acquire(state_dir: &Path) -> GridResult<Self> {
        let path = handover_take_lock_path(state_dir).ok_or_else(|| {
            GridError::Config(format!(
                "cannot determine move-back lock path for {}",
                state_dir.display()
            ))
        })?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent).map_err(GridError::Io)?;
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if is_link_or_reparse(&meta) || !meta.is_file() {
                return Err(GridError::Storage(format!(
                    "refusing non-regular or linked handover lock file {}",
                    path.display()
                )));
            }
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(&path).map_err(GridError::Io)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file: Some(file),
                path,
            }),
            Err(std::fs::TryLockError::WouldBlock) => Err(GridError::Config(
                "another handover take is already running on this machine".into(),
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(GridError::Io(e)),
        }
    }
}

impl Drop for TakeLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
            drop(file);
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Non-blocking probe returning `true` iff `<state_dir_name>.take.lock` is currently exclusively
/// locked by an in-flight `handover take` process (design 0131 D6a).
pub(crate) fn try_probe_take_lock_held(state_dir: &Path) -> bool {
    let Some(path) = handover_take_lock_path(state_dir) else {
        return false;
    };
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return false;
    };
    if is_link_or_reparse(&meta) || !meta.is_file() {
        return false;
    }
    let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

fn try_probe_store_lock_held(state_dir: &Path) -> bool {
    let lock_path = state_dir.join("store.lock");
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

fn is_moved_state_dir(state_dir: &Path) -> bool {
    let state_file = state_dir.join(HANDOVER_STATE_FILE);
    fs::symlink_metadata(&state_file).is_ok_and(|m| !is_link_or_reparse(&m) && m.is_file())
        && HandoverState::load(state_dir).is_ok_and(|s| s.role == HandoverRole::Moved)
}

async fn stop_moved_signpost_if_running(
    state_dir: &Path,
    stop_timeout: Duration,
) -> GridResult<()> {
    if !try_probe_store_lock_held(state_dir) {
        return Ok(());
    }
    let req_path = state_dir.join(HANDOVER_REQUEST_FILE);
    write_private_durable(&req_path, b"handover\n").map_err(GridError::Io)?;
    let deadline = Instant::now() + stop_timeout;
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if !try_probe_store_lock_held(state_dir) {
            let _ = fs::remove_file(&req_path);
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = fs::remove_file(&req_path);
            return Err(GridError::Timeout {
                operation: "wait for handover signpost on target machine to stop cleanly".into(),
                duration_secs: stop_timeout.as_secs(),
            });
        }
    }
}

async fn bind_verify_listener_stopping_signpost(
    listen_addr: SocketAddr,
    state_dir: &Path,
    replace_state_dir: bool,
    allowed_v3_peer: Option<PublicKey>,
    staged_creds: &StagedAuthCreds,
) -> GridResult<TempAuthListener> {
    let allow_retry = replace_state_dir && is_moved_state_dir(state_dir);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut requested = false;
    loop {
        match TempAuthListener::bind(
            listen_addr,
            TempListenerMode::VerifyOnly { allowed_v3_peer },
            staged_creds.master_noise_key.clone(),
            Arc::clone(&staged_creds.members),
            staged_creds.cluster_secret.clone(),
            staged_creds.auth_mode,
        )
        .await
        {
            Ok(listener) => return Ok(listener),
            Err(GridError::Io(ref io_err))
                if allow_retry
                    && io_err.kind() == std::io::ErrorKind::AddrInUse
                    && Instant::now() < deadline =>
            {
                if !requested {
                    let req_path = state_dir.join(HANDOVER_REQUEST_FILE);
                    let _ = write_private_durable(&req_path, b"handover\n");
                    requested = true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => {
                if requested {
                    let _ = fs::remove_file(state_dir.join(HANDOVER_REQUEST_FILE));
                }
                return Err(e);
            }
        }
    }
}

/// Evaluates an existing target state directory for remote handover (`--pre-shared-secret-stdin`,
/// design 0131 D6a rules 1 & 4).
///
/// Returns `Ok(true)` (`auto_replace_moved`) ONLY when ALL of the following hold:
/// - `state_dir` is a non-empty real directory (not a symlink/reparse point),
/// - `handover.json` is a readable regular non-link file with `role: moved`,
/// - `state.epoch < next_epoch`, and
/// - `master_noise.key` is a readable regular non-link file whose public key matches the
///   worker session's pinned `expected_master_pubkey`.
///
/// Everything else (active, incoming, equal/higher epoch, foreign cluster, missing/unreadable
/// `handover.json`, other files) is refused with an actionable sentence never naming `--replace`.
pub(crate) fn evaluate_remote_target_state_dir(
    state_dir: &Path,
    next_epoch: u64,
    expected_master_pubkey: Option<PublicKey>,
    replace: bool,
) -> GridResult<bool> {
    rusty_grid_core::private_file::ensure_volume_keeps_permissions(state_dir, "state directory")
        .map_err(GridError::Config)?;
    if !state_dir.exists() {
        return Ok(false);
    }
    let meta = fs::symlink_metadata(state_dir).map_err(GridError::Io)?;
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return Err(GridError::Config(format!(
            "target state directory {} is a link or not a directory",
            state_dir.display()
        )));
    }
    let has_any_entry = fs::read_dir(state_dir)
        .map_err(GridError::Io)?
        .next()
        .is_some();
    if !has_any_entry || replace {
        return Ok(false);
    }

    let state_file = state_dir.join(HANDOVER_STATE_FILE);
    let state_file_regular =
        fs::symlink_metadata(&state_file).is_ok_and(|m| !is_link_or_reparse(&m) && m.is_file());
    if !state_file_regular {
        return Err(GridError::Config(format!(
            "the folder for the master on this machine is not empty: {}",
            state_dir.display()
        )));
    }
    let Ok(state) = HandoverState::load(state_dir) else {
        return Err(GridError::Config(format!(
            "the folder for the master on this machine is not empty: {}",
            state_dir.display()
        )));
    };
    match state.role {
        HandoverRole::Active => {
            return Err(GridError::Config(format!(
                "the folder for the master on this machine already holds an active master: {}",
                state_dir.display()
            )));
        }
        HandoverRole::Incoming => {
            return Err(GridError::Config(
                "the folder for the master on this machine has an unfinished handover; run `oxideswarm handover cancel` there"
                    .to_string(),
            ));
        }
        HandoverRole::Moved => {}
    }
    let Some(expected_pk) = expected_master_pubkey else {
        return Err(GridError::Config(
            "this machine still holds the state of an earlier move; run `oxideswarm handover retire` there"
                .to_string(),
        ));
    };
    let key_path = state_dir.join("master_noise.key");
    let key_regular =
        fs::symlink_metadata(&key_path).is_ok_and(|m| !is_link_or_reparse(&m) && m.is_file());
    if !key_regular {
        return Err(GridError::Config(
            "this machine holds state from another cluster; run `oxideswarm handover retire` there"
                .to_string(),
        ));
    }
    let Ok(existing_kp) = NodeKeypair::load_file(&key_path) else {
        return Err(GridError::Config(
            "this machine holds state from another cluster; run `oxideswarm handover retire` there"
                .to_string(),
        ));
    };
    if *existing_kp.public_key() != expected_pk {
        return Err(GridError::Config(
            "this machine holds state from another cluster; run `oxideswarm handover retire` there"
                .to_string(),
        ));
    }
    if state.epoch >= next_epoch {
        return Err(GridError::Config(format!(
            "this machine still holds state from an equal or newer move (epoch {}); run `oxideswarm handover retire` there",
            state.epoch
        )));
    }
    Ok(true)
}

fn check_taker_target_state_dir(state_dir: &Path, replace: bool) -> GridResult<()> {
    rusty_grid_core::private_file::ensure_volume_keeps_permissions(state_dir, "state directory")
        .map_err(GridError::Config)?;
    if !state_dir.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(state_dir).map_err(GridError::Io)?;
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return Err(GridError::Config(format!(
            "target state directory {} is a link or not a directory",
            state_dir.display()
        )));
    }
    let has_master_state = [
        "snapshot.bin",
        "journal.bin",
        "master_noise.key",
        MEMBERS_FILE_NAME,
        HANDOVER_STATE_FILE,
    ]
    .iter()
    .any(|name| state_dir.join(name).exists());
    let has_any_entry = fs::read_dir(state_dir)
        .map_err(GridError::Io)?
        .next()
        .is_some();
    if !replace && (has_master_state || has_any_entry) {
        if has_master_state {
            return Err(GridError::Config(format!(
                "state directory {} already belongs to another master; pass --replace to rename the old directory aside (it is never deleted)",
                state_dir.display()
            )));
        }
        return Err(GridError::Config(format!(
            "target state directory {} is not empty; pass --replace to rename it aside (it is never deleted)",
            state_dir.display()
        )));
    }
    Ok(())
}

fn load_taker_node_key_if_present(explicit: Option<&Path>) -> Option<NodeKeypair> {
    if let Some(p) = explicit {
        return NodeKeypair::load_file(p).ok();
    }
    default_node_key_path().and_then(|p| NodeKeypair::load_file(&p).ok())
}

fn compute_existing_taker_key_hashes(
    secret_file_path: Option<&Path>,
    p2p_key_path: Option<&Path>,
) -> GridResult<(Option<String>, Option<String>)> {
    let secret_dst = secret_file_path
        .map(Path::to_path_buf)
        .or_else(ClusterSecret::default_path);
    let p2p_dst = p2p_key_path
        .map(Path::to_path_buf)
        .or_else(rusty_grid_master::server::default_master_key_file);

    let secret_hash = match secret_dst.as_deref() {
        Some(p) => read_optional_regular(p, 64 * 1024)?.map(|b| secret_bytes_blake3_hex(&b)),
        None => None,
    };
    let p2p_hash = match p2p_dst.as_deref() {
        Some(p) => read_optional_regular(p, 64 * 1024)?.map(|b| raw_bytes_blake3_hex(&b)),
        None => None,
    };
    Ok((secret_hash, p2p_hash))
}

fn read_staged_extra_meta_strict(dir: &Path) -> GridResult<Option<StagedExtraMeta>> {
    let meta_path = dir.join(STAGED_META_FILE);
    let Some(raw) = read_optional_regular(&meta_path, 16 * 1024 * 1024)? else {
        return Ok(None);
    };
    let meta = serde_json::from_slice::<StagedExtraMeta>(&raw).map_err(|e| {
        GridError::Storage(format!(
            "cannot parse staged handover metadata {}: {e} (file kept intact)",
            meta_path.display()
        ))
    })?;
    Ok(Some(meta))
}

fn load_or_create_taker_node_key(explicit: Option<&Path>) -> GridResult<NodeKeypair> {
    if let Some(p) = explicit {
        return NodeKeypair::load_or_generate_file(p).map(|(kp, _)| kp);
    }
    if let Some(p) = default_node_key_path() {
        return NodeKeypair::load_or_generate_file(&p).map(|(kp, _)| kp);
    }
    NodeKeypair::generate()
}

fn prepare_incoming_dir(incoming_dir: &Path, epoch: u64) -> GridResult<()> {
    if incoming_dir.exists() {
        let meta = fs::symlink_metadata(incoming_dir).map_err(GridError::Io)?;
        if is_link_or_reparse(&meta) || !meta.is_dir() {
            return Err(GridError::Storage(format!(
                "refusing non-directory or link at {}",
                incoming_dir.display()
            )));
        }
        fs::remove_dir_all(incoming_dir).map_err(GridError::Io)?;
    }
    create_private_dir(incoming_dir).map_err(GridError::Io)?;
    HandoverState::incoming(epoch, now_unix_secs())
        .save(incoming_dir)
        .map_err(|e| GridError::Storage(format!("cannot write incoming handover.json: {e}")))
}

struct StagedAuthCreds {
    master_noise_key: Option<NodeKeypair>,
    members: Arc<rusty_grid_master::server::MemberStore>,
    cluster_secret: Option<ClusterSecret>,
    auth_mode: AuthMode,
}

fn stage_bundle_into_incoming(
    incoming_dir: &Path,
    bundle: &HandoverBundle,
    taker_node_key: &NodeKeypair,
) -> GridResult<StagedAuthCreds> {
    // 1. Validate revoked_keys & rename old machine's `local-host` (D1 + D5).
    let prepared_members = match bundle.members_json.as_deref() {
        Some(raw) => Some(prepare_members_for_taker(
            raw,
            &bundle.old_hostname,
            Some(taker_node_key.public_key()),
        )?),
        None => None,
    };

    // 2. Write snapshot.bin + empty journal.bin and verify readability.
    let snapshot: rusty_grid_master::store::SnapshotImage =
        serde_json::from_slice(&bundle.snapshot_json)
            .map_err(|e| GridError::Storage(format!("invalid snapshot JSON in bundle: {e}")))?;
    write_handover_snapshot_and_empty_journal(incoming_dir, &snapshot)?;
    let verified_snap = peek_state_dir_snapshot(incoming_dir)?;
    if verified_snap.tasks.len() != snapshot.tasks.len() {
        return Err(GridError::Storage(
            "staged handover snapshot task count verification failed".into(),
        ));
    }

    // 3. Write cold results, action_cache.json, members.json, and master_noise.key.
    for cold in &bundle.cold_results {
        let path = cold_result_path(incoming_dir, &cold.task_id);
        write_private_durable(&path, &cold.bytes).map_err(GridError::Io)?;
    }
    if let Some(ref cache_bytes) = bundle.action_cache_json {
        write_private_durable(
            &incoming_dir.join(rusty_grid_master::action_cache::ACTION_CACHE_FILE),
            cache_bytes,
        )
        .map_err(GridError::Io)?;
    }
    if let Some(ref mem_bytes) = prepared_members {
        write_private_durable(&incoming_dir.join(MEMBERS_FILE_NAME), mem_bytes)
            .map_err(GridError::Io)?;
    }
    let master_noise_key = if let Some(ref mk_bytes) = bundle.master_noise_key_bytes {
        let mk_path = incoming_dir.join("master_noise.key");
        write_private_durable(&mk_path, mk_bytes).map_err(GridError::Io)?;
        Some(NodeKeypair::load_file(&mk_path)?)
    } else {
        None
    };

    let cluster_secret = match bundle.cluster_secret_bytes.as_deref() {
        Some(raw) => {
            let text = std::str::from_utf8(raw)
                .map_err(|_| GridError::Config("invalid UTF-8 cluster.secret in bundle".into()))?;
            Some(ClusterSecret::from_hex(text.trim())?)
        }
        None => None,
    };

    let members = member_store_from_bytes(
        prepared_members.as_deref(),
        Some(*taker_node_key.public_key()),
    );
    let auth_mode = match (master_noise_key.is_some(), cluster_secret.is_some()) {
        (true, true) => AuthMode::Both,
        (true, false) => AuthMode::Members,
        (false, true) => AuthMode::Secret,
        (false, false) => AuthMode::Both,
    };
    Ok(StagedAuthCreds {
        master_noise_key,
        members,
        cluster_secret,
        auth_mode,
    })
}

async fn poll_old_master_for_commit(
    old_addr: Option<&str>,
    expected_epoch: u64,
    master_noise_pub: Option<&rusty_grid_core::noise_auth::PublicKey>,
    node_key: Option<&NodeKeypair>,
    cluster_secret: Option<&ClusterSecret>,
    timeout: Duration,
    interval: Duration,
) -> bool {
    let Some(addr) = old_addr else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(HandoverNotice::Moved(notice))) = probe_cluster_endpoint(
            addr,
            master_noise_pub,
            node_key,
            cluster_secret,
            Duration::from_secs(2),
        )
        .await
        {
            if notice.epoch == expected_epoch {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(interval).await;
    }
}

#[derive(Debug)]
struct PromoteResult {
    abs_state_dir: PathBuf,
    replaced_backup: Option<PathBuf>,
    replaced_key_backups: Vec<PathBuf>,
    master_settings: Option<HandoverMasterSettings>,
    config_written: Option<PathBuf>,
}

fn check_home_key_install_allowed(
    dst: &Path,
    incoming_bytes: Option<&[u8]>,
    is_secret: bool,
    replace: bool,
) -> GridResult<()> {
    let Some(existing) = read_optional_regular(dst, 64 * 1024)? else {
        return Ok(());
    };
    let same = match incoming_bytes {
        Some(incoming) if is_secret => {
            secret_bytes_blake3_hex(&existing) == secret_bytes_blake3_hex(incoming)
        }
        Some(incoming) => existing == incoming,
        // Incoming cluster has NO key of this kind, so any existing file on taker belongs to
        // another cluster and must never be adopted silently.
        None => false,
    };
    if same || replace {
        return Ok(());
    }
    Err(GridError::Config(format!(
        "{} already holds a key from another cluster; pass --replace to rename it aside (it is never overwritten or deleted)",
        dst.display()
    )))
}

fn install_or_clear_home_key_file(
    dst: &Path,
    incoming_bytes: Option<&[u8]>,
    is_secret: bool,
    replace: bool,
) -> GridResult<Option<PathBuf>> {
    let mut backup = None;
    if let Some(existing) = read_optional_regular(dst, 64 * 1024)? {
        let same = match incoming_bytes {
            Some(incoming) if is_secret => {
                secret_bytes_blake3_hex(&existing) == secret_bytes_blake3_hex(incoming)
            }
            Some(incoming) => existing == incoming,
            None => false,
        };
        if same {
            return Ok(None);
        }
        if !replace {
            return Err(GridError::Config(format!(
                "{} already holds a key from another cluster; pass --replace to rename it aside (it is never overwritten or deleted)",
                dst.display()
            )));
        }
        let renamed = build_replaced_backup_path(dst)?;
        fs::rename(dst, &renamed).map_err(GridError::Io)?;
        backup = Some(renamed);
    }
    if let Some(incoming) = incoming_bytes {
        write_private_durable(dst, incoming).map_err(GridError::Io)?;
    }
    Ok(backup)
}

#[allow(clippy::too_many_arguments)]
fn promote_incoming_dir_to_active(
    incoming_dir: &Path,
    state_dir: &Path,
    listen_addr: SocketAddr,
    epoch: u64,
    replace_state_dir: bool,
    replace_keys_and_config: bool,
    p2p_key_path: Option<&Path>,
    secret_file_path: Option<&Path>,
    config_path: Option<&Path>,
) -> GridResult<PromoteResult> {
    // Parse staged metadata and validate all target paths (including existing config state_dir)
    // BEFORE mutating anything on disk so corrupt metadata, another cluster's key file, or a
    // conflicting config leaves `incoming_dir` and `STAGED_META_FILE` completely intact.
    check_taker_config_state_dir(config_path, state_dir, replace_keys_and_config)?;
    let meta = read_staged_extra_meta_strict(incoming_dir)?;

    let resolved_p2p_dst = p2p_key_path
        .map(Path::to_path_buf)
        .or_else(rusty_grid_master::server::default_master_key_file);
    let resolved_secret_dst = secret_file_path
        .map(Path::to_path_buf)
        .or_else(ClusterSecret::default_path);

    if let Some(ref m) = meta {
        if let Some(dst) = resolved_p2p_dst.as_deref() {
            check_home_key_install_allowed(
                dst,
                m.p2p_key_bytes.as_deref(),
                false,
                replace_keys_and_config,
            )?;
        }
        if let Some(dst) = resolved_secret_dst.as_deref() {
            check_home_key_install_allowed(
                dst,
                m.cluster_secret_bytes.as_deref(),
                true,
                replace_keys_and_config,
            )?;
        }
    }

    let mut replaced_backup = None;
    if incoming_dir != state_dir {
        if state_dir.exists() {
            if !replace_state_dir {
                let is_empty_dir = fs::symlink_metadata(state_dir)
                    .map(|m| !is_link_or_reparse(&m) && m.is_dir())
                    .unwrap_or(false)
                    && fs::read_dir(state_dir)
                        .map(|mut rd| rd.next().is_none())
                        .unwrap_or(false);
                if is_empty_dir {
                    fs::remove_dir(state_dir).map_err(GridError::Io)?;
                } else {
                    return Err(GridError::Config(format!(
                        "target state directory {} already exists; pass --replace to rename it aside",
                        state_dir.display()
                    )));
                }
            } else {
                let backup = build_replaced_backup_path(state_dir)?;
                fs::rename(state_dir, &backup).map_err(GridError::Io)?;
                replaced_backup = Some(backup);
            }
        }
        if let Some(parent) = state_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Err(e) = create_private_dir(parent) {
                if let Some(ref backup) = replaced_backup {
                    let _ = fs::rename(backup, state_dir);
                }
                return Err(GridError::Io(e));
            }
        }
        if let Err(e) = fs::rename(incoming_dir, state_dir) {
            if let Some(ref backup) = replaced_backup {
                let _ = fs::rename(backup, state_dir);
            }
            return Err(GridError::Io(e));
        }
    }

    // Install home-level identity files (`master_key.bin`, `cluster.secret`) safely (no-op on
    // identical bytes, rename aside on `--replace`, never overwrite or silently adopt another
    // cluster's keys).
    let mut replaced_key_backups = Vec::new();
    let mut master_settings = None;
    if let Some(ref m) = meta {
        if let Some(dst) = resolved_p2p_dst.as_deref() {
            if let Some(b) = install_or_clear_home_key_file(
                dst,
                m.p2p_key_bytes.as_deref(),
                false,
                replace_keys_and_config,
            )? {
                replaced_key_backups.push(b);
            }
        }
        if let Some(dst) = resolved_secret_dst.as_deref() {
            if let Some(b) = install_or_clear_home_key_file(
                dst,
                m.cluster_secret_bytes.as_deref(),
                true,
                replace_keys_and_config,
            )? {
                replaced_key_backups.push(b);
            }
        }
        master_settings = m.master_settings.clone();
    }

    let abs_state_dir = resolve_absolute_path(state_dir)?;
    let mut config_written = None;
    if let Some(cfg_path) = config_path {
        apply_master_settings_to_config(
            cfg_path,
            master_settings.as_ref(),
            &abs_state_dir,
            listen_addr,
            replace_keys_and_config,
        )?;
        config_written = Some(cfg_path.to_path_buf());
    }

    HandoverState::active(epoch, now_unix_secs())
        .save(state_dir)
        .map_err(|e| GridError::Storage(format!("cannot commit active handover.json: {e}")))?;

    let meta_path = state_dir.join(STAGED_META_FILE);
    if meta_path.exists() {
        let _ = fs::remove_file(&meta_path);
    }

    Ok(PromoteResult {
        abs_state_dir,
        replaced_backup,
        replaced_key_backups,
        master_settings,
        config_written,
    })
}

fn build_replaced_backup_path(state_dir: &Path) -> GridResult<PathBuf> {
    let name = state_dir
        .file_name()
        .ok_or_else(|| GridError::Config("invalid state_dir path".into()))?
        .to_string_lossy();
    let ts = now_unix_secs();
    let parent = state_dir.parent().unwrap_or_else(|| Path::new("."));
    for suffix in 0u32..100 {
        let candidate = if suffix == 0 {
            parent.join(format!("{name}.replaced-{ts}"))
        } else {
            parent.join(format!("{name}.replaced-{ts}-{suffix}"))
        };
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(GridError::Storage(
        "could not find an unused backup name for --replace".into(),
    ))
}

fn build_taker_advertised_addrs(listen_addr: SocketAddr, fallback_ip: IpAddr) -> Vec<String> {
    let port = listen_addr.port();
    if port == 0 {
        return Vec::new();
    }
    let ip = normalize_ip(listen_addr.ip());
    let chosen = if ip.is_unspecified() {
        if fallback_ip.is_unspecified() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            fallback_ip
        }
    } else {
        ip
    };
    vec![SocketAddr::new(chosen, port).to_string()]
}

#[cfg(test)]
mod p13i_promotion_rollback_tests {
    use super::*;

    #[test]
    fn p13i_promote_rename_failure_restores_old_moved_dir_name() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("master-state");
        create_private_dir(&state_dir).unwrap();
        HandoverState::moved(1, vec!["127.0.0.1:18088".into()], 1_700_000_000)
            .unwrap()
            .save(&state_dir)
            .unwrap();
        fs::write(state_dir.join("sentinel.txt"), b"keep-me").unwrap();

        // Point incoming_dir at a non-existent path so `fs::rename(incoming_dir, state_dir)` fails
        // right AFTER `state_dir` was renamed to `master-state.replaced-*`.
        let missing_incoming = tmp.path().join("master-state.incoming-2");
        let err = promote_incoming_dir_to_active(
            &missing_incoming,
            &state_dir,
            "127.0.0.1:18088".parse().unwrap(),
            2,
            true,
            false,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, GridError::Io(_)), "expected Io error: {err}");

        // The old moved directory MUST have its original name and contents back intact!
        assert!(state_dir.is_dir(), "old state_dir must be restored");
        assert_eq!(
            fs::read(state_dir.join("sentinel.txt")).unwrap(),
            b"keep-me"
        );
        let restored = HandoverState::load(&state_dir).unwrap();
        assert_eq!(restored.role, HandoverRole::Moved);
        assert_eq!(restored.epoch, 1);
    }
}
