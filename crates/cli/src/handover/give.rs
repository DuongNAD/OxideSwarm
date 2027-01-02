//! `oxideswarm handover give` implementation (design 0127 D1–D5).

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::handover::{
    ensure_blocking_snapshot_header, now_unix_secs, validate_target_addr, HandoverRole,
    HandoverState, HANDOVER_REQUEST_FILE,
};
use rusty_grid_core::noise_auth::{NodeKeypair, PublicKey, RedactedString};
use rusty_grid_master::server::members::AuthMode;
use rusty_grid_master::store::{
    collect_referenced_blobs_and_cold_results, fold_recovered_to_snapshot, peek_state_dir_snapshot,
    TaskStore, STORE_FORMAT_VERSION,
};
use tokio::net::{TcpListener, UdpSocket};

use crate::config::{ConfigFile, SecretSection};
use crate::members_cmd::sanitize_terminal_text;
use crate::secret_cmd::SecretOpts;
use crate::wordlist::PairCode;

use super::bundle::{
    build_handover_bundle, check_taker_not_revoked_on_giver, format_human_bytes,
    format_step5_unreachable_message, is_step5_unreachable_error, member_store_from_bytes,
    probe_cluster_endpoint, raw_bytes_blake3_hex, read_optional_regular,
    record_giver_state_dir_in_config, resolve_absolute_path, resolve_giver_secret_bytes,
    resolve_master_paths, secret_bytes_blake3_hex, summarize_for_prompt, write_private_durable,
    GiverConfigPersistOutcome, HandoverSummary, ResolvedMasterPaths, TempAuthListener,
    TempListenerMode,
};
use super::channel::{
    accept_encrypted_data_channel, handle_handover_udp_packet, handover_bind_ip, handover_udp_port,
    normalize_ip, push_missing_blobs, recv_data_msg, run_giver_spake2, send_data_msg,
    send_giver_control_reply, GiverSpakeOutcome,
};
use super::protocol::{
    DataMessage, FaultInjection, FaultSide, GiverControlReply, HandoverMasterSettings,
    LocalHandoverSettingsFile, TakerHello, DISK_SAFETY_MARGIN_BYTES, HANDOVER_BURN_MESSAGE,
    HANDOVER_CONTROL_STEP_TIMEOUT, HANDOVER_DATA_STEP_TIMEOUT, HANDOVER_SETTINGS_FILE,
    MAX_METADATA_FILE_BYTES,
};

/// Options controlling `handover give` (CLI and library/test entrypoints).
#[derive(Debug, Clone)]
pub struct GiveOptions {
    pub state_dir: PathBuf,
    pub blob_dir: Option<PathBuf>,
    pub p2p_key_file: Option<PathBuf>,
    /// Optional explicit `node.key` path override (defaults to `default_node_key_path()`).
    pub node_key_path: Option<PathBuf>,
    /// Optional explicit `cluster.secret` file path override.
    pub secret_file_path: Option<PathBuf>,
    /// Optional TOML config file path where the old master's `state_dir` and `listen` are recorded
    /// when absent so a plain `oxideswarm master` after a reboot runs as the signpost (BUG-184).
    pub config_path: Option<PathBuf>,
    /// Explicit old master grid listen address passed via CLI flag or env to `give` (highest
    /// precedence in `flag/env -> running master -> config file -> default`, BUG-184).
    pub old_master_listen: Option<SocketAddr>,
    /// Fallback default listen address (`127.0.0.1:8088` in CLI; `None` in unit tests that
    /// intentionally disable binding a temporary signpost listener).
    pub default_old_master_listen: Option<SocketAddr>,
    /// How long to wait for a running master to release `store.lock` after `handover.request`.
    pub stop_timeout: Duration,
    /// How long `give` waits for a valid SPAKE2 taker before timing out (600 s in CLI).
    pub control_accept_timeout: Duration,
    /// Timeout per data-plane transfer/accept step (`HANDOVER_DATA_STEP_TIMEOUT` in CLI).
    pub data_step_timeout: Duration,
    /// Optional pre-generated pairing code (used by tests; `None` generates a fresh random code).
    pub code_override: Option<PairCode>,
    /// Optional explicit bind IP for control/data listeners (defaults to `handover_bind_ip()`).
    pub bind_ip_override: Option<IpAddr>,
    /// Optional explicit UDP discovery port (`Some(0)` disables/uses ephemeral in tests).
    pub udp_port_override: Option<u16>,
    /// If `true`, keep the `"moved"` listener alive briefly after step 7 so a taker whose
    /// `"committed"` frame was dropped can poll it.
    pub post_commit_grace: Duration,
    /// Test-only deterministic fault injection.
    pub fault: Option<FaultInjection>,
}

/// Outcome returned by [`run_give_with_hooks`].
#[derive(Debug, Clone)]
pub struct GiveOutcome {
    pub committed: bool,
    pub declined: bool,
    pub epoch: u64,
    pub moved_to: Vec<String>,
    /// Elapsed time between stopping the old master and finishing commit (printed in reports,
    /// never asserted in tests per design 0127 Test Plan).
    pub master_pause: Option<Duration>,
    /// `true` when `give` stopped a live running `oxideswarm master` process (which transitions
    /// automatically into the handover signpost on commit or resumes on rollback).
    pub master_was_running: bool,
    /// Absolute path of the old master's state directory.
    pub abs_state_dir: PathBuf,
    /// Effective listen address resolved for the old master (`flag/env -> running master ->
    /// config file -> default`, BUG-184).
    pub effective_listen: Option<SocketAddr>,
    /// Whether the old master's `state_dir` was persisted into its config file after commit.
    pub config_persist: GiverConfigPersistOutcome,
}

