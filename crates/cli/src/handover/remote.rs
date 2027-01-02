//! Owner-initiated remote handover CLI (`oxideswarm handover give --to <worker>`), pre-shared
//! secret stdin helpers, and `--standby-master` reboot recovery + detached takeover launching
//! (design 0131 D6, protocol 13).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::handover::{HandoverRole, HandoverState};
use rusty_grid_core::placement::ID_TAG_PREFIX;
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_worker::{StandbyTakeoverCallback, TakeoverDirective};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::config::{
    default_oxideswarm_dir, resolve_string, ConfigFile, SecretSection, CLIENT_MASTER_ENV_VARS,
};
use crate::connect::{
    connect_master, normalize_master_addr, with_client_prefer_local_v3, DEFAULT_MASTER_ADDR,
};
use crate::members_cmd::sanitize_terminal_text;
use crate::secret_cmd::{client_secret, SecretOpts};

use super::bundle::format_human_bytes;
use super::prompt_yes_no_stdin;

/// Maximum bytes accepted on standard input when reading a 64-hex pre-shared handover secret.
const MAX_STDIN_SECRET_LINE_BYTES: usize = 256;

/// How long `handover give --to <worker>` polls the old master address after step-4 disconnect
/// waiting for `"moving"` -> `"moved"` (or rollback back to active).
const REMOTE_POST_CLOSE_POLL_TIMEOUT: Duration = Duration::from_secs(90);

/// Interval between post-close signpost polls in `handover give --to <worker>`.
const REMOTE_POST_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Reads a single 32-byte (64-hex) pre-shared handover secret line from stdin and zeroizes the
/// temporary string buffer immediately.
pub(crate) fn read_preshared_secret_from_stdin() -> GridResult<ClusterSecret> {
    let stdin = io::stdin();
    let mut handle = stdin.lock();
    let mut buf = Vec::with_capacity(96);
    let mut byte = [0u8; 1];
    loop {
        match io::Read::read(&mut handle, &mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_STDIN_SECRET_LINE_BYTES {
                    buf.zeroize();
                    return Err(GridError::Config(
                        "pre-shared handover secret on stdin exceeded maximum line length".into(),
                    ));
                }
                buf.push(byte[0]);
            }
            Err(e) => {
                buf.zeroize();
                return Err(GridError::Io(e));
            }
        }
    }
    let mut line = String::from_utf8(buf).map_err(|_| {
        GridError::Config("pre-shared handover secret on stdin was not valid UTF-8".into())
    })?;
    let res = ClusterSecret::from_hex(line.trim());
    line.zeroize();
    res
}

/// Resolves the master state directory managed by a `--standby-master` worker
/// (`--standby-state-dir` > `[master].state_dir` > `<oxideswarm_dir>/master-state`).
pub(crate) fn resolve_standby_master_state_dir(
    cli_flag: Option<PathBuf>,
    config_file: Option<&ConfigFile>,
) -> Option<PathBuf> {
    if let Some(dir) = cli_flag {
        return Some(dir);
    }
    if let Some(raw) = config_file
        .and_then(|c| c.master.as_ref())
        .and_then(|m| m.state_dir.as_deref())
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    default_oxideswarm_dir().map(|d| d.join("master-state"))
}

/// Returns the private log file path used by detached `handover take` and standby-master reboot
/// recovery processes, placed alongside the launcher logs (`$OXIDESWARM_HOME/run/master.log`).
pub(crate) fn resolve_standby_master_log_path(state_dir: &Path) -> PathBuf {
    default_oxideswarm_dir()
        .map(|d| d.join("run").join("master.log"))
        .unwrap_or_else(|| state_dir.join("master.log"))
}

fn open_standby_master_log_stdio(state_dir: &Path) -> GridResult<(PathBuf, Stdio, Stdio)> {
    let log_path = resolve_standby_master_log_path(state_dir);
    let stdout_file =
        rusty_grid_core::private_file::open_private_append(&log_path).map_err(GridError::Io)?;
    let stderr_file = stdout_file.try_clone().map_err(GridError::Io)?;
    Ok((log_path, Stdio::from(stdout_file), Stdio::from(stderr_file)))
}

