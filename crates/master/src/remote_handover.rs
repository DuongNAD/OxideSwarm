//! Owner-initiated remote handover coordination (`PlanHandover`, `ConfirmHandover`,
//! `MasterMessage::PrepareTakeover`, design 0131 D6 / protocol 13).
//!
//! Design 0127 remains the single handover implementation: after an authorized owner device (or
//! the master machine's own key) plans and confirms a move to an opted-in `--standby-master`
//! v3 member worker, this module generates the single-use 32-byte handover secret, spawns
//! `oxideswarm handover give --pre-shared-secret-stdin` detached from master shutdown, sends
//! `MasterMessage::PrepareTakeover` over the worker's v3 member control lane, and streams
//! `ClientResponse::HandoverProgress` frames until the old master closes connections for step 4.
//! No cluster key or task queue ever travels over client messages or `PrepareTakeover`.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use rusty_grid_core::error::GridResult;
use rusty_grid_core::handover::{HandoverRole, HandoverState};
use rusty_grid_core::noise_auth::{PublicKey, RedactedBytes32};
use rusty_grid_core::placement::IsolationLevel;
use rusty_grid_core::protocol::{
    ClientResponse, MasterMessage, MessageTransport, ProtocolCapabilities,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

use crate::queue::TaskQueue;
use crate::registry::{WorkerRegistry, WorkerStatus};
use crate::server::members::MemberStore;
use crate::server::tasks_and_blobs::send_client_response;

/// Lifetime of an unconfirmed `PlanHandover` (design 0131 D6: 2 minutes, one plan at a time).
pub const HANDOVER_PLAN_TTL: Duration = Duration::from_secs(120);

/// Fixed warning emitted in `ClientResponse::HandoverPlan` whenever the target standby worker runs
/// tasks without OS isolation (`IsolationLevel::Off`, design 0131 D6 #2).
pub const REMOTE_HANDOVER_UNISOLATED_WARNING: &str =
    "target worker runs tasks without isolation; tasks running there can read the keys of this cluster";

/// Machine-readable stdout prefix emitted by `oxideswarm handover give --pre-shared-secret-stdin`
/// as soon as its encrypted data listener is bound.
pub const HANDOVER_DATA_PORT_PREFIX: &str = "HANDOVER_DATA_PORT=";

/// Machine-readable stdout prefix emitted by `oxideswarm handover give --pre-shared-secret-stdin`
/// for each progress milestone forwarded as `ClientResponse::HandoverProgress`.
pub const HANDOVER_PROGRESS_PREFIX: &str = "HANDOVER_PROGRESS=";

/// Maximum time to wait for the spawned `handover give` process to announce `HANDOVER_DATA_PORT=`.
const GIVER_READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Inputs required to launch the detached `handover give` helper for a confirmed remote plan.
#[derive(Debug, Clone)]
pub struct GiveLaunchRequest {
    pub state_dir: PathBuf,
    pub blob_dir: Option<PathBuf>,
    pub p2p_key_file: Option<PathBuf>,
    pub listen_addr: Option<SocketAddr>,
    pub expected_taker_pubkey_hex: String,
    pub handover_secret: RedactedBytes32,
}

/// Running `handover give` helper returned by [`RemoteHandoverLauncher::spawn_giver`].
pub struct SpawnedGiver {
    /// Bound TCP port of the encrypted handover data listener.
    pub data_port: u16,
    /// Progress step names (`"waiting-for-target"`, `"pre-copy"`, ...).
    pub progress_rx: mpsc::Receiver<String>,
    /// Resolves when the helper finishes or aborts before master shutdown.
    pub done_rx: oneshot::Receiver<Result<(), String>>,
    /// Fires if the master fails to deliver `PrepareTakeover` to the target worker before step 3.
    pub cancel_tx: Option<oneshot::Sender<()>>,
}

/// Launches the local `handover give` step-2..7 helper for a confirmed remote handover.
///
/// The production implementation spawns `<current_exe> handover give --pre-shared-secret-stdin`
/// (reusing design 0127 directly with no second handover implementation). Tests may supply a
/// deterministic launcher to exercise plan/confirm state transitions and fault handling.
pub trait RemoteHandoverLauncher: Send + Sync {
    fn spawn_giver(
        &self,
        req: GiveLaunchRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SpawnedGiver, String>> + Send>>;
}

/// Default launcher spawning the current `oxideswarm` binary in `--pre-shared-secret-stdin` mode.
#[derive(Debug, Default)]
pub struct CliSubprocessHandoverLauncher;

impl RemoteHandoverLauncher for CliSubprocessHandoverLauncher {
    fn spawn_giver(
        &self,
        req: GiveLaunchRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SpawnedGiver, String>> + Send>> {
        Box::pin(async move { spawn_cli_handover_give(req).await })
    }
}

async fn spawn_cli_handover_give(req: GiveLaunchRequest) -> Result<SpawnedGiver, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("failed to locate current oxideswarm binary: {e}"))?;
    let mut cmd = tokio::process::Command::new(&exe);
    cmd.arg("handover")
        .arg("give")
        .arg("--pre-shared-secret-stdin")
        .arg("--state-dir")
        .arg(&req.state_dir)
        .arg("--expected-taker-pubkey")
        .arg(&req.expected_taker_pubkey_hex);
    if let Some(ref blob_dir) = req.blob_dir {
        cmd.arg("--blob-dir").arg(blob_dir);
    }
    if let Some(ref p2p_key) = req.p2p_key_file {
        cmd.arg("--p2p-key-file").arg(p2p_key);
    }
    if let Some(listen) = req.listen_addr {
        cmd.arg("--listen").arg(listen.to_string());
    }
    // Detached from master drop/shutdown: step 4 stops this master cleanly while `give` stays
    // alive to serve the temporary moving/moved listener and write `handover.json` (Moved).
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    #[cfg(windows)]
    {
        // Detached from the master's console Ctrl-C / job signals so a clean master stop does not
        // interrupt the detached handover helper.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let mut flags = CREATE_NEW_PROCESS_GROUP;
        if rusty_grid_core::capabilities::current_process_standby_job_policy()
            == rusty_grid_core::capabilities::StandbyJobPolicy::AllowedWithBreakaway
        {
            flags |= CREATE_BREAKAWAY_FROM_JOB;
        }
        cmd.creation_flags(flags);
    }
    #[cfg(unix)]
    {
        // Isolate `handover give` in its own process group so stopping the master (Ctrl-C / launchd)
        // does not terminate the detached handover helper while it completes steps 4-7.
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start `oxideswarm handover give`: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "handover give stdin pipe unavailable".to_string())?;
    let secret_line = rusty_grid_core::noise_auth::RedactedString(format!(
        "{}\n",
        encode_hex(&req.handover_secret.0)
    ));
    let write_res = stdin.write_all(secret_line.as_str().as_bytes()).await;
    drop(secret_line);
    write_res.map_err(|e| format!("failed to pass handover secret on stdin: {e}"))?;
    let _ = stdin.shutdown().await;
    drop(stdin);

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "handover give stdout pipe unavailable".to_string())?;
    let mut stderr = child.stderr.take();
    let mut reader = BufReader::new(stdout).lines();

    let data_port = wait_for_giver_data_port(&mut reader, &mut child, &mut stderr).await?;
    let (progress_tx, progress_rx) = mpsc::channel::<String>(32);
    let (done_tx, done_rx) = oneshot::channel::<Result<(), String>>();
    let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

    tokio::spawn(forward_giver_process(
        child,
        reader,
        stderr,
        progress_tx,
        done_tx,
        cancel_rx,
    ));

    Ok(SpawnedGiver {
        data_port,
        progress_rx,
        done_rx,
        cancel_tx: Some(cancel_tx),
    })
}