/// Formats the exact D2 confirmation prompt shown on the giving machine.
pub(crate) fn format_give_confirmation_prompt(
    taker_host: &str,
    peer_ip: IpAddr,
    check_digits: &str,
    summary: &HandoverSummary,
) -> String {
    let clean_host = sanitize_terminal_text(taker_host);
    let size = format_human_bytes(summary.estimated_bytes);
    let running_note = if summary.zero_retry_running > 0 {
        format!(
            "{} running ({} of them must not run twice)",
            summary.running, summary.zero_retry_running
        )
    } else {
        format!("{} running", summary.running)
    };
    format!(
        "Hand this cluster over to \"{clean_host}\" ({peer_ip})?   Check: {check_digits}\n  \
         {} tasks waiting, {running_note}, {size} of files, {} members\n  \
         The new machine gets the keys of this cluster. Continue? [y/N] ",
        summary.waiting, summary.members_count
    )
}

/// Runs `handover give` with injectable hooks for code announcement, interactive `[y/N]`
/// confirmation (no CLI flag can skip it, D2), and pre-commit master rollback restart.
pub(crate) async fn run_give_with_hooks<OnReady, Confirm, OnRollback>(
    opts: GiveOptions,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    mut on_ready: OnReady,
    mut confirm: Confirm,
    on_rollback_restart: OnRollback,
) -> GridResult<GiveOutcome>
where
    OnReady: FnMut(&PairCode, SocketAddr),
    Confirm: FnMut(&str) -> GridResult<bool>,
    OnRollback: FnMut(),
{
    validate_giver_state_dir(&opts.state_dir)?;
    let mut paths = resolve_master_paths(
        opts.state_dir.clone(),
        opts.blob_dir.clone(),
        opts.p2p_key_file.clone(),
        config_file,
        secret_opts,
    );
    if let Some(ref p) = opts.node_key_path {
        paths.node_key_path = Some(p.clone());
    }
    if let Some(ref p) = opts.secret_file_path {
        paths.secret_file_path = Some(p.clone());
    }
    let current_state = HandoverState::load(&paths.state_dir)
        .map_err(|e| GridError::Config(format!("invalid handover.json: {e}")))?;
    match current_state.role {
        HandoverRole::Active => {}
        HandoverRole::Moved => {
            return Err(GridError::Config(format!(
                "this state directory was already moved to {} (epoch {}); run `oxideswarm handover retire` when ready",
                current_state.moved_to.join(", "),
                current_state.epoch
            )));
        }
        HandoverRole::Incoming => {
            return Err(GridError::Config(
                "this state directory holds an unfinished incoming handover; finish or cancel it first"
                    .into(),
            ));
        }
    }
    let next_epoch = current_state.epoch.saturating_add(1);
    let default_retries = config_file
        .and_then(|c| c.master.as_ref())
        .and_then(|m| m.default_retry_max)
        .unwrap_or(3);
    let peek_image = peek_state_dir_snapshot(&paths.state_dir)?;
    let summary = summarize_for_prompt(&paths, &peek_image, default_retries);
    let (precopy_blobs, _) = collect_referenced_blobs_and_cold_results(
        &paths.state_dir,
        Some(&paths.blob_dir),
        &peek_image,
    );

    let code = match opts.code_override {
        Some(c) => c,
        None => PairCode::generate()?,
    };
    let bind_ip = match opts.bind_ip_override {
        Some(ip) => ip,
        None => handover_bind_ip().map_err(GridError::Config)?,
    };
    let udp_port = match opts.udp_port_override {
        Some(p) => p,
        None => handover_udp_port().map_err(GridError::Config)?,
    };
    let ctrl_listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .map_err(GridError::Io)?;
    let ctrl_addr = ctrl_listener.local_addr().map_err(GridError::Io)?;
    let udp_sock = UdpSocket::bind(SocketAddr::new(bind_ip, udp_port))
        .await
        .ok();

    on_ready(&code, ctrl_addr);

    // Step 1: accept one authenticated taker over SPAKE2 (`oxs-handover-*`).
    let (hello, keys, peer_ip, local_ip, mut ctrl_stream) = accept_authenticated_taker(
        &ctrl_listener,
        udp_sock.as_ref(),
        &code,
        opts.control_accept_timeout,
        opts.fault,
    )
    .await?;
    drop(ctrl_listener);
    drop(udp_sock);

    // Step 2: check compatibility, free disk, revoked_keys, cluster-key conflicts, and `[y/N]`.
    if let Err(reason) =
        validate_taker_compat_and_disk(&hello, &summary, &paths, config_file, secret_opts, false)
    {
        let _ = send_giver_control_reply(
            &mut ctrl_stream,
            &keys,
            &GiverControlReply::Refused {
                reason: reason.clone(),
            },
            HANDOVER_CONTROL_STEP_TIMEOUT,
        )
        .await;
        return Err(GridError::Config(reason));
    }
    if opts
        .fault
        .is_some_and(|f| f.matches(2, FaultSide::Giver) || f.matches(2, FaultSide::Connection))
    {
        return Err(GridError::ConnectionClosed);
    }

    let prompt =
        format_give_confirmation_prompt(&hello.hostname, peer_ip, &keys.check_digits, &summary);
    if !confirm(&prompt)? {
        let _ = send_giver_control_reply(
            &mut ctrl_stream,
            &keys,
            &GiverControlReply::Refused {
                reason: "handover declined by operator on old master".into(),
            },
            HANDOVER_CONTROL_STEP_TIMEOUT,
        )
        .await;
        return Ok(GiveOutcome {
            committed: false,
            declined: true,
            epoch: current_state.epoch,
            moved_to: Vec::new(),
            master_pause: None,
            master_was_running: false,
            abs_state_dir: resolve_absolute_path(&paths.state_dir)
                .unwrap_or_else(|_| paths.state_dir.clone()),
            effective_listen: None,
            config_persist: GiverConfigPersistOutcome::NoConfigPath,
        });
    }

    // Generate the single-use 32-byte handover secret and open the data listener (D2).
    let handover_secret = ClusterSecret::generate()?;
    let data_listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .map_err(GridError::Io)?;
    let data_port = data_listener.local_addr().map_err(GridError::Io)?.port();
    let peeked_live_listen = peek_live_handover_listen(&paths.state_dir);
    let step2_old_listen = resolve_old_master_listen(
        opts.old_master_listen,
        peeked_live_listen,
        config_file,
        opts.default_old_master_listen,
    );
    let old_master_probe_addr = step2_old_listen.map(|sa| {
        let ip = normalize_ip(sa.ip());
        let host_ip = if ip.is_unspecified() { local_ip } else { ip };
        SocketAddr::new(host_ip, sa.port()).to_string()
    });
    send_giver_control_reply(
        &mut ctrl_stream,
        &keys,
        &GiverControlReply::Accepted {
            handover_secret_hex: RedactedString(handover_secret.to_hex()),
            data_port,
            next_epoch,
            old_master_probe_addr,
        },
        HANDOVER_CONTROL_STEP_TIMEOUT,
    )
    .await?;
    drop(ctrl_stream);
    drop(keys);

    let data_tx =
        accept_encrypted_data_channel(&data_listener, &handover_secret, opts.data_step_timeout)
            .await?;
    drop(data_listener);

    let taker_node_pubkey = hello
        .node_public_key_hex
        .as_deref()
        .and_then(|h| PublicKey::from_hex(h).ok());
    let taker_is_windows = hello
        .os
        .as_deref()
        .is_some_and(|os| os.eq_ignore_ascii_case("windows"));

    run_give_data_and_commit(
        data_tx,
        &opts,
        &paths,
        &precopy_blobs,
        next_epoch,
        taker_node_pubkey,
        taker_is_windows,
        config_file,
        secret_opts,
        on_rollback_restart,
        |_| {},
    )
    .await
}

