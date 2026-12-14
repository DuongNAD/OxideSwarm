//! `oxideswarm doctor`: checks a running cluster end to end.
//!
//! Connects like every client command ([`connect_master`]), lists the workers, then runs probes
//! pinned to each worker with a `require:worker=<id>` constraint (`rusty_grid_core::placement`):
//! a built-in task in the worker process, a process start-up, a GEMM on every GPU worker, and a
//! burst of unpinned tasks to see the work spread, then the link kind of each worker (C7) and a
//! blob transfer to each worker (C8). These are checks C1 to C8 of the design record
//! `docs/design/0001-two-node-readiness.md`.
//!
//! Probes are submitted without `wait` and collected with `GetTaskResult` on one connection, so a
//! slow worker does not hold up the others. Nothing runs on a worker but built-in tasks, `echo`
//! and the GEMM; nothing is written outside the per-task sandbox.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use uuid::Uuid;

use rusty_grid_core::blob::TaskInput;
use rusty_grid_core::blob_transfer::BlobChannel;
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::GridError;
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::placement::{
    listed_worker_id, tag_value, IsolationLevel, Placement, ARCH_TAG_PREFIX, ISO_TAG_PREFIX,
    LINK_TAG_PREFIX, OS_TAG_PREFIX, RESERVED_TAG_PREFIXES, STATE_TAG_PREFIX,
};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse, MessageTransport};
use rusty_grid_core::task::{Task, TaskId, TaskRequirements, TaskResult, TaskSpec};
use rusty_grid_core::transport::GridStream;
use rusty_grid_core::WorkerCapabilities;

use crate::connect::{connect_master, describe_auth_error};

/// What the process probe prints; its output must contain it.
pub const PROBE_TOKEN: &str = "oxideswarm-doctor-probe";
/// Largest GEMM the simulated GPU accepts (`SIMULATOR_MAX_DIM` of the worker crate).
pub const SIMULATED_GPU_MAX_DIM: u32 = 2048;
/// Length of one task of the spread check.
pub const SPREAD_TASK_MS: u64 = 500;
/// Tasks of the spread check per connected worker, unless `spread_tasks` says otherwise.
pub const SPREAD_TASKS_PER_WORKER: usize = 4;
/// Size of the blob the throughput probe (C8) moves to direct/TCP workers.
pub const THROUGHPUT_PROBE_BYTES: usize = 8 * 1024 * 1024;
/// Smaller blob C8 moves to a relayed worker so a slow relay still yields a measured rate within
/// [`DoctorOptions::probe_timeout`] instead of timing out at 60 s (`BUG-41`).
pub const THROUGHPUT_PROBE_RELAY_BYTES: usize = 1024 * 1024;
/// Where the throughput probe's blob appears in the worker's task sandbox.
const THROUGHPUT_PROBE_FILE: &str = "doctor-probe.bin";
/// How often outstanding probes are polled.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How often the throughput probe polls, so a fast link is not rounded to the default interval.
const THROUGHPUT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// What a GPU result says when the product passed the CPU check.
const GPU_VERIFIED: &str = "Status: VERIFIED_OK";

/// Options of one run.
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    /// C2 fails with fewer connected workers.
    pub expect_workers: usize,
    /// How long one probe (or the whole spread check) may take.
    pub probe_timeout: Duration,
    /// Matrix edge of the GPU probe (capped at [`SIMULATED_GPU_MAX_DIM`] on a simulated GPU).
    pub gpu_dim: u32,
    /// Tasks of the spread check; `None`: [`SPREAD_TASKS_PER_WORKER`] per connected worker.
    pub spread_tasks: Option<usize>,
    pub skip_gpu: bool,
    pub skip_spread: bool,
    /// Leave out the blob throughput probe (C8).
    pub skip_throughput: bool,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            expect_workers: 1,
            probe_timeout: Duration::from_secs(60),
            gpu_dim: 512,
            spread_tasks: None,
            skip_gpu: false,
            skip_spread: false,
            skip_throughput: false,
        }
    }
}

/// Result of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Warn => "WARN",
            Outcome::Fail => "FAIL",
            Outcome::Skip => "SKIP",
        }
    }
}

/// One line of the report.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    /// `C1` to `C6`.
    pub id: &'static str,
    pub name: &'static str,
    /// The worker a per-worker check ran on.
    pub worker: Option<String>,
    pub outcome: Outcome,
    pub detail: String,
}

/// A worker as the report lists it.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerSummary {
    pub name: String,
    /// From the master's `id:` tag; `None` with a master older than placement support.
    pub id: Option<Uuid>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub cores: usize,
    pub ram_mb: u64,
    /// `none`, the GPU's name, or `<name> (simulated)`.
    pub gpu: String,
    /// Task isolation level from the `iso:` tag: `off`, `fs` or `fs+net`. A worker without the
    /// tag (older, or one that reports none) counts as `off`.
    pub isolation: String,
    pub link: Option<String>,
    /// `direct`, `relay`, `tcp`, or `-` when the master sent no usable `link:` tag.
    pub link_kind: String,
    /// Round-trip time of a P2P link in milliseconds, when the tag carries it.
    pub link_rtt_ms: Option<f64>,
    pub state: Option<String>,
    /// The worker's user tags (everything without a reserved prefix).
    pub tags: Vec<String>,
}

impl WorkerSummary {
    fn of(caps: &WorkerCapabilities) -> Self {
        let value = |prefix: &str| tag_value(&caps.tags, prefix).map(str::to_string);
        let gpu = match (caps.has_gpu, caps.is_simulated_gpu) {
            (_, true) => format!(
                "{} (simulated)",
                caps.gpu_device_name.as_deref().unwrap_or("GPU")
            ),
            (true, false) => caps
                .gpu_device_name
                .clone()
                .unwrap_or_else(|| "GPU".to_string()),
            (false, false) => "none".to_string(),
        };
        let link = value(LINK_TAG_PREFIX);
        let (link_kind, link_rtt_ms) = parse_link(link.as_deref());
        Self {
            name: caps.name.clone(),
            id: listed_worker_id(caps),
            os: value(OS_TAG_PREFIX),
            arch: value(ARCH_TAG_PREFIX),
            cores: caps.cpu_cores,
            ram_mb: caps.ram_mb,
            gpu,
            isolation: IsolationLevel::from_tags(&caps.tags).to_string(),
            link,
            link_kind: link_kind.label().to_string(),
            link_rtt_ms,
            state: value(STATE_TAG_PREFIX),
            tags: caps
                .tags
                .iter()
                .filter(|t| !RESERVED_TAG_PREFIXES.iter().any(|p| t.starts_with(p)))
                .cloned()
                .collect(),
        }
    }

    fn relayed(&self) -> bool {
        self.link_kind == LinkKind::Relay.label()
    }

    /// The LINK column: kind and, for a P2P link, the round-trip time.
    fn link_text(&self) -> String {
        match self.link_rtt_ms {
            Some(rtt) => format!("{} {rtt:.1}ms", self.link_kind),
            None => self.link_kind.clone(),
        }
    }

    fn connected(&self) -> bool {
        self.state.as_deref() != Some("disconnected")
    }

    fn paused(&self) -> bool {
        self.state.as_deref() == Some("paused")
    }
}

/// How the master reaches a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkKind {
    Direct,
    Relay,
    Tcp,
    /// No tag, or one this version does not understand.
    Unknown,
}

impl LinkKind {
    fn label(self) -> &'static str {
        match self {
            LinkKind::Direct => "direct",
            LinkKind::Relay => "relay",
            LinkKind::Tcp => "tcp",
            LinkKind::Unknown => "-",
        }
    }
}

/// Reads the master's `link:` tag value: `Direct P2P (QUIC):<rtt>ms`, `Relay (DERP):<rtt>ms` or
/// `TCP/LAN`. A missing or unrecognised tag is [`LinkKind::Unknown`]; a round-trip time that does
/// not parse is left out.
fn parse_link(tag: Option<&str>) -> (LinkKind, Option<f64>) {
    let Some(tag) = tag.map(str::trim) else {
        return (LinkKind::Unknown, None);
    };
    let (kind_text, rtt_text) = match tag.rsplit_once(':') {
        Some((kind, rtt)) if rtt.trim_end().ends_with("ms") => (kind, Some(rtt)),
        _ => (tag, None),
    };
    let kind = if kind_text.starts_with("Direct") {
        LinkKind::Direct
    } else if kind_text.starts_with("Relay") {
        LinkKind::Relay
    } else if kind_text.starts_with("TCP") {
        LinkKind::Tcp
    } else {
        return (LinkKind::Unknown, None);
    };
    let rtt = rtt_text
        .and_then(|t| {
            t.trim_end()
                .trim_end_matches("ms")
                .trim()
                .parse::<f64>()
                .ok()
        })
        .filter(|ms| ms.is_finite() && *ms >= 0.0);
    (kind, rtt)
}

/// Everything one run found.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub master: String,
    pub workers: Vec<WorkerSummary>,
    pub checks: Vec<Check>,
    /// The master refused the cluster secret, or wants one (exit code 6).
    #[serde(skip)]
    pub auth_failed: bool,
}