async fn wait_for_giver_data_port(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: &mut tokio::process::Child,
    stderr: &mut Option<tokio::process::ChildStderr>,
) -> Result<u16, String> {
    let deadline = Instant::now() + GIVER_READY_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = child.kill().await;
            return Err("timed out waiting for `handover give` data listener".into());
        }
        match tokio::time::timeout(remaining, reader.next_line()).await {
            Ok(Ok(Some(line))) => {
                if let Some(raw) = line.trim().strip_prefix(HANDOVER_DATA_PORT_PREFIX) {
                    return raw
                        .trim()
                        .parse::<u16>()
                        .map_err(|e| format!("invalid handover data port '{raw}': {e}"));
                }
            }
            Ok(Ok(None)) => {
                let status = child.wait().await.ok();
                let mut err_buf = String::new();
                if let Some(mut se) = stderr.take() {
                    let _ = tokio::io::AsyncReadExt::read_to_string(&mut se, &mut err_buf).await;
                }
                let detail = clean_giver_error_message(&err_buf);
                return Err(if detail.is_empty() {
                    format!("`handover give` exited before opening data listener ({status:?})")
                } else {
                    detail
                });
            }
            Ok(Err(e)) => {
                let _ = child.kill().await;
                return Err(format!("failed reading `handover give` stdout: {e}"));
            }
            Err(_) => {
                let _ = child.kill().await;
                return Err("timed out waiting for `handover give` data listener".into());
            }
        }
    }
}