/// Runs `handover give` steps 2–7 using a pre-shared 32-byte handover secret delivered by the
/// running master after an owner device confirmed `ConfirmHandover` (design 0131 D6).
///
/// Reuses `validate_taker_compat_and_disk` and `run_give_data_and_commit` directly (no second
/// handover implementation) and pins `expected_taker_pubkey` so no other node can hijack the
/// encrypted data socket.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_give_with_preshared_secret<OnPort, OnProgress, OnRollback>(
    opts: GiveOptions,
    handover_secret: ClusterSecret,
    expected_taker_pubkey: PublicKey,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    mut on_data_port: OnPort,
    mut on_progress: OnProgress,
    on_rollback_restart: OnRollback,
) -> GridResult<GiveOutcome>
where
    OnPort: FnMut(u16),
    OnProgress: FnMut(&str),
    OnRollback: FnMut(),
{
    validate_giver_state_dir(&opts.state_dir)?;
    let mut paths = resolve_master_paths(
        opts.state_dir.clone(),
        opts.blob_dir.clone(),
        opts.p2p_key_file.clone(),
        config_file,
        secret_opts,
    );
    if let Some(ref p) = opts.node_key_path {
        paths.node_key_path = Some(p.clone());
    }
    if let Some(ref p) = opts.secret_file_path {
        paths.secret_file_path = Some(p.clone());
    }
    let current_state = HandoverState::load(&paths.state_dir)
        .map_err(|e| GridError::Config(format!("invalid handover.json: {e}")))?;
    if current_state.role != HandoverRole::Active {
        return Err(GridError::Config(format!(
            "cannot give state directory in role {:?}",
            current_state.role
        )));
    }
    let next_epoch = current_state.epoch.saturating_add(1);
    let default_retries = config_file
        .and_then(|c| c.master.as_ref())
        .and_then(|m| m.default_retry_max)
        .unwrap_or(3);
    let peek_image = peek_state_dir_snapshot(&paths.state_dir)?;
    let summary = summarize_for_prompt(&paths, &peek_image, default_retries);
    let (precopy_blobs, _) = collect_referenced_blobs_and_cold_results(
        &paths.state_dir,
        Some(&paths.blob_dir),
        &peek_image,
    );

    let bind_ip = match opts.bind_ip_override {
        Some(ip) => ip,
        None => opts
            .old_master_listen
            .map(|sa| sa.ip())
            .filter(|ip| ip.is_loopback())
            .unwrap_or_else(|| handover_bind_ip().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))),
    };
    let data_listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .map_err(GridError::Io)?;
    let data_port = data_listener.local_addr().map_err(GridError::Io)?.port();
    on_data_port(data_port);
    on_progress("waiting-for-target");

    if opts
        .fault
        .is_some_and(|f| f.matches(1, FaultSide::Giver) || f.matches(1, FaultSide::Connection))
    {
        return Err(GridError::ConnectionClosed);
    }

    let mut data_tx =
        accept_encrypted_data_channel(&data_listener, &handover_secret, opts.data_step_timeout)
            .await?;
    drop(data_listener);

    if opts
        .fault
        .is_some_and(|f| f.matches(2, FaultSide::Giver) || f.matches(2, FaultSide::Connection))
    {
        return Err(GridError::ConnectionClosed);
    }

    let hello = match recv_data_msg(&mut data_tx, opts.data_step_timeout).await? {
        DataMessage::RemoteTakerHello(h) => *h,
        DataMessage::Abort { reason } => return Err(GridError::Config(reason)),
        _ => {
            return Err(GridError::HandshakeFailed(
                "expected RemoteTakerHello from standby target".into(),
            ));
        }
    };

    let got_pubkey = hello
        .node_public_key_hex
        .as_deref()
        .and_then(|h| PublicKey::from_hex(h).ok());
    if got_pubkey != Some(expected_taker_pubkey) {
        let reason =
            "taker node key does not match the planned standby worker's member key".to_string();
        let _ = send_data_msg(
            &mut data_tx,
            &DataMessage::Abort {
                reason: reason.clone(),
            },
            Duration::from_secs(2),
        )
        .await;
        return Err(GridError::AuthFailed(reason));
    }

    if let Err(reason) =
        validate_taker_compat_and_disk(&hello, &summary, &paths, config_file, secret_opts, true)
    {
        let _ = send_data_msg(
            &mut data_tx,
            &DataMessage::Abort {
                reason: reason.clone(),
            },
            Duration::from_secs(2),
        )
        .await;
        return Err(GridError::Config(reason));
    }

    let taker_is_windows = hello
        .os
        .as_deref()
        .is_some_and(|os| os.eq_ignore_ascii_case("windows"));

    run_give_data_and_commit(
        data_tx,
        &opts,
        &paths,
        &precopy_blobs,
        next_epoch,
        Some(expected_taker_pubkey),
        taker_is_windows,
        config_file,
        secret_opts,
        on_rollback_restart,
        on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_give_data_and_commit<OnRollback, OnProgress>(
    mut data_tx: rusty_grid_core::protocol::MessageTransport<tokio::net::TcpStream>,
    opts: &GiveOptions,
    paths: &ResolvedMasterPaths,
    precopy_blobs: &[rusty_grid_core::blob::BlobId],
    next_epoch: u64,
    taker_node_pubkey: Option<PublicKey>,
    taker_is_windows: bool,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    mut on_rollback_restart: OnRollback,
    mut on_progress: OnProgress,
) -> GridResult<GiveOutcome>
where
    OnRollback: FnMut(),
    OnProgress: FnMut(&str),
{
    on_progress("pre-copy");
    // Step 3: stream referenced blobs while the old master keeps working.
    if opts
        .fault
        .is_some_and(|f| f.matches(3, FaultSide::Giver) || f.matches(3, FaultSide::Connection))
    {
        return Err(GridError::ConnectionClosed);
    }
    push_missing_blobs(
        &mut data_tx,
        &paths.blob_dir,
        precopy_blobs,
        HANDOVER_DATA_STEP_TIMEOUT,
    )
    .await?;
    send_data_msg(
        &mut data_tx,
        &DataMessage::PreCopyDone,
        HANDOVER_DATA_STEP_TIMEOUT,
    )
    .await?;

    // Step 4: stop old master cleanly (D4), take store.lock, read its live settings + bound
    // listen address, serve "moving" on the exact old address, compact, and send delta.
    on_progress("stopping-old-master");
    let (store, recovered, master_was_running) =
        stop_master_and_open_store(&paths.state_dir, opts.stop_timeout).await?;
    let stopped_at = Instant::now();

    let live_file = consume_live_handover_settings(&paths.state_dir, master_was_running)?;
    let live_listen = live_file
        .as_ref()
        .and_then(|f| f.listen_addr.as_deref())
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|sa| sa.port() != 0);
    let effective_old_listen = resolve_old_master_listen(
        opts.old_master_listen,
        live_listen,
        config_file,
        opts.default_old_master_listen,
    );
    let effective_settings = live_file.map(|f| f.settings);
    let effective_auth = effective_settings.as_ref().and_then(|s| s.auth.clone());

    let (temp_listener, auth_creds) = start_moving_listener_if_configured(
        effective_old_listen,
        paths,
        taker_node_pubkey,
        config_file,
        secret_opts,
    )
    .await;

    let step45_res = run_steps_4_and_5(
        &mut data_tx,
        &store,
        recovered,
        paths,
        next_epoch,
        effective_settings,
        taker_is_windows,
        config_file,
        secret_opts,
        &auth_creds,
        opts.fault,
    )
    .await;

    let verified_addrs = match step45_res {
        Ok(addrs) => addrs,
        Err(e) => {
            let abort_reason = match &e {
                GridError::ConnectionFailed(msg) => msg.clone(),
                other => other.to_string(),
            };
            let _ = send_data_msg(
                &mut data_tx,
                &DataMessage::Abort {
                    reason: abort_reason,
                },
                Duration::from_secs(2),
            )
            .await;
            if let Some(l) = temp_listener {
                l.stop().await;
            }
            drop(store);
            if master_was_running {
                on_rollback_restart();
            }
            return Err(e);
        }
    };

    // Step 6: COMMIT (D5 exact 3 barriers while `store.lock` is still held!).
    on_progress("committing");
    if opts.fault.is_some_and(|f| f.matches(6, FaultSide::Giver)) {
        if let Some(l) = temp_listener {
            l.stop().await;
        }
        drop(store);
        if master_was_running {
            on_rollback_restart();
        }
        return Err(GridError::Storage(
            "injected giver failure before handover.json commit".into(),
        ));
    }

    let moved_state = HandoverState::moved(next_epoch, verified_addrs.clone(), now_unix_secs())
        .map_err(|e| GridError::Config(e.to_string()))?;
    if let Err(commit_err) = store.commit_handover_moved(next_epoch, &moved_state) {
        let already_moved = HandoverState::load(&paths.state_dir)
            .is_ok_and(|st| st.role == HandoverRole::Moved && st.epoch == next_epoch);
        if already_moved {
            // Barrier 2 (`handover.json = moved`) already committed! Repair Barrier 3 best-effort
            // and continue step 7 as committed so the taker activates cleanly.
            tracing::warn!(
                epoch = next_epoch,
                error = %commit_err,
                "commit_handover_moved failed after handover.json committed; repairing blocking snapshot header and continuing"
            );
            let _ = ensure_blocking_snapshot_header(&paths.state_dir, next_epoch);
        } else {
            // Commit point was NOT reached: notify taker immediately so it cleans up without
            // waiting 15 s, then tear down the temporary listener so the old master can resume.
            let _ = send_data_msg(
                &mut data_tx,
                &DataMessage::Abort {
                    reason: commit_err.to_string(),
                },
                Duration::from_secs(2),
            )
            .await;
            if let Some(l) = temp_listener {
                l.stop().await;
            }
            if master_was_running {
                on_rollback_restart();
            }
            return Err(commit_err);
        }
    }
    let pause = stopped_at.elapsed();

    // Switch old-port listener immediately to `[oxs-moved v1 epoch=<N> to=<ADDRS>]`!
    if let Some(ref l) = temp_listener {
        l.set_mode(TempListenerMode::Moved {
            epoch: next_epoch,
            moved_to: verified_addrs.clone(),
        });
    }

    // Step 7: transmit `"committed"` (unless fault injected after commit).
    let drop_committed = opts.fault.is_some_and(|f| {
        f.matches(6, FaultSide::Connection)
            || f.matches(7, FaultSide::Giver)
            || f.matches(7, FaultSide::Connection)
    });
    let mut taker_acked = false;
    if !drop_committed {
        let _ = send_data_msg(
            &mut data_tx,
            &DataMessage::Committed { epoch: next_epoch },
            HANDOVER_DATA_STEP_TIMEOUT,
        )
        .await;
        taker_acked = matches!(
            recv_data_msg(&mut data_tx, Duration::from_secs(5)).await,
            Ok(DataMessage::AckCommitted)
        );
    }
    drop(data_tx);

    // Only keep the temporary `[oxs-moved]` listener alive for `post_commit_grace` when the taker
    // did not acknowledge `"committed"` (so its step-7 fallback poll can hit us). When the taker
    // already acknowledged, release the port immediately so the live old master transitions straight
    // into the HAND-3 signpost without delay.
    if !taker_acked && !opts.post_commit_grace.is_zero() {
        tokio::time::sleep(opts.post_commit_grace).await;
    }
    if let Some(l) = temp_listener {
        l.stop().await;
    }

    let abs_state_dir =
        resolve_absolute_path(&paths.state_dir).unwrap_or_else(|_| paths.state_dir.clone());
    let config_persist = match record_giver_state_dir_in_config(
        opts.config_path.as_deref(),
        &paths.state_dir,
        effective_old_listen,
        effective_auth.as_deref(),
    ) {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "could not record old master state_dir in config after handover commit"
            );
            GiverConfigPersistOutcome::WriteFailed {
                path: opts.config_path.clone().unwrap_or_default(),
                error: e.to_string(),
            }
        }
    };

    Ok(GiveOutcome {
        committed: true,
        declined: false,
        epoch: next_epoch,
        moved_to: verified_addrs,
        master_pause: Some(pause),
        master_was_running,
        abs_state_dir,
        effective_listen: effective_old_listen,
        config_persist,
    })
}