impl DoctorReport {
    /// True when at least one check failed.
    pub fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.outcome == Outcome::Fail)
    }

    fn count(&self, outcome: Outcome) -> usize {
        self.checks.iter().filter(|c| c.outcome == outcome).count()
    }

    fn push(
        &mut self,
        id: &'static str,
        name: &'static str,
        worker: Option<&str>,
        outcome: Outcome,
        detail: impl Into<String>,
    ) {
        self.checks.push(Check {
            id,
            name,
            worker: worker.map(str::to_string),
            outcome,
            detail: detail.into(),
        });
    }

    /// The report as the terminal shows it.
    pub fn render(&self) -> String {
        let mut out = format!("OxideSwarm doctor: master {}\n", self.master);
        if !self.workers.is_empty() {
            let connected = self.workers.iter().filter(|w| w.connected()).count();
            out.push_str(&format!(
                "\nWorkers ({connected} connected, {} registered)\n",
                self.workers.len()
            ));
            out.push_str(&format!(
                "  {:<20} {:<9} {:<16} {:>5} {:>9}  {:<28} {:<7} {:<14} {:<10} {}\n",
                "NAME", "ID", "OS/ARCH", "CORES", "RAM MB", "GPU", "ISO", "LINK", "STATE", "TAGS"
            ));
            for w in &self.workers {
                let os_arch = format!(
                    "{}/{}",
                    w.os.as_deref().unwrap_or("?"),
                    w.arch.as_deref().unwrap_or("?")
                );
                out.push_str(&format!(
                    "  {:<20} {:<9} {:<16} {:>5} {:>9}  {:<28} {:<7} {:<14} {:<10} {}\n",
                    w.name,
                    w.id.map(|id| short_id(&id)).unwrap_or_else(|| "?".into()),
                    os_arch,
                    w.cores,
                    w.ram_mb,
                    w.gpu,
                    w.isolation,
                    w.link_text(),
                    w.state.as_deref().unwrap_or("?"),
                    w.tags.join(","),
                ));
            }
        }
        out.push_str("\nChecks\n");
        for c in &self.checks {
            out.push_str(&format!(
                "  {}  {} {:<18} {:<20} {}\n",
                c.outcome.label(),
                c.id,
                c.name,
                c.worker.as_deref().unwrap_or(""),
                c.detail
            ));
        }
        out.push_str(&format!(
            "\nSummary: {} passed, {} warnings, {} failed, {} skipped\n",
            self.count(Outcome::Pass),
            self.count(Outcome::Warn),
            self.count(Outcome::Fail),
            self.count(Outcome::Skip),
        ));
        out
    }
}

/// The first eight characters of a worker id, as the report shows it.
fn short_id(id: &Uuid) -> String {
    id.to_string()[..8].to_string()
}

/// What happened to one submitted task.
#[derive(Debug, Clone)]
enum Collected {
    Done(Box<TaskResult>),
    /// The master refused the task or does not know it (its message).
    Refused(String),
    /// Still not finished at the deadline (its last known state).
    TimedOut(String),
}

/// What a probe checks once its task finished.
#[derive(Debug, Clone, Copy)]
enum ProbeKind {
    InProcess,
    Process,
    Gpu { dim: u32, simulated: bool },
}

impl ProbeKind {
    fn check(self) -> (&'static str, &'static str) {
        match self {
            ProbeKind::InProcess => ("C3", "In-process probe"),
            ProbeKind::Process => ("C4", "Process probe"),
            ProbeKind::Gpu { .. } => ("C5", "GPU probe"),
        }
    }
}

/// A probe pinned to one worker.
struct Probe {
    kind: ProbeKind,
    worker_name: String,
    worker_id: Uuid,
    /// The worker's isolation level (`iso:` tag), shown with the process probe.
    isolation: String,
    task: Result<TaskId, String>,
}

/// One request, one reply.
async fn request(
    transport: &mut MessageTransport<GridStream>,
    message: &ClientMessage,
) -> Result<ClientResponse, GridError> {
    transport.send_msg(message).await.map_err(GridError::from)?;
    match transport.recv_msg::<ClientResponse>().await {
        Ok(Some(response)) => Ok(response),
        Ok(None) => Err(GridError::ConnectionClosed),
        Err(e) => Err(GridError::from(e)),
    }
}

/// Submits `task` without waiting for it.
async fn submit(
    transport: &mut MessageTransport<GridStream>,
    task: Task,
) -> Result<Result<TaskId, String>, GridError> {
    Ok(
        match request(transport, &ClientMessage::SubmitTask { task, wait: false }).await? {
            ClientResponse::TaskSubmitted { task_id } => Ok(task_id),
            ClientResponse::Error { message } => Err(message),
            other => Err(format!("unexpected reply {other:?}")),
        },
    )
}

/// Polls `GetTaskResult` for every task until each one finished or `timeout` passed; tasks still
/// running then are cancelled.
async fn collect(
    transport: &mut MessageTransport<GridStream>,
    tasks: &[TaskId],
    timeout: Duration,
) -> Result<HashMap<TaskId, Collected>, GridError> {
    collect_with(transport, tasks, timeout, POLL_INTERVAL).await
}

/// [`collect`] with its own polling interval.
async fn collect_with(
    transport: &mut MessageTransport<GridStream>,
    tasks: &[TaskId],
    timeout: Duration,
    poll_interval: Duration,
) -> Result<HashMap<TaskId, Collected>, GridError> {
    let deadline = crate::matrix::safe_std_deadline(timeout);
    let mut done: HashMap<TaskId, Collected> = HashMap::new();
    let mut last_state: HashMap<TaskId, String> = HashMap::new();
    let mut transport_stalled = false;
    'poll: loop {
        for &task_id in tasks {
            if done.contains_key(&task_id) {
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break 'poll;
            }
            let resp = match tokio::time::timeout(
                remaining,
                request(transport, &ClientMessage::GetTaskResult { task_id }),
            )
            .await
            {
                Ok(res) => res?,
                Err(_) => {
                    transport_stalled = true;
                    break 'poll;
                }
            };
            match resp {
                ClientResponse::TaskCompleted { result, .. } => {
                    done.insert(task_id, Collected::Done(Box::new(result)));
                }
                ClientResponse::TaskStatusInfo {
                    status,
                    state_name,
                    error,
                    ..
                } => {
                    let state = match error {
                        Some(e) => format!("{state_name}: {e}"),
                        None => state_name,
                    };
                    if status.is_terminal() {
                        done.insert(
                            task_id,
                            Collected::Refused(format!("task ended ({state}) without result")),
                        );
                    } else {
                        last_state.insert(task_id, state);
                    }
                }
                ClientResponse::Error { message } => {
                    done.insert(task_id, Collected::Refused(message));
                }
                other => {
                    done.insert(
                        task_id,
                        Collected::Refused(format!("unexpected reply {other:?}")),
                    );
                }
            }
        }
        if done.len() == tasks.len() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(poll_interval.min(remaining)).await;
    }
    for &task_id in tasks {
        if let std::collections::hash_map::Entry::Vacant(slot) = done.entry(task_id) {
            if !transport_stalled {
                // Best effort: a probe that outlived the run must not keep a slot.
                let cancel_res = tokio::time::timeout(
                    Duration::from_secs(2),
                    request(transport, &ClientMessage::CancelTask { task_id }),
                )
                .await;
                if cancel_res.is_err() || matches!(cancel_res, Ok(Err(_))) {
                    transport_stalled = true;
                }
            }
            let state = last_state
                .remove(&task_id)
                .unwrap_or_else(|| "unknown".to_string());
            slot.insert(Collected::TimedOut(state));
        }
    }
    Ok(done)
}

/// The first line of a failed task's error, standard error or output.
fn failure_text(result: &TaskResult) -> String {
    let text = result
        .error
        .clone()
        .filter(|e| !e.trim().is_empty())
        .unwrap_or_else(|| {
            let stderr = result.stderr_str();
            if stderr.trim().is_empty() {
                result.stdout_str().into_owned()
            } else {
                stderr.into_owned()
            }
        });
    text.lines().next().unwrap_or("").trim().to_string()
}

/// Worker refusal text of a locally paused worker (`Task rejected by worker: paused: ...`).
const PAUSE_REFUSAL_MARKER: &str = "rejected by worker: paused";

/// A probe the worker refused because its contributor paused it is expected, not a fault
/// (design 0113 D3.3): the master may still list the worker as `state:connected`.
fn soften_pause_refusal(outcome: Outcome, detail: String) -> (Outcome, String) {
    if outcome == Outcome::Fail && detail.to_ascii_lowercase().contains(PAUSE_REFUSAL_MARKER) {
        (
            Outcome::Warn,
            format!("worker is paused by its contributor, probe not run: {detail}"),
        )
    } else {
        (outcome, detail)
    }
}