/// Design 0131 D6 #6: after a reboot of a standby-master target, a worker starting with
/// `--standby-master` checks `<state_dir>/handover.json`; when its role is `active` and nobody
/// holds `store.lock`, it spawns `oxideswarm master --state-dir <state_dir>` detached so the
/// cluster does not stay without a master.
///
/// Returns `Ok(true)` if a new master process was spawned, `Ok(false)` if no master was needed or
/// one already held `store.lock`.
pub(crate) fn maybe_start_active_standby_master(
    state_dir: &Path,
    listen_override: Option<&str>,
) -> GridResult<bool> {
    let handover_json = state_dir.join(rusty_grid_core::handover::HANDOVER_STATE_FILE);
    if !handover_json.is_file() {
        return Ok(false);
    }
    let state = HandoverState::load(state_dir)
        .map_err(|e| GridError::Config(format!("invalid handover.json: {e}")))?;
    if state.role != HandoverRole::Active {
        return Ok(false);
    }
    let Some(lock_guard) = rusty_grid_master::store::try_acquire_state_dir_lock(state_dir)? else {
        tracing::debug!(
            state_dir = %state_dir.display(),
            "Standby master state is active and store.lock is already held; not starting duplicate master"
        );
        return Ok(false);
    };
    // Release the probe lock immediately before spawning the real master process.
    drop(lock_guard);

    let (log_path, stdout_io, stderr_io) = open_standby_master_log_stdio(state_dir)?;
    let exe = std::env::current_exe().map_err(GridError::Io)?;
    let mut cmd = Command::new(&exe);
    cmd.arg("master").arg("--state-dir").arg(state_dir);
    if let Some(listen) = listen_override.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--listen").arg(listen.trim());
    }
    cmd.stdin(Stdio::null()).stdout(stdout_io).stderr(stderr_io);
    detach_child_process(&mut cmd);

    let child = cmd.spawn().map_err(GridError::Io)?;
    tracing::info!(
        pid = child.id(),
        state_dir = %state_dir.display(),
        log_file = %log_path.display(),
        "Standby-master state is active with no running master; started oxideswarm master"
    );
    Ok(true)
}

/// Builds the [`StandbyTakeoverCallback`] for a `--standby-master` worker (design 0131 D6 #4).
///
/// Spawns `<current_exe> handover take --pre-shared-secret-stdin ...` completely outside the
/// worker's task process tree (no task JobObject/cgroup/sandbox) and passes the single-use
/// 32-byte handover secret strictly on standard input.
pub(crate) fn build_standby_takeover_callback(
    state_dir: PathBuf,
    listen_override: Option<String>,
    p2p_key_file: Option<PathBuf>,
) -> StandbyTakeoverCallback {
    StandbyTakeoverCallback(Arc::new(move |directive: TakeoverDirective| {
        if let Err(e) = spawn_detached_handover_take(
            &directive,
            &state_dir,
            listen_override.as_deref(),
            p2p_key_file.as_deref(),
        ) {
            tracing::error!(
                error = %e,
                giver = %directive.giver_data_addr,
                next_epoch = directive.next_epoch,
                "Failed to launch detached `oxideswarm handover take` for PrepareTakeover"
            );
        }
    }))
}

fn spawn_detached_handover_take(
    directive: &TakeoverDirective,
    state_dir: &Path,
    listen_override: Option<&str>,
    p2p_key_file: Option<&Path>,
) -> GridResult<()> {
    let exe = std::env::current_exe().map_err(GridError::Io)?;
    let mut cmd = Command::new(&exe);
    cmd.arg("handover")
        .arg("take")
        .arg("--pre-shared-secret-stdin")
        .arg("--giver-data-addr")
        .arg(&directive.giver_data_addr)
        .arg("--next-epoch")
        .arg(directive.next_epoch.to_string())
        .arg("--state-dir")
        .arg(state_dir);
    if let Some(listen) = listen_override.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--listen").arg(listen.trim());
    }
    if let Some(ref probe) = directive.old_master_probe_addr {
        cmd.arg("--old-master-probe-addr").arg(probe);
    }
    if let Some(ref master_pk) = directive.expected_master_pubkey {
        cmd.arg("--expected-master-pubkey").arg(master_pk.to_hex());
    }
    if let Some(p2p) = p2p_key_file {
        cmd.arg("--p2p-key-file").arg(p2p);
    }
    let (log_path, stdout_io, stderr_io) = open_standby_master_log_stdio(state_dir)?;
    cmd.stdin(Stdio::piped())
        .stdout(stdout_io)
        .stderr(stderr_io);
    detach_child_process(&mut cmd);

    let mut child = cmd.spawn().map_err(GridError::Io)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| GridError::Config("handover take stdin pipe unavailable".into()))?;
    let mut line = format!("{}\n", encode_hex(&directive.handover_secret.0));
    let write_res = stdin
        .write_all(line.as_bytes())
        .and_then(|()| stdin.flush());
    line.zeroize();
    drop(stdin);
    write_res.map_err(GridError::Io)?;
    tracing::info!(
        pid = child.id(),
        state_dir = %state_dir.display(),
        giver = %directive.giver_data_addr,
        next_epoch = directive.next_epoch,
        log_file = %log_path.display(),
        "Spawned detached `oxideswarm handover take` outside worker task tree"
    );
    Ok(())
}