fn validate_giver_state_dir(state_dir: &Path) -> GridResult<()> {
    if !state_dir.exists() {
        return Err(GridError::Config(format!(
            "state directory {} does not exist (a master without --state-dir has nothing on disk to hand over; restart it with --state-dir or use switch_role)",
            state_dir.display()
        )));
    }
    rusty_grid_core::private_file::ensure_volume_keeps_permissions(state_dir, "state directory")
        .map_err(GridError::Config)
}

async fn accept_authenticated_taker(
    ctrl_listener: &TcpListener,
    udp_sock: Option<&UdpSocket>,
    code: &PairCode,
    accept_timeout: Duration,
    fault: Option<FaultInjection>,
) -> GridResult<(
    TakerHello,
    super::channel::HandoverSessionKeys,
    IpAddr,
    IpAddr,
    tokio::net::TcpStream,
)> {
    let tcp_port = ctrl_listener.local_addr().map_err(GridError::Io)?.port();
    let mut udp_buf = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + accept_timeout;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(GridError::Timeout {
                operation: "wait for handover taker".into(),
                duration_secs: accept_timeout.as_secs(),
            });
        }
        let stream = match udp_sock {
            Some(sock) => {
                tokio::select! {
                    _ = tokio::time::sleep(remaining) => {
                        return Err(GridError::Timeout {
                            operation: "wait for handover taker".into(),
                            duration_secs: accept_timeout.as_secs(),
                        });
                    }
                    pkt = sock.recv_from(&mut udp_buf) => {
                        if let Ok((n, peer)) = pkt {
                            handle_handover_udp_packet(sock, &udp_buf[..n], peer, code.nameplate, tcp_port).await;
                        }
                        continue;
                    }
                    acc = ctrl_listener.accept() => {
                        let (s, _) = acc.map_err(GridError::Io)?;
                        s
                    }
                }
            }
            None => {
                let (s, _) = tokio::time::timeout(remaining, ctrl_listener.accept())
                    .await
                    .map_err(|_| GridError::Timeout {
                        operation: "wait for handover taker".into(),
                        duration_secs: accept_timeout.as_secs(),
                    })?
                    .map_err(GridError::Io)?;
                s
            }
        };

        if fault
            .is_some_and(|f| f.matches(1, FaultSide::Giver) || f.matches(1, FaultSide::Connection))
        {
            return Err(GridError::ConnectionClosed);
        }

        match run_giver_spake2(stream, code, HANDOVER_CONTROL_STEP_TIMEOUT).await {
            GiverSpakeOutcome::StallOrMalformed(why) => {
                tracing::debug!(reason = %why, "Ignoring pre-confirmation handover probe");
                continue;
            }
            GiverSpakeOutcome::Burned => {
                return Err(GridError::AuthFailed(HANDOVER_BURN_MESSAGE.to_string()));
            }
            GiverSpakeOutcome::Authenticated {
                hello,
                keys,
                peer_ip,
                local_ip,
                stream,
            } => return Ok((*hello, *keys, peer_ip, local_ip, stream)),
        }
    }
}