fn judge(probe: &Probe, collected: Option<&Collected>, timeout: Duration) -> (Outcome, String) {
    let (o, d) = judge_raw(probe, collected, timeout);
    soften_pause_refusal(o, d)
}

fn judge_throughput(
    worker: &WorkerSummary,
    worker_id: Uuid,
    probe_bytes: usize,
    collected: Option<&Collected>,
    elapsed: Duration,
    timeout: Duration,
) -> (Outcome, String) {
    let (o, d) = judge_throughput_raw(worker, worker_id, probe_bytes, collected, elapsed, timeout);
    soften_pause_refusal(o, d)
}

/// The verdict of a probe from what its task returned.
fn judge_raw(probe: &Probe, collected: Option<&Collected>, timeout: Duration) -> (Outcome, String) {
    let result = match collected {
        Some(Collected::Done(result)) => result,
        Some(Collected::Refused(message)) => {
            return (
                Outcome::Fail,
                format!("the master refused the probe: {message}"),
            )
        }
        Some(Collected::TimedOut(state)) => {
            return (
                Outcome::Fail,
                format!(
                    "no result within {}s (last state {state}); the worker may be busy, low on available RAM, or above its CPU limit",
                    timeout.as_secs()
                ),
            )
        }
        None => return (Outcome::Fail, "the probe was not collected".to_string()),
    };
    if result.worker_id != probe.worker_id {
        return (
            Outcome::Fail,
            format!(
                "ran on worker {} instead: the master ignores placement constraints (upgrade the master)",
                short_id(&result.worker_id)
            ),
        );
    }
    if result.exit_code != 0 {
        return (
            Outcome::Fail,
            format!("exit code {}: {}", result.exit_code, failure_text(result)),
        );
    }
    let ms = result.execution_time_ms;
    match probe.kind {
        ProbeKind::InProcess => (Outcome::Pass, format!("completed in {ms} ms")),
        ProbeKind::Process => {
            if result.stdout_str().contains(PROBE_TOKEN) {
                (
                    Outcome::Pass,
                    format!("started a process and read its output in {ms} ms"),
                )
            } else {
                (
                    Outcome::Fail,
                    format!(
                        "the process printed {:?} instead of the probe token",
                        result.stdout_str().trim()
                    ),
                )
            }
        }
        ProbeKind::Gpu { dim, simulated } => {
            if !result.stdout_str().contains(GPU_VERIFIED) {
                return (
                    Outcome::Fail,
                    format!(
                        "the product did not pass the CPU check: {}",
                        failure_text(result)
                    ),
                );
            }
            let gflops = 2.0 * f64::from(dim).powi(3) / (ms.max(1) as f64 * 1e6);
            let device = result.device_name.as_deref().unwrap_or("unknown device");
            (
                Outcome::Pass,
                format!(
                    "{dim}x{dim} GEMM verified in {ms} ms, {gflops:.1} GFLOP/s on {device}{}",
                    if simulated {
                        " (simulated: runs on the CPU)"
                    } else {
                        ""
                    }
                ),
            )
        }
    }
}

/// The task a probe submits, pinned to `worker_id`.
fn probe_task(
    kind: ProbeKind,
    worker_id: Uuid,
    os: Option<&str>,
    timeout: Duration,
) -> Option<Task> {
    let timeout_secs = timeout.as_secs().max(1);
    let (spec, mut requirements) = match kind {
        ProbeKind::InProcess => (
            TaskSpec::builtin_test("hash_compute", 10_000),
            TaskRequirements::generic(1, timeout_secs),
        ),
        ProbeKind::Process => {
            let spec = match os? {
                "windows" => {
                    TaskSpec::command("cmd", vec!["/C".into(), "echo".into(), PROBE_TOKEN.into()])
                }
                _ => TaskSpec::command("sh", vec!["-c".into(), format!("echo {PROBE_TOKEN}")]),
            };
            (spec, TaskRequirements::generic(1, timeout_secs))
        }
        ProbeKind::Gpu { dim, .. } => (
            TaskSpec::gpu_compute_with_params("matrix_multiply", vec![1, 2, 3, 4], 16, dim),
            TaskRequirements::gpu(timeout_secs),
        ),
    };
    // BUG-37: match `submit`'s default `ram_mb = 0` so lightweight diagnostic probes do not stay
    // Queued on v0.4.3/v0.4.4 macOS workers when `sysinfo 0.30.13` under-reports available RAM.
    requirements.ram_mb = 0;
    let pin = Placement {
        worker: Some(worker_id.to_string()),
        ..Placement::default()
    };
    Some(Task::new(spec, requirements.with_max_retries(0)).with_placement(&pin))
}

/// Runs every check against the master at `master_addr`.
pub async fn run_doctor(
    master_addr: &str,
    secret: Option<&ClusterSecret>,
    options: &DoctorOptions,
) -> DoctorReport {
    let mut report = DoctorReport {
        master: master_addr.to_string(),
        workers: Vec::new(),
        checks: Vec::new(),
        auth_failed: false,
    };
    if let Err(e) = run_checks(master_addr, secret, options, &mut report).await {
        let detail = describe_auth_error(master_addr, &e).unwrap_or_else(|| e.to_string());
        if matches!(e, GridError::AuthFailed(_) | GridError::AuthRequired(_)) {
            report.auth_failed = true;
        }
        let id = if report.checks.is_empty() { "C1" } else { "--" };
        report.push(id, "Connection", None, Outcome::Fail, detail);
    }
    rusty_grid_core::transport::drain_pending_p2p_client_closes().await;
    report
}

/// The checks; an error is a broken connection, which ends the run.
async fn run_checks(
    master_addr: &str,
    secret: Option<&ClusterSecret>,
    options: &DoctorOptions,
    report: &mut DoctorReport,
) -> Result<(), GridError> {
    // C1: connection, authentication and a first answer (a master that wants a secret this client
    // lacks only says so in its first reply), plus task-store health when `--state-dir` is enabled.
    let started = Instant::now();
    let mut transport = connect_master(master_addr, secret).await?;
    let (listed, store_error) = match request(&mut transport, &ClientMessage::ClusterStatus).await?
    {
        ClientResponse::ClusterStatus {
            workers,
            store_error,
            ..
        } => (workers, store_error),
        other => {
            return Err(GridError::UnexpectedMessage {
                expected: "ClusterStatus".to_string(),
                actual: format!("{other:?}"),
            })
        }
    };
    report.push(
        "C1",
        "Connect",
        None,
        Outcome::Pass,
        format!(
            "{} in {} ms",
            if secret.is_some() {
                "connected and authenticated"
            } else {
                "connected without a cluster secret"
            },
            started.elapsed().as_millis()
        ),
    );
    if let Some(reason) = store_error {
        report.push(
            "C1",
            "Task store",
            None,
            Outcome::Fail,
            format!("task store failed (durability is gone until a restart): {reason}"),
        );
    }

    // C2: who is there.
    report.workers = listed.iter().map(WorkerSummary::of).collect();
    let connected: Vec<WorkerSummary> = report
        .workers
        .iter()
        .filter(|w| w.connected())
        .cloned()
        .collect();
    let mut names: Vec<String> = connected.iter().map(|w| w.name.to_lowercase()).collect();
    names.sort();
    let mut shared: Vec<String> = names
        .windows(2)
        .filter(|pair| pair[0] == pair[1])
        .map(|pair| pair[0].clone())
        .collect();
    shared.dedup();
    let (outcome, detail) = if connected.len() < options.expect_workers {
        (
            Outcome::Fail,
            format!(
                "{} connected, at least {} expected",
                connected.len(),
                options.expect_workers
            ),
        )
    } else if !shared.is_empty() {
        (
            Outcome::Warn,
            format!(
                "{} connected; several workers share the name {} (give each its own --name)",
                connected.len(),
                shared.join(", ")
            ),
        )
    } else {
        (
            Outcome::Pass,
            format!(
                "{} connected (at least {} expected)",
                connected.len(),
                options.expect_workers
            ),
        )
    };
    report.push("C2", "Workers", None, outcome, detail);
    paused_worker_check(report);
    let active_connected: Vec<WorkerSummary> =
        connected.iter().filter(|w| !w.paused()).cloned().collect();

    // C3 to C5: probes pinned to each active connected worker (skipping paused ones).
    let mut probes: Vec<Probe> = Vec::new();
    for w in &active_connected {
        let Some(worker_id) = w.id else {
            report.push(
                "C3",
                "In-process probe",
                Some(w.name.as_str()),
                Outcome::Fail,
                "the master lists workers without ids, so probes cannot be pinned (upgrade the master)",
            );
            continue;
        };
        let caps = listed
            .iter()
            .find(|c| listed_worker_id(c) == Some(worker_id))
            .expect("summaries come from the listed workers");
        let mut kinds = vec![ProbeKind::InProcess, ProbeKind::Process];
        if caps.can_execute_gpu() && !options.skip_gpu {
            let simulated = caps.is_simulated_gpu;
            let dim = if simulated {
                options.gpu_dim.min(SIMULATED_GPU_MAX_DIM)
            } else {
                options.gpu_dim
            };
            kinds.push(ProbeKind::Gpu { dim, simulated });
        }
        for kind in kinds {
            let Some(task) = probe_task(kind, worker_id, w.os.as_deref(), options.probe_timeout)
            else {
                let (id, name) = kind.check();
                report.push(
                    id,
                    name,
                    Some(w.name.as_str()),
                    Outcome::Skip,
                    "the worker reports no os: tag (older worker), so the command is unknown",
                );
                continue;
            };
            let task = submit(&mut transport, task).await?;
            probes.push(Probe {
                kind,
                worker_name: w.name.clone(),
                worker_id,
                isolation: w.isolation.clone(),
                task,
            });
        }
    }
    let submitted: Vec<TaskId> = probes
        .iter()
        .filter_map(|p| p.task.as_ref().ok().copied())
        .collect();
    let collected = collect(&mut transport, &submitted, options.probe_timeout).await?;
    for probe in &probes {
        let (id, name) = probe.kind.check();
        let (outcome, detail) = match &probe.task {
            Ok(task_id) => judge(probe, collected.get(task_id), options.probe_timeout),
            Err(message) => soften_pause_refusal(
                Outcome::Fail,
                format!("the master refused the probe: {message}"),
            ),
        };
        // The process probe is the one that runs under the worker's isolation.
        let detail = match probe.kind {
            ProbeKind::Process => format!("{detail} [{ISO_TAG_PREFIX}{}]", probe.isolation),
            _ => detail,
        };
        report.push(id, name, Some(probe.worker_name.as_str()), outcome, detail);
    }
    if options.skip_gpu {
        report.push("C5", "GPU probe", None, Outcome::Skip, "--skip-gpu");
    } else if !active_connected.is_empty()
        && !listed
            .iter()
            .filter(|c| !c.tags.iter().any(|t| t == "state:paused"))
            .any(|c| c.can_execute_gpu())
    {
        report.push(
            "C5",
            "GPU probe",
            None,
            Outcome::Skip,
            "no active worker advertises a GPU",
        );
    }

    spread_check(&mut transport, options, &active_connected, report).await?;
    link_check(report);
    if !options.skip_throughput {
        throughput_check(
            master_addr,
            secret,
            &mut transport,
            options,
            &active_connected,
            report,
        )
        .await?;
    } else {
        report.push(
            "C8",
            "Blob throughput",
            None,
            Outcome::Skip,
            "--skip-throughput",
        );
    }
    transport.close().await;
    Ok(())
}

