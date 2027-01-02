//! Worker transport connection, authentication handshake, and active session loop.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
#[cfg(feature = "p2p")]
use tracing::error;
use tracing::{debug, info, warn};

use rusty_grid_core::capabilities::MobileLiveStatus;
use rusty_grid_core::cluster_auth::{client_handshake, WIRE_FORMAT_AUTH};
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::noise_auth::{v3_client_handshake, HandshakePurpose};
use rusty_grid_core::protocol::{
    format_incompatible_version_error, is_master_echo_acceptable, master_features, EndpointRole,
    MasterMessage, MessageReader, MessageTransport, MessageWriter, ProtocolCapabilities,
    ProtocolError, WireCodec, WorkerMessage, PROTOCOL_VERSION_CURRENT,
};
use rusty_grid_core::task::{TaskId, TaskResult};

use crate::backoff::ExponentialBackoff;
use crate::blob_client::{upload_task_outputs, BlobClient};
use crate::heartbeat::{
    current_epoch_secs, spawn_adaptive_heartbeat_task, IoClock, StampedStream, WakeDetector,
    WAKE_JUMP_HEARTBEAT_FACTOR,
};
use crate::runner::EXIT_CODE_GENERAL_ERROR;

use super::tasks::BufferedTaskResult;
use super::{
    current_evacuation_reason, AbortOnDrop, WorkerClient, MOBILE_TELEMETRY_CHECK_INTERVAL,
};

/// How long a closing session lets its writers flush the farewell message.
const FAREWELL_TIMEOUT: Duration = Duration::from_secs(1);

/// Capacity of the per-session control queue (heartbeats, telemetry, farewell).
const CONTROL_QUEUE_CAPACITY: usize = 16;

/// Capacity of the per-session data queue (task progress, results, checkpoints, resume).
const DATA_QUEUE_CAPACITY: usize = 64;

/// Capacity of the per-session blob-request queue (`BlobRequest`, design 0132 D2).
/// Kept strictly behind `data_rx` so queued upload/download requests never stall `TaskResult`
/// or `Checkpoint` frames, and strictly ahead of best-effort live output (`live_rx`).
const BLOB_QUEUE_CAPACITY: usize = 64;

/// Capacity of the per-session low-priority live-output queue (`TaskOutputChunk`, design 0109 D2).
const LIVE_SESSION_QUEUE_CAPACITY: usize = 64;

/// How often an active session refreshes its proactive `state:paused` hold-back notice on the
/// Master while a manual pause or contributor limit hold persists (`BUG-44`).
const PAUSE_ANNOUNCE_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// After this many consecutive failed P2P dials the log escalates to an error: the ticket is
/// almost certainly stale (the Master restarted with a new identity), not momentarily unlucky.
#[cfg(feature = "p2p")]
const P2P_STALE_ERROR_AFTER: u32 = 3;

/// Resolves when shutdown was requested (the flag is `true`) or the sender was dropped.
/// Cancel-safe, so it can sit in a `select!` next to any connect/handshake future.
pub(super) async fn shutdown_requested(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Connection stream mode to Master: single stream (direct TCP) or 2-lane QUIC multiplexed streams (iroh P2P).
pub enum WorkerStreamMode {
    Single(rusty_grid_core::transport::GridStream),
    #[cfg(feature = "p2p")]
    Multiplexed {
        control: rusty_grid_core::transport::GridStream,
        data: rusty_grid_core::transport::GridStream,
    },
}

/// What the lane tasks of a session report to its loop.
pub(super) enum Inbound {
    /// A decoded frame from the Master (boxed: a `Task` makes it much larger than the other events).
    Message(Box<MasterMessage>),
    /// The Master closed the lane (EOF).
    Closed(&'static str),
    /// Reading from or writing to the lane failed.
    Failed(&'static str, ProtocolError),
}

/// A receiver whose sender is gone: a writer lane that does not serve this queue.
fn closed_queue() -> mpsc::Receiver<WorkerMessage> {
    let (_tx, rx) = mpsc::channel(1);
    rx
}

/// Truncates `text` to at most `max_bytes` on a UTF-8 character boundary.
fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Rewrites an oversized `TaskResult` into a failed `WorkerMessage::TaskResult` that fits within
/// `MAX_FRAME_SIZE` by dropping `asset_bytes` first, then `artifacts`, and then `stdout` and
/// `stderr`, stopping as soon as the serialized frame fits.
pub(super) fn rewrite_oversized_task_result(
    result: TaskResult,
    size: usize,
    max: usize,
    codec: WireCodec,
    encrypted: bool,
) -> WorkerMessage {
    const MAX_PRESERVED_ERROR_BYTES: usize = 4096;

    let exit_code = if result.exit_code != 0 {
        result.exit_code
    } else {
        EXIT_CODE_GENERAL_ERROR
    };
    let overhead = if encrypted {
        rusty_grid_core::protocol::AEAD_RECORD_OVERHEAD
    } else {
        0
    };
    let fits = |msg: &WorkerMessage| {
        rusty_grid_core::protocol::serialize_message(msg, codec)
            .is_ok_and(|bytes| bytes.len().saturating_add(overhead) <= max)
    };

    let build = |keep_artifacts: bool, keep_streams: bool| -> WorkerMessage {
        let mut dropped = Vec::new();
        if result.asset_bytes.is_some() {
            dropped.push("asset_bytes");
        }
        if !keep_artifacts && !result.artifacts.is_empty() {
            dropped.push("artifacts");
        }
        if !keep_streams {
            if !result.stdout.is_empty() {
                dropped.push("stdout");
            }
            if !result.stderr.is_empty() {
                dropped.push("stderr");
            }
        }
        if dropped.is_empty() {
            dropped.push("stdout, stderr");
        }
        let reason = format!(
            "Task result size ({size} bytes) exceeds maximum frame limit ({max} bytes); dropped {}",
            dropped.join(", ")
        );
        let combined_error = match result.error.as_deref().filter(|s| !s.is_empty()) {
            Some(orig) => {
                let prefix = truncate_utf8_prefix(orig, MAX_PRESERVED_ERROR_BYTES);
                format!("{prefix}; {reason}")
            }
            None => reason.clone(),
        };
        let (stdout, stderr) = if keep_streams {
            let mut err_bytes = result.stderr.0.to_vec();
            if !err_bytes.is_empty() && !err_bytes.ends_with(b"\n") {
                err_bytes.push(b'\n');
            }
            err_bytes.extend_from_slice(reason.as_bytes());
            (
                result.stdout.clone(),
                rusty_grid_core::task::Bytes::from(err_bytes),
            )
        } else {
            (
                rusty_grid_core::task::Bytes::new(),
                rusty_grid_core::task::Bytes::from(reason),
            )
        };
        let mut candidate = TaskResult::failure(
            result.worker_id,
            result.task_id,
            exit_code,
            stdout,
            stderr,
            result.execution_time_ms,
            Some(combined_error),
        );
        candidate.is_gpu_executed = result.is_gpu_executed;
        candidate.device_name = result.device_name.clone();
        if keep_artifacts {
            candidate.artifacts = result.artifacts.clone();
        }
        candidate.outputs = result.outputs.clone();
        WorkerMessage::from(candidate)
    };

    if result.asset_bytes.is_some() {
        let candidate = build(true, true);
        if fits(&candidate) {
            return candidate;
        }
    }
    if !result.artifacts.is_empty() {
        let candidate = build(false, true);
        if fits(&candidate) {
            return candidate;
        }
    }
    build(false, false)
}

/// Writes queued messages to one lane until told to close or until a write fails.
///
/// Strict priority order (design 0109 D2, design 0132 D2):
/// 1. `control_rx` (heartbeats, telemetry, farewell)
/// 2. `flush_first` (trailing live-output chunks belonging to a finishing task + its `TaskResult`)
/// 3. `data_rx` (task progress, checkpoints, results, resume — strict FIFO among themselves)
/// 4. `blob_rx` (`BlobRequest` — matched by `request_id`, may wait behind task frames)
/// 5. `deferred_live` / `live_rx` (`TaskOutputChunk` for other running tasks)
///
/// An oversized `TaskResult` is rewritten into a failure that fits (`rewrite_oversized_task_result`)
/// and an oversized `Checkpoint` is dropped with a warning; any other write failure is reported
/// through `events`. On `closing` the writer first flushes the control queue and then returns.
#[allow(clippy::too_many_arguments)]
pub(super) async fn lane_writer<W: AsyncWrite + Unpin>(
    mut writer: MessageWriter<W>,
    mut control_rx: mpsc::Receiver<WorkerMessage>,
    mut data_rx: mpsc::Receiver<WorkerMessage>,
    mut blob_rx: mpsc::Receiver<WorkerMessage>,
    mut live_rx: mpsc::Receiver<WorkerMessage>,
    lane: &'static str,
    mut closing: watch::Receiver<bool>,
    events: mpsc::Sender<Inbound>,
) {
    let mut deferred_live: std::collections::VecDeque<WorkerMessage> =
        std::collections::VecDeque::new();
    let mut flush_first: std::collections::VecDeque<WorkerMessage> =
        std::collections::VecDeque::new();

    loop {
        let mut msg = match control_rx.try_recv() {
            Ok(msg) => msg,
            Err(_) => {
                if *closing.borrow() {
                    return;
                }
                if let Some(msg) = flush_first.pop_front() {
                    msg
                } else {
                    match data_rx.try_recv() {
                        Ok(msg) => msg,
                        Err(_) => match blob_rx.try_recv() {
                            Ok(msg) => msg,
                            Err(_) => {
                                if let Some(msg) = deferred_live.pop_front() {
                                    msg
                                } else {
                                    tokio::select! {
                                        biased;
                                        Some(msg) = control_rx.recv() => msg,
                                        changed = closing.changed() => {
                                            if changed.is_err() {
                                                return;
                                            }
                                            continue;
                                        }
                                        Some(msg) = data_rx.recv() => msg,
                                        Some(msg) = blob_rx.recv() => msg,
                                        Some(msg) = live_rx.recv() => msg,
                                        else => return,
                                    }
                                }
                            }
                        },
                    }
                }
            }
        };

        // Keep already-queued live output chunks for a finishing task ahead of its own
        // `TaskResult` so the Master ingests trailing output before marking the task terminal,
        // while preserving priority over other tasks' queued live output.
        if let WorkerMessage::TaskResult { task_id, .. } = &msg {
            let target_id = *task_id;
            let mut remaining_deferred =
                std::collections::VecDeque::with_capacity(deferred_live.len());
            while let Some(item) = deferred_live.pop_front() {
                if matches!(item, WorkerMessage::TaskOutputChunk { task_id: tid, .. } if tid == target_id)
                {
                    flush_first.push_back(item);
                } else {
                    remaining_deferred.push_back(item);
                }
            }
            deferred_live = remaining_deferred;

            for _ in 0..LIVE_SESSION_QUEUE_CAPACITY {
                match live_rx.try_recv() {
                    Ok(item) => {
                        if matches!(item, WorkerMessage::TaskOutputChunk { task_id: tid, .. } if tid == target_id)
                        {
                            flush_first.push_back(item);
                        } else {
                            if deferred_live.len() >= LIVE_SESSION_QUEUE_CAPACITY {
                                deferred_live.pop_front();
                            }
                            deferred_live.push_back(item);
                        }
                    }
                    Err(_) => break,
                }
            }

            if !flush_first.is_empty() {
                flush_first.push_back(msg);
                msg = flush_first.pop_front().expect("non-empty flush_first");
            }
        }
        if let Err(e) = writer.send_msg(&msg).await {
            if let ProtocolError::FrameTooLarge { size, max } = e {
                match msg {
                    WorkerMessage::TaskResult {
                        worker_id,
                        task_id,
                        exit_code,
                        stdout,
                        stderr,
                        execution_time_ms,
                        is_gpu_executed,
                        device_name,
                        error,
                        asset_bytes,
                        artifacts,
                        outputs,
                    } => {
                        warn!(
                            %worker_id,
                            %task_id,
                            size,
                            max,
                            "Task result exceeds maximum frame size; failing only this task"
                        );
                        let fallback = rewrite_oversized_task_result(
                            TaskResult {
                                worker_id,
                                task_id,
                                exit_code,
                                stdout,
                                stderr,
                                execution_time_ms,
                                is_gpu_executed,
                                device_name,
                                error,
                                asset_bytes,
                                artifacts,
                                outputs,
                                cached: false,
                            },
                            size,
                            max,
                            writer.codec(),
                            writer.is_encrypted(),
                        );
                        if let Err(fallback_err) = writer.send_msg(&fallback).await {
                            let _ = events.send(Inbound::Failed(lane, fallback_err)).await;
                            return;
                        }
                        continue;
                    }
                    WorkerMessage::Checkpoint {
                        task_id, sequence, ..
                    } => {
                        warn!(
                            %task_id,
                            sequence,
                            size,
                            max,
                            "Checkpoint exceeds maximum frame size; dropping oversized checkpoint"
                        );
                        continue;
                    }
                    WorkerMessage::TaskOutputChunk { task_id, seq, .. } => {
                        warn!(
                            %task_id,
                            seq,
                            size,
                            max,
                            "Live output chunk exceeds maximum frame size; dropping chunk"
                        );
                        continue;
                    }
                    _ => {}
                }
            }
            let _ = events.send(Inbound::Failed(lane, e)).await;
            return;
        }
    }
}

/// Reads frames from one lane and forwards them to the session loop, in their own task so that
/// the loop never has to cancel a half-finished read.
pub(super) fn spawn_lane_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: MessageReader<R>,
    lane: &'static str,
    events: mpsc::Sender<Inbound>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let event = match reader.recv_msg::<MasterMessage>().await {
                Ok(Some(msg)) => Inbound::Message(Box::new(msg)),
                Ok(None) => Inbound::Closed(lane),
                Err(e) => Inbound::Failed(lane, e),
            };
            let last = !matches!(event, Inbound::Message(_));
            if events.send(event).await.is_err() || last {
                return;
            }
        }
    })
}