fn validate_taker_compat_and_disk(
    hello: &TakerHello,
    summary: &HandoverSummary,
    paths: &ResolvedMasterPaths,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    remote_mode: bool,
) -> Result<(), String> {
    if hello.store_format_version < STORE_FORMAT_VERSION
        || hello.min_store_format_version > STORE_FORMAT_VERSION
    {
        return Err(format!(
            "target machine reads store formats {}..={}, which cannot read this master's store format {STORE_FORMAT_VERSION}",
            hello.min_store_format_version, hello.store_format_version
        ));
    }
    let needed = summary
        .estimated_bytes
        .saturating_add(DISK_SAFETY_MARGIN_BYTES);
    if hello.free_disk_bytes < needed {
        return Err(format!(
            "target machine has only {} free disk space, but {} is required for this cluster",
            format_human_bytes(hello.free_disk_bytes),
            format_human_bytes(needed)
        ));
    }
    check_taker_not_revoked_on_giver(&paths.members_path, hello.node_public_key_hex.as_deref())
        .map_err(|e| e.to_string())?;
    check_taker_cluster_key_conflicts(hello, paths, config_file, secret_opts, remote_mode)
}

fn check_taker_cluster_key_conflicts(
    hello: &TakerHello,
    paths: &ResolvedMasterPaths,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    remote_mode: bool,
) -> Result<(), String> {
    if hello.replace {
        return Ok(());
    }
    if let Some(ref taker_secret_hash) = hello.existing_secret_blake3 {
        match resolve_giver_secret_bytes(paths, config_file, secret_opts) {
            Ok(Some(giver_secret)) => {
                if secret_bytes_blake3_hex(&giver_secret) != *taker_secret_hash {
                    return Err(if remote_mode {
                        "target machine already has a different cluster.secret belonging to another cluster; remove or move that file on the target machine before moving".into()
                    } else {
                        "target machine already has a different cluster.secret belonging to another cluster; pass --replace on the taker to rename it aside (it is never overwritten or deleted)".into()
                    });
                }
            }
            Ok(None) => {
                return Err(if remote_mode {
                    "target machine already has a cluster.secret belonging to another cluster, whereas this cluster has no cluster.secret; remove or move that file on the target machine before moving".into()
                } else {
                    "target machine already has a cluster.secret belonging to another cluster, whereas this cluster has no cluster.secret; pass --replace on the taker to rename it aside so the new master does not adopt the foreign secret".into()
                });
            }
            Err(_) => {}
        }
    }
    if let Some(ref taker_p2p_hash) = hello.existing_p2p_key_blake3 {
        let giver_p2p = match paths.p2p_key_path.as_deref() {
            Some(p2p_path) => read_optional_regular(p2p_path, 64 * 1024).ok().flatten(),
            None => None,
        };
        match giver_p2p {
            Some(giver_bytes) => {
                if raw_bytes_blake3_hex(&giver_bytes) != *taker_p2p_hash {
                    return Err(if remote_mode {
                        "target machine already has a different master_key.bin belonging to another cluster; remove or move that file on the target machine before moving".into()
                    } else {
                        "target machine already has a different master_key.bin belonging to another cluster; pass --replace on the taker to rename it aside (it is never overwritten or deleted)".into()
                    });
                }
            }
            None => {
                return Err(if remote_mode {
                    "target machine already has a master_key.bin belonging to another cluster, whereas this cluster has no master_key.bin; remove or move that file on the target machine before moving".into()
                } else {
                    "target machine already has a master_key.bin belonging to another cluster, whereas this cluster has no master_key.bin; pass --replace on the taker to rename it aside".into()
                });
            }
        }
    }
    Ok(())
}