/// Emits a `WARN` for each connected worker that is held back due to contributor pause
/// (`state:paused`), without failing `doctor`.
fn paused_worker_check(report: &mut DoctorReport) {
    let paused_names: Vec<String> = report
        .workers
        .iter()
        .filter(|w| w.paused())
        .map(|w| w.name.clone())
        .collect();
    for name in paused_names {
        report.push(
            "C2",
            "Workers",
            Some(name.as_str()),
            Outcome::Warn,
            "worker is paused (state:paused); skipping active probes",
        );
    }
}

/// C7: warns for every connected worker whose link goes through a relay.
fn link_check(report: &mut DoctorReport) {
    let relayed: Vec<String> = report
        .workers
        .iter()
        .filter(|w| w.connected() && w.relayed())
        .map(|w| format!("{} ({})", w.name, w.link_text()))
        .collect();
    let connected = report.workers.iter().filter(|w| w.connected()).count();
    if relayed.is_empty() {
        report.push(
            "C7",
            "Links",
            None,
            Outcome::Pass,
            format!("no relayed link among {connected} connected worker(s)"),
        );
        return;
    }
    for w in report.workers.clone() {
        if w.connected() && w.relayed() {
            report.push(
                "C7",
                "Links",
                Some(w.name.as_str()),
                Outcome::Warn,
                format!(
                    "relayed link ({}): traffic goes through a relay server, so blob transfers will be slower; \
                     a self-hosted relay option is planned (LINK-1)",
                    w.link_text()
                ),
            );
        }
    }
}

/// The bytes of the throughput probe: pseudo-random and different on every run, so neither the
/// master's blob store nor a worker's blob cache can answer from an earlier run.
#[cfg(test)]
fn throughput_payload(seed: Uuid) -> Vec<u8> {
    throughput_payload_of_size(seed, THROUGHPUT_PROBE_BYTES)
}

/// Generates `size` pseudo-random bytes for a throughput probe payload.
fn throughput_payload_of_size(seed: Uuid, size: usize) -> Vec<u8> {
    let (hi, lo) = seed.as_u64_pair();
    let mut state = hi ^ lo.rotate_left(32) | 1;
    let mut out = Vec::with_capacity(size);
    while out.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(size);
    out
}

/// Probe payload size selected for `worker` (1 MiB when relayed, 8 MiB otherwise).
fn throughput_probe_bytes_for_worker(worker: &WorkerSummary) -> usize {
    if worker.relayed() {
        THROUGHPUT_PROBE_RELAY_BYTES
    } else {
        THROUGHPUT_PROBE_BYTES
    }
}

/// Formats decimal megabytes per second (`1e6` bytes/s), using two decimals below 1.0 MB/s so
/// slow relayed rates remain legible.
fn format_throughput_mbps(bytes: usize, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64().max(1e-6);
    let mbps = bytes as f64 / 1e6 / secs;
    if mbps < 1.0 {
        format!("{mbps:.2}")
    } else {
        format!("{mbps:.1}")
    }
}

/// Evaluates one worker's C8 throughput probe outcome and detail message.
fn judge_throughput_raw(
    worker: &WorkerSummary,
    worker_id: Uuid,
    probe_bytes: usize,
    collected: Option<&Collected>,
    elapsed: Duration,
    timeout: Duration,
) -> (Outcome, String) {
    let mib = probe_bytes as f64 / (1024.0 * 1024.0);
    match collected {
        Some(Collected::Done(result)) if result.worker_id != worker_id => (
            Outcome::Fail,
            "ran on another worker: the master ignores placement constraints".to_string(),
        ),
        Some(Collected::Done(result)) if result.exit_code == 0 => {
            let rate = format_throughput_mbps(probe_bytes, elapsed);
            if worker.relayed() {
                (
                    Outcome::Warn,
                    format!(
                        "fetch to the worker over {}: {mib:.0} MiB in {} ms, {rate} MB/s (relayed link; smaller probe, submit to result, includes scheduling and a {} ms task)",
                        worker.link_text(),
                        elapsed.as_millis(),
                        result.execution_time_ms
                    ),
                )
            } else {
                (
                    Outcome::Pass,
                    format!(
                        "fetch to the worker over {}: {mib:.0} MiB in {} ms, {rate} MB/s (submit to result, includes scheduling and a {} ms task)",
                        worker.link_text(),
                        elapsed.as_millis(),
                        result.execution_time_ms
                    ),
                )
            }
        }
        Some(Collected::Done(result)) => (
            Outcome::Fail,
            format!("exit code {}: {}", result.exit_code, failure_text(result)),
        ),
        Some(Collected::Refused(message)) => (
            Outcome::Fail,
            format!("the master refused the probe: {message}"),
        ),
        Some(Collected::TimedOut(state)) => (
            Outcome::Fail,
            format!(
                "no result within {}s (last state {state}); the worker may not support file transfer or the link is very slow",
                timeout.as_secs()
            ),
        ),
        None => (Outcome::Fail, "the probe was not collected".to_string()),
    }
}

struct ProbeTempGuard(PathBuf);