/// The tasks and queues of one registered connection.
pub(super) struct Session {
    pub(super) control_tx: mpsc::Sender<WorkerMessage>,
    pub(super) data_tx: mpsc::Sender<WorkerMessage>,
    pub(super) blob_tx: mpsc::Sender<WorkerMessage>,
    pub(super) live_tx: mpsc::Sender<WorkerMessage>,
    pub(super) control_rx: Option<mpsc::Receiver<WorkerMessage>>,
    pub(super) data_rx: Option<mpsc::Receiver<WorkerMessage>>,
    pub(super) blob_rx: Option<mpsc::Receiver<WorkerMessage>>,
    pub(super) live_rx: Option<mpsc::Receiver<WorkerMessage>>,
    pub(super) inbound_tx: mpsc::Sender<Inbound>,
    pub(super) inbound_rx: mpsc::Receiver<Inbound>,
    pub(super) closing_tx: watch::Sender<bool>,
    pub(super) writers: Vec<JoinHandle<()>>,
    pub(super) readers: Vec<JoinHandle<()>>,
    pub(super) clock: Arc<IoClock>,
}

impl Session {
    pub(super) fn new(clock: Arc<IoClock>) -> Self {
        let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
        let (data_tx, data_rx) = mpsc::channel(DATA_QUEUE_CAPACITY);
        let (blob_tx, blob_rx) = mpsc::channel(BLOB_QUEUE_CAPACITY);
        let (live_tx, live_rx) = mpsc::channel(LIVE_SESSION_QUEUE_CAPACITY);
        let (inbound_tx, inbound_rx) = mpsc::channel(64);
        let (closing_tx, _) = watch::channel(false);
        Self {
            control_tx,
            data_tx,
            blob_tx,
            live_tx,
            control_rx: Some(control_rx),
            data_rx: Some(data_rx),
            blob_rx: Some(blob_rx),
            live_rx: Some(live_rx),
            inbound_tx,
            inbound_rx,
            closing_tx,
            writers: Vec::new(),
            readers: Vec::new(),
            clock,
        }
    }

    /// Starts the reader and writer tasks of one lane. `control` / `data` say which outbound
    /// queues this lane serves: a single TCP stream serves both, a QUIC session one each.
    /// Blob requests ride the `data` lane at strictly lower priority than `data_rx`, and live
    /// output chunks ride at strictly lower priority than both `data_rx` and `blob_rx`.
    pub(super) fn attach_lane<W, R>(
        &mut self,
        writer: MessageWriter<W>,
        reader: MessageReader<R>,
        lane: &'static str,
        control: bool,
        data: bool,
    ) where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let control_rx = control
            .then(|| self.control_rx.take())
            .flatten()
            .unwrap_or_else(closed_queue);
        let data_rx = data
            .then(|| self.data_rx.take())
            .flatten()
            .unwrap_or_else(closed_queue);
        let blob_rx = data
            .then(|| self.blob_rx.take())
            .flatten()
            .unwrap_or_else(closed_queue);
        let live_rx = data
            .then(|| self.live_rx.take())
            .flatten()
            .unwrap_or_else(closed_queue);
        self.writers.push(tokio::spawn(lane_writer(
            writer,
            control_rx,
            data_rx,
            blob_rx,
            live_rx,
            lane,
            self.closing_tx.subscribe(),
            self.inbound_tx.clone(),
        )));
        self.readers
            .push(spawn_lane_reader(reader, lane, self.inbound_tx.clone()));
    }

    pub(super) fn stop_lanes(&self) {
        for task in self.writers.iter().chain(self.readers.iter()) {
            task.abort();
        }
    }

    /// Waits briefly for queued data frames (such as pause hand-back results) to leave `data_tx`
    /// before closing a session to re-register.
    pub(super) async fn flush_data_queue_briefly(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        while self.data_tx.capacity() < self.data_tx.max_capacity()
            && !self.data_tx.is_closed()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Ends the session: queues `farewell`, lets the writers flush the control queue (bounded),
    /// then stops every lane task, which closes the sockets.
    pub(super) async fn close(self, farewell: Option<WorkerMessage>) {
        self.close_with_timeout(farewell, FAREWELL_TIMEOUT).await;
    }

    /// Ends the session using an explicit upper bound for flushing `farewell`.
    pub(super) async fn close_with_timeout(
        mut self,
        farewell: Option<WorkerMessage>,
        farewell_timeout: Duration,
    ) {
        if let Some(msg) = farewell {
            let _ = self.control_tx.try_send(msg);
        }
        let _ = self.closing_tx.send(true);
        if !farewell_timeout.is_zero() {
            let flush = async {
                for writer in &mut self.writers {
                    let _ = writer.await;
                }
            };
            let _ = tokio::time::timeout(farewell_timeout, flush).await;
        }
        self.stop_lanes();
    }
}

/// The lane tasks are spawned, so they would outlive a dropped `run()` future (a caller aborting
/// the worker task, a panic) and keep the socket open: the Master would never see the connection
/// end. Dropping the session therefore stops them, which closes the socket exactly as dropping
/// the connection did when the lanes were polled inside the future.
impl Drop for Session {
    fn drop(&mut self) {
        self.stop_lanes();
    }
}

#[cfg(feature = "p2p")]
fn p2p_target_display(ticket: &str) -> String {
    match rusty_grid_core::transport::parse_p2p_ticket(ticket) {
        Ok(addr) => format!("iroh://{}", addr.id),
        Err(_) => "p2p:<invalid-ticket>".to_string(),
    }
}

struct SessionControlState {
    last_pause_announce: Option<tokio::time::Instant>,
    handback_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    handback_notify: Arc<tokio::sync::Notify>,
    handback_guards: Vec<AbortOnDrop>,
    pending_resume_reconnect: bool,
}

struct SessionCloseState {
    farewell: Option<WorkerMessage>,
    presleep_ack: Option<crate::power::PowerAckGuard>,
    presleep_hard_deadline: Option<tokio::time::Instant>,
    detected_wake_jump: Option<Duration>,
}