/// Requests a running master to stop cleanly via `<state_dir>/handover.request` (D4) and acquires
/// `store.lock` via `TaskStore::open`. If the master is already stopped, opens immediately.
async fn stop_master_and_open_store(
    state_dir: &Path,
    stop_timeout: Duration,
) -> GridResult<(TaskStore, rusty_grid_master::store::Recovered, bool)> {
    match TaskStore::open(state_dir) {
        Ok((store, rec)) => return Ok((store, rec, false)),
        Err(GridError::Config(msg)) if msg.contains("locked by another master process") => {}
        Err(other) => return Err(other),
    }

    let req_path = state_dir.join(HANDOVER_REQUEST_FILE);
    write_private_durable(&req_path, b"handover\n").map_err(GridError::Io)?;

    let deadline = Instant::now() + stop_timeout;
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        match TaskStore::open(state_dir) {
            Ok((store, rec)) => {
                let _ = fs::remove_file(&req_path);
                return Ok((store, rec, true));
            }
            Err(GridError::Config(msg)) if msg.contains("locked by another master process") => {
                if Instant::now() >= deadline {
                    let _ = fs::remove_file(&req_path);
                    return Err(GridError::Timeout {
                        operation: "wait for running master to stop cleanly after handover.request"
                            .into(),
                        duration_secs: stop_timeout.as_secs(),
                    });
                }
            }
            Err(other) => {
                let _ = fs::remove_file(&req_path);
                return Err(other);
            }
        }
    }
}