impl Drop for ProbeTempGuard {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.0) {
            if !is_link_or_reparse(&meta) && meta.is_file() {
                let _ = std::fs::remove_file(&self.0);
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

fn validate_probe_temp_dir(base_dir: &Path) -> Result<PathBuf, String> {
    if base_dir.as_os_str().is_empty() {
        return Err("cannot stage the probe file: temp directory path is empty".to_string());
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
        format!(
            "cannot inspect probe temp directory '{}': {e}",
            normalized.display()
        )
    })?;
    if is_link_or_reparse(&meta) {
        return Err(format!(
            "refusing symbolic link or reparse point probe temp directory '{}'",
            normalized.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "probe temp path '{}' is not a directory",
            normalized.display()
        ));
    }
    Ok(normalized)
}

/// Stages a fresh `size`-byte probe file inside `temp_dir`, uploads it over `connection`, and
/// removes the temp file on both completion and future cancellation/drop.
async fn stage_and_upload_probe_in<C: BlobChannel>(
    connection: &C,
    temp_dir: &Path,
    size: usize,
) -> Result<(crate::blobs::PreparedInputs, Duration), String> {
    let base = validate_probe_temp_dir(temp_dir)?;
    let path = base.join(format!("oxideswarm-doctor-{}.bin", Uuid::new_v4()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("cannot stage the probe file: {e}"))?;
    let _guard = ProbeTempGuard(path.clone());
    let payload = throughput_payload_of_size(Uuid::new_v4(), size);
    std::io::Write::write_all(&mut file, &payload)
        .map_err(|e| format!("cannot stage the probe file: {e}"))?;
    drop(file);
    let prepared = crate::blobs::scan_input_paths_with_limits(
        &[(path, Some(THROUGHPUT_PROBE_FILE.into()))],
        crate::blobs::InputLimits {
            max_files: 1,
            max_bytes: size as u64,
        },
    )?;
    let started = Instant::now();
    crate::blobs::upload_inputs(connection, &prepared).await?;
    Ok((prepared, started.elapsed()))
}

/// Stages a fresh `size`-byte probe file, uploads it over `connection`, and removes the temp file.
async fn stage_and_upload_probe(
    connection: &crate::blobs::BlobConnection,
    size: usize,
) -> Result<(crate::blobs::PreparedInputs, Duration), String> {
    stage_and_upload_probe_in(connection, &std::env::temp_dir(), size).await
}

/// The task that makes a worker fetch and read the probe blob.
fn throughput_task(worker_id: Uuid, os: &str, inputs: &[TaskInput], timeout: Duration) -> Task {
    let spec = match os {
        "windows" => TaskSpec::command(
            "cmd",
            vec![
                "/C".into(),
                "certutil".into(),
                "-hashfile".into(),
                THROUGHPUT_PROBE_FILE.into(),
                "SHA256".into(),
            ],
        ),
        _ => TaskSpec::command("cksum", vec![THROUGHPUT_PROBE_FILE.into()]),
    };
    let pin = Placement {
        worker: Some(worker_id.to_string()),
        ..Placement::default()
    };
    let mut req = TaskRequirements::generic(1, timeout.as_secs().max(1)).with_max_retries(0);
    req.ram_mb = 0;
    Task::new(spec, req)
        .with_placement(&pin)
        .with_inputs(inputs.to_vec())
}

/// C8: moves a fixed-size blob to every connected worker and reports MB/s.
///
/// The 8 MiB blob is uploaded to the master once (timed on its own); each direct/TCP worker then
/// runs a pinned `cksum` (`certutil` on Windows) on it, while any relayed worker fetches a smaller
/// 1 MiB probe (`THROUGHPUT_PROBE_RELAY_BYTES`) and reports its measured rate as a warning instead
/// of timing out at 60 s (`BUG-41`). The worker figure is the time from submit to result and so
/// includes scheduling and the task's own run; it is a lower bound on the link speed. Workers are
/// probed one after the other so they do not share the master's bandwidth.
async fn throughput_check(
    master_addr: &str,
    secret: Option<&ClusterSecret>,
    transport: &mut MessageTransport<GridStream>,
    options: &DoctorOptions,
    connected: &[WorkerSummary],
    report: &mut DoctorReport,
) -> Result<(), GridError> {
    const NAME: &str = "Blob throughput";
    if connected.is_empty() {
        report.push("C8", NAME, None, Outcome::Skip, "no connected worker");
        return Ok(());
    }
    let mib = THROUGHPUT_PROBE_BYTES as f64 / (1024.0 * 1024.0);
    let any_relayed = connected.iter().any(WorkerSummary::relayed);

    let outcome = async {
        let connection = crate::blobs::BlobConnection::connect(master_addr, secret)
            .await
            .map_err(|e| e.to_string())?;
        let full_res = match tokio::time::timeout(
            options.probe_timeout,
            stage_and_upload_probe(&connection, THROUGHPUT_PROBE_BYTES),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(format!(
                "timed out uploading the probe blob after {}s",
                options.probe_timeout.as_secs()
            )),
        };
        let relay_res = if full_res.is_ok() && any_relayed {
            Some(
                match tokio::time::timeout(
                    options.probe_timeout,
                    stage_and_upload_probe(&connection, THROUGHPUT_PROBE_RELAY_BYTES),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(format!(
                        "timed out uploading the relay probe blob after {}s",
                        options.probe_timeout.as_secs()
                    )),
                },
            )
        } else {
            None
        };
        connection.close().await;
        let (prepared_full, upload) = full_res?;
        let prepared_relay = match relay_res {
            Some(res) => Some(res?.0),
            None => None,
        };
        Ok::<_, String>((prepared_full, upload, prepared_relay))
    }
    .await;
    let (prepared_full, upload, prepared_relay) = match outcome {
        Ok(ok) => ok,
        Err(message) => {
            let (outcome, detail) = if message.contains("no blob store") {
                (
                    Outcome::Skip,
                    "the master has no blob store (start it with --blob-dir), so it cannot move files"
                        .to_string(),
                )
            } else {
                (
                    Outcome::Warn,
                    format!("could not upload the probe blob: {message}"),
                )
            };
            report.push("C8", NAME, None, outcome, detail);
            return Ok(());
        }
    };
    report.push(
        "C8",
        NAME,
        None,
        Outcome::Pass,
        format!(
            "upload to the master: {mib:.0} MiB in {} ms, {} MB/s",
            upload.as_millis(),
            format_throughput_mbps(THROUGHPUT_PROBE_BYTES, upload)
        ),
    );

    for w in connected {
        let (Some(worker_id), Some(os)) = (w.id, w.os.as_deref()) else {
            report.push(
                "C8",
                NAME,
                Some(w.name.as_str()),
                Outcome::Skip,
                "the worker reports no id: or os: tag (older master or worker)",
            );
            continue;
        };
        let probe_bytes = throughput_probe_bytes_for_worker(w);
        let inputs = if w.relayed() {
            &prepared_relay
                .as_ref()
                .expect("relayed probe staged when any_relayed")
                .inputs
        } else {
            &prepared_full.inputs
        };
        let task = throughput_task(worker_id, os, inputs, options.probe_timeout);
        let started = Instant::now();
        let task_id = match submit(transport, task).await? {
            Ok(id) => id,
            Err(message) => {
                report.push(
                    "C8",
                    NAME,
                    Some(w.name.as_str()),
                    Outcome::Warn,
                    format!("the master refused the probe task: {message}"),
                );
                continue;
            }
        };
        let collected = collect_with(
            transport,
            &[task_id],
            options.probe_timeout,
            THROUGHPUT_POLL_INTERVAL,
        )
        .await?;
        let elapsed = started.elapsed();
        let (outcome, detail) = judge_throughput(
            w,
            worker_id,
            probe_bytes,
            collected.get(&task_id),
            elapsed,
            options.probe_timeout,
        );
        report.push("C8", NAME, Some(w.name.as_str()), outcome, detail);
    }
    Ok(())
}

/// C6: unpinned tasks spread over the workers.
async fn spread_check(
    transport: &mut MessageTransport<GridStream>,
    options: &DoctorOptions,
    connected: &[WorkerSummary],
    report: &mut DoctorReport,
) -> Result<(), GridError> {
    if options.skip_spread {
        report.push("C6", "Spread", None, Outcome::Skip, "--skip-spread");
        return Ok(());
    }
    if connected.is_empty() {
        report.push("C6", "Spread", None, Outcome::Skip, "no connected worker");
        return Ok(());
    }
    let count = options
        .spread_tasks
        .unwrap_or_else(|| SPREAD_TASKS_PER_WORKER.saturating_mul(connected.len()))
        .max(1);
    let started = Instant::now();
    let mut tasks = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let mut req = TaskRequirements::generic(1, options.probe_timeout.as_secs().max(1))
            .with_max_retries(0);
        req.ram_mb = 0;
        let task = Task::new(
            TaskSpec::BuiltinTest {
                test_name: "sleep".into(),
                iterations: 0,
                duration_ms: SPREAD_TASK_MS,
                should_fail: false,
                require_gpu: false,
            },
            req,
        );
        match submit(transport, task).await? {
            Ok(task_id) => tasks.push(task_id),
            Err(message) => {
                report.push(
                    "C6",
                    "Spread",
                    None,
                    Outcome::Fail,
                    format!("the master refused a task: {message}"),
                );
                return Ok(());
            }
        }
    }
    let collected = collect(transport, &tasks, options.probe_timeout).await?;
    let elapsed_ms = started.elapsed().as_millis();
    let mut per_worker: HashMap<Uuid, usize> = HashMap::new();
    let mut unfinished = 0usize;
    for task_id in &tasks {
        match collected.get(task_id) {
            Some(Collected::Done(result)) if result.exit_code == 0 => {
                *per_worker.entry(result.worker_id).or_default() += 1;
            }
            _ => unfinished += 1,
        }
    }
    let name_of = |id: &Uuid| {
        connected
            .iter()
            .find(|w| w.id == Some(*id))
            .map(|w| w.name.clone())
            .unwrap_or_else(|| short_id(id))
    };
    let mut spread: Vec<(String, usize)> =
        per_worker.iter().map(|(id, n)| (name_of(id), *n)).collect();
    spread.sort();
    let spread_text = spread
        .iter()
        .map(|(name, n)| format!("{name} {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let (outcome, detail) = if unfinished > 0 {
        (
            Outcome::Fail,
            format!(
                "{unfinished} of {count} tasks did not complete within {}s",
                options.probe_timeout.as_secs()
            ),
        )
    } else if connected.len() >= 2 && per_worker.len() < 2 {
        (
            Outcome::Warn,
            format!(
                "all {count} tasks ran on {spread_text}; the other workers took none (busy, above their CPU limit, or kept free for GPU work)"
            ),
        )
    } else {
        (
            Outcome::Pass,
            format!(
                "{count} tasks of {SPREAD_TASK_MS} ms finished in {elapsed_ms} ms on {} worker(s): {spread_text}",
                per_worker.len()
            ),
        )
    };
    report.push("C6", "Spread", None, outcome, detail);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(name: &str, tags: &[&str]) -> WorkerCapabilities {
        WorkerCapabilities::new(name, 8, 16_384, false, false, None)
            .with_tags(tags.iter().map(|t| t.to_string()).collect())
    }

    #[test]
    fn test_worker_summary_reads_the_master_and_worker_tags() {
        let id = Uuid::new_v4();
        let summary = WorkerSummary::of(&caps(
            "MAC",
            &[
                "os:macos",
                "arch:aarch64",
                "laptop",
                "link:TCP/LAN",
                &format!("id:{id}"),
                "state:busy",
            ],
        ));
        assert_eq!(summary.id, Some(id));
        assert_eq!(summary.os.as_deref(), Some("macos"));
        assert_eq!(summary.arch.as_deref(), Some("aarch64"));
        assert_eq!(summary.link.as_deref(), Some("TCP/LAN"));
        assert_eq!(summary.state.as_deref(), Some("busy"));
        assert_eq!(summary.tags, ["laptop"], "only user tags");
        assert_eq!(summary.gpu, "none");
        assert!(summary.connected());
        assert!(!WorkerSummary::of(&caps("x", &["state:disconnected"])).connected());
    }

    #[test]
    fn test_probe_tasks_are_pinned_and_valid() {
        let id = Uuid::new_v4();
        let timeout = Duration::from_secs(30);
        for (kind, os) in [
            (ProbeKind::InProcess, None),
            (ProbeKind::Process, Some("windows")),
            (ProbeKind::Process, Some("macos")),
            (
                ProbeKind::Gpu {
                    dim: 256,
                    simulated: false,
                },
                Some("linux"),
            ),
        ] {
            let task = probe_task(kind, id, os, timeout).expect("a probe task");
            task.validate()
                .expect("probe tasks pass the master's validation");
            assert_eq!(
                task.placement().unwrap().worker.as_deref(),
                Some(id.to_string().as_str())
            );
            assert_eq!(
                task.requirements.max_retries,
                Some(0),
                "no retry hides a failure"
            );
        }
        assert!(
            probe_task(ProbeKind::Process, id, None, timeout).is_none(),
            "no os tag: no command"
        );
        match probe_task(ProbeKind::Process, id, Some("windows"), timeout)
            .unwrap()
            .spec
        {
            TaskSpec::Command { program, args, .. } => {
                assert_eq!(program, "cmd");
                assert_eq!(args, ["/C", "echo", PROBE_TOKEN]);
            }
            other => panic!("{other:?}"),
        }
    }

    fn done(worker_id: Uuid, exit_code: i32, stdout: &str) -> Collected {
        let mut result =
            TaskResult::success(worker_id, TaskId::new(), stdout.to_string(), 12, false);
        result.exit_code = exit_code;
        Collected::Done(Box::new(result))
    }

    #[test]
    fn test_judge() {
        let worker_id = Uuid::new_v4();
        let probe = |kind| Probe {
            kind,
            worker_name: "w".into(),
            worker_id,
            isolation: "off".into(),
            task: Ok(TaskId::new()),
        };
        let timeout = Duration::from_secs(5);
        let in_process = probe(ProbeKind::InProcess);
        assert_eq!(
            judge(&in_process, Some(&done(worker_id, 0, "ok")), timeout).0,
            Outcome::Pass
        );
        let (outcome, detail) = judge(&in_process, Some(&done(Uuid::new_v4(), 0, "ok")), timeout);
        assert_eq!(outcome, Outcome::Fail);
        assert!(detail.contains("ignores placement"), "{detail}");
        let (outcome, detail) = judge(&in_process, Some(&done(worker_id, 3, "boom")), timeout);
        assert_eq!(outcome, Outcome::Fail);
        assert!(
            detail.contains("exit code 3") && detail.contains("boom"),
            "{detail}"
        );
        let (outcome, detail) = judge(
            &in_process,
            Some(&Collected::TimedOut("Queued".into())),
            timeout,
        );
        assert_eq!(outcome, Outcome::Fail);
        assert!(
            detail.contains("within 5s") && detail.contains("Queued"),
            "{detail}"
        );

        let process = probe(ProbeKind::Process);
        assert_eq!(
            judge(
                &process,
                Some(&done(worker_id, 0, &format!("{PROBE_TOKEN}\r\n"))),
                timeout
            )
            .0,
            Outcome::Pass
        );
        assert_eq!(
            judge(
                &process,
                Some(&done(worker_id, 0, "something else")),
                timeout
            )
            .0,
            Outcome::Fail
        );

        let gpu = probe(ProbeKind::Gpu {
            dim: 512,
            simulated: true,
        });
        let (outcome, detail) = judge(
            &gpu,
            Some(&done(worker_id, 0, "...\nStatus: VERIFIED_OK\n")),
            timeout,
        );
        assert_eq!(outcome, Outcome::Pass);
        assert!(
            detail.contains("512x512") && detail.contains("simulated"),
            "{detail}"
        );
        assert_eq!(
            judge(
                &gpu,
                Some(&done(worker_id, 0, "Status: VERIFICATION_FAILED")),
                timeout
            )
            .0,
            Outcome::Fail
        );
    }

    #[test]
    fn test_report_shows_each_workers_isolation_level() {
        let summary = |tags: &[&str]| WorkerSummary::of(&caps("W", tags));
        assert_eq!(summary(&["os:macos", "iso:fs+net"]).isolation, "fs+net");
        assert_eq!(summary(&["iso:fs", "laptop"]).isolation, "fs");
        assert_eq!(summary(&["os:linux"]).isolation, "off");
        assert!(
            summary(&["iso:fs", "laptop"]).tags == ["laptop"],
            "the iso: tag is reserved, not a user tag"
        );
        let report = DoctorReport {
            master: "m".into(),
            workers: vec![summary(&["os:macos", "iso:fs+net"])],
            checks: Vec::new(),
            auth_failed: false,
        };
        assert!(report.render().contains("fs+net"));
        assert_eq!(
            serde_json::to_value(&report).unwrap()["workers"][0]["isolation"],
            "fs+net"
        );
    }

    #[test]
    fn test_report_rendering_and_outcome() {
        let mut report = DoctorReport {
            master: "127.0.0.1:8088".into(),
            workers: vec![WorkerSummary::of(&caps(
                "MAC",
                &["os:macos", "arch:aarch64"],
            ))],
            checks: Vec::new(),
            auth_failed: false,
        };
        report.push("C1", "Connect", None, Outcome::Pass, "connected in 3 ms");
        report.push("C6", "Spread", None, Outcome::Warn, "all on one worker");
        assert!(!report.failed());
        let text = report.render();
        assert!(
            text.contains("MAC") && text.contains("macos/aarch64"),
            "{text}"
        );
        assert!(text.contains("PASS  C1"), "{text}");
        let header = text.lines().find(|l| l.contains("NAME")).unwrap();
        assert!(header.contains("ISO"), "{header}");
        let row = text.lines().find(|l| l.contains("macos/aarch64")).unwrap();
        assert!(
            row.contains(" off "),
            "a worker without iso: counts as off: {row}"
        );
        assert!(
            text.contains("1 passed, 1 warnings, 0 failed, 0 skipped"),
            "{text}"
        );
        report.push("C3", "In-process probe", Some("MAC"), Outcome::Fail, "x");
        assert!(report.failed());
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["checks"][2]["outcome"], "fail");
        assert_eq!(json["workers"][0]["isolation"], "off");
        assert!(json.get("auth_failed").is_none());
    }

    #[test]
    fn test_parse_link_reads_the_masters_tag() {
        assert_eq!(
            parse_link(Some("Direct P2P (QUIC):4.5ms")),
            (LinkKind::Direct, Some(4.5))
        );
        assert_eq!(
            parse_link(Some("Relay (DERP):120.0ms")),
            (LinkKind::Relay, Some(120.0))
        );
        assert_eq!(
            parse_link(Some("Direct P2P (QUIC)")),
            (LinkKind::Direct, None)
        );
        assert_eq!(parse_link(Some("TCP/LAN")), (LinkKind::Tcp, None));
        assert_eq!(parse_link(None), (LinkKind::Unknown, None));
        assert_eq!(
            parse_link(Some("carrier pigeon")),
            (LinkKind::Unknown, None)
        );
        assert_eq!(
            parse_link(Some("Relay (DERP):fastms")),
            (LinkKind::Relay, None),
            "an unreadable round-trip time is left out"
        );
    }

    #[test]
    fn test_report_shows_the_link_column_and_warns_about_a_relayed_worker() {
        let mut report = DoctorReport {
            master: "m".into(),
            workers: vec![
                WorkerSummary::of(&caps("lan", &["os:linux", "link:TCP/LAN"])),
                WorkerSummary::of(&caps("far", &["os:linux", "link:Relay (DERP):88.0ms"])),
                WorkerSummary::of(&caps("near", &["os:linux", "link:Direct P2P (QUIC):3.2ms"])),
                WorkerSummary::of(&caps("old", &["os:linux"])),
            ],
            checks: Vec::new(),
            auth_failed: false,
        };
        link_check(&mut report);
        let text = report.render();
        assert!(
            text.lines()
                .any(|l| l.contains("NAME") && l.contains("LINK")),
            "{text}"
        );
        let row = |name: &str| {
            text.lines()
                .find(|l| l.trim_start().starts_with(name))
                .unwrap()
        };
        assert!(row("lan").contains(" tcp "), "{text}");
        assert!(row("far").contains("relay 88.0ms"), "{text}");
        assert!(row("near").contains("direct 3.2ms"), "{text}");
        assert!(row("old").contains(" - "), "{text}");
        let warns: Vec<&Check> = report
            .checks
            .iter()
            .filter(|c| c.outcome == Outcome::Warn)
            .collect();
        assert_eq!(warns.len(), 1, "only the relayed worker: {text}");
        assert_eq!(warns[0].worker.as_deref(), Some("far"));
        assert!(
            warns[0].detail.contains("slower") && warns[0].detail.contains("planned (LINK-1)"),
            "{text}"
        );
        assert!(!report.failed(), "a relayed link warns, it does not fail");
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["workers"][1]["link_kind"], "relay");
        assert_eq!(json["workers"][1]["link_rtt_ms"], 88.0);

        let mut clean = DoctorReport {
            master: "m".into(),
            workers: vec![WorkerSummary::of(&caps("lan", &["link:TCP/LAN"]))],
            checks: Vec::new(),
            auth_failed: false,
        };
        link_check(&mut clean);
        assert_eq!(clean.checks[0].outcome, Outcome::Pass);
    }