impl WorkerClient {
    pub(super) fn spawn_limits_probe_poller(
        &self,
        mut initial_ready_tx: Option<tokio::sync::oneshot::Sender<()>>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let control = Arc::clone(&self.control);
        let active_task_table = Arc::clone(&self.active_task_table);
        let cached_probes = Arc::clone(&self.cached_limit_probes);
        let limits_evaluator = Arc::clone(&self.limits_evaluator);
        let limits_reeval_notify = Arc::clone(&self.limits_reeval_notify);
        let probe_refresh_notify = Arc::clone(&self.probe_refresh_notify);
        let last_task_start = Arc::clone(&self.last_task_start);
        let battery_probe = self.battery_probe.clone();
        let metered_probe = Arc::clone(&self.metered_probe);
        let cpu_probe = self.cpu_probe.clone();
        let keep_awake = Arc::clone(&self.keep_awake);
        let interval = self
            .config
            .limit_eval_interval
            .max(Duration::from_millis(50));
        let step_interval = interval
            .min(Duration::from_secs(1))
            .max(Duration::from_millis(50));

        tokio::spawn(async move {
            struct InitialProbeGate {
                pending: std::sync::atomic::AtomicUsize,
                tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            }
            impl InitialProbeGate {
                fn done_one(&self) {
                    if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                        if let Some(tx) = self.tx.lock().ok().and_then(|mut s| s.take()) {
                            let _ = tx.send(());
                        }
                    }
                }
            }

            let tree_sampler = Arc::new(std::sync::Mutex::new(
                crate::limits::WorkerTreeCpuSampler::new(),
            ));
            let mut battery_inflight: Option<tokio::task::JoinHandle<()>> = None;
            let mut metered_inflight: Option<tokio::task::JoinHandle<()>> = None;
            let mut cpu_inflight: Option<tokio::task::JoinHandle<()>> = None;
            let mut persist_inflight: Option<tokio::task::JoinHandle<()>> = None;
            let mut last_battery_poll: Option<tokio::time::Instant> = None;
            let mut last_metered_poll: Option<tokio::time::Instant> = None;
            let mut last_cpu_poll: Option<tokio::time::Instant> = None;
            let mut last_keep_awake_poll: Option<tokio::time::Instant> = None;
            let mut keep_awake_inflight: Option<tokio::task::JoinHandle<()>> = None;
            let mut tick = tokio::time::interval(step_interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                let lim = control.limits();
                let need_battery = lim.no_tasks_on_battery.unwrap_or(false);
                let need_metered = lim.no_tasks_on_metered.unwrap_or(false);
                let need_cpu = lim.local_max_cpu_pct.is_some();
                let now_tokio = tokio::time::Instant::now();

                let initial_gate = if let Some(tx) = initial_ready_tx.take() {
                    let count = usize::from(need_battery && battery_probe.is_some())
                        + usize::from(need_metered);
                    if count == 0 {
                        let _ = tx.send(());
                        None
                    } else {
                        Some(Arc::new(InitialProbeGate {
                            pending: std::sync::atomic::AtomicUsize::new(count),
                            tx: std::sync::Mutex::new(Some(tx)),
                        }))
                    }
                } else {
                    None
                };

                if need_battery
                    && battery_inflight
                        .as_ref()
                        .is_none_or(tokio::task::JoinHandle::is_finished)
                    && last_battery_poll.is_none_or(|t| now_tokio.duration_since(t) >= interval)
                {
                    if let Some(probe) = battery_probe.as_ref().map(Arc::clone) {
                        last_battery_poll = Some(now_tokio);
                        let cache = Arc::clone(&cached_probes);
                        let notify = Arc::clone(&limits_reeval_notify);
                        let gate = initial_gate.as_ref().map(Arc::clone);
                        battery_inflight = Some(tokio::spawn(async move {
                            let val = tokio::task::spawn_blocking(move || probe.probe_battery())
                                .await
                                .unwrap_or(crate::limits::BatteryStatus::Unknown);
                            if let Ok(mut guard) = cache.lock() {
                                guard.battery = val;
                            }
                            if let Some(g) = gate {
                                g.done_one();
                            }
                            notify.notify_one();
                        }));
                    }
                }

                if lim.keep_awake
                    && keep_awake_inflight
                        .as_ref()
                        .is_none_or(tokio::task::JoinHandle::is_finished)
                    && last_keep_awake_poll.is_none_or(|t| now_tokio.duration_since(t) >= interval)
                {
                    last_keep_awake_poll = Some(now_tokio);
                    let ka = Arc::clone(&keep_awake);
                    keep_awake_inflight = Some(tokio::spawn(async move {
                        let _ =
                            tokio::task::spawn_blocking(move || ka.refresh_power_source()).await;
                    }));
                }

                if need_metered
                    && metered_inflight
                        .as_ref()
                        .is_none_or(tokio::task::JoinHandle::is_finished)
                    && last_metered_poll.is_none_or(|t| now_tokio.duration_since(t) >= interval)
                {
                    last_metered_poll = Some(now_tokio);
                    let probe = Arc::clone(&metered_probe);
                    let cache = Arc::clone(&cached_probes);
                    let notify = Arc::clone(&limits_reeval_notify);
                    let gate = initial_gate.as_ref().map(Arc::clone);
                    metered_inflight = Some(tokio::spawn(async move {
                        let val = tokio::task::spawn_blocking(move || probe.probe_metered())
                            .await
                            .unwrap_or(crate::limits::MeteredStatus::Unknown);
                        if let Ok(mut guard) = cache.lock() {
                            guard.metered = val;
                        }
                        if let Some(g) = gate {
                            g.done_one();
                        }
                        notify.notify_one();
                    }));
                }

                if need_cpu
                    && cpu_inflight
                        .as_ref()
                        .is_none_or(tokio::task::JoinHandle::is_finished)
                {
                    let (has_active, root_pids): (bool, Vec<u32>) = {
                        let table = active_task_table.read().await;
                        let pids = table
                            .values()
                            .map(|h| h.child_pid.load(Ordering::Acquire))
                            .filter(|&p| p != 0)
                            .collect();
                        (!table.is_empty(), pids)
                    };
                    let cpu_cadence = if has_active { step_interval } else { interval };
                    if last_cpu_poll.is_none_or(|t| now_tokio.duration_since(t) >= cpu_cadence) {
                        last_cpu_poll = Some(now_tokio);
                        let cache = Arc::clone(&cached_probes);
                        let notify = Arc::clone(&limits_reeval_notify);
                        if let Some(probe) = cpu_probe.as_ref().map(Arc::clone) {
                            cpu_inflight = Some(tokio::spawn(async move {
                                let val =
                                    tokio::task::spawn_blocking(move || probe.probe_cpu_pct())
                                        .await
                                        .ok()
                                        .flatten();
                                if let Ok(mut guard) = cache.lock() {
                                    guard.host_cpu_pct = val;
                                }
                                notify.notify_one();
                            }));
                        } else {
                            let task_start = last_task_start.lock().ok().and_then(|g| *g);
                            let sampler = Arc::clone(&tree_sampler);
                            cpu_inflight = Some(tokio::spawn(async move {
                                let val = tokio::task::spawn_blocking(move || {
                                    sampler.lock().ok().and_then(|mut s| {
                                        s.sample_external_cpu_pct(
                                            std::time::Instant::now(),
                                            task_start,
                                            &root_pids,
                                        )
                                    })
                                })
                                .await
                                .ok()
                                .flatten();
                                if let Ok(mut guard) = cache.lock() {
                                    guard.host_cpu_pct = val;
                                }
                                notify.notify_one();
                            }));
                        }
                    }
                }

                if persist_inflight
                    .as_ref()
                    .is_none_or(tokio::task::JoinHandle::is_finished)
                {
                    let work = limits_evaluator
                        .lock()
                        .ok()
                        .and_then(|eval| eval.pending_budget_persist(false));
                    if let Some(work) = work {
                        let eval_ref = Arc::clone(&limits_evaluator);
                        persist_inflight = Some(tokio::spawn(async move {
                            let day = work.day;
                            let used_ms = work.used_ms;
                            let wrote =
                                tokio::task::spawn_blocking(move || match work.write_to_disk() {
                                    Ok(()) => true,
                                    Err(err) => {
                                        warn!(
                                            error = %err,
                                            "Failed to persist daily task budget"
                                        );
                                        false
                                    }
                                })
                                .await
                                .unwrap_or(false);
                            if wrote {
                                if let Ok(mut eval) = eval_ref.lock() {
                                    eval.mark_budget_persisted(day, used_ms);
                                }
                            }
                        }));
                    }
                }

                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tick.tick() => {}
                    _ = probe_refresh_notify.notified() => {
                        // Force immediate refresh when limit needs change.
                        last_battery_poll = None;
                        last_metered_poll = None;
                        last_cpu_poll = None;
                    }
                }
            }

            if let Some(h) = battery_inflight.take() {
                h.abort();
            }
            if let Some(h) = metered_inflight.take() {
                h.abort();
            }
            if let Some(h) = cpu_inflight.take() {
                h.abort();
            }
            if let Some(h) = keep_awake_inflight.take() {
                h.abort();
            }
            if let Some(handle) = persist_inflight.take() {
                let _ = handle.await;
            }
        })
    }

    fn limits_probe_needs(&self) -> (bool, bool, bool) {
        let Ok(eval) = self.limits_evaluator.lock() else {
            return (false, false, false);
        };
        let lim = eval.limits();
        (
            lim.no_tasks_on_battery,
            lim.no_tasks_on_metered,
            lim.local_max_cpu_pct.is_some(),
        )
    }

    /// Evaluates active D1 contributor limits from cached OS probes (optionally syncing updated
    /// `limits set` config) and updates [`ControlHandle::set_held_with_detail`].
    pub(super) async fn sync_and_evaluate_limits(&self, sync_from_control: bool) {
        let prev_needs = self.limits_probe_needs();
        if sync_from_control {
            let latest = crate::limits::WorkerLimits::from_control_config(&self.control.limits());
            let ka = Arc::clone(&self.keep_awake);
            let ka_enabled = latest.keep_awake;
            let _ = tokio::task::spawn_blocking(move || ka.set_enabled(ka_enabled)).await;
            if let Ok(mut eval) = self.limits_evaluator.lock() {
                if let Err(err) = eval.update_limits(latest) {
                    warn!(error = %err, "Failed to apply updated contributor limits");
                }
            }
        }

        let (need_battery, need_metered, need_cpu) = self.limits_probe_needs();
        if (need_battery, need_metered, need_cpu) != prev_needs {
            self.probe_refresh_notify.notify_one();
        }

        let (host_cpu_pct, battery, metered) = {
            let mut guard = self
                .cached_limit_probes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cpu = if need_cpu {
                guard.host_cpu_pct.take()
            } else {
                guard.host_cpu_pct = None;
                None
            };
            (cpu, guard.battery, guard.metered)
        };
        let sample = crate::limits::LimitSample {
            now: std::time::Instant::now(),
            local_now: self.local_clock.local_now(),
            host_cpu_pct,
            battery: if need_battery {
                battery
            } else {
                crate::limits::BatteryStatus::Unknown
            },
            metered: if need_metered {
                metered
            } else {
                crate::limits::MeteredStatus::Unknown
            },
        };
        let eval_res = {
            let Ok(mut eval) = self.limits_evaluator.lock() else {
                return;
            };
            eval.evaluate(sample)
        };
        self.control.set_held_with_detail(
            eval_res.held,
            eval_res.reason,
            eval_res.local_detail,
            eval_res.hand_back_running,
        );
    }

    async fn should_reconnect_after_hold_clears(&self, session: &Session) -> bool {
        !self.control.is_paused_or_held()
            && self.active_task_table.read().await.is_empty()
            && session.data_tx.capacity() == session.data_tx.max_capacity()
            && self.control.take_session_reconnect_needed()
    }

    /// Announces the active local pause or limit hold immediately to the Master via a sentinel
    /// `TaskResult` with `TaskId(Uuid::nil())` (`BUG-44`, zero wire change).
    fn announce_pause_or_hold(
        &self,
        session: &Session,
        reason: &str,
        last_pause_announce: &mut Option<tokio::time::Instant>,
    ) {
        let msg = WorkerMessage::TaskResult {
            worker_id: self.worker_id,
            task_id: TaskId(uuid::Uuid::nil()),
            exit_code: 1,
            stdout: rusty_grid_core::task::Bytes::new(),
            stderr: rusty_grid_core::task::Bytes::new(),
            execution_time_ms: 0,
            is_gpu_executed: false,
            device_name: None,
            error: Some(crate::control::ControlHandle::format_pause_rejection(
                reason,
            )),
            asset_bytes: None,
            artifacts: Vec::new(),
            outputs: Vec::new(),
        };
        if session.data_tx.try_send(msg).is_ok() {
            self.control.mark_session_pause_rejection();
            *last_pause_announce = Some(tokio::time::Instant::now());
        }
    }

    /// True when a plain TCP address (or `auto` discovery) is configured next to a P2P ticket.
    #[cfg(feature = "p2p")]
    pub(super) fn has_tcp_fallback(&self) -> bool {
        !self.config.master_addr.trim().is_empty()
    }

    /// Establishes an underlying stream to the Master (either P2P QUIC via ticket, or direct TCP).
    ///
    /// With a ticket the P2P dial comes first; if it fails and a TCP address is configured too
    /// (the Android app passes both) the worker falls back to TCP instead of retrying a stale
    /// ticket forever: after the Master restarts with a new identity the old ticket never works
    /// again, while its LAN address still does.
    pub(super) async fn establish_stream(&self) -> GridResult<(WorkerStreamMode, String)> {
        #[cfg(feature = "p2p")]
        if let Some(ticket) = self.config.p2p_ticket.as_deref() {
            let p2p_target = p2p_target_display(ticket);
            return match self.establish_p2p().await {
                Ok(established) => {
                    self.p2p_failures.store(0, Ordering::Relaxed);
                    Ok(established)
                }
                Err(e) => {
                    let failures = self.p2p_failures.fetch_add(1, Ordering::Relaxed) + 1;
                    if failures >= P2P_STALE_ERROR_AFTER {
                        error!(
                            worker_id = %self.worker_id,
                            failures,
                            master = %p2p_target,
                            error = %e,
                            "The P2P ticket keeps failing; the Master probably restarted with a new identity (copy its current ticket)"
                        );
                    }
                    if !self.has_tcp_fallback() {
                        warn!(
                            worker_id = %self.worker_id,
                            error = %e,
                            master = %p2p_target,
                            "P2P connect failed; no TCP fallback address configured"
                        );
                        return Err(e);
                    }
                    warn!(
                        error = %e,
                        master = %p2p_target,
                        tcp_fallback = %self.config.master_addr,
                        "P2P connect failed; falling back to the Master's TCP address"
                    );
                    self.establish_tcp().await
                }
            };
        }
        self.establish_tcp().await
    }

    /// Dials the Master over iroh QUIC with the configured ticket.
    #[cfg(feature = "p2p")]
    pub(super) async fn establish_p2p(&self) -> GridResult<(WorkerStreamMode, String)> {
        let ticket_str = self.config.p2p_ticket.as_deref().unwrap_or_default();
        self.establish_p2p_with_ticket(ticket_str).await
    }

    /// Dials the Master over iroh QUIC using an explicit P2P ticket string.
    #[cfg(feature = "p2p")]
    pub(super) async fn establish_p2p_with_ticket(
        &self,
        ticket_str: &str,
    ) -> GridResult<(WorkerStreamMode, String)> {
        let node_addr = rusty_grid_core::transport::parse_p2p_ticket(ticket_str)
            .map_err(|e| GridError::Config(format!("Invalid P2P ticket: {e}")))?;
        let p2p_target = format!("iroh://{}", node_addr.id);
        info!(master = %p2p_target, "Connecting to Master via P2P NAT Traversal (iroh QUIC)...");

        let mut ep_guard = self.p2p_endpoint.lock().await;
        let (endpoint, is_cached) = match ep_guard.as_ref() {
            Some(ep) => (ep.clone(), true),
            None => {
                let ep = rusty_grid_core::transport::bind_p2p_endpoint_with_relay(
                    self.config.p2p_minimal_preset,
                    self.config.p2p_relay_url.as_deref(),
                )
                .await?;
                *ep_guard = Some(ep.clone());
                (ep, false)
            }
        };
        drop(ep_guard);

        let connect_timeout = self.config.connect_timeout;
        let reset_cached_endpoint = || async {
            if is_cached {
                let mut guard = self.p2p_endpoint.lock().await;
                *guard = None;
            }
        };
        let conn = match rusty_grid_core::transport::dial_p2p_endpoint(
            &endpoint,
            node_addr,
            connect_timeout,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                reset_cached_endpoint().await;
                return Err(e);
            }
        };

        // Open the two lanes: Control / Telemetry (Tag 0x01) and Data / Workload (Tag 0x02).
        // A peer that accepts the connection but never completes the stream setup must not
        // be able to park the worker here forever.
        let open_lanes = async {
            let (ctrl_send, ctrl_recv) = rusty_grid_core::transport::open_p2p_tagged_stream(
                &conn,
                rusty_grid_core::transport::STREAM_CONTROL,
                "control",
            )
            .await?;
            let (data_send, data_recv) = rusty_grid_core::transport::open_p2p_tagged_stream(
                &conn,
                rusty_grid_core::transport::STREAM_DATA,
                "data",
            )
            .await?;
            GridResult::Ok((ctrl_send, ctrl_recv, data_send, data_recv))
        };
        let (ctrl_send, ctrl_recv, data_send, data_recv) =
            tokio::time::timeout(connect_timeout, open_lanes)
                .await
                .map_err(|_| GridError::Timeout {
                    operation: "p2p_open_streams".into(),
                    duration_secs: connect_timeout.as_secs(),
                })??;

        let ctrl_bi = rusty_grid_core::transport::BiStream::new(ctrl_recv, ctrl_send);
        let data_bi = rusty_grid_core::transport::BiStream::new(data_recv, data_send);
        let path_info = rusty_grid_core::transport::inspect_connection_paths(&conn);
        if let Some(ref info) = path_info {
            info!(
                connection_type = %info.connection_type,
                is_relay = info.is_relay,
                is_ip = info.is_ip,
                rtt_ms = info.rtt_ms,
                remote = %info.remote_addr,
                "P2P transport path active (QUIC 2-lane multiplexed)"
            );
        }
        {
            let mut conn_guard = self.p2p_conn.write().await;
            *conn_guard = Some(conn.clone());
        }
        if let Ok(mut peer) = self.live_master_tcp_peer.write() {
            *peer = None;
        }

        Ok((
            WorkerStreamMode::Multiplexed {
                control: rusty_grid_core::transport::GridStream::P2p(ctrl_bi),
                data: rusty_grid_core::transport::GridStream::P2p(data_bi),
            },
            format!("iroh://{:?}", conn.remote_id()),
        ))
    }

    /// Connects over plain TCP, discovering the Master first when the address is `auto`.
    pub(super) async fn establish_tcp(&self) -> GridResult<(WorkerStreamMode, String)> {
        let mut target_addr = self.current_master_addr();
        #[cfg(feature = "p2p")]
        let mut discovered_p2p_ticket: Option<String> = None;
        if target_addr.is_empty()
            || target_addr.eq_ignore_ascii_case("auto")
            || target_addr.starts_with("auto:")
        {
            let disc_port = if let Some(port_str) = target_addr.strip_prefix("auto:") {
                port_str
                    .parse::<u16>()
                    .unwrap_or(rusty_grid_core::DEFAULT_DISCOVERY_PORT)
            } else {
                rusty_grid_core::DEFAULT_DISCOVERY_PORT
            };
            info!(
                port = disc_port,
                authenticated = self.config.cluster_secret.is_some(),
                "Master address set to 'auto'; probing local network via UDP discovery..."
            );
            // With a cluster secret only beacons signed for this probe are accepted, so a LAN
            // host that does not know the secret cannot steer the worker to itself.
            match rusty_grid_core::discovery::discover_master_with_secret_and_rendezvous(
                Duration::from_secs(3),
                disc_port,
                self.config.cluster_secret.as_ref(),
                self.config.rendezvous_url.as_deref(),
            )
            .await
            {
                Some(beacon) => {
                    info!(
                        master = %beacon.cluster_addr,
                        hostname = %beacon.hostname,
                        "Discovered active Master via discovery"
                    );
                    #[cfg(feature = "p2p")]
                    {
                        discovered_p2p_ticket = beacon.p2p_ticket.clone();
                    }
                    *self.master_beacon.write().await = Some(beacon.clone());
                    target_addr = beacon.cluster_addr;
                }
                None => {
                    // No silent fallback to a guessed address: an unanswered probe means no
                    // (authentic) master is reachable, and the supervisor retries with backoff.
                    return Err(GridError::ConnectionFailed(format!(
                        "auto-discovery found no Master on UDP port {disc_port}{}; start a Master, or set --master HOST:8088",
                        if self.config.cluster_secret.is_some() {
                            " (only Masters holding the same cluster secret are accepted)"
                        } else {
                            ""
                        }
                    )));
                }
            }
        }

        let connect_timeout = self.config.connect_timeout;
        let stream = match tokio::time::timeout(connect_timeout, TcpStream::connect(&target_addr))
            .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(tcp_err)) => {
                #[cfg(feature = "p2p")]
                if let Some(ticket) = discovered_p2p_ticket.as_deref().filter(|t| !t.is_empty()) {
                    info!(
                        tcp_addr = %target_addr,
                        error = %tcp_err,
                        "TCP connect to discovered Master failed; falling back to discovered P2P ticket"
                    );
                    return self.establish_p2p_with_ticket(ticket).await;
                }
                return Err(GridError::Io(tcp_err));
            }
            Err(_) => {
                #[cfg(feature = "p2p")]
                if let Some(ticket) = discovered_p2p_ticket.as_deref().filter(|t| !t.is_empty()) {
                    info!(
                        tcp_addr = %target_addr,
                        timeout_secs = connect_timeout.as_secs(),
                        "TCP connect to discovered Master timed out; falling back to discovered P2P ticket"
                    );
                    return self.establish_p2p_with_ticket(ticket).await;
                }
                return Err(GridError::Timeout {
                    operation: format!("tcp_connect {target_addr}"),
                    duration_secs: connect_timeout.as_secs(),
                });
            }
        };
        // TCP_NODELAY + keepalive: a Master that vanishes without a FIN (Wi-Fi drop, suspended
        // laptop) is noticed in about a minute instead of the OS default of hours.
        if let Err(e) = rusty_grid_core::transport::configure_tcp_stream(&stream) {
            debug!(error = %e, "Could not apply TCP nodelay/keepalive options to the Master socket");
        }
        let peer_addr = stream.peer_addr().ok();
        if let Ok(mut live_peer) = self.live_master_tcp_peer.write() {
            *live_peer = peer_addr;
        }
        let remote = peer_addr
            .map(|a| a.to_string())
            .unwrap_or_else(|| target_addr.clone());

        if let Some(peer) = peer_addr {
            let mut lock = self.master_beacon.write().await;
            if lock.is_none() {
                let peer_ip = peer.ip();
                *lock = Some(rusty_grid_core::discovery::MasterBeacon::new(
                    target_addr.clone(),
                    format!("http://{}:8080", peer_ip),
                    "MasterNode",
                    1,
                ));
            }
        }
        Ok((
            WorkerStreamMode::Single(rusty_grid_core::transport::GridStream::Tcp(stream)),
            remote,
        ))
    }

    /// Conducts a single connection lifecycle: TCP/P2P connect, registration handshake,
    /// heartbeat task spawning, and bidirectional message processing.
    pub(super) async fn connect_and_run(
        &mut self,
        shutdown_rx: &mut watch::Receiver<bool>,
        power_events_rx: &mut Option<mpsc::Receiver<crate::power::SystemPowerEvent>>,
        backoff: &mut ExponentialBackoff,
    ) -> GridResult<()> {
        // Discovery, TCP connect / P2P dial and the handshake are all raced against shutdown and
        // OS pre-sleep notices (and bounded by `connect_timeout` / `handshake_timeout`), so
        // stopping or suspending never has to wait for an unreachable Master.
        enum EstablishSelect {
            Shutdown,
            PreSleep(Option<crate::power::PowerAckGuard>),
            Finished(GridResult<(WorkerStreamMode, String)>),
        }

        let mut deadline = self.resume_window.deadline();
        let established = {
            let establish_fut = self.establish_stream();
            tokio::pin!(establish_fut);
            loop {
                let resume_wait = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = shutdown_requested(shutdown_rx) => break EstablishSelect::Shutdown,
                    _ = resume_wait => {
                        deadline = None;
                        self.expire_resume_window("session-resume grace window expired").await;
                    }
                    ev = crate::power::recv_power_event(power_events_rx) => {
                        match ev {
                            crate::power::SystemPowerEvent::WillSleep { ack } => {
                                break EstablishSelect::PreSleep(ack);
                            }
                            crate::power::SystemPowerEvent::DidWake
                            | crate::power::SystemPowerEvent::SleepCancelled => {
                                // Already connecting; continue.
                            }
                        }
                    }
                    res = &mut establish_fut => break EstablishSelect::Finished(res),
                }
            }
        };
        if deadline.is_none() {
            self.resume_window.clear();
        }
        let established = match established {
            EstablishSelect::Shutdown => {
                info!(worker_id = %self.worker_id, "Shutdown requested while connecting to Master");
                return Ok(());
            }
            EstablishSelect::PreSleep(ack) => {
                info!(worker_id = %self.worker_id, "System sleep notice received while connecting to Master; pausing until wake");
                self.keep_awake.set_suspended(true);
                self.resume_window.clear();
                let _ = tokio::time::timeout(
                    crate::power::PRESLEEP_DRAIN_BUDGET,
                    self.expire_resume_window(crate::power::SYSTEM_SLEEP_DISCONNECT_REASON),
                )
                .await;
                drop(ack);
                self.host_sleeping = true;
                return Err(GridError::ConnectionClosed);
            }
            EstablishSelect::Finished(res) => res,
        };
        let (stream_mode, remote_desc) = established?;
        info!(master = %remote_desc, worker_id = %self.worker_id, "Connected to Master; initiating handshake");

        let clock = IoClock::new();
        let res = match stream_mode {
            WorkerStreamMode::Single(stream) => {
                if let Some(link_cfg) = self.config.simulated_link.clone() {
                    let wrapped = crate::sim::SimulatedLinkStream::wrap(stream, link_cfg);
                    self.run_single_stream_session(
                        wrapped,
                        &remote_desc,
                        clock,
                        backoff,
                        shutdown_rx,
                        power_events_rx,
                    )
                    .await
                } else {
                    self.run_single_stream_session(
                        stream,
                        &remote_desc,
                        clock,
                        backoff,
                        shutdown_rx,
                        power_events_rx,
                    )
                    .await
                }
            }
            #[cfg(feature = "p2p")]
            WorkerStreamMode::Multiplexed { control, data } => {
                let mut ctrl_transport = MessageTransport::with_codec(
                    StampedStream::new(control, Arc::clone(&clock)),
                    self.config.wire_codec,
                );
                let data_transport = MessageTransport::with_codec(
                    StampedStream::new(data, Arc::clone(&clock)),
                    self.config.wire_codec,
                );

                // Cluster authentication + handshake over the dedicated control stream (Tag 0x01)
                enum HandshakeSelect {
                    Shutdown,
                    PreSleep(Option<crate::power::PowerAckGuard>),
                    Finished(GridResult<Duration>),
                }
                let mut deadline = self.resume_window.deadline();
                let handshake = {
                    let hs_fut = self.perform_handshake(&mut ctrl_transport);
                    tokio::pin!(hs_fut);
                    loop {
                        let resume_wait = async {
                            match deadline {
                                Some(d) => tokio::time::sleep_until(d).await,
                                None => std::future::pending::<()>().await,
                            }
                        };
                        tokio::select! {
                            biased;
                            _ = shutdown_requested(shutdown_rx) => break HandshakeSelect::Shutdown,
                            _ = resume_wait => {
                                deadline = None;
                                self.expire_resume_window("session-resume grace window expired").await;
                            }
                            ev = crate::power::recv_power_event(power_events_rx) => {
                                match ev {
                                    crate::power::SystemPowerEvent::WillSleep { ack } => {
                                        break HandshakeSelect::PreSleep(ack);
                                    }
                                    crate::power::SystemPowerEvent::DidWake
                                    | crate::power::SystemPowerEvent::SleepCancelled => {}
                                }
                            }
                            res = &mut hs_fut => break HandshakeSelect::Finished(res),
                        }
                    }
                };
                if deadline.is_none() {
                    self.resume_window.clear();
                }
                let heartbeat_interval = match handshake {
                    HandshakeSelect::Finished(Ok(interval)) => interval,
                    outcome => {
                        // The QUIC connection stays cached in `p2p_conn` only while it is in use.
                        *self.p2p_conn.write().await = None;
                        return match outcome {
                            HandshakeSelect::Finished(Err(e)) => Err(e),
                            HandshakeSelect::PreSleep(ack) => {
                                info!(worker_id = %self.worker_id, "System sleep notice received during P2P handshake; pausing until wake");
                                self.keep_awake.set_suspended(true);
                                self.resume_window.clear();
                                let _ = tokio::time::timeout(
                                    crate::power::PRESLEEP_DRAIN_BUDGET,
                                    self.expire_resume_window(
                                        crate::power::SYSTEM_SLEEP_DISCONNECT_REASON,
                                    ),
                                )
                                .await;
                                drop(ack);
                                self.host_sleeping = true;
                                Err(GridError::ConnectionClosed)
                            }
                            HandshakeSelect::Shutdown | HandshakeSelect::Finished(Ok(_)) => {
                                info!(worker_id = %self.worker_id, "Shutdown requested during handshake");
                                Ok(())
                            }
                        };
                    }
                };
                backoff.reset();
                let link_kind = {
                    let conn_guard = self.p2p_conn.read().await;
                    let path_info = conn_guard
                        .as_ref()
                        .and_then(rusty_grid_core::transport::inspect_connection_paths);
                    if path_info.is_some_and(|p| p.is_relay && !p.is_ip) {
                        crate::control::ControlLinkKind::Relay
                    } else {
                        crate::control::ControlLinkKind::Direct
                    }
                };
                let dashboard_url = {
                    let beacon = self.master_beacon.read().await;
                    super::portal::derive_local_dashboard_url(beacon.as_ref(), &remote_desc)
                };
                self.control
                    .set_connected(link_kind, Some(remote_desc), dashboard_url);
                info!(worker_id = %self.worker_id, "Registration accepted over QUIC control stream; backoff counter reset");

                // Control traffic (heartbeats, telemetry) and bulk data (results) each get their own
                // stream *and* their own writer task, so a result upload cannot hold a heartbeat back.
                let (ctrl_writer, ctrl_reader) = ctrl_transport.split();
                let (data_writer, data_reader) = data_transport.split();
                let mut session = Session::new(clock);
                session.attach_lane(ctrl_writer, ctrl_reader, "control", true, false);
                session.attach_lane(data_writer, data_reader, "data", false, true);
                self.run_session(session, heartbeat_interval, shutdown_rx, power_events_rx)
                    .await
            }
        };
        if let Ok(mut live_peer) = self.live_master_tcp_peer.write() {
            *live_peer = None;
        }
        res
    }

    pub(super) async fn run_single_stream_session<
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    >(
        &mut self,
        stream: S,
        remote_desc: &str,
        clock: Arc<IoClock>,
        backoff: &mut ExponentialBackoff,
        shutdown_rx: &mut watch::Receiver<bool>,
        power_events_rx: &mut Option<mpsc::Receiver<crate::power::SystemPowerEvent>>,
    ) -> GridResult<()> {
        let mut transport = MessageTransport::with_codec(
            StampedStream::new(stream, Arc::clone(&clock)),
            self.config.wire_codec,
        );

        // Cluster authentication (when a secret is configured) + atomic registration handshake
        enum HandshakeSelect {
            Shutdown,
            PreSleep(Option<crate::power::PowerAckGuard>),
            Finished(GridResult<Duration>),
        }
        let mut deadline = self.resume_window.deadline();
        let handshake = {
            let hs_fut = self.perform_handshake(&mut transport);
            tokio::pin!(hs_fut);
            loop {
                let resume_wait = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = shutdown_requested(shutdown_rx) => break HandshakeSelect::Shutdown,
                    _ = resume_wait => {
                        deadline = None;
                        self.expire_resume_window("session-resume grace window expired").await;
                    }
                    ev = crate::power::recv_power_event(power_events_rx) => {
                        match ev {
                            crate::power::SystemPowerEvent::WillSleep { ack } => {
                                break HandshakeSelect::PreSleep(ack);
                            }
                            crate::power::SystemPowerEvent::DidWake
                            | crate::power::SystemPowerEvent::SleepCancelled => {}
                        }
                    }
                    res = &mut hs_fut => break HandshakeSelect::Finished(res),
                }
            }
        };
        if deadline.is_none() {
            self.resume_window.clear();
        }
        let handshake = match handshake {
            HandshakeSelect::Shutdown => {
                info!(worker_id = %self.worker_id, "Shutdown requested during handshake");
                return Ok(());
            }
            HandshakeSelect::PreSleep(ack) => {
                info!(worker_id = %self.worker_id, "System sleep notice received during handshake; pausing until wake");
                self.keep_awake.set_suspended(true);
                self.resume_window.clear();
                let _ = tokio::time::timeout(
                    crate::power::PRESLEEP_DRAIN_BUDGET,
                    self.expire_resume_window(crate::power::SYSTEM_SLEEP_DISCONNECT_REASON),
                )
                .await;
                drop(ack);
                self.host_sleeping = true;
                return Err(GridError::ConnectionClosed);
            }
            HandshakeSelect::Finished(res) => res,
        };
        let heartbeat_interval = handshake?;
        let _sim_session = self
            .config
            .simulated_link
            .as_ref()
            .and_then(|cfg| cfg.control.as_ref())
            .map(crate::sim::SimulatedNetworkControl::enter_session);
        backoff.reset();
        let dashboard_url = {
            let beacon = self.master_beacon.read().await;
            super::portal::derive_local_dashboard_url(beacon.as_ref(), remote_desc)
        };
        self.control.set_connected(
            crate::control::ControlLinkKind::Tcp,
            Some(remote_desc.to_string()),
            dashboard_url,
        );
        info!(worker_id = %self.worker_id, "Registration accepted; backoff counter reset");

        // Split transport into independent reader and writer; one stream serves both queues.
        let (writer, reader) = transport.split();
        let mut session = Session::new(clock);
        session.attach_lane(writer, reader, "master", true, true);
        self.run_session(session, heartbeat_interval, shutdown_rx, power_events_rx)
            .await
    }

    /// Returns the intersection of `ProtocolCapabilities` supported by this worker and
    /// acknowledged by the Master in the most recent `RegisterAck`.
    pub fn negotiated_features(&self) -> ProtocolCapabilities {
        ProtocolCapabilities::from_bits_truncate(self.negotiated_features.load(Ordering::Acquire))
    }

    fn send_initial_mobile_telemetry(
        &self,
        worker_id: uuid::Uuid,
        session: &Session,
    ) -> Option<MobileLiveStatus> {
        let mut last_reported: Option<MobileLiveStatus> = None;
        if self.initial_telemetry_delay.is_zero() {
            if let Some(status) = self.mobile.live_status() {
                let report = WorkerMessage::MobileTelemetry {
                    worker_id,
                    battery_pct: status.battery_pct,
                    is_charging: status.is_charging,
                    thermal_throttled: status.thermal_throttled,
                    battery_temperature: status.battery_temperature,
                    network_type: status.network_type.clone(),
                    battery_tier: status.battery_tier,
                    thermal_tier: status.thermal_tier,
                };
                if session.control_tx.try_send(report).is_ok() {
                    last_reported = Some(status);
                }
            }
        }
        last_reported
    }

    fn spawn_outbox_flush_guard(
        &self,
        data_tx: mpsc::Sender<WorkerMessage>,
        blob_client: Option<Arc<BlobClient>>,
        buffered_checkpoints: Vec<(TaskId, WorkerMessage)>,
        buffered_results: Vec<BufferedTaskResult>,
    ) -> Option<AbortOnDrop> {
        (!buffered_checkpoints.is_empty() || !buffered_results.is_empty()).then(|| {
            let flush_blob_client = blob_client;
            let flush_runner = Arc::clone(&self.runner);
            let flush_outbox = Arc::clone(&self.pending_resume_outbox);
            AbortOnDrop::new(tokio::spawn(async move {
                for (tid, cp_msg) in buffered_checkpoints {
                    let cancelled = flush_outbox
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .cancelled
                        .contains(&tid);
                    if !cancelled && data_tx.send(cp_msg).await.is_err() {
                        return;
                    }
                }
                for item in buffered_results {
                    let still_pending = {
                        let outbox = flush_outbox.lock().unwrap_or_else(|e| e.into_inner());
                        !outbox.cancelled.contains(&item.task.id)
                            && outbox.results.iter().any(|r| {
                                r.result.task_id == item.task.id && r.ack_token == item.ack_token
                            })
                    };
                    if !still_pending {
                        continue;
                    }

                    let mut result = item.result.clone();
                    if !result.outputs.is_empty() {
                        match flush_runner.ensure_blob_cache().await {
                            Ok(cache) => {
                                upload_task_outputs(
                                    &item.task,
                                    &mut result,
                                    flush_blob_client.as_deref(),
                                    &cache,
                                )
                                .await;
                            }
                            Err(e) => {
                                result.outputs.clear();
                                result.error = Some(e);
                            }
                        }
                    }

                    if !item.result.outputs.is_empty()
                        && flush_blob_client
                            .as_ref()
                            .is_some_and(|client| client.is_closed())
                    {
                        return;
                    }

                    let current_token = {
                        let mut outbox = flush_outbox.lock().unwrap_or_else(|e| e.into_inner());
                        outbox.update_result(item.task.id, item.ack_token, result.clone())
                    };
                    let still_pending = {
                        let outbox = flush_outbox.lock().unwrap_or_else(|e| e.into_inner());
                        !outbox.cancelled.contains(&item.task.id)
                            && outbox.results.iter().any(|r| {
                                r.result.task_id == item.task.id && r.ack_token == current_token
                            })
                    };
                    if !still_pending {
                        continue;
                    }

                    if data_tx.send(WorkerMessage::from(result)).await.is_err() {
                        return;
                    }
                }
            }))
        })
    }

    async fn handle_session_inbound_event(
        &mut self,
        event: Option<Inbound>,
        session: &Session,
        blob_client: &Option<Arc<BlobClient>>,
    ) -> Option<GridResult<()>> {
        match event {
            Some(Inbound::Message(msg)) => match *msg {
                MasterMessage::HeartbeatAck { timestamp } => {
                    self.heartbeat_tracker
                        .record_ack(timestamp, current_epoch_secs());
                }
                MasterMessage::Shutdown { reason, .. } => {
                    // The Master is going away (not the worker): keep `farewell = None`
                    // so we close cleanly without sending `WorkerMessage::Disconnecting`,
                    // preserving any `SESSION_RESUME` tasks/outbox without triggering
                    // evacuation on the master.
                    warn!(reason = %reason, "Master announced its shutdown; disconnecting and waiting for it to return");
                    self.master_shutdown_announced = true;
                    return Some(Err(GridError::ConnectionClosed));
                }
                MasterMessage::AssignTask { task } => {
                    debug!(task_id = %task.id, "AssignTask received; dispatching runner");
                    let checkpoint = task.latest_checkpoint.clone();
                    self.handle_assign_task_with_checkpoint(
                        task,
                        checkpoint,
                        session.data_tx.clone(),
                    )
                    .await;
                }
                MasterMessage::AssignTaskWithCheckpoint {
                    task,
                    latest_checkpoint,
                } => {
                    debug!(task_id = %task.id, "AssignTaskWithCheckpoint received; dispatching runner");
                    let checkpoint = latest_checkpoint.or_else(|| task.latest_checkpoint.clone());
                    self.handle_assign_task_with_checkpoint(
                        task,
                        checkpoint,
                        session.data_tx.clone(),
                    )
                    .await;
                }
                MasterMessage::CancelTask { task_id, reason } => {
                    debug!(task_id = %task_id, reason = ?reason, "CancelTask received; aborting task");
                    self.handle_cancel_task(task_id, reason).await;
                }
                MasterMessage::RegisterAck { .. } => {
                    warn!("Unexpected RegisterAck during active connection");
                }
                MasterMessage::RoleHandoverAck {
                    accepted, reason, ..
                } => {
                    info!(accepted, reason = ?reason, "Received RoleHandoverAck from master");
                }
                MasterMessage::UnknownVariant { tag, ref raw_bytes } => {
                    warn!(
                        tag,
                        bytes_len = raw_bytes.len(),
                        "Ignoring unknown MasterMessage variant"
                    );
                }
                MasterMessage::BlobReply { request_id, reply } => {
                    let delivered = blob_client
                        .as_ref()
                        .is_some_and(|client| client.deliver(request_id, reply));
                    if !delivered {
                        debug!(request_id, "Blob reply for a request nobody waits for");
                    }
                }
                MasterMessage::PrepareTakeover {
                    handover_secret,
                    data_port,
                    next_epoch,
                    old_master_probe_addr,
                    giver_data_addr,
                } => {
                    self.handle_prepare_takeover(
                        handover_secret,
                        data_port,
                        next_epoch,
                        old_master_probe_addr,
                        giver_data_addr,
                    );
                }
            },
            Some(Inbound::Closed(lane)) => {
                info!(lane, "Master closed the connection (EOF)");
                return Some(Err(GridError::ConnectionClosed));
            }
            Some(Inbound::Failed(lane, e)) => {
                warn!(lane, error = %e, "Connection error");
                return Some(Err(e.into()));
            }
            None => return Some(Err(GridError::ConnectionClosed)),
        }
        None
    }

    /// Handles an inbound `MasterMessage::PrepareTakeover` (design 0131 D6, protocol 13).
    /// Enforces local `--standby-master` opt-in, active OXS-AUTH v3 member authentication (never
    /// secret-only), and negotiated `STANDBY_MASTER` capability before invoking the detached
    /// takeover launcher callback.
    pub(super) fn handle_prepare_takeover(
        &self,
        handover_secret: rusty_grid_core::noise_auth::RedactedBytes32,
        data_port: u16,
        next_epoch: u64,
        old_master_probe_addr: Option<String>,
        _giver_data_addr: Option<String>,
    ) {
        if !self.config.standby_master {
            warn!(
                worker_id = %self.worker_id,
                "Refusing PrepareTakeover: --standby-master is not enabled on this worker"
            );
            return;
        }
        if !self.session_is_v3_member.load(Ordering::Acquire) {
            warn!(
                worker_id = %self.worker_id,
                "Refusing PrepareTakeover: session is not authenticated with a v3 member key"
            );
            return;
        }
        if !self
            .negotiated_features()
            .contains(ProtocolCapabilities::STANDBY_MASTER)
        {
            warn!(
                worker_id = %self.worker_id,
                "Refusing PrepareTakeover: STANDBY_MASTER capability was not negotiated"
            );
            return;
        }
        // Always derive the giver's host IP from the live TCP session's peer address (never from
        // `self.config.master_addr`, which stays stale after an earlier move M -> A and holds
        // `"auto"` under `--master auto`, design 0131 D6).
        let Some(live_peer) = self.live_master_tcp_peer.read().ok().and_then(|g| *g) else {
            warn!(
                worker_id = %self.worker_id,
                data_port,
                "Refusing PrepareTakeover: live worker session has no direct TCP peer address"
            );
            return;
        };
        let live_peer_ip = live_peer.ip().to_canonical();
        let resolved_data_addr = std::net::SocketAddr::new(live_peer_ip, data_port).to_string();
        let resolved_probe_addr = match old_master_probe_addr {
            Some(raw) => {
                let trimmed = raw.trim();
                if let Some(port_str) = trimmed.strip_prefix(':') {
                    port_str
                        .parse::<u16>()
                        .ok()
                        .map(|port| std::net::SocketAddr::new(live_peer_ip, port).to_string())
                } else if let Ok(sa) = trimmed.parse::<std::net::SocketAddr>() {
                    Some(std::net::SocketAddr::new(live_peer_ip, sa.port()).to_string())
                } else if trimmed.is_empty() {
                    Some(std::net::SocketAddr::new(live_peer_ip, live_peer.port()).to_string())
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => Some(std::net::SocketAddr::new(live_peer_ip, live_peer.port()).to_string()),
        };
        let Some(ref callback) = self.config.standby_takeover_callback else {
            warn!(
                worker_id = %self.worker_id,
                "Received PrepareTakeover but no standby takeover callback is configured"
            );
            return;
        };
        info!(
            worker_id = %self.worker_id,
            giver_data_addr = %resolved_data_addr,
            next_epoch,
            "Accepted PrepareTakeover on standby-master member session; launching detached handover take"
        );
        (callback.0)(super::TakeoverDirective {
            handover_secret,
            giver_data_addr: resolved_data_addr,
            next_epoch,
            old_master_probe_addr: resolved_probe_addr,
            expected_master_pubkey: self.config.master_public_key,
        });
    }

    fn handle_session_watchdog_tick(
        &mut self,
        worker_id: uuid::Uuid,
        heartbeat_interval: Duration,
        wake_detector: &mut WakeDetector,
        detected_wake_jump: &mut Option<Duration>,
        dead_after: &mut Duration,
        session: &Session,
    ) -> Option<GridResult<()>> {
        // Dead-peer watchdog + PWR-2 wake detector:
        // 1) If wall-clock jumped more than 2x the effective heartbeat interval ahead of
        //    `Instant`, the host resumed from sleep on a platform whose monotonic clock
        //    pauses during suspend (macOS/Linux): drop the stale connection and reconnect
        //    immediately instead of waiting for `dead_after`.
        // 2) Otherwise, nothing received for `dead_after` (and no frame upload making
        //    progress) means the Master is gone even though the socket still accepts writes.
        let effective_hb = self.current_keepalive_interval(heartbeat_interval);
        if let Some(jump) = wake_detector.observe(effective_hb) {
            let threshold = effective_hb.saturating_mul(WAKE_JUMP_HEARTBEAT_FACTOR);
            warn!(
                worker_id = %worker_id,
                wake_jump_secs = jump.as_secs_f32(),
                threshold_secs = threshold.as_secs_f32(),
                heartbeat_interval_secs = effective_hb.as_secs(),
                "Detected system wake from sleep (wall-clock jumped ahead of monotonic clock); dropping stale connection to reconnect immediately"
            );
            *detected_wake_jump = Some(jump);
            *self
                .pending_wake_jump
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(jump);
            self.wake_reconnect_pending.store(true, Ordering::Release);
            return Some(Err(GridError::HeartbeatTimeout {
                worker_id,
                last_seen_secs: jump.as_secs(),
            }));
        }
        *dead_after = (*dead_after).max(self.dead_peer_timeout(effective_hb));
        let silence = session.clock.silence();
        if silence > *dead_after {
            warn!(
                silent_secs = silence.as_secs_f32(),
                limit_secs = (*dead_after).as_secs_f32(),
                "Master has been silent for too long; dropping the connection to reconnect"
            );
            return Some(Err(GridError::HeartbeatTimeout {
                worker_id,
                last_seen_secs: silence.as_secs(),
            }));
        }
        None
    }

    async fn handle_session_control_event(
        &mut self,
        worker_id: uuid::Uuid,
        ev: Result<crate::control::ControlEvent, tokio::sync::broadcast::error::RecvError>,
        session: &Session,
        ctrl_state: &mut SessionControlState,
    ) -> Option<GridResult<()>> {
        let last_pause_announce = &mut ctrl_state.last_pause_announce;
        let handback_in_flight = &ctrl_state.handback_in_flight;
        let handback_notify = &ctrl_state.handback_notify;
        let handback_guards = &mut ctrl_state.handback_guards;
        let pending_resume_reconnect = &mut ctrl_state.pending_resume_reconnect;
        match ev {
            Ok(crate::control::ControlEvent::PauseHandBack { reason }) => {
                self.announce_pause_or_hold(session, &reason, last_pause_announce);
                if let Some(h) = self
                    .spawn_hand_back_running_tasks_on_pause(
                        &reason,
                        session.data_tx.clone(),
                        Arc::clone(handback_in_flight),
                        Arc::clone(handback_notify),
                    )
                    .await
                {
                    handback_guards.retain(|g| !g.is_finished());
                    handback_guards.push(AbortOnDrop::new(h));
                }
            }
            Ok(crate::control::ControlEvent::HoldAnnounce { reason }) => {
                if last_pause_announce.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                    self.announce_pause_or_hold(session, &reason, last_pause_announce);
                }
            }
            Ok(crate::control::ControlEvent::LimitsUpdated) => {
                self.probe_refresh_notify.notify_one();
                self.sync_and_evaluate_limits(true).await;
                if let Some(reason) = self.control.active_pause_or_hold_reason() {
                    if last_pause_announce.is_none() {
                        self.announce_pause_or_hold(session, &reason, last_pause_announce);
                    }
                } else {
                    *last_pause_announce = None;
                    if self.should_reconnect_after_hold_clears(session).await {
                        info!(
                            worker_id = %worker_id,
                            "Worker limits updated and hold cleared; closing session to re-register immediately"
                        );
                        self.resume_reconnect_pending.store(true, Ordering::Release);
                        return Some(Err(GridError::ConnectionClosed));
                    }
                }
            }
            Ok(crate::control::ControlEvent::ResumeReconnect) => {
                if !self.control.is_paused_or_held() {
                    *last_pause_announce = None;
                }
                if handback_in_flight.load(Ordering::Acquire) > 0 {
                    *pending_resume_reconnect = true;
                } else if self.should_reconnect_after_hold_clears(session).await {
                    info!(
                        worker_id = %worker_id,
                        "Worker resumed while held back; closing session to re-register immediately"
                    );
                    self.resume_reconnect_pending.store(true, Ordering::Release);
                    return Some(Err(GridError::ConnectionClosed));
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                // Events were dropped: re-read the current state instead of the lost
                // events, so a pause is never missed and a resume is never stuck.
                if let Some(reason) = self.control.active_pause_or_hold_reason() {
                    self.announce_pause_or_hold(session, &reason, last_pause_announce);
                } else {
                    *last_pause_announce = None;
                }
                if let Some(reason) = self.control.active_pause_handback_reason() {
                    if let Some(h) = self
                        .spawn_hand_back_running_tasks_on_pause(
                            &reason,
                            session.data_tx.clone(),
                            Arc::clone(handback_in_flight),
                            Arc::clone(handback_notify),
                        )
                        .await
                    {
                        handback_guards.retain(|g| !g.is_finished());
                        handback_guards.push(AbortOnDrop::new(h));
                    }
                } else if handback_in_flight.load(Ordering::Acquire) > 0 {
                    *pending_resume_reconnect = true;
                } else if self.control.take_session_pause_rejection()
                    && self.active_task_table.read().await.is_empty()
                {
                    self.resume_reconnect_pending.store(true, Ordering::Release);
                    return Some(Err(GridError::ConnectionClosed));
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
        }
        None
    }

    async fn handle_session_power_event(
        &mut self,
        worker_id: uuid::Uuid,
        ev: crate::power::SystemPowerEvent,
        session: &Session,
        close_state: &mut SessionCloseState,
    ) -> Option<GridResult<()>> {
        let farewell = &mut close_state.farewell;
        let presleep_ack = &mut close_state.presleep_ack;
        let presleep_hard_deadline = &mut close_state.presleep_hard_deadline;
        match ev {
            crate::power::SystemPowerEvent::WillSleep { ack } => {
                let hard_deadline =
                    tokio::time::Instant::now() + crate::power::PRESLEEP_ACK_HARD_DEADLINE;
                self.keep_awake.set_suspended(true);
                info!(
                    worker_id = %worker_id,
                    "System sleep notice received; draining active tasks and notifying Master"
                );
                let drain_budget = hard_deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(crate::power::PRESLEEP_DRAIN_BUDGET);
                let drained = self.drain_active_tasks_for_shutdown(drain_budget).await;
                if drained > 0 || session.data_tx.capacity() < session.data_tx.max_capacity() {
                    let flush_budget = hard_deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .min(crate::power::PRESLEEP_FLUSH_BUDGET);
                    if !flush_budget.is_zero() {
                        session.flush_data_queue_briefly(flush_budget).await;
                    }
                }
                *farewell = Some(WorkerMessage::Disconnecting {
                    worker_id,
                    reason: crate::power::SYSTEM_SLEEP_DISCONNECT_REASON.to_string(),
                });
                *presleep_ack = ack;
                *presleep_hard_deadline = Some(hard_deadline);
                self.host_sleeping = true;
                return Some(Err(GridError::ConnectionClosed));
            }
            crate::power::SystemPowerEvent::DidWake => {
                info!(
                    worker_id = %worker_id,
                    "System wake notice received during active session; dropping stale connection to reconnect immediately"
                );
                self.host_sleeping = false;
                let ka = Arc::clone(&self.keep_awake);
                drop(tokio::task::spawn_blocking(move || ka.set_suspended(false)));
                self.power_wake_reconnect_pending
                    .store(true, Ordering::Release);
                return Some(Err(GridError::ConnectionClosed));
            }
            crate::power::SystemPowerEvent::SleepCancelled => {
                debug!(
                    worker_id = %worker_id,
                    "System sleep cancelled while session is active; continuing"
                );
                self.host_sleeping = false;
                let ka = Arc::clone(&self.keep_awake);
                drop(tokio::task::spawn_blocking(move || ka.set_suspended(false)));
            }
        }
        None
    }

    async fn handle_session_shutdown_signal(
        &mut self,
        worker_id: uuid::Uuid,
        res: Result<(), tokio::sync::watch::error::RecvError>,
        shutdown_requested: bool,
        session: &Session,
        farewell: &mut Option<WorkerMessage>,
    ) -> Option<GridResult<()>> {
        if res.is_ok() && shutdown_requested {
            let evac_reason = current_evacuation_reason();
            if evac_reason.is_none() {
                let drained = self
                    .drain_active_tasks_for_shutdown(Duration::from_secs(2))
                    .await;
                if drained > 0 {
                    let flush_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                    while session.data_tx.capacity() < session.data_tx.max_capacity()
                        && !session.data_tx.is_closed()
                        && tokio::time::Instant::now() < flush_deadline
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
            let reason = evac_reason.unwrap_or_else(|| "Graceful worker shutdown".to_string());
            info!(worker_id = %worker_id, reason = %reason, "Worker shutdown initiated; notifying Master");
            *farewell = Some(WorkerMessage::Disconnecting { worker_id, reason });
            return Some(Ok(()));
        } else if res.is_err() {
            return Some(Ok(()));
        }
        None
    }

    async fn finalize_session_close(
        &mut self,
        session: Session,
        heartbeat_handle: crate::HeartbeatHandle,
        outcome: GridResult<()>,
        shutdown_requested: bool,
        close_state: SessionCloseState,
    ) -> GridResult<()> {
        let detected_wake_jump = close_state.detected_wake_jump;
        let farewell = close_state.farewell;
        let presleep_ack = close_state.presleep_ack;
        let presleep_hard_deadline = close_state.presleep_hard_deadline;
        // Subtract any detected sleep duration (`PWR-2`) from the session-resume grace window so a
        // worker waking after the Master already expired its hold window cancels stale runs cleanly
        // before reconnecting instead of keeping them alive for a full fresh grace window.
        let grace = self
            .effective_resume_grace()
            .saturating_sub(detected_wake_jump.unwrap_or(Duration::ZERO));
        if outcome.is_err()
            && !shutdown_requested
            && current_evacuation_reason().is_none()
            && !self.host_sleeping
            && !self.resume_reconnect_pending.load(Ordering::Acquire)
            && farewell.is_none()
            && grace > Duration::ZERO
        {
            self.resume_window.start(tokio::time::Instant::now(), grace);
            self.resume_window_active.store(true, Ordering::Release);
        } else {
            self.resume_window.clear();
            self.resume_window_active.store(false, Ordering::Release);
        }
        *self
            .session_data_tx
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .session_live_tx
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;

        // Cleanly terminate heartbeat task and the lanes.
        // On pre-sleep, bound teardown by `presleep_hard_deadline` so `PowerAckGuard` is
        // always dropped within `PRESLEEP_ACK_HARD_DEADLINE` even on a stalled socket.
        if let Some(deadline) = presleep_hard_deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout(remaining, heartbeat_handle.stop()).await;
        } else {
            heartbeat_handle.stop().await;
        }
        if let Some(client) = self
            .blob_client
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            client.close();
        }
        if let Some(deadline) = presleep_hard_deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            session
                .close_with_timeout(farewell, remaining.min(FAREWELL_TIMEOUT))
                .await;
        } else {
            session.close(farewell).await;
        }
        #[cfg(feature = "p2p")]
        {
            let mut conn_guard = self.p2p_conn.write().await;
            *conn_guard = None;
        }
        // Release the OS sleep acknowledgment only after drain + flush + `Disconnecting` close.
        drop(presleep_ack);

        outcome
    }

    fn handle_session_telemetry_tick(
        &self,
        worker_id: uuid::Uuid,
        session: &Session,
        last_reported: &mut Option<MobileLiveStatus>,
    ) {
        let current = self.mobile.live_status();
        if current != *last_reported {
            if let Some(ref status) = current {
                let report = WorkerMessage::MobileTelemetry {
                    worker_id,
                    battery_pct: status.battery_pct,
                    is_charging: status.is_charging,
                    thermal_throttled: status.thermal_throttled,
                    battery_temperature: status.battery_temperature,
                    network_type: status.network_type.clone(),
                    battery_tier: status.battery_tier,
                    thermal_tier: status.thermal_tier,
                };
                if session.control_tx.try_send(report).is_ok() {
                    *last_reported = current;
                }
            }
        }
    }

    async fn handle_session_limit_eval_tick(
        &mut self,
        worker_id: uuid::Uuid,
        session: &Session,
        ctrl_state: &mut SessionControlState,
    ) -> Option<GridResult<()>> {
        self.sync_and_evaluate_limits(true).await;
        if let Some(reason) = self.control.active_pause_or_hold_reason() {
            if ctrl_state
                .last_pause_announce
                .is_none_or(|t| t.elapsed() >= PAUSE_ANNOUNCE_REFRESH_INTERVAL)
            {
                self.announce_pause_or_hold(session, &reason, &mut ctrl_state.last_pause_announce);
            }
        } else {
            ctrl_state.last_pause_announce = None;
            if self.should_reconnect_after_hold_clears(session).await {
                info!(
                    worker_id = %worker_id,
                    "Contributor limit hold cleared; closing session to re-register immediately"
                );
                self.resume_reconnect_pending.store(true, Ordering::Release);
                return Some(Err(GridError::ConnectionClosed));
            }
        }
        None
    }

    async fn handle_session_limits_reeval(
        &mut self,
        worker_id: uuid::Uuid,
        session: &Session,
        ctrl_state: &mut SessionControlState,
    ) -> Option<GridResult<()>> {
        self.sync_and_evaluate_limits(true).await;
        if let Some(reason) = self.control.active_pause_or_hold_reason() {
            self.announce_pause_or_hold(session, &reason, &mut ctrl_state.last_pause_announce);
        } else {
            ctrl_state.last_pause_announce = None;
            if self.should_reconnect_after_hold_clears(session).await {
                info!(
                    worker_id = %worker_id,
                    "Completed task idle check cleared hold; closing session to re-register immediately"
                );
                self.resume_reconnect_pending.store(true, Ordering::Release);
                return Some(Err(GridError::ConnectionClosed));
            }
        }
        None
    }

    async fn handle_session_handback_notified(
        &mut self,
        worker_id: uuid::Uuid,
        session: &Session,
        ctrl_state: &mut SessionControlState,
    ) -> Option<GridResult<()>> {
        if ctrl_state.handback_in_flight.load(Ordering::Acquire) == 0 {
            ctrl_state.pending_resume_reconnect = false;
            session
                .flush_data_queue_briefly(Duration::from_millis(500))
                .await;
            if self.should_reconnect_after_hold_clears(session).await {
                info!(
                    worker_id = %worker_id,
                    "Worker resumed after pause hand-back finished; closing session to re-register immediately"
                );
                self.resume_reconnect_pending.store(true, Ordering::Release);
                return Some(Err(GridError::ConnectionClosed));
            }
        }
        None
    }

    async fn handle_session_pause_expiry_tick(
        &mut self,
        worker_id: uuid::Uuid,
        session: &Session,
        ctrl_state: &mut SessionControlState,
    ) -> Option<GridResult<()>> {
        let _ = self.control.check_pause_expiry();
        if !self.control.is_paused_or_held() {
            ctrl_state.last_pause_announce = None;
        }
        if ctrl_state.pending_resume_reconnect
            && ctrl_state.handback_in_flight.load(Ordering::Acquire) == 0
        {
            ctrl_state.pending_resume_reconnect = false;
            session
                .flush_data_queue_briefly(Duration::from_millis(500))
                .await;
        }
        if self.should_reconnect_after_hold_clears(session).await {
            info!(
                worker_id = %worker_id,
                "Worker pause expired or hand-back finished while held back; closing session to re-register immediately"
            );
            self.resume_reconnect_pending.store(true, Ordering::Release);
            return Some(Err(GridError::ConnectionClosed));
        }
        None
    }

    async fn publish_session_and_drain_outbox(
        &mut self,
        session: &Session,
    ) -> (
        Option<Arc<BlobClient>>,
        Vec<(TaskId, WorkerMessage)>,
        Vec<BufferedTaskResult>,
    ) {
        if self.current_session_hold_secs.load(Ordering::Acquire) == 0 {
            self.expire_resume_window("reconnected to a Master with session-resume disabled")
                .await;
        }
        // Blob requests ride the dedicated lower-priority blob queue on the data lane so upload
        // chunks never stall `Checkpoint` / `TaskResult` frames (design 0132 D2).
        // Snapshot the outbox and publish `blob_client` + `session_data_tx` while holding the
        // outbox lock before clearing `resume_window_active` so a task finishing right as the
        // session starts never sees both `session_data_tx == None` and `resume_window_active == false`.
        let blob_client = self
            .master_has_blobs
            .load(Ordering::Acquire)
            .then(|| BlobClient::new(session.blob_tx.clone()));
        let (buffered_checkpoints, buffered_results) = {
            let mut outbox = self
                .pending_resume_outbox
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            outbox.cancelled.clear();
            let cps: Vec<(TaskId, WorkerMessage)> = outbox.checkpoints.drain().collect();
            let res: Vec<BufferedTaskResult> = outbox.results.clone();
            *self.blob_client.write().unwrap_or_else(|e| e.into_inner()) = blob_client.clone();
            *self
                .session_data_tx
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(session.data_tx.clone());
            *self
                .session_live_tx
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(session.live_tx.clone());
            self.resume_window_active.store(false, Ordering::Release);
            (cps, res)
        };
        self.resume_window.clear();
        (blob_client, buffered_checkpoints, buffered_results)
    }

    async fn init_session_control_state(
        &mut self,
        session: &Session,
    ) -> (
        tokio::sync::broadcast::Receiver<crate::control::ControlEvent>,
        SessionControlState,
    ) {
        self.control.clear_session_pause_rejection();
        self.sync_and_evaluate_limits(true).await;
        // Subscribe BEFORE spawning the session task loop and immediately check whether a
        // pause happened during reconnect or the resume grace window so surviving resumed tasks
        // are handed back cleanly on session start instead of running to completion while paused.
        let control_rx = self.control.subscribe();
        let mut last_pause_announce: Option<tokio::time::Instant> = None;
        if let Some(reason) = self.control.active_pause_or_hold_reason() {
            self.announce_pause_or_hold(session, &reason, &mut last_pause_announce);
        }
        let handback_in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handback_notify = Arc::new(tokio::sync::Notify::new());
        let mut handback_guards: Vec<AbortOnDrop> = Vec::new();
        if let Some(reason) = self.control.active_pause_handback_reason() {
            if let Some(h) = self
                .spawn_hand_back_running_tasks_on_pause(
                    &reason,
                    session.data_tx.clone(),
                    Arc::clone(&handback_in_flight),
                    Arc::clone(&handback_notify),
                )
                .await
            {
                handback_guards.push(AbortOnDrop::new(h));
            }
        }
        let ctrl_state = SessionControlState {
            last_pause_announce,
            handback_in_flight,
            handback_notify,
            handback_guards,
            pending_resume_reconnect: false,
        };
        (control_rx, ctrl_state)
    }

    fn init_gpu_memory_poll_state(
        &self,
    ) -> (
        tokio::time::Interval,
        Option<JoinHandle<crate::gpu_memory::GpuFreeMemoryProbeOutcome>>,
    ) {
        let interval = self
            .gpu_memory_monitor
            .as_ref()
            .map_or(crate::gpu_memory::GPU_MEMORY_POLL_INTERVAL, |m| {
                m.poll_interval()
            });
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        (tick, None)
    }

    async fn poll_gpu_memory_if_idle(
        &mut self,
        inflight: &mut Option<JoinHandle<crate::gpu_memory::GpuFreeMemoryProbeOutcome>>,
    ) {
        let is_idle = self.active_task_table.read().await.is_empty();
        let Some(monitor) = self.gpu_memory_monitor.as_mut() else {
            return;
        };
        if monitor.is_disabled() {
            return;
        }
        if !is_idle {
            monitor.on_busy();
            return;
        }
        let probe = monitor.probe_arc();
        *inflight = Some(tokio::task::spawn_blocking(move || {
            probe.probe_free_memory()
        }));
    }

    async fn finish_gpu_memory_poll(
        &mut self,
        worker_id: uuid::Uuid,
        res: Result<crate::gpu_memory::GpuFreeMemoryProbeOutcome, tokio::task::JoinError>,
        close_state: &mut SessionCloseState,
    ) -> Option<GridResult<()>> {
        let is_idle = self.active_task_table.read().await.is_empty();
        let monitor = self.gpu_memory_monitor.as_mut()?;
        if !is_idle {
            monitor.on_busy();
            return None;
        }
        let Ok(outcome) = res else {
            return None;
        };
        match monitor.observe_idle(tokio::time::Instant::now(), outcome) {
            crate::gpu_memory::GpuMemoryDecision::NoChange => {
                if monitor.take_ambiguous_warning_needed() {
                    warn!(
                        worker_id = %worker_id,
                        "Multiple NVIDIA GPUs detected and adapter name did not uniquely match one; keeping initial VRAM figure"
                    );
                }
                None
            }
            crate::gpu_memory::GpuMemoryDecision::DisabledAfterFailures { failures, kept_mb } => {
                warn!(
                    worker_id = %worker_id,
                    consecutive_failures = failures,
                    kept_vram_mb = kept_mb,
                    "Live GPU free-memory probe failed repeatedly; stopping live VRAM polling and keeping start value"
                );
                None
            }
            crate::gpu_memory::GpuMemoryDecision::Reregister { old_mb, new_mb } => {
                self.capabilities.vram_mb = Some(new_mb);
                info!(
                    worker_id = %worker_id,
                    old_vram_mb = old_mb,
                    new_vram_mb = new_mb,
                    "Idle GPU free memory changed by more than 1 GiB for 30 s; re-registering immediately"
                );
                close_state.farewell = Some(WorkerMessage::Disconnecting {
                    worker_id,
                    reason: "GPU free memory changed; re-registering".to_string(),
                });
                self.wake_reconnect_pending.store(true, Ordering::Release);
                Some(Err(GridError::ConnectionClosed))
            }
        }
    }

    /// The event loop of one registered connection: reacts to the Master's frames, watches for a
    /// silently dead peer, reports live mobile telemetry, and obeys the local shutdown signal.
    /// Returns `Ok(())` only for the local shutdown; every other way out is an error the
    /// supervisor answers by reconnecting.
    pub(super) async fn run_session(
        &mut self,
        mut session: Session,
        heartbeat_interval: Duration,
        shutdown_rx: &mut watch::Receiver<bool>,
        power_events_rx: &mut Option<mpsc::Receiver<crate::power::SystemPowerEvent>>,
    ) -> GridResult<()> {
        let worker_id = self.worker_id;
        let (blob_client, buffered_checkpoints, buffered_results) =
            self.publish_session_and_drain_outbox(&session).await;

        let adaptive_keepalive = self
            .negotiated_features()
            .contains(ProtocolCapabilities::ADAPTIVE_KEEPALIVE);
        let heartbeat_handle = spawn_adaptive_heartbeat_task(
            worker_id,
            heartbeat_interval,
            session.control_tx.clone(),
            Arc::clone(&self.heartbeat_tracker),
            adaptive_keepalive.then(|| self.mobile.clone()),
        );

        let mut dead_after =
            self.dead_peer_timeout(self.current_keepalive_interval(heartbeat_interval));
        let mut wake_detector = WakeDetector::new(Arc::clone(&self.wake_clock));
        let mut watchdog = tokio::time::interval(
            (dead_after / 8).clamp(Duration::from_millis(25), Duration::from_secs(1)),
        );
        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut telemetry = if self.initial_telemetry_delay > Duration::ZERO {
            tokio::time::interval_at(
                tokio::time::Instant::now() + self.initial_telemetry_delay,
                MOBILE_TELEMETRY_CHECK_INTERVAL,
            )
        } else {
            tokio::time::interval(MOBILE_TELEMETRY_CHECK_INTERVAL)
        };
        telemetry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // `Register` carries only `MobileCapabilities` (no `network_type`, `battery_temperature`,
        // or tiers), so send one `MobileTelemetry` right after `RegisterAck` when the Master
        // announced `mobile-telemetry` (unless a test configured `initial_telemetry_delay`).
        // Only to a Master that said it can read the report (an older one would drop us for it).
        let report_telemetry = self.master_takes_mobile_telemetry.load(Ordering::Acquire);
        let mut last_reported = if report_telemetry {
            self.send_initial_mobile_telemetry(worker_id, &session)
        } else {
            None
        };
        let (mut control_rx, mut ctrl_state) = self.init_session_control_state(&session).await;
        let mut pause_expiry_tick = tokio::time::interval(Duration::from_secs(1));
        pause_expiry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut limit_eval_tick = tokio::time::interval(
            self.config
                .limit_eval_interval
                .max(Duration::from_millis(50)),
        );
        limit_eval_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let (mut gpu_mem_tick, mut gpu_mem_inflight) = self.init_gpu_memory_poll_state();

        let mut close_state = SessionCloseState {
            farewell: None,
            presleep_ack: None,
            presleep_hard_deadline: None,
            detected_wake_jump: None,
        };
        let _outbox_flush_guard = self.spawn_outbox_flush_guard(
            session.data_tx.clone(),
            blob_client.clone(),
            buffered_checkpoints,
            buffered_results,
        );

        let outcome: GridResult<()> = loop {
            tokio::select! {
                event = session.inbound_rx.recv() => {
                    if let Some(res) = self.handle_session_inbound_event(event, &session, &blob_client).await {
                        break res;
                    }
                }

                _ = watchdog.tick() => {
                    if let Some(res) = self.handle_session_watchdog_tick(
                        worker_id,
                        heartbeat_interval,
                        &mut wake_detector,
                        &mut close_state.detected_wake_jump,
                        &mut dead_after,
                        &session,
                    ) {
                        break res;
                    }
                }

                // Live battery / thermal state: tell the Master whenever it changed.
                _ = telemetry.tick(), if report_telemetry => {
                    self.handle_session_telemetry_tick(worker_id, &session, &mut last_reported);
                }

                // Local pause / resume control transitions (`design 0113` D2/D3).
                ev = control_rx.recv() => {
                    if let Some(res) = self.handle_session_control_event(
                        worker_id,
                        ev,
                        &session,
                        &mut ctrl_state,
                    ).await {
                        break res;
                    }
                }

                _ = limit_eval_tick.tick() => {
                    if let Some(res) = self.handle_session_limit_eval_tick(
                        worker_id,
                        &session,
                        &mut ctrl_state,
                    ).await {
                        break res;
                    }
                }

                _ = self.limits_reeval_notify.notified() => {
                    if let Some(res) = self.handle_session_limits_reeval(
                        worker_id,
                        &session,
                        &mut ctrl_state,
                    ).await {
                        break res;
                    }
                }

                _ = ctrl_state.handback_notify.notified(), if ctrl_state.pending_resume_reconnect => {
                    if let Some(res) = self.handle_session_handback_notified(
                        worker_id,
                        &session,
                        &mut ctrl_state,
                    ).await {
                        break res;
                    }
                }

                _ = pause_expiry_tick.tick() => {
                    if let Some(res) = self.handle_session_pause_expiry_tick(
                        worker_id,
                        &session,
                        &mut ctrl_state,
                    ).await {
                        break res;
                    }
                }

                // Live whole-card free GPU memory polling for discrete NVIDIA cards (design 0129).
                _ = gpu_mem_tick.tick(), if self.gpu_memory_monitor.as_ref().is_some_and(|m| !m.is_disabled()) && gpu_mem_inflight.is_none() => {
                    self.poll_gpu_memory_if_idle(&mut gpu_mem_inflight).await;
                }

                res = async { gpu_mem_inflight.as_mut().expect("guarded by is_some").await }, if gpu_mem_inflight.is_some() => {
                    gpu_mem_inflight = None;
                    if let Some(done) = self.finish_gpu_memory_poll(worker_id, res, &mut close_state).await {
                        break done;
                    }
                }

                // OS pre-sleep / wake power notifications (`design 0121` D4, `PWR-3`).
                ev = crate::power::recv_power_event(power_events_rx) => {
                    if let Some(res) = self.handle_session_power_event(
                        worker_id,
                        ev,
                        &session,
                        &mut close_state,
                    ).await {
                        break res;
                    }
                }

                // External shutdown signal
                res = shutdown_rx.changed() => {
                    let shutdown_requested = *shutdown_rx.borrow();
                    if let Some(done) = self.handle_session_shutdown_signal(
                        worker_id,
                        res,
                        shutdown_requested,
                        &session,
                        &mut close_state.farewell,
                    ).await {
                        break done;
                    }
                }
            }
        };

        let shutdown_requested = *shutdown_rx.borrow();
        self.finalize_session_close(
            session,
            heartbeat_handle,
            outcome,
            shutdown_requested,
            close_state,
        )
        .await
    }

    /// Executes the cluster authentication (when a secret is configured) and the atomic
    /// registration handshake over the transport.
    ///
    /// With a secret, `client_handshake` runs first, so nothing about this worker is sent to a
    /// Master that cannot prove it holds the same secret. Without one, a Master that demands
    /// authentication answers the `Register` with a rejection that surfaces as
    /// `GridError::AuthRequired`. `AuthFailed`/`AuthRequired` are permanent for a given secret:
    /// the supervisor in [`WorkerClient::run`] backs off for at least [`super::AUTH_FAILURE_MIN_BACKOFF`].
    ///
    /// The capabilities in `Register` carry the *current* battery / thermal state, not the
    /// snapshot taken at startup.
    pub async fn perform_handshake<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        transport: &mut MessageTransport<S>,
    ) -> GridResult<Duration> {
        self.session_is_v3_member.store(false, Ordering::Release);
        let mut is_v3_member = false;
        if let Some(master_pub) = self.config.master_public_key.as_ref() {
            let node_key = self.config.node_key.as_ref().ok_or_else(|| {
                GridError::Config(
                    "master_public_key is set on WorkerConfig without node_key; pass both via WorkerConfig::with_v3_auth".into(),
                )
            })?;
            let session_key = tokio::time::timeout(
                self.config.handshake_timeout,
                v3_client_handshake(transport, node_key, master_pub, HandshakePurpose::Member),
            )
            .await
            .map_err(|_| GridError::Timeout {
                operation: "cluster_authentication".into(),
                duration_secs: self.config.handshake_timeout.as_secs(),
            })??;
            debug!(
                worker_id = %self.worker_id,
                member_id = %node_key.member_id(),
                "Master authenticated via OXS-AUTH v3 (Noise IK)"
            );
            transport.enable_encryption(&session_key, EndpointRole::Client);
            is_v3_member = true;
            self.session_is_v3_member.store(true, Ordering::Release);
        } else if let Some(secret) = self.config.cluster_secret.as_ref() {
            // Upgrade transport to AEAD record layer upon successful authentication.
            let session_key = tokio::time::timeout(
                self.config.handshake_timeout,
                client_handshake(transport, secret),
            )
            .await
            .map_err(|_| GridError::Timeout {
                operation: "cluster_authentication".into(),
                duration_secs: self.config.handshake_timeout.as_secs(),
            })??;
            debug!(worker_id = %self.worker_id, "Master proved knowledge of the cluster secret");
            transport.enable_encryption(&session_key, EndpointRole::Client);
        }

        // Whatever the previous connection's Master could do says nothing about this one.
        self.master_takes_mobile_telemetry
            .store(false, Ordering::Release);
        self.master_has_blobs.store(false, Ordering::Release);
        self.current_session_hold_secs.store(0, Ordering::Release);
        self.negotiated_features.store(0, Ordering::Release);
        self.negotiated_protocol_version.store(0, Ordering::Release);
        let advertised = self.advertised_features_for_session(is_v3_member);
        let mut capabilities = self.capabilities.clone();
        capabilities.mobile = self.mobile.snapshot();
        let register_msg = WorkerMessage::Register {
            worker_id: self.worker_id,
            capabilities,
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: advertised,
        };

        transport.send_msg(&register_msg).await.map_err(|e| {
            GridError::HandshakeFailed(format!("Failed to send Register message: {e}"))
        })?;

        debug!(worker_id = %self.worker_id, "WorkerMessage::Register dispatched; awaiting RegisterAck");

        let maybe_ack = tokio::time::timeout(
            self.config.handshake_timeout,
            transport.recv_msg::<MasterMessage>(),
        )
        .await
        .map_err(|_| GridError::Timeout {
            operation: "registration_handshake".into(),
            duration_secs: self.config.handshake_timeout.as_secs(),
        })?
        .map_err(|e| match e {
            // A Master that requires the cluster secret answers our un-authenticated Register
            // with an authentication REJECT frame; keep that actionable error intact.
            ProtocolError::InvalidFormatTag(WIRE_FORMAT_AUTH) => GridError::from(e),
            e => GridError::HandshakeFailed(format!("Transport error awaiting RegisterAck: {e}")),
        })?
        .ok_or(GridError::ConnectionClosed)?;

        match maybe_ack {
            MasterMessage::RegisterAck {
                accepted,
                worker_id: ack_wid,
                heartbeat_interval_secs,
                message,
                protocol_version,
                features,
            } => {
                if !accepted {
                    let reason =
                        message.unwrap_or_else(|| "Registration rejected by master".into());
                    warn!(worker_id = %self.worker_id, reason = %reason, "Master rejected registration");
                    return Err(GridError::RegistrationRejected(reason));
                }

                // Only an echo of the own version (design 0083 D5): the window protects a newer
                // master from older peers, never the reverse.
                if !is_master_echo_acceptable(protocol_version) {
                    return Err(GridError::HandshakeFailed(
                        format_incompatible_version_error("Master", protocol_version),
                    ));
                }

                if ack_wid != self.worker_id {
                    return Err(GridError::HandshakeFailed(format!(
                        "Worker ID mismatch in RegisterAck: expected {}, got {}",
                        self.worker_id, ack_wid
                    )));
                }

                let handover_event = self.check_and_record_register_epoch(message.as_deref())?;

                let interval = if heartbeat_interval_secs > 0 {
                    Duration::from_secs(heartbeat_interval_secs)
                } else {
                    self.config.default_heartbeat_interval
                };

                let negotiated = features & advertised;
                self.negotiated_features
                    .store(negotiated.bits(), Ordering::Release);
                self.negotiated_protocol_version
                    .store(protocol_version, Ordering::Release);

                let takes_telemetry = negotiated.contains(ProtocolCapabilities::MOBILE_TELEMETRY)
                    && master_features::announced(
                        message.as_deref(),
                        master_features::MOBILE_TELEMETRY,
                    );
                self.master_takes_mobile_telemetry
                    .store(takes_telemetry, Ordering::Release);
                let has_blobs = negotiated.contains(ProtocolCapabilities::BLOB_TRANSFER)
                    && master_features::announced(message.as_deref(), master_features::BLOBS);
                self.master_has_blobs.store(has_blobs, Ordering::Release);

                let hold_secs = if negotiated.contains(ProtocolCapabilities::SESSION_RESUME) {
                    master_features::parse_session_resume_hold_secs(message.as_deref()).unwrap_or(0)
                } else {
                    0
                };
                self.current_session_hold_secs
                    .store(hold_secs, Ordering::Release);
                self.last_negotiated_hold_secs
                    .store(hold_secs, Ordering::Release);
                self.last_heartbeat_interval_ms
                    .store(interval.as_millis() as u64, Ordering::Release);

                if !takes_telemetry && self.mobile.live_status().is_some() {
                    info!(
                        worker_id = %self.worker_id,
                        "This Master does not announce live battery/thermal reports (older build?); sending them only at registration"
                    );
                }

                if hold_secs > 0 {
                    if self.resume_window.is_expired(tokio::time::Instant::now()) {
                        self.expire_resume_window("session-resume grace window expired")
                            .await;
                    }
                    let running = self.resumable_task_ids().await;
                    let resume_msg = WorkerMessage::ResumeSession {
                        worker_id: self.worker_id,
                        running,
                    };
                    transport.send_msg(&resume_msg).await.map_err(|e| {
                        GridError::HandshakeFailed(format!(
                            "Failed to send ResumeSession message: {e}"
                        ))
                    })?;
                }

                let wake_jump = self
                    .pending_wake_jump
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(jump) = wake_jump {
                    let jump_ms = jump.as_millis().min(u64::MAX as u128).max(1) as u64;
                    self.last_reported_wake_jump_ms
                        .store(jump_ms, Ordering::Release);
                    info!(
                        worker_id = %self.worker_id,
                        heartbeat_interval_secs = interval.as_secs(),
                        wake_jump_secs = jump.as_secs_f32(),
                        "Worker successfully registered with Master after detected system wake"
                    );
                } else {
                    info!(
                        worker_id = %self.worker_id,
                        heartbeat_interval_secs = interval.as_secs(),
                        "Worker successfully registered with Master"
                    );
                }

                if let Some(ev) = handover_event {
                    self.notify_master_handover(&ev);
                }

                Ok(interval)
            }
            unexpected => Err(GridError::UnexpectedMessage {
                expected: "RegisterAck".into(),
                actual: unexpected.variant_name().into(),
            }),
        }
    }
}