struct GiverAuthCreds {
    master_noise_key: Option<NodeKeypair>,
    cluster_secret: Option<ClusterSecret>,
}

async fn start_moving_listener_if_configured(
    listen_addr: Option<SocketAddr>,
    paths: &ResolvedMasterPaths,
    taker_node_pubkey: Option<PublicKey>,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
) -> (Option<TempAuthListener>, GiverAuthCreds) {
    let master_noise_key = NodeKeypair::load_file(&paths.master_noise_key_path).ok();
    let cluster_secret = secret_opts
        .resolve(config_file, SecretSection::Master)
        .ok()
        .flatten()
        .or_else(|| {
            paths
                .secret_file_path
                .as_deref()
                .and_then(|p| ClusterSecret::load_file(p).ok())
        });
    let members_raw = read_optional_regular(&paths.members_path, MAX_METADATA_FILE_BYTES)
        .ok()
        .flatten();
    // Admit the authenticated taker's `node.key` on the temporary Moving/Moved listener so step-7
    // fallback polling succeeds even for a brand-new taker not yet in `members.json` (and without
    // relying on the old machine's `local-host` key).
    let members = member_store_from_bytes(members_raw.as_deref(), taker_node_pubkey);
    let auth_mode = match (master_noise_key.is_some(), cluster_secret.is_some()) {
        (true, true) => AuthMode::Both,
        (true, false) => AuthMode::Members,
        (false, true) => AuthMode::Secret,
        (false, false) => AuthMode::Both,
    };

    let listener = match listen_addr {
        Some(sa) => TempAuthListener::bind(
            sa,
            TempListenerMode::Moving,
            master_noise_key.clone(),
            Arc::clone(&members),
            cluster_secret.clone(),
            auth_mode,
        )
        .await
        .ok(),
        None => None,
    };

    (
        listener,
        GiverAuthCreds {
            master_noise_key,
            cluster_secret,
        },
    )
}

/// Resolves the old master's grid listen address in strict precedence order (BUG-184):
/// 1. CLI `--listen` or env (`RUSTY_GRID_MASTER_LISTEN` / `RUSTY_GRID_LISTEN`) passed to `give`
/// 2. Concrete bound address of the running master (`handover.settings.json`)
/// 3. `[master].listen` from the config file
/// 4. Default (`127.0.0.1:8088` in CLI)
pub(crate) fn resolve_old_master_listen(
    explicit_listen: Option<SocketAddr>,
    live_listen: Option<SocketAddr>,
    config_file: Option<&ConfigFile>,
    default_listen: Option<SocketAddr>,
) -> Option<SocketAddr> {
    let config_listen = config_file
        .and_then(|c| c.master.as_ref())
        .and_then(|m| m.listen.as_deref())
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|sa| sa.port() != 0);
    explicit_listen
        .filter(|sa| sa.port() != 0)
        .or_else(|| live_listen.filter(|sa| sa.port() != 0))
        .or(config_listen)
        .or_else(|| default_listen.filter(|sa| sa.port() != 0))
}

/// Peeks the running master's bound `listen_addr` from `<state_dir>/handover.settings.json`
/// without removing it (used in step 2 to report `old_master_probe_addr` to the taker before step
/// 4 stops the master).
fn peek_live_handover_listen(state_dir: &Path) -> Option<SocketAddr> {
    let path = state_dir.join(HANDOVER_SETTINGS_FILE);
    let bytes = read_optional_regular(&path, MAX_METADATA_FILE_BYTES)
        .ok()
        .flatten()?;
    let parsed: LocalHandoverSettingsFile = serde_json::from_slice(&bytes).ok()?;
    parsed
        .listen_addr
        .as_deref()
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|sa| sa.port() != 0)
}