fn detach_child_process(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let mut flags = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
        if rusty_grid_core::capabilities::current_process_standby_job_policy()
            == rusty_grid_core::capabilities::StandbyJobPolicy::AllowedWithBreakaway
        {
            flags |= CREATE_BREAKAWAY_FROM_JOB;
        }
        cmd.creation_flags(flags);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

/// Formats the interactive confirmation prompt for `oxideswarm handover give --to <worker>`
/// (design 0131 D6 #2/#3; no flag skips this question).
#[allow(clippy::too_many_arguments)]
pub(crate) fn format_remote_handover_plan_prompt(
    target_name: &str,
    target_key_short: &str,
    tasks_waiting: usize,
    tasks_running: usize,
    tasks_zero_retry_running: usize,
    files_bytes: u64,
    members_count: usize,
    warnings: &[String],
) -> String {
    let clean_name = sanitize_terminal_text(target_name);
    let clean_key = sanitize_terminal_text(target_key_short);
    let size = format_human_bytes(files_bytes);
    let running_note = if tasks_zero_retry_running > 0 {
        format!("{tasks_running} running ({tasks_zero_retry_running} of them must not run twice)")
    } else {
        format!("{tasks_running} running")
    };
    let mut out = format!(
        "Hand this cluster over to \"{clean_name}\" (key {clean_key})?\n  \
         {tasks_waiting} tasks waiting, {running_note}, {size} of files, {members_count} members\n"
    );
    for w in warnings {
        let clean_w = sanitize_terminal_text(w);
        out.push_str(&format!("  Warning: {clean_w}\n"));
    }
    out.push_str("  The new machine gets the keys of this cluster. Continue? [y/N] ");
    out
}

/// Runs `oxideswarm handover give --to <worker>` (design 0131 D6 #3) on the master machine or from
/// an owner device.
pub(crate) async fn run_remote_give_to_cli(
    target: &str,
    master_flag: Option<String>,
    p2p_ticket_flag: Option<String>,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
) -> GridResult<()> {
    let submit_cfg = config_file.and_then(|c| c.submit.as_ref());
    let connect_addr = if let Some(ticket) = p2p_ticket_flag
        .filter(|s| !s.trim().is_empty())
        .or_else(|| submit_cfg.and_then(|c| c.p2p_ticket.clone()))
    {
        ticket
    } else {
        let raw = resolve_string(
            master_flag,
            CLIENT_MASTER_ENV_VARS,
            submit_cfg.and_then(|c| c.master.clone()),
            DEFAULT_MASTER_ADDR,
        );
        normalize_master_addr(&raw)
    };

    let cluster_secret = client_secret(
        secret_opts,
        config_file,
        SecretSection::Submit,
        &connect_addr,
        false,
    )
    .map_err(|_| {
        GridError::Config(
            "failed to resolve cluster credentials for handover give --to".to_string(),
        )
    })?;

    let mut transport =
        with_client_prefer_local_v3(true, connect_master(&connect_addr, cluster_secret.as_ref()))
            .await?;

    let worker_id = resolve_target_worker_id(&mut transport, target).await?;

    transport
        .send_msg(&ClientMessage::PlanHandover { worker_id })
        .await?;
    let plan = match transport.recv_msg::<ClientResponse>().await? {
        Some(ClientResponse::HandoverPlan {
            plan_id,
            target_name,
            target_key_short,
            tasks_waiting,
            tasks_running,
            tasks_zero_retry_running,
            files_bytes,
            members_count,
            warnings,
            ..
        }) => (
            plan_id,
            target_name,
            target_key_short,
            tasks_waiting,
            tasks_running,
            tasks_zero_retry_running,
            files_bytes,
            members_count,
            warnings,
        ),
        Some(ClientResponse::Error { message }) => return Err(GridError::Config(message)),
        Some(other) => {
            return Err(GridError::HandshakeFailed(format!(
                "unexpected response to PlanHandover: {other:?}"
            )));
        }
        None => return Err(GridError::ConnectionClosed),
    };

    let prompt = format_remote_handover_plan_prompt(
        &plan.1, &plan.2, plan.3, plan.4, plan.5, plan.6, plan.7, &plan.8,
    );
    if !prompt_yes_no_stdin(&prompt)? {
        println!("Handover cancelled; nothing was changed.");
        return Ok(());
    }

    transport
        .send_msg(&ClientMessage::ConfirmHandover { plan_id: plan.0 })
        .await?;

    loop {
        match transport.recv_msg::<ClientResponse>().await {
            Ok(Some(ClientResponse::HandoverProgress { step })) => {
                println!("Handover progress: {}", sanitize_terminal_text(&step));
            }
            Ok(Some(ClientResponse::Error { message })) => {
                return Err(GridError::Config(message));
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                // Old master closed connections for step 4: follow signpost via design 0127 D6.
                break;
            }
        }
    }
    drop(transport);

    println!("Old master closed the connection for step 4; waiting for new master...");
    poll_until_handover_reaches_new_master(&connect_addr, cluster_secret.as_ref()).await
}

async fn resolve_target_worker_id<S>(
    transport: &mut rusty_grid_core::protocol::MessageTransport<S>,
    selector: &str,
) -> GridResult<Uuid>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let trimmed = selector.trim();
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        return Ok(uuid);
    }
    transport.send_msg(&ClientMessage::ListWorkers).await?;
    let workers = match transport.recv_msg::<ClientResponse>().await? {
        Some(ClientResponse::WorkerList { workers }) => workers,
        Some(ClientResponse::Error { message }) => return Err(GridError::Config(message)),
        _ => {
            return Err(GridError::HandshakeFailed(
                "unexpected reply to ListWorkers".into(),
            ));
        }
    };
    let mut matches = Vec::new();
    for w in &workers {
        let Some(id) = w.tags.iter().find_map(|t| {
            t.strip_prefix(ID_TAG_PREFIX)
                .and_then(|raw| Uuid::parse_str(raw).ok())
        }) else {
            continue;
        };
        let id_str = id.to_string();
        if w.name.eq_ignore_ascii_case(trimmed) || id_str.starts_with(trimmed) {
            matches.push((id, w.name.clone()));
        }
    }
    match matches.len() {
        1 => Ok(matches[0].0),
        0 => Err(GridError::Config(format!(
            "no connected worker matches '{trimmed}' (run `oxideswarm workers` to list connected workers)"
        ))),
        _ => Err(GridError::Config(format!(
            "worker selector '{trimmed}' matched multiple workers ({}); pass a full worker UUID",
            matches
                .iter()
                .map(|(id, n)| format!("{n} ({id})"))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

async fn poll_until_handover_reaches_new_master(
    old_addr: &str,
    cluster_secret: Option<&ClusterSecret>,
) -> GridResult<()> {
    let deadline = Instant::now() + REMOTE_POST_CLOSE_POLL_TIMEOUT;
    let relay_url = crate::connect::active_client_relay_url();
    loop {
        let followed: std::sync::Mutex<Option<(String, u64)>> = std::sync::Mutex::new(None);
        let on_handover = |ev: &rusty_grid_control::handover::ClientHandoverEvent| {
            let source = crate::handover_follow::active_client_master_addr_source();
            crate::handover_follow::persist_or_announce_moved_master(
                &source,
                &ev.old_master_addr,
                &ev.new_master_addr,
                ev.epoch,
            );
            if let Ok(mut guard) = followed.lock() {
                *guard = Some((ev.new_master_addr.clone(), ev.epoch));
            }
        };
        let connect_res = with_client_prefer_local_v3(
            true,
            rusty_grid_control::connect::connect_master_with_options(
                old_addr,
                cluster_secret,
                rusty_grid_control::connect::ConnectOptions {
                    relay_url: relay_url.as_deref(),
                    p2p_minimal_default: cfg!(test),
                    on_handover: Some(&on_handover),
                },
            ),
        )
        .await;
        match connect_res {
            Ok((mut transport, _, _)) => {
                let moved = followed.lock().ok().and_then(|g| g.clone());
                if let Some((new_target, epoch)) = moved {
                    let _ = transport.send_msg(&ClientMessage::ClusterStatus).await;
                    if let Ok(Some(ClientResponse::ClusterStatus { .. })) =
                        transport.recv_msg::<ClientResponse>().await
                    {
                        println!(
                            "Handover complete (epoch {epoch}); new master active at {new_target}."
                        );
                        return Ok(());
                    }
                } else {
                    return Err(GridError::HandshakeFailed(format!(
                        "handover rolled back; old master resumed on {old_addr}"
                    )));
                }
            }
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(GridError::Timeout {
                        operation: format!(
                            "waiting for handover signpost / new master after step 4 ({e})"
                        ),
                        duration_secs: REMOTE_POST_CLOSE_POLL_TIMEOUT.as_secs(),
                    });
                }
            }
        }
        tokio::time::sleep(REMOTE_POST_CLOSE_POLL_INTERVAL).await;
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}