    #[test]
    fn test_throughput_probe_task_and_payload() {
        let id = Uuid::new_v4();
        let a = throughput_payload(Uuid::new_v4());
        assert_eq!(a.len(), THROUGHPUT_PROBE_BYTES);
        assert_ne!(
            a,
            throughput_payload(Uuid::new_v4()),
            "differs on every run"
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("oxideswarm-doctor-unit.bin");
        std::fs::write(&file, &a[..1024]).unwrap();
        let prepared =
            crate::blobs::scan_input_paths(&[(file, Some(THROUGHPUT_PROBE_FILE.into()))]).unwrap();
        for os in ["windows", "macos", "linux"] {
            let task = throughput_task(id, os, &prepared.inputs, Duration::from_secs(30));
            task.validate().expect("passes the master's validation");
            assert_eq!(task.inputs.len(), 1);
            assert_eq!(
                task.placement().unwrap().worker.as_deref(),
                Some(id.to_string().as_str())
            );
        }
    }

    #[test]
    fn test_bug37_doctor_probes_use_zero_ram_floor_like_submit() {
        let id = Uuid::new_v4();
        let timeout = Duration::from_secs(60);
        for (kind, expect_gpu) in [
            (ProbeKind::InProcess, false),
            (ProbeKind::Process, false),
            (
                ProbeKind::Gpu {
                    dim: 512,
                    simulated: false,
                },
                true,
            ),
        ] {
            let task = probe_task(kind, id, Some("macos"), timeout).expect("a probe task");
            assert_eq!(
                task.requirements.ram_mb, 0,
                "doctor probes must match submit's ram_mb=0 so under-reported macOS RAM never strands C5"
            );
            assert_eq!(task.requirements.gpu_required, expect_gpu);
            assert_eq!(task.spec.requires_gpu(), expect_gpu);
        }
        let throughput = throughput_task(id, "macos", &[], timeout);
        assert_eq!(throughput.requirements.ram_mb, 0);
    }

    #[test]
    fn test_net9a_pause_refusal_is_a_warning_not_a_failure() {
        let refused =
            "the master refused the probe: Task rejected by worker: paused: gaming".to_string();
        let (o, d) = soften_pause_refusal(Outcome::Fail, refused);
        assert_eq!(o, Outcome::Warn);
        assert!(d.contains("paused"));
        let (o, _) = soften_pause_refusal(Outcome::Fail, "exit code 1: boom".to_string());
        assert_eq!(o, Outcome::Fail);
        let (o, _) = soften_pause_refusal(Outcome::Pass, "ok".to_string());
        assert_eq!(o, Outcome::Pass);
    }

    #[test]
    fn test_net9a_doctor_warns_on_paused_worker_without_failing() {
        let mut report = DoctorReport {
            master: "m".into(),
            workers: vec![
                WorkerSummary::of(&caps("paused-box", &["state:paused"])),
                WorkerSummary::of(&caps("ready-box", &["state:connected"])),
            ],
            checks: Vec::new(),
            auth_failed: false,
        };
        assert!(report.workers[0].connected());
        assert!(report.workers[0].paused());
        assert!(!report.workers[1].paused());
        paused_worker_check(&mut report);
        let warns: Vec<&Check> = report
            .checks
            .iter()
            .filter(|c| c.outcome == Outcome::Warn)
            .collect();
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].worker.as_deref(), Some("paused-box"));
        assert!(warns[0].detail.contains("state:paused"));
        assert!(!report.failed());
    }

    #[tokio::test]
    async fn test_bug41_relayed_worker_c8_uses_smaller_probe_and_warns_with_rate() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        use rusty_grid_master::reaper::ReaperConfig;
        use rusty_grid_master::registry::WorkerStatus;
        use rusty_grid_master::scheduler::SchedulerConfig;
        use rusty_grid_master::server::{MasterServer, ServerConfig};
        use rusty_grid_worker::client::{WorkerClient, WorkerConfig};
        use tokio::sync::watch;

        let blob_dir = tempfile::tempdir().expect("blob dir");
        let sandbox_dir = tempfile::tempdir().expect("sandbox dir");
        let master = MasterServer::spawn_with_config(
            ServerConfig::new("127.0.0.1:0".parse().unwrap())
                .with_blob_store(blob_dir.path(), 64 * 1024 * 1024),
            SchedulerConfig::default().without_host_cpu_backpressure(),
            ReaperConfig::default(),
        )
        .await
        .expect("master starts");
        let addr = master.server_addr().to_string();

        let config = WorkerConfig::new(addr.clone())
            .with_no_battery(true)
            .with_name("relayed-w")
            .with_cores(2)
            .with_ram_mb(2048)
            .with_sandbox_base_dir(sandbox_dir.path())
            .with_redirection_portal(false);
        let mut client = WorkerClient::new(config);
        let worker_id = client.worker_id();
        let (tx, rx) = watch::channel(false);
        let worker_handle = tokio::spawn(async move { client.run(rx).await });

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if worker_handle.is_finished() {
                let res = worker_handle.await;
                panic!("worker exited before registering: {res:?}");
            }
            if let Ok(workers) = master.list_workers().await {
                if workers
                    .iter()
                    .any(|w| w.worker_id == worker_id && w.status != WorkerStatus::Disconnected)
                {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "worker did not register");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let os_tag = format!("os:{}", std::env::consts::OS);
        let id_tag = format!("id:{worker_id}");
        let relayed = WorkerSummary::of(&caps(
            "relayed-w",
            &[&os_tag, "link:Relay (DERP):2200.0ms", &id_tag],
        ));
        let mut transport = connect_master(&addr, None).await.expect("connect master");
        let mut report = DoctorReport {
            master: addr.clone(),
            workers: vec![relayed.clone()],
            checks: Vec::new(),
            auth_failed: false,
        };
        let options = DoctorOptions {
            probe_timeout: Duration::from_secs(60),
            ..DoctorOptions::default()
        };

        throughput_check(
            &addr,
            None,
            &mut transport,
            &options,
            &[relayed],
            &mut report,
        )
        .await
        .expect("throughput_check succeeds");

        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(10), worker_handle).await;
        let _ = master.shutdown();

        let worker_c8 = report
            .checks
            .iter()
            .find(|c| c.id == "C8" && c.worker.as_deref() == Some("relayed-w"))
            .expect("worker C8 line");
        assert_eq!(
            worker_c8.outcome,
            Outcome::Warn,
            "relayed worker C8 must warn with its rate: {:?}",
            worker_c8
        );
        assert!(
            worker_c8.detail.contains("1 MiB")
                && worker_c8.detail.contains("relay")
                && worker_c8.detail.contains("MB/s"),
            "unexpected C8 detail: {}",
            worker_c8.detail
        );
        assert!(!report.failed(), "{}", report.render());
    }

    #[test]
    fn test_bug41_probe_size_and_judge_throughput_cases() {
        let wid = Uuid::new_v4();
        let timeout = Duration::from_secs(60);
        let relayed =
            WorkerSummary::of(&caps("msi", &["os:windows", "link:Relay (DERP):2200.0ms"]));
        let tcp = WorkerSummary::of(&caps("lan", &["os:linux", "link:TCP/LAN"]));
        let direct = WorkerSummary::of(&caps("p2p", &["os:macos", "link:Direct P2P (QUIC):3.1ms"]));

        assert_eq!(
            throughput_probe_bytes_for_worker(&relayed),
            THROUGHPUT_PROBE_RELAY_BYTES
        );
        assert_eq!(
            throughput_probe_bytes_for_worker(&tcp),
            THROUGHPUT_PROBE_BYTES
        );
        assert_eq!(
            throughput_probe_bytes_for_worker(&direct),
            THROUGHPUT_PROBE_BYTES
        );

        // Slow relayed transfer (~0.12 MB/s for 1 MiB) warns with formatted rate and does not fail.
        let (outcome, detail) = judge_throughput(
            &relayed,
            wid,
            THROUGHPUT_PROBE_RELAY_BYTES,
            Some(&done(wid, 0, "ok")),
            Duration::from_millis(8700),
            timeout,
        );
        assert_eq!(outcome, Outcome::Warn, "{detail}");
        assert!(
            detail.contains("1 MiB") && detail.contains("0.12 MB/s") && detail.contains("relay"),
            "{detail}"
        );

        // Relayed timeout (no blob support / stalled) and non-zero exit still fail.
        for bad in [
            Some(Collected::TimedOut("Queued".to_string())),
            Some(Collected::TimedOut("Running".to_string())),
            Some(Collected::Refused("no blob store".to_string())),
            Some(done(wid, 1, "missing certutil")),
            None,
        ] {
            let (outcome, _) = judge_throughput(
                &relayed,
                wid,
                THROUGHPUT_PROBE_RELAY_BYTES,
                bad.as_ref(),
                timeout,
                timeout,
            );
            assert_eq!(outcome, Outcome::Fail);
        }

        // Direct/TCP workers continue to pass with the 8 MiB probe.
        let (outcome, detail) = judge_throughput(
            &tcp,
            wid,
            THROUGHPUT_PROBE_BYTES,
            Some(&done(wid, 0, "ok")),
            Duration::from_millis(200),
            timeout,
        );
        assert_eq!(outcome, Outcome::Pass, "{detail}");
        assert!(
            detail.contains("8 MiB") && detail.contains("MB/s"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn collect_with_exits_promptly_on_terminal_status_and_bounds_stalled_request() {
        use rusty_grid_core::task::TaskStatus;
        use tokio::net::TcpListener;

        // 1. Terminal TaskStatusInfo without retained TaskResult must exit promptly instead of
        //    polling until the full 30s timeout expires.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task_id = TaskId::new();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            let req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req, ClientMessage::GetTaskResult { .. }));
            transport
                .send_msg(&ClientResponse::TaskStatusInfo {
                    task_id,
                    status: TaskStatus::Cancelled,
                    state_name: "Cancelled".to_string(),
                    assigned_worker: None,
                    error: Some("cancelled by admin".to_string()),
                })
                .await
                .unwrap();
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut client = MessageTransport::new(GridStream::Tcp(stream));
        let collected = tokio::time::timeout(
            Duration::from_secs(2),
            collect_with(
                &mut client,
                &[task_id],
                Duration::from_secs(30),
                Duration::from_millis(20),
            ),
        )
        .await
        .expect("terminal TaskStatusInfo must not poll until 30s timeout")
        .expect("collect_with should return Ok");
        server.await.unwrap();
        match collected.get(&task_id) {
            Some(Collected::Refused(msg)) => {
                assert!(
                    msg.contains("Cancelled") && msg.contains("cancelled by admin"),
                    "unexpected detail: {msg}"
                );
            }
            other => panic!("expected Collected::Refused on terminal status, got {other:?}"),
        }

        // 2. Stalled GetTaskResult response must be bounded by the probe timeout rather than hang.
        let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        let stall_task_id = TaskId::new();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let stall_server = tokio::spawn(async move {
            let (sock, _) = stall_listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            let _req: Option<ClientMessage> = transport.recv_msg().await.ok().flatten();
            // Hold connection open without answering until client finishes.
            let _ = done_rx.await;
        });

        let stream2 = tokio::net::TcpStream::connect(stall_addr).await.unwrap();
        let mut client2 = MessageTransport::new(GridStream::Tcp(stream2));
        let stalled = tokio::time::timeout(
            Duration::from_secs(2),
            collect_with(
                &mut client2,
                &[stall_task_id],
                Duration::from_millis(120),
                Duration::from_millis(20),
            ),
        )
        .await
        .expect("stalled GetTaskResult must be bounded by probe timeout")
        .expect("collect_with should report TimedOut cleanly");
        let _ = done_tx.send(());
        let _ = stall_server.await;
        assert!(
            matches!(stalled.get(&stall_task_id), Some(Collected::TimedOut(_))),
            "expected Collected::TimedOut on stalled response, got {:?}",
            stalled.get(&stall_task_id)
        );
    }

    #[tokio::test]
    async fn bug138_cancelled_stage_and_upload_probe_removes_temp_file() {
        use std::collections::HashSet;
        use tokio::net::TcpListener;

        let list_doctor_bins = || -> HashSet<std::ffi::OsString> {
            std::fs::read_dir(std::env::temp_dir())
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name())
                .filter(|n| {
                    let s = n.to_string_lossy();
                    s.starts_with("oxideswarm-doctor-") && s.ends_with(".bin")
                })
                .collect()
        };

        let before = list_doctor_bins();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            // Read the Missing request and stall without answering so upload_inputs awaits.
            let _req: Option<ClientMessage> = transport.recv_msg().await.ok().flatten();
            let _ = done_rx.await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let conn =
            crate::blobs::BlobConnection::new(MessageTransport::new(GridStream::Tcp(stream)));
        let timed = tokio::time::timeout(
            Duration::from_millis(120),
            stage_and_upload_probe(&conn, 1024),
        )
        .await;
        assert!(timed.is_err(), "stalled upload must time out");
        conn.close().await;
        let _ = done_tx.send(());
        let _ = server.await;

        let after = list_doctor_bins();
        let leaked: Vec<_> = after.difference(&before).cloned().collect();
        for name in &leaked {
            let _ = std::fs::remove_file(std::env::temp_dir().join(name));
        }
        assert!(
            leaked.is_empty(),
            "dropping stage_and_upload_probe mid-upload must not leak temp probe file(s): {leaked:?}"
        );
    }

    #[tokio::test]
    async fn bug138_stage_and_upload_probe_refuses_linked_or_nondir_temp_dir() {
        use rusty_grid_core::blob_transfer::{BlobError, BlobReply, BlobRequest};

        struct PanicChannel;
        impl BlobChannel for PanicChannel {
            async fn call(&self, req: BlobRequest) -> Result<BlobReply, BlobError> {
                panic!("invalid temp_dir must fail before touching blob channel: {req:?}");
            }
        }

        let root = tempfile::tempdir().unwrap();
        let real_dir = root.path().join("real_tmp");
        std::fs::create_dir(&real_dir).unwrap();

        let not_a_dir = root.path().join("file_tmp");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let err_file = stage_and_upload_probe_in(&PanicChannel, &not_a_dir, 64)
            .await
            .err()
            .expect("non-dir temp_dir must fail");
        assert!(err_file.contains("not a directory"), "{err_file}");

        #[cfg(unix)]
        {
            let link_dir = root.path().join("link_tmp");
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            let err_link = stage_and_upload_probe_in(&PanicChannel, &link_dir, 64)
                .await
                .err()
                .expect("symlink temp_dir must fail");
            assert!(err_link.contains("symbolic link"), "{err_link}");
            let link_trailing = PathBuf::from(format!("{}/", link_dir.display()));
            let err_trailing = stage_and_upload_probe_in(&PanicChannel, &link_trailing, 64)
                .await
                .err()
                .expect("trailing-sep symlink temp_dir must fail");
            assert!(err_trailing.contains("symbolic link"), "{err_trailing}");
        }

        #[cfg(windows)]
        {
            let junc_dir = root.path().join("junc_tmp");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junc_dir)
                .arg(&real_dir)
                .status()
                .expect("mklink /J");
            assert!(status.success(), "mklink /J failed");
            let err_junc = stage_and_upload_probe_in(&PanicChannel, &junc_dir, 64)
                .await
                .err()
                .expect("NTFS junction temp_dir must fail");
            assert!(
                err_junc.contains("reparse") || err_junc.contains("symbolic link"),
                "{err_junc}"
            );
            let junc_trailing = PathBuf::from(format!("{}\\", junc_dir.display()));
            let err_trailing = stage_and_upload_probe_in(&PanicChannel, &junc_trailing, 64)
                .await
                .err()
                .expect("trailing-sep NTFS junction temp_dir must fail");
            assert!(
                err_trailing.contains("reparse") || err_trailing.contains("symbolic link"),
                "{err_trailing}"
            );
        }
    }
}