/// Reads and removes `<state_dir>/handover.settings.json` written by a live running master before
/// it released `store.lock`. When no master was running (`!master_was_running`), removes any stale
/// copy and returns `None` so the config file is used instead.
fn consume_live_handover_settings(
    state_dir: &Path,
    master_was_running: bool,
) -> GridResult<Option<LocalHandoverSettingsFile>> {
    let path = state_dir.join(HANDOVER_SETTINGS_FILE);
    let raw = read_optional_regular(&path, MAX_METADATA_FILE_BYTES)?;
    let _ = fs::remove_file(&path);
    if !master_was_running {
        return Ok(None);
    }
    match raw {
        Some(bytes) => {
            let parsed: LocalHandoverSettingsFile =
                serde_json::from_slice(&bytes).map_err(|e| {
                    GridError::Config(format!(
                        "invalid live master settings in {}: {e}",
                        path.display()
                    ))
                })?;
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_steps_4_and_5(
    data_tx: &mut rusty_grid_core::protocol::MessageTransport<tokio::net::TcpStream>,
    store: &TaskStore,
    recovered: rusty_grid_master::store::Recovered,
    paths: &ResolvedMasterPaths,
    next_epoch: u64,
    effective_settings: Option<HandoverMasterSettings>,
    taker_is_windows: bool,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    auth_creds: &GiverAuthCreds,
    fault: Option<FaultInjection>,
) -> GridResult<Vec<String>> {
    // Compact without losing `Running`/`Scheduled` state or `max_retries=0` tasks.
    let snapshot = fold_recovered_to_snapshot(recovered);
    store.compact(snapshot.clone())?.await?;
    let (final_blobs, cold_ids) = collect_referenced_blobs_and_cold_results(
        &paths.state_dir,
        Some(&paths.blob_dir),
        &snapshot,
    );

    if fault.is_some_and(|f| f.matches(4, FaultSide::Giver) || f.matches(4, FaultSide::Connection))
    {
        return Err(GridError::ConnectionClosed);
    }

    push_missing_blobs(
        data_tx,
        &paths.blob_dir,
        &final_blobs,
        HANDOVER_DATA_STEP_TIMEOUT,
    )
    .await?;

    // Generate a fresh ephemeral keypair for the step-5 identity probe so handover never depends
    // on the old machine's `local-host` key still being enrolled (CT0 finding) and step 5 admits
    // only this probe.
    let step5_probe_kp = NodeKeypair::generate()?;
    let bundle = build_handover_bundle(
        paths,
        next_epoch,
        snapshot,
        &cold_ids,
        config_file,
        secret_opts,
        Some(step5_probe_kp.public_key().to_hex()),
        effective_settings,
    )?;
    send_data_msg(
        data_tx,
        &DataMessage::InstallBundle(Box::new(bundle)),
        HANDOVER_DATA_STEP_TIMEOUT,
    )
    .await?;

    let verify_addrs = match recv_data_msg(data_tx, HANDOVER_DATA_STEP_TIMEOUT).await? {
        DataMessage::ReadyToVerify { verify_addrs } => verify_addrs,
        DataMessage::Abort { reason } => {
            return Err(GridError::Config(format!(
                "taker aborted handover: {reason}"
            )));
        }
        _ => {
            return Err(GridError::HandshakeFailed(
                "expected ReadyToVerify from handover taker".into(),
            ));
        }
    };

    if fault.is_some_and(|f| f.matches(5, FaultSide::Giver) || f.matches(5, FaultSide::Connection))
    {
        return Err(GridError::ConnectionClosed);
    }

    // Step 5: dial taker's port and verify it answers with the cluster's own identity (D3).
    if verify_addrs.is_empty() || verify_addrs.len() > rusty_grid_core::handover::MAX_MOVED_TO_ADDRS
    {
        return Err(GridError::Config(
            "taker reported no valid verification addresses".into(),
        ));
    }
    let mut verified = Vec::new();
    let mut last_err = None;
    for addr in &verify_addrs {
        validate_target_addr(addr).map_err(|e| GridError::Config(e.to_string()))?;
        match probe_cluster_endpoint(
            addr,
            auth_creds
                .master_noise_key
                .as_ref()
                .map(NodeKeypair::public_key),
            Some(&step5_probe_kp),
            auth_creds.cluster_secret.as_ref(),
            Duration::from_secs(5),
        )
        .await
        {
            Ok(_) => verified.push(addr.clone()),
            Err(e) => last_err = Some(e),
        }
    }
    if verified.is_empty() {
        tracing::warn!(
            ?verify_addrs,
            error = ?last_err,
            "handover step-5 verification could not reach taker grid port"
        );
        if is_step5_unreachable_error(last_err.as_ref()) {
            return Err(GridError::ConnectionFailed(
                format_step5_unreachable_message(&verify_addrs, taker_is_windows),
            ));
        }
        return Err(last_err.unwrap_or(GridError::ConnectionClosed));
    }
    Ok(verified)
}

/// Prints the local machine's best non-loopback address hint if available.
pub(crate) fn format_give_host_hint(ctrl_addr: SocketAddr, advertise_host: Option<&str>) -> String {
    if let Some(h) = advertise_host {
        return format!("{h}:{}", ctrl_addr.port());
    }
    let ip = normalize_ip(ctrl_addr.ip());
    if !ip.is_unspecified() && !ip.is_loopback() {
        return SocketAddr::new(ip, ctrl_addr.port()).to_string();
    }
    let lan = rusty_grid_core::discovery::get_local_ip_or_loopback();
    if lan == IpAddr::V4(Ipv4Addr::LOCALHOST) {
        ctrl_addr.to_string()
    } else {
        SocketAddr::new(lan, ctrl_addr.port()).to_string()
    }
}