/// Resolves only when `cancel_tx.send(())` explicitly requests cancellation.
/// Dropping `cancel_tx` disarms cancellation (resolves to `Err`, turning this future into pending)
/// so `handover give` survives once `PrepareTakeover` has been dispatched to the target worker.
async fn wait_explicit_cancel(rx: &mut Option<oneshot::Receiver<()>>) {
    match rx {
        Some(r) => match r.await {
            Ok(()) => {}
            Err(_) => {
                *rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

/// Strips outer CLI/GridError wrappers (`Error: `, `Configuration error: `, etc.) from a
/// child `handover give` stderr block so the owner device sees only the single actionable
/// sentence reported by the giver or target (design 0131 D6a).
pub(crate) fn clean_giver_error_message(stderr_text: &str) -> String {
    let last_line = stderr_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut s = last_line;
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

async fn forward_giver_process(
    mut child: tokio::process::Child,
    mut reader: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    stderr: Option<tokio::process::ChildStderr>,
    progress_tx: mpsc::Sender<String>,
    done_tx: oneshot::Sender<Result<(), String>>,
    cancel_rx: oneshot::Receiver<()>,
) {
    // Keep draining stderr in a background task so the child never hits a broken stderr pipe
    // and any failure diagnostic is preserved for reporting.
    let stderr_task = stderr.map(|mut se| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut se, &mut buf).await;
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });
    let mut cancel_opt = Some(cancel_rx);
    loop {
        tokio::select! {
            _ = wait_explicit_cancel(&mut cancel_opt) => {
                let _ = child.kill().await;
                let _ = done_tx.send(Err("handover cancelled before PrepareTakeover was queued".into()));
                return;
            }
            line = reader.next_line() => {
                match line {
                    Ok(Some(text)) => {
                        if let Some(step) = text.trim().strip_prefix(HANDOVER_PROGRESS_PREFIX) {
                            let step = step.trim();
                            if !step.is_empty() {
                                let _ = progress_tx.send(step.to_string()).await;
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }
    let stderr_text = match stderr_task {
        Some(handle) => handle.await.unwrap_or_default(),
        None => String::new(),
    };
    let cleaned_stderr = clean_giver_error_message(&stderr_text);
    let outcome = match child.wait().await {
        Ok(status) if status.success() => Ok(()),
        Ok(status) if cleaned_stderr.is_empty() => {
            Err(format!("handover give aborted with status {status}"))
        }
        Ok(_) => Err(cleaned_stderr),
        Err(e) => Err(format!("failed waiting for handover give: {e}")),
    };
    let _ = done_tx.send(outcome);
}

struct ActiveHandoverPlan {
    plan_id: String,
    creator_pubkey: PublicKey,
    target_worker_id: Uuid,
    target_session_id: u64,
    target_member_pubkey: PublicKey,
    next_epoch: u64,
    expires_at: Instant,
    confirmed: bool,
}

/// Coordinates owner-initiated remote handover plans and execution on one Master instance.
pub struct RemoteHandoverCoordinator {
    state_dir: Option<PathBuf>,
    blob_dir: Option<PathBuf>,
    p2p_key_file: Option<PathBuf>,
    listen_addr: RwLock<Option<SocketAddr>>,
    default_retry_max: u32,
    plan_ttl: Duration,
    launcher: Arc<dyn RemoteHandoverLauncher>,
    active: Mutex<Option<ActiveHandoverPlan>>,
}

impl std::fmt::Debug for RemoteHandoverCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteHandoverCoordinator")
            .field("state_dir", &self.state_dir)
            .field("plan_ttl", &self.plan_ttl)
            .finish()
    }
}

impl Default for RemoteHandoverCoordinator {
    fn default() -> Self {
        Self::new(None, None, None, 3)
    }
}

impl RemoteHandoverCoordinator {
    /// Builds a coordinator for a master instance with optional persistent state paths.
    pub fn new(
        state_dir: Option<PathBuf>,
        blob_dir: Option<PathBuf>,
        p2p_key_file: Option<PathBuf>,
        default_retry_max: u32,
    ) -> Self {
        Self {
            state_dir,
            blob_dir,
            p2p_key_file,
            listen_addr: RwLock::new(None),
            default_retry_max,
            plan_ttl: HANDOVER_PLAN_TTL,
            launcher: Arc::new(CliSubprocessHandoverLauncher),
            active: Mutex::new(None),
        }
    }

    /// Records the master's concrete bound TCP grid listen address (after `TcpListener::bind`).
    pub fn set_listen_addr(&self, addr: SocketAddr) {
        if let Ok(mut guard) = self.listen_addr.write() {
            *guard = Some(addr);
        }
    }

    /// Overrides the plan TTL (used by unit tests for deterministic expiry without sleeping).
    pub fn with_plan_ttl(mut self, ttl: Duration) -> Self {
        self.plan_ttl = ttl;
        self
    }

    /// Replaces the giver subprocess launcher (used by tests).
    pub fn with_launcher(mut self, launcher: Arc<dyn RemoteHandoverLauncher>) -> Self {
        self.launcher = launcher;
        self
    }

    /// Handles `ClientMessage::PlanHandover { worker_id }` for an already-authorized owner or
    /// master-host caller.
    pub async fn create_plan(
        &self,
        creator_pubkey: PublicKey,
        worker_id: Uuid,
        registry: &WorkerRegistry,
        queue: &TaskQueue,
        members: &MemberStore,
    ) -> Result<ClientResponse, String> {
        let state_dir = self.state_dir.clone().ok_or_else(|| {
            "master has no --state-dir on disk; cannot hand over an in-memory master".to_string()
        })?;
        let state = HandoverState::load(&state_dir)
            .map_err(|e| format!("invalid handover.json in {}: {e}", state_dir.display()))?;
        if state.role != HandoverRole::Active {
            return Err(format!(
                "master state is {:?}, not active; cannot plan a new handover",
                state.role
            ));
        }
        let next_epoch = state.epoch.saturating_add(1);

        let mut active_guard = self.active.lock().await;
        let now = Instant::now();
        if let Some(ref existing) = *active_guard {
            if !existing.confirmed
                && (existing.expires_at <= now || existing.creator_pubkey == creator_pubkey)
            {
                *active_guard = None;
            } else {
                return Err(
                    "another handover plan is already active; wait for it to finish or expire"
                        .to_string(),
                );
            }
        }

        let (target_info, target_member_pubkey) =
            validate_standby_target(worker_id, None, registry, members).await?;

        let (tasks_waiting, tasks_running, tasks_zero_retry_running) =
            queue.handover_task_counts(self.default_retry_max).await;
        let members_count = members.list_members().len();
        let blob_dir = self.blob_dir.clone();
        let state_dir_for_size = state_dir.clone();
        let files_bytes = tokio::task::spawn_blocking(move || {
            estimate_handover_files_bytes(&state_dir_for_size, blob_dir.as_deref())
        })
        .await
        .unwrap_or(0);

        let mut warnings = Vec::new();
        if IsolationLevel::from_tags(&target_info.capabilities.tags) == IsolationLevel::Off {
            warnings.push(REMOTE_HANDOVER_UNISOLATED_WARNING.to_string());
        }

        let plan_id = format!("plan-{}", encode_hex(&random_bytes::<8>()?));
        let target_key_short = target_member_pubkey.fingerprint();
        let target_name = target_info.capabilities.name.clone();
        *active_guard = Some(ActiveHandoverPlan {
            plan_id: plan_id.clone(),
            creator_pubkey,
            target_worker_id: worker_id,
            target_session_id: target_info.session_id,
            target_member_pubkey,
            next_epoch,
            expires_at: now + self.plan_ttl,
            confirmed: false,
        });

        Ok(ClientResponse::HandoverPlan {
            plan_id,
            target_worker_id: worker_id,
            target_name,
            target_key_short,
            tasks_waiting,
            tasks_running,
            tasks_zero_retry_running,
            files_bytes,
            members_count,
            warnings,
            expires_in_secs: self.plan_ttl.as_secs(),
        })
    }

    /// Handles `ClientMessage::ConfirmHandover { plan_id }` for an already-authorized owner or
    /// master-host caller, spawning a supervisor task that owns the active plan and streaming
    /// `ClientResponse::HandoverProgress` until master shutdown, pre-commit error, or client
    /// disconnect.
    pub async fn confirm_and_run<S: AsyncRead + AsyncWrite + Unpin + Send>(
        self: &Arc<Self>,
        transport: &mut MessageTransport<S>,
        caller_pubkey: PublicKey,
        plan_id: &str,
        registry: &WorkerRegistry,
        members: &MemberStore,
        shutdown_rx: watch::Receiver<bool>,
    ) -> GridResult<()> {
        let confirmed = match self
            .claim_confirmed_plan(caller_pubkey, plan_id, registry, members)
            .await
        {
            Ok(c) => c,
            Err(message) => {
                send_client_response(transport, &ClientResponse::Error { message }).await?;
                return Ok(());
            }
        };

        // The active plan belongs to the background supervisor task, not to this client
        // connection: even if the phone disconnects immediately after ConfirmHandover (or before
        // `"starting"` is written), the supervisor still runs `handover give` and clears the
        // active plan on every pre-shutdown exit path.
        let (client_tx, mut client_rx) = mpsc::channel::<ClientResponse>(64);
        let coord = Arc::clone(self);
        let plan_id_owned = plan_id.to_string();
        let reg = registry.clone();
        tokio::spawn(async move {
            coord
                .run_confirmed_handover_supervisor(
                    plan_id_owned,
                    confirmed,
                    reg,
                    shutdown_rx,
                    client_tx,
                )
                .await;
        });

        while let Some(resp) = client_rx.recv().await {
            if send_client_response(transport, &resp).await.is_err() {
                // Client disconnected after confirming: supervisor continues independently and
                // clears the active plan on any pre-shutdown failure.
                return Ok(());
            }
        }
        Ok(())
    }

    async fn run_confirmed_handover_supervisor(
        self: Arc<Self>,
        plan_id: String,
        confirmed: ConfirmedPlan,
        registry: WorkerRegistry,
        mut shutdown_rx: watch::Receiver<bool>,
        client_tx: mpsc::Sender<ClientResponse>,
    ) {
        let _ = client_tx.try_send(ClientResponse::HandoverProgress {
            step: "starting".into(),
        });

        let secret_bytes = match random_bytes::<32>() {
            Ok(b) => RedactedBytes32(b),
            Err(message) => {
                self.clear_active_plan(&plan_id).await;
                let _ = client_tx.try_send(ClientResponse::Error { message });
                return;
            }
        };

        let listen_addr = self.listen_addr.read().ok().and_then(|g| *g);
        let launch_req = GiveLaunchRequest {
            state_dir: confirmed.state_dir,
            blob_dir: self.blob_dir.clone(),
            p2p_key_file: self.p2p_key_file.clone(),
            listen_addr,
            expected_taker_pubkey_hex: confirmed.target_member_pubkey.to_hex(),
            handover_secret: secret_bytes,
        };

        let mut spawned = match self.launcher.spawn_giver(launch_req).await {
            Ok(s) => s,
            Err(message) => {
                self.clear_active_plan(&plan_id).await;
                let _ = client_tx.try_send(ClientResponse::Error { message });
                return;
            }
        };

        let (old_master_probe_addr, giver_data_addr) =
            compute_takeover_addrs(listen_addr, spawned.data_port);
        let prepare_msg = MasterMessage::PrepareTakeover {
            handover_secret: secret_bytes,
            data_port: spawned.data_port,
            next_epoch: confirmed.next_epoch,
            old_master_probe_addr,
            giver_data_addr,
        };

        if let Err(e) = registry
            .send_control_to_worker_session(
                &confirmed.target_worker_id,
                Some(confirmed.target_session_id),
                prepare_msg,
            )
            .await
        {
            if let Some(cancel_tx) = spawned.cancel_tx.take() {
                let _ = cancel_tx.send(());
            }
            self.clear_active_plan(&plan_id).await;
            let _ = client_tx.try_send(ClientResponse::Error {
                message: format!("failed to notify target standby worker: {e}"),
            });
            return;
        }
        // Queued PrepareTakeover on the target worker's member control lane: disarm cancel_tx so
        // `handover give` survives master shutdown at step 4.
        let _disarm_cancel = spawned.cancel_tx.take();
        info!(
            plan_id = %plan_id,
            target_worker = %confirmed.target_worker_id,
            data_port = spawned.data_port,
            next_epoch = confirmed.next_epoch,
            "Queued PrepareTakeover for target standby worker"
        );

        let _ = client_tx.try_send(ClientResponse::HandoverProgress {
            step: "notified-target".into(),
        });

        self.supervise_giver_progress(&plan_id, spawned, &mut shutdown_rx, &client_tx)
            .await;
    }

    async fn claim_confirmed_plan(
        &self,
        caller_pubkey: PublicKey,
        plan_id: &str,
        registry: &WorkerRegistry,
        members: &MemberStore,
    ) -> Result<ConfirmedPlan, String> {
        let state_dir = self
            .state_dir
            .clone()
            .ok_or_else(|| "master has no --state-dir on disk".to_string())?;
        let mut active_guard = self.active.lock().await;
        let now = Instant::now();
        let Some(ref mut plan) = *active_guard else {
            return Err("no active handover plan (create one with PlanHandover first)".into());
        };
        if plan.confirmed {
            return Err("a remote handover is already in progress".into());
        }
        if plan.expires_at <= now {
            *active_guard = None;
            return Err("handover plan has expired; create a new plan".into());
        }
        if plan.plan_id != plan_id {
            return Err(format!("unknown handover plan '{plan_id}'"));
        }
        if plan.creator_pubkey != caller_pubkey {
            return Err(
                "handover plan can only be confirmed by the same owner key that created it".into(),
            );
        }
        let target_worker_id = plan.target_worker_id;
        let target_session_id = plan.target_session_id;
        let target_member_pubkey = plan.target_member_pubkey;
        let next_epoch = plan.next_epoch;

        match validate_standby_target(target_worker_id, Some(target_session_id), registry, members)
            .await
        {
            Ok((_, pk)) if pk == target_member_pubkey => {
                plan.confirmed = true;
                Ok(ConfirmedPlan {
                    state_dir,
                    target_worker_id,
                    target_session_id,
                    target_member_pubkey,
                    next_epoch,
                })
            }
            Ok(_) => {
                *active_guard = None;
                Err("target standby worker identity changed before confirmation".into())
            }
            Err(e) => {
                *active_guard = None;
                Err(format!(
                    "target standby worker is no longer ready before confirmation: {e}"
                ))
            }
        }
    }

    async fn clear_active_plan(&self, plan_id: &str) {
        let mut guard = self.active.lock().await;
        if guard.as_ref().is_some_and(|p| p.plan_id == plan_id) {
            *guard = None;
        }
    }

    async fn supervise_giver_progress(
        &self,
        plan_id: &str,
        mut spawned: SpawnedGiver,
        shutdown_rx: &mut watch::Receiver<bool>,
        client_tx: &mpsc::Sender<ClientResponse>,
    ) {
        let mut done_rx = spawned.done_rx;
        loop {
            if *shutdown_rx.borrow() {
                let _ = client_tx.try_send(ClientResponse::HandoverProgress {
                    step: "stopping-old-master".into(),
                });
                return;
            }
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        let _ = client_tx.try_send(ClientResponse::HandoverProgress {
                            step: "stopping-old-master".into(),
                        });
                        return;
                    }
                }
                maybe_step = spawned.progress_rx.recv() => {
                    match maybe_step {
                        Some(step) => {
                            let _ = client_tx.try_send(ClientResponse::HandoverProgress { step });
                        }
                        None => {
                            self.finish_supervised_giver(
                                plan_id,
                                done_rx.await,
                                shutdown_rx,
                                client_tx,
                            )
                            .await;
                            return;
                        }
                    }
                }
                done = &mut done_rx => {
                    self.finish_supervised_giver(plan_id, done, shutdown_rx, client_tx)
                        .await;
                    return;
                }
            }
        }
    }

    async fn finish_supervised_giver(
        &self,
        plan_id: &str,
        done: Result<Result<(), String>, oneshot::error::RecvError>,
        shutdown_rx: &watch::Receiver<bool>,
        client_tx: &mpsc::Sender<ClientResponse>,
    ) {
        match done {
            Ok(Ok(())) => {
                if !*shutdown_rx.borrow() {
                    self.clear_active_plan(plan_id).await;
                }
            }
            Ok(Err(message)) => {
                warn!(plan_id = %plan_id, error = %message, "Remote handover aborted before shutdown");
                self.clear_active_plan(plan_id).await;
                let _ = client_tx.try_send(ClientResponse::Error { message });
            }
            Err(_) => {
                self.clear_active_plan(plan_id).await;
            }
        }
    }
}

struct ConfirmedPlan {
    state_dir: PathBuf,
    target_worker_id: Uuid,
    target_session_id: u64,
    target_member_pubkey: PublicKey,
    next_epoch: u64,
}

async fn validate_standby_target(
    worker_id: Uuid,
    expected_session: Option<u64>,
    registry: &WorkerRegistry,
    members: &MemberStore,
) -> Result<(crate::registry::WorkerInfo, PublicKey), String> {
    let info = registry
        .get_worker(worker_id)
        .await
        .ok_or_else(|| format!("worker {worker_id} is not registered"))?;
    if info.status == WorkerStatus::Disconnected {
        return Err(format!(
            "worker '{}' ({worker_id}) is disconnected",
            info.capabilities.name
        ));
    }
    if let Some(sid) = expected_session {
        if info.session_id != sid {
            return Err(format!(
                "worker '{}' reconnected under a new session",
                info.capabilities.name
            ));
        }
    }
    if !info.features.contains(ProtocolCapabilities::STANDBY_MASTER) {
        return Err(format!(
            "worker '{}' is not enabled as a standby master (start it with --standby-master and a member key)",
            info.capabilities.name
        ));
    }
    if registry.is_worker_p2p(&worker_id).await {
        return Err("this worker is connected over P2P; a move needs a direct address".into());
    }
    let owner_member_id = registry
        .get_worker_owner_member_id(&worker_id)
        .await
        .ok_or_else(|| {
            format!(
                "worker '{}' is not authenticated with a member key (cluster-secret workers cannot receive a remote handover)",
                info.capabilities.name
            )
        })?;
    let member = members
        .list_members()
        .into_iter()
        .find(|m| m.id == owner_member_id)
        .ok_or_else(|| {
            format!(
                "member '{}' for worker '{}' is no longer enrolled",
                owner_member_id, info.capabilities.name
            )
        })?;
    if !member.has_worker_role() {
        return Err(format!(
            "member '{}' no longer has the worker role",
            member.name
        ));
    }
    Ok((info, member.public_key))
}

fn compute_takeover_addrs(
    listen_addr: Option<SocketAddr>,
    data_port: u16,
) -> (Option<String>, Option<String>) {
    let Some(sa) = listen_addr else {
        return (None, None);
    };
    if sa.ip().is_unspecified() {
        (Some(format!(":{}", sa.port())), None)
    } else {
        (
            Some(sa.to_string()),
            Some(SocketAddr::new(sa.ip(), data_port).to_string()),
        )
    }
}

fn estimate_handover_files_bytes(state_dir: &Path, blob_dir: Option<&Path>) -> u64 {
    let mut total = dir_regular_bytes_shallow(state_dir);
    let cold_dir = state_dir.join(crate::cold_results::COLD_RESULTS_DIR);
    if cold_dir.is_dir() {
        total = total.saturating_add(dir_regular_bytes_recursive(&cold_dir, 4));
    }
    let effective_blobs = blob_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_dir.join("blobs"));
    if effective_blobs.is_dir() {
        total = total.saturating_add(dir_regular_bytes_recursive(&effective_blobs, 4));
    }
    total
}

fn dir_regular_bytes_shallow(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
            if meta.file_type().is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn dir_regular_bytes_recursive(dir: &Path, max_depth: usize) -> u64 {
    if max_depth == 0 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() {
            total = total.saturating_add(meta.len());
        } else if meta.file_type().is_dir() {
            total = total.saturating_add(dir_regular_bytes_recursive(&path, max_depth - 1));
        }
    }
    total
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let rng = SystemRandom::new();
    let mut out = [0u8; N];
    rng.fill(&mut out)
        .map_err(|_| "OS CSPRNG failed to generate random bytes".to_string())?;
    Ok(out)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::members::{AuthMode, MemberEntry, MemberRole, MemberStore};
    use crate::server::{MasterServer, ServerConfig};
    use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
    use rusty_grid_core::noise_auth::{v3_client_handshake, HandshakePurpose, NodeKeypair};
    use rusty_grid_core::protocol::{
        ClientMessage, EndpointRole, WireCodec, WorkerMessage, PROTOCOL_VERSION_CURRENT,
    };
    use rusty_grid_core::WorkerCapabilities;
    use tokio::net::TcpStream;

    struct FakeLauncher {
        data_port: u16,
        steps: Vec<String>,
        fail_after: Option<String>,
    }

    impl RemoteHandoverLauncher for FakeLauncher {
        fn spawn_giver(
            &self,
            _req: GiveLaunchRequest,
        ) -> Pin<Box<dyn Future<Output = Result<SpawnedGiver, String>> + Send>> {
            let port = self.data_port;
            let steps = self.steps.clone();
            let fail_after = self.fail_after.clone();
            Box::pin(async move {
                let (ptx, prx) = mpsc::channel(16);
                let (dtx, drx) = oneshot::channel();
                tokio::spawn(async move {
                    for s in steps {
                        let _ = ptx.send(s).await;
                    }
                    drop(ptx);
                    let _ = dtx.send(match fail_after {
                        Some(msg) => Err(msg),
                        None => Ok(()),
                    });
                });
                Ok(SpawnedGiver {
                    data_port: port,
                    progress_rx: prx,
                    done_rx: drx,
                    cancel_tx: None,
                })
            })
        }
    }

    async fn connect_v3_client(
        addr: SocketAddr,
        client_kp: &NodeKeypair,
        master_pub: &PublicKey,
    ) -> MessageTransport<TcpStream> {
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut t = MessageTransport::with_codec(stream, WireCodec::Bincode);
        let sk = v3_client_handshake(&mut t, client_kp, master_pub, HandshakePurpose::Member)
            .await
            .unwrap();
        t.enable_encryption(&sk, EndpointRole::Client);
        t
    }

    async fn connect_v2_client(
        addr: SocketAddr,
        secret: &ClusterSecret,
    ) -> MessageTransport<TcpStream> {
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut t = MessageTransport::with_codec(stream, WireCodec::Bincode);
        let sk = client_handshake(&mut t, secret).await.unwrap();
        t.enable_encryption(&sk, EndpointRole::Client);
        t
    }

    #[allow(clippy::too_many_arguments)]
    async fn register_v3_worker(
        addr: SocketAddr,
        worker_kp: &NodeKeypair,
        master_pub: &PublicKey,
        wid: Uuid,
        name: &str,
        standby: bool,
        isolated: bool,
        proto_ver: u32,
    ) -> (MessageTransport<TcpStream>, ProtocolCapabilities) {
        let mut t = connect_v3_client(addr, worker_kp, master_pub).await;
        let mut caps = WorkerCapabilities::new(name, 4, 8192, false, false, None);
        if isolated {
            caps.tags.push("iso:fs".to_string());
        }
        let mut features = ProtocolCapabilities::all_supported();
        if standby {
            features.insert(ProtocolCapabilities::STANDBY_MASTER);
        }
        t.send_msg(&WorkerMessage::Register {
            worker_id: wid,
            capabilities: caps,
            protocol_version: proto_ver,
            features,
        })
        .await
        .unwrap();
        match t.recv_msg::<MasterMessage>().await.unwrap() {
            Some(MasterMessage::RegisterAck {
                accepted: true,
                features: neg,
                ..
            }) => (t, neg),
            other => panic!("expected accepted RegisterAck, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn p13f_rbac_matrix_and_negative_plan_confirm_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("master-state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let master_kp = NodeKeypair::generate().unwrap();
        let local_host_kp = NodeKeypair::generate().unwrap();
        let owner_kp = NodeKeypair::generate().unwrap();
        let other_admin_kp = NodeKeypair::generate().unwrap();
        let client_only_kp = NodeKeypair::generate().unwrap();
        let worker_only_kp = NodeKeypair::generate().unwrap();
        let standby_uniso_kp = NodeKeypair::generate().unwrap();
        let standby_iso_kp = NodeKeypair::generate().unwrap();
        let v12_worker_kp = NodeKeypair::generate().unwrap();
        let secret = ClusterSecret::generate().unwrap();

        let members = MemberStore::from_entries(vec![
            MemberEntry::new(
                "local-host",
                *local_host_kp.public_key(),
                vec![MemberRole::Admin, MemberRole::Client],
            ),
            MemberEntry::new(
                "owner-phone",
                *owner_kp.public_key(),
                vec![MemberRole::Admin, MemberRole::Client],
            ),
            MemberEntry::new(
                "other-admin",
                *other_admin_kp.public_key(),
                vec![MemberRole::Admin, MemberRole::Client],
            ),
            MemberEntry::new(
                "client-only",
                *client_only_kp.public_key(),
                vec![MemberRole::Client],
            ),
            MemberEntry::new(
                "worker-only",
                *worker_only_kp.public_key(),
                vec![MemberRole::Worker],
            ),
            MemberEntry::new(
                "standby-uniso",
                *standby_uniso_kp.public_key(),
                vec![MemberRole::Worker],
            ),
            MemberEntry::new(
                "standby-iso",
                *standby_iso_kp.public_key(),
                vec![MemberRole::Worker],
            ),
            MemberEntry::new(
                "v12-worker",
                *v12_worker_kp.public_key(),
                vec![MemberRole::Worker],
            ),
        ]);
        members.set_local_host_pubkey(Some(*local_host_kp.public_key()));
        members.set_owner("owner-phone").unwrap();

        let coord = Arc::new(
            RemoteHandoverCoordinator::new(Some(state_dir.clone()), None, None, 3).with_launcher(
                Arc::new(FakeLauncher {
                    data_port: 18_777,
                    steps: vec!["waiting-for-target".into(), "pre-copy".into()],
                    fail_after: Some("simulated pre-commit abort".into()),
                }),
            ),
        );

        let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_dir)
            .with_cluster_secret(secret.clone())
            .with_auth_mode(AuthMode::Both)
            .with_master_noise_key(master_kp.clone())
            .with_members(members);
        cfg.remote_handover = Some(Arc::clone(&coord));
        let handle = MasterServer::spawn(cfg).await.unwrap();
        let addr = handle.server_addr();
        let master_pub = *master_kp.public_key();

        // 1. Connect workers:
        //    - non-standby v3 worker
        //    - v2 cluster-secret worker attempting to advertise STANDBY_MASTER (must be stripped!)
        //    - v12 worker attempting to advertise STANDBY_MASTER (must be stripped!)
        //    - standby v3 worker without isolation
        //    - standby v3 worker with iso:fs
        let wid_plain = Uuid::new_v4();
        let (_w_plain, neg_plain) = register_v3_worker(
            addr,
            &worker_only_kp,
            &master_pub,
            wid_plain,
            "plain-w",
            false,
            false,
            PROTOCOL_VERSION_CURRENT,
        )
        .await;
        assert!(!neg_plain.contains(ProtocolCapabilities::STANDBY_MASTER));

        let wid_v2 = Uuid::new_v4();
        let mut w_v2 = connect_v2_client(addr, &secret).await;
        w_v2.send_msg(&WorkerMessage::Register {
            worker_id: wid_v2,
            capabilities: WorkerCapabilities::new("secret-w", 4, 8192, false, false, None),
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported() | ProtocolCapabilities::STANDBY_MASTER,
        })
        .await
        .unwrap();
        match w_v2.recv_msg::<MasterMessage>().await.unwrap() {
            Some(MasterMessage::RegisterAck {
                accepted: true,
                features,
                ..
            }) => assert!(
                !features.contains(ProtocolCapabilities::STANDBY_MASTER),
                "master must never negotiate STANDBY_MASTER over v2 cluster-secret session"
            ),
            other => panic!("unexpected v2 RegisterAck: {other:?}"),
        }

        let wid_v12 = Uuid::new_v4();
        let (_w_v12, neg_v12) = register_v3_worker(
            addr,
            &v12_worker_kp,
            &master_pub,
            wid_v12,
            "v12-w",
            true,
            true,
            12,
        )
        .await;
        assert!(
            !neg_v12.contains(ProtocolCapabilities::STANDBY_MASTER),
            "master must never negotiate STANDBY_MASTER with a protocol-12 worker"
        );

        let wid_uniso = Uuid::new_v4();
        let (mut w_uniso, neg_uniso) = register_v3_worker(
            addr,
            &standby_uniso_kp,
            &master_pub,
            wid_uniso,
            "standby-uniso",
            true,
            false,
            PROTOCOL_VERSION_CURRENT,
        )
        .await;
        assert!(neg_uniso.contains(ProtocolCapabilities::STANDBY_MASTER));

        let wid_iso = Uuid::new_v4();
        let (w_iso, neg_iso) = register_v3_worker(
            addr,
            &standby_iso_kp,
            &master_pub,
            wid_iso,
            "standby-iso",
            true,
            true,
            PROTOCOL_VERSION_CURRENT,
        )
        .await;
        assert!(neg_iso.contains(ProtocolCapabilities::STANDBY_MASTER));

        // 2. ClaimMasterRole stays refused (design 0131 D6).
        w_uniso
            .send_msg(&WorkerMessage::ClaimMasterRole {
                ticket: rusty_grid_core::arbitrage::MasterLeaseTicket {
                    cluster_id: Uuid::new_v4(),
                    master_id: Uuid::new_v4(),
                    lease_sequence: 1,
                    authority_score: 9999,
                    issued_at_epoch_ms: 1,
                    expires_at_epoch_ms: u64::MAX,
                    signature: vec![0u8; 32],
                },
            })
            .await
            .unwrap();
        assert!(matches!(
            w_uniso.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RoleHandoverAck {
                accepted: false,
                ..
            })
        ));

        // 3. RBAC matrix ("Who may what") on PlanHandover:
        //    - worker-only v3 member -> refused (handshake/role)
        let mut c_worker = connect_v3_client(addr, &worker_only_kp, &master_pub).await;
        c_worker
            .send_msg(&ClientMessage::PlanHandover {
                worker_id: wid_uniso,
            })
            .await
            .unwrap();
        assert!(matches!(
            c_worker.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { .. })
        ));

        //    - client-only v3 member -> refused
        let mut c_client = connect_v3_client(addr, &client_only_kp, &master_pub).await;
        c_client
            .send_msg(&ClientMessage::PlanHandover {
                worker_id: wid_uniso,
            })
            .await
            .unwrap();
        assert!(matches!(
            c_client.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { .. })
        ));

        //    - non-owner admin v3 member -> refused
        let mut c_admin = connect_v3_client(addr, &other_admin_kp, &master_pub).await;
        c_admin
            .send_msg(&ClientMessage::PlanHandover {
                worker_id: wid_uniso,
            })
            .await
            .unwrap();
        assert!(matches!(
            c_admin.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("owner")
        ));

        //    - cluster-secret v2 client -> refused
        let mut c_v2 = connect_v2_client(addr, &secret).await;
        c_v2.send_msg(&ClientMessage::PlanHandover {
            worker_id: wid_uniso,
        })
        .await
        .unwrap();
        assert!(matches!(
            c_v2.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("owner")
        ));

        // 4. Owner key checks target eligibility:
        let mut c_owner = connect_v3_client(addr, &owner_kp, &master_pub).await;

        //    - non-standby worker -> refused with clear --standby-master error
        c_owner
            .send_msg(&ClientMessage::PlanHandover {
                worker_id: wid_plain,
            })
            .await
            .unwrap();
        assert!(matches!(
            c_owner.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("--standby-master")
        ));

        //    - v2 cluster-secret worker -> refused
        c_owner
            .send_msg(&ClientMessage::PlanHandover { worker_id: wid_v2 })
            .await
            .unwrap();
        assert!(matches!(
            c_owner.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { .. })
        ));

        //    - v12 worker -> refused
        c_owner
            .send_msg(&ClientMessage::PlanHandover { worker_id: wid_v12 })
            .await
            .unwrap();
        assert!(matches!(
            c_owner.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { .. })
        ));

        // 5. Owner key plans unisolated standby worker -> succeeds with fixed isolation warning!
        c_owner
            .send_msg(&ClientMessage::PlanHandover {
                worker_id: wid_uniso,
            })
            .await
            .unwrap();
        let plan_id = match c_owner.recv_msg::<ClientResponse>().await.unwrap() {
            Some(ClientResponse::HandoverPlan {
                plan_id,
                target_worker_id,
                target_name,
                target_key_short,
                warnings,
                members_count,
                ..
            }) => {
                assert_eq!(target_worker_id, wid_uniso);
                assert_eq!(target_name, "standby-uniso");
                assert_eq!(
                    target_key_short,
                    standby_uniso_kp.public_key().fingerprint()
                );
                assert_eq!(members_count, 8);
                assert!(
                    warnings
                        .iter()
                        .any(|w| w == REMOTE_HANDOVER_UNISOLATED_WARNING),
                    "expected fixed isolation warning, got: {warnings:?}"
                );
                plan_id
            }
            other => panic!("expected HandoverPlan, got: {other:?}"),
        };

        // 6. Another authorized key (`local-host`) is refused while owner's unconfirmed plan is
        //    active; meanwhile, the SAME owner key replaces its own unconfirmed plan cleanly!
        let mut c_local = connect_v3_client(addr, &local_host_kp, &master_pub).await;
        c_local
            .send_msg(&ClientMessage::PlanHandover { worker_id: wid_iso })
            .await
            .unwrap();
        assert!(matches!(
            c_local.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("already active")
        ));

        c_owner
            .send_msg(&ClientMessage::PlanHandover {
                worker_id: wid_uniso,
            })
            .await
            .unwrap();
        let replaced_plan_id = match c_owner.recv_msg::<ClientResponse>().await.unwrap() {
            Some(ClientResponse::HandoverPlan {
                plan_id: new_id, ..
            }) => {
                assert_ne!(new_id, plan_id);
                new_id
            }
            other => panic!("same owner key must replace its own unconfirmed plan, got: {other:?}"),
        };
        // Old superseded plan_id is no longer valid.
        c_owner
            .send_msg(&ClientMessage::ConfirmHandover { plan_id })
            .await
            .unwrap();
        assert!(matches!(
            c_owner.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("unknown handover plan")
        ));
        let plan_id = replaced_plan_id;

        // 7. Another admin (and even master's own local-host key!) cannot confirm owner's plan!
        c_admin
            .send_msg(&ClientMessage::ConfirmHandover {
                plan_id: plan_id.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(
            c_admin.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { .. })
        ));
        c_local
            .send_msg(&ClientMessage::ConfirmHandover {
                plan_id: plan_id.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(
            c_local.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("same owner key")
        ));

        // 8. Owner confirms -> target receives PrepareTakeover over control lane, owner receives
        //    HandoverProgress frames, and pre-commit abort clears active plan cleanly!
        c_owner
            .send_msg(&ClientMessage::ConfirmHandover { plan_id })
            .await
            .unwrap();
        let prepare_msg =
            tokio::time::timeout(Duration::from_secs(3), w_uniso.recv_msg::<MasterMessage>())
                .await
                .expect("PrepareTakeover timeout")
                .unwrap();
        assert!(matches!(
            prepare_msg,
            Some(MasterMessage::PrepareTakeover {
                data_port: 18_777,
                next_epoch: 1,
                ..
            })
        ));
        let mut steps = Vec::new();
        let mut got_abort = false;
        for _ in 0..8 {
            match c_owner.recv_msg::<ClientResponse>().await.unwrap() {
                Some(ClientResponse::HandoverProgress { step }) => steps.push(step),
                Some(ClientResponse::Error { message }) => {
                    assert!(message.contains("simulated pre-commit abort"), "{message}");
                    got_abort = true;
                    break;
                }
                other => panic!("unexpected confirm reply: {other:?}"),
            }
        }
        assert!(got_abort, "expected pre-commit abort error");
        assert!(steps.contains(&"starting".to_string()));
        assert!(steps.contains(&"notified-target".to_string()));
        assert!(steps.contains(&"pre-copy".to_string()));

        // 9. Master machine's own key (`local-host`) IS allowed to plan isolated standby worker
        //    (no isolation warning!), and if target vanishes before confirm, confirm fails cleanly!
        c_local
            .send_msg(&ClientMessage::PlanHandover { worker_id: wid_iso })
            .await
            .unwrap();
        let iso_plan_id = match c_local.recv_msg::<ClientResponse>().await.unwrap() {
            Some(ClientResponse::HandoverPlan {
                plan_id, warnings, ..
            }) => {
                assert!(
                    warnings.is_empty(),
                    "isolated worker should have no warning: {warnings:?}"
                );
                plan_id
            }
            other => panic!("expected HandoverPlan from local-host, got: {other:?}"),
        };
        // Disconnect the target standby worker cleanly before confirmation.
        drop(w_iso);
        // Wait until registry observes disconnect.
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_deadline {
            if handle
                .registry()
                .get_worker(wid_iso)
                .await
                .is_none_or(|w| w.status == WorkerStatus::Disconnected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        c_local
            .send_msg(&ClientMessage::ConfirmHandover {
                plan_id: iso_plan_id,
            })
            .await
            .unwrap();
        assert!(matches!(
            c_local.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("no longer ready")
        ));

        let _ = handle.shutdown();
    }

    #[tokio::test]
    async fn p13f_expired_plan_is_refused_deterministically() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("master-state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let master_kp = NodeKeypair::generate().unwrap();
        let owner_kp = NodeKeypair::generate().unwrap();
        let standby_kp = NodeKeypair::generate().unwrap();
        let members = MemberStore::from_entries(vec![
            MemberEntry::new(
                "owner",
                *owner_kp.public_key(),
                vec![MemberRole::Admin, MemberRole::Client],
            ),
            MemberEntry::new(
                "standby",
                *standby_kp.public_key(),
                vec![MemberRole::Worker],
            ),
        ]);
        members.set_owner("owner").unwrap();

        let coord = Arc::new(
            RemoteHandoverCoordinator::new(Some(state_dir.clone()), None, None, 3)
                .with_plan_ttl(Duration::ZERO),
        );
        let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_dir)
            .with_auth_mode(AuthMode::Members)
            .with_master_noise_key(master_kp.clone())
            .with_members(members);
        cfg.remote_handover = Some(coord);
        let handle = MasterServer::spawn(cfg).await.unwrap();
        let addr = handle.server_addr();
        let master_pub = *master_kp.public_key();

        let wid = Uuid::new_v4();
        let (_w, _) = register_v3_worker(
            addr,
            &standby_kp,
            &master_pub,
            wid,
            "standby-exp",
            true,
            true,
            PROTOCOL_VERSION_CURRENT,
        )
        .await;

        let mut c = connect_v3_client(addr, &owner_kp, &master_pub).await;
        c.send_msg(&ClientMessage::PlanHandover { worker_id: wid })
            .await
            .unwrap();
        let plan_id = match c.recv_msg::<ClientResponse>().await.unwrap() {
            Some(ClientResponse::HandoverPlan { plan_id, .. }) => plan_id,
            other => panic!("expected HandoverPlan, got: {other:?}"),
        };
        c.send_msg(&ClientMessage::ConfirmHandover { plan_id })
            .await
            .unwrap();
        assert!(matches!(
            c.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("expired")
        ));

        let _ = handle.shutdown();
    }

    struct GatedFailLauncher {
        data_port: u16,
        gate: Arc<tokio::sync::Notify>,
        fail_msg: String,
    }

    impl RemoteHandoverLauncher for GatedFailLauncher {
        fn spawn_giver(
            &self,
            _req: GiveLaunchRequest,
        ) -> Pin<Box<dyn Future<Output = Result<SpawnedGiver, String>> + Send>> {
            let port = self.data_port;
            let gate = Arc::clone(&self.gate);
            let fail_msg = self.fail_msg.clone();
            Box::pin(async move {
                let (ptx, prx) = mpsc::channel(16);
                let (dtx, drx) = oneshot::channel();
                tokio::spawn(async move {
                    let _ = ptx.send("waiting-for-target".into()).await;
                    gate.notified().await;
                    drop(ptx);
                    let _ = dtx.send(Err(fail_msg));
                });
                Ok(SpawnedGiver {
                    data_port: port,
                    progress_rx: prx,
                    done_rx: drx,
                    cancel_tx: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn p13f_client_disconnect_after_confirm_and_before_starting_clears_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("master-state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let master_kp = NodeKeypair::generate().unwrap();
        let owner_kp = NodeKeypair::generate().unwrap();
        let standby_kp = NodeKeypair::generate().unwrap();
        let members = MemberStore::from_entries(vec![
            MemberEntry::new(
                "owner",
                *owner_kp.public_key(),
                vec![MemberRole::Admin, MemberRole::Client],
            ),
            MemberEntry::new(
                "standby",
                *standby_kp.public_key(),
                vec![MemberRole::Worker],
            ),
        ]);
        members.set_owner("owner").unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        let coord = Arc::new(
            RemoteHandoverCoordinator::new(Some(state_dir.clone()), None, None, 3).with_launcher(
                Arc::new(GatedFailLauncher {
                    data_port: 18_881,
                    gate: Arc::clone(&gate),
                    fail_msg: "simulated delayed target timeout".into(),
                }),
            ),
        );
        let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_dir)
            .with_auth_mode(AuthMode::Members)
            .with_master_noise_key(master_kp.clone())
            .with_members(members.clone());
        cfg.remote_handover = Some(Arc::clone(&coord));
        let handle = MasterServer::spawn(cfg).await.unwrap();
        let addr = handle.server_addr();
        let master_pub = *master_kp.public_key();

        let wid = Uuid::new_v4();
        let (mut w_standby, _) = register_v3_worker(
            addr,
            &standby_kp,
            &master_pub,
            wid,
            "standby-disc",
            true,
            true,
            PROTOCOL_VERSION_CURRENT,
        )
        .await;

        // Case A: client closes socket immediately after sending ConfirmHandover, launcher fails later.
        let mut c1 = connect_v3_client(addr, &owner_kp, &master_pub).await;
        c1.send_msg(&ClientMessage::PlanHandover { worker_id: wid })
            .await
            .unwrap();
        let plan_id_a = match c1.recv_msg::<ClientResponse>().await.unwrap() {
            Some(ClientResponse::HandoverPlan { plan_id, .. }) => plan_id,
            other => panic!("expected HandoverPlan, got: {other:?}"),
        };
        c1.send_msg(&ClientMessage::ConfirmHandover { plan_id: plan_id_a })
            .await
            .unwrap();
        // Close confirming client immediately before launcher finishes!
        drop(c1);

        // Wait until supervisor queues PrepareTakeover to the standby worker.
        let msg = tokio::time::timeout(
            Duration::from_secs(3),
            w_standby.recv_msg::<MasterMessage>(),
        )
        .await
        .expect("PrepareTakeover timeout")
        .unwrap();
        assert!(matches!(msg, Some(MasterMessage::PrepareTakeover { .. })));

        // While launcher is still running, a new plan is refused as active.
        let mut c2 = connect_v3_client(addr, &owner_kp, &master_pub).await;
        c2.send_msg(&ClientMessage::PlanHandover { worker_id: wid })
            .await
            .unwrap();
        assert!(matches!(
            c2.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message }) if message.contains("already active")
        ));

        // Now fail the launcher: supervisor clears the active plan even though c1 disconnected!
        gate.notify_one();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut accepted = false;
        while Instant::now() < deadline {
            c2.send_msg(&ClientMessage::PlanHandover { worker_id: wid })
                .await
                .unwrap();
            match c2.recv_msg::<ClientResponse>().await.unwrap() {
                Some(ClientResponse::HandoverPlan { .. }) => {
                    accepted = true;
                    break;
                }
                Some(ClientResponse::Error { .. }) => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                other => panic!("unexpected reply: {other:?}"),
            }
        }
        assert!(
            accepted,
            "new PlanHandover must succeed after detached launcher fails with closed client"
        );

        // Case B: client stream already closed BEFORE `"starting"` is written.
        let plan_id_b = match coord
            .create_plan(
                *owner_kp.public_key(),
                wid,
                handle.registry(),
                handle.queue(),
                &members,
            )
            .await
            .unwrap()
        {
            ClientResponse::HandoverPlan { plan_id, .. } => plan_id,
            other => panic!("expected HandoverPlan, got: {other:?}"),
        };
        let (server_half, client_half) = tokio::io::duplex(64);
        drop(client_half);
        let mut broken_transport = MessageTransport::with_codec(server_half, WireCodec::Bincode);
        let (_shut_tx, shut_rx) = watch::channel(false);
        coord
            .confirm_and_run(
                &mut broken_transport,
                *owner_kp.public_key(),
                &plan_id_b,
                handle.registry(),
                &members,
                shut_rx,
            )
            .await
            .expect("closed client before starting must return Ok(())");

        let msg_b = tokio::time::timeout(
            Duration::from_secs(3),
            w_standby.recv_msg::<MasterMessage>(),
        )
        .await
        .expect("PrepareTakeover B timeout")
        .unwrap();
        assert!(matches!(msg_b, Some(MasterMessage::PrepareTakeover { .. })));

        gate.notify_one();
        let deadline_b = Instant::now() + Duration::from_secs(3);
        let mut accepted_b = false;
        while Instant::now() < deadline_b {
            if coord
                .create_plan(
                    *owner_kp.public_key(),
                    wid,
                    handle.registry(),
                    handle.queue(),
                    &members,
                )
                .await
                .is_ok()
            {
                accepted_b = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            accepted_b,
            "new PlanHandover must succeed after client closed before starting and launcher failed"
        );

        let _ = handle.shutdown();
    }

    #[tokio::test]
    async fn p13f_p2p_worker_refused_at_plan_handover() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("master-state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let master_kp = NodeKeypair::generate().unwrap();
        let owner_kp = NodeKeypair::generate().unwrap();
        let standby_kp = NodeKeypair::generate().unwrap();
        let members = MemberStore::from_entries(vec![
            MemberEntry::new(
                "owner",
                *owner_kp.public_key(),
                vec![MemberRole::Admin, MemberRole::Client],
            ),
            MemberEntry::new(
                "standby-p2p",
                *standby_kp.public_key(),
                vec![MemberRole::Worker],
            ),
        ]);
        members.set_owner("owner").unwrap();

        let coord = Arc::new(RemoteHandoverCoordinator::new(
            Some(state_dir.clone()),
            None,
            None,
            3,
        ));
        let mut cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_dir)
            .with_auth_mode(AuthMode::Members)
            .with_master_noise_key(master_kp.clone())
            .with_members(members);
        cfg.remote_handover = Some(coord);
        let handle = MasterServer::spawn(cfg).await.unwrap();
        let addr = handle.server_addr();
        let master_pub = *master_kp.public_key();

        let wid = Uuid::new_v4();
        let (_w, _) = register_v3_worker(
            addr,
            &standby_kp,
            &master_pub,
            wid,
            "standby-p2p",
            true,
            true,
            PROTOCOL_VERSION_CURRENT,
        )
        .await;
        let session_id = handle.registry().get_worker(wid).await.unwrap().session_id;
        handle
            .registry()
            .set_p2p_session(&wid, session_id, true)
            .await;

        let mut c = connect_v3_client(addr, &owner_kp, &master_pub).await;
        c.send_msg(&ClientMessage::PlanHandover { worker_id: wid })
            .await
            .unwrap();
        assert!(matches!(
            c.recv_msg::<ClientResponse>().await.unwrap(),
            Some(ClientResponse::Error { ref message })
                if message == "this worker is connected over P2P; a move needs a direct address"
        ));

        let _ = handle.shutdown();
    }

    #[test]
    fn p13i_clean_giver_error_message_strips_nested_wrappers() {
        assert_eq!(
            clean_giver_error_message(
                "Error: Configuration error: Configuration error: the folder for the master on this machine is not empty: E:\\state"
            ),
            "the folder for the master on this machine is not empty: E:\\state"
        );
        assert_eq!(
            clean_giver_error_message(
                "some warning line\nError: Connection failed: The new machine does not answer on port 8088"
            ),
            "The new machine does not answer on port 8088"
        );
        assert_eq!(clean_giver_error_message("   \n  "), "");
    }
}
