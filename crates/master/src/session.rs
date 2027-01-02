//! Unified worker session state machine shared by single-stream (TCP) and two-lane multiplexed
//! (QUIC / iroh) connections (`docs/design/0044-dead-code-and-connection-loop-unification.md`, D4).
//!
//! Both transports run the same sequence:
//! 1. [`PreAuthSession`]: cluster-secret authentication and first-frame watchdog on the primary
//!    stream, releasing `handshake_permit` immediately after authentication and draining refusal
//!    frames on multiplexed connections (`BUG-17`). A connection that authenticated as an
//!    OXS-AUTH v3 member then registers in `MemberConnections` and ends when its member is revoked
//!    (design 0051 D5).
//! 2. [`WorkerSession::register`]: `WorkerMessage::Register` validation, `ClaimMasterRole`
//!    refusal, `WorkerRegistry::register_session`, `RxClock` attachment, superseded-session
//!    failover (`BUG-18`), `P2pConnGuard` registration, and `RegisterAck` delivery.
//! 3. [`ActiveLanes`]: transport splitting and background outbound writer / router task setup
//!    (single writer for TCP; head-of-line-free control + data writers for QUIC).
//! 4. [`WorkerSession::run`]: one `tokio::select!` event loop over `lanes.recv_next()` and
//!    `shutdown_rx.changed()`, enforcing lane-specific message acceptance (`LaneKind`) and
//!    unified disconnect / evacuation cleanup.

#[cfg(feature = "p2p")]
use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{debug, info, warn};
use uuid::Uuid;

use rusty_grid_core::capabilities::MobileLiveStatus;
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::noise_auth::HandshakePurpose;
use rusty_grid_core::protocol::{
    format_incompatible_version_error, is_protocol_version_compatible, InboundMessage,
    MessageReader, MessageWriter, ProtocolCapabilities, ProtocolError, PROTOCOL_VERSION_CURRENT,
};
use rusty_grid_core::{
    GridError, GridResult, MasterMessage, MessageTransport, WireCodec, WorkerMessage,
};

use crate::action_cache::ActionCache;
use crate::blob_store::BlobStore;
use crate::liveness::{RxClock, StampedStream};
use crate::member_connections::{MemberConnectionGuard, MemberLane};
use crate::queue::{DisconnectCause, TaskQueue};
use crate::registry::{HeartbeatOutcome, WorkerRegistry};
use crate::server::members::MEMBER_NO_LONGER_ENROLLED;
#[cfg(feature = "dashboard")]
use crate::server::DashboardTx;
#[cfg(feature = "p2p")]
use crate::server::P2pConnGuard;
use crate::server::{
    apply_mobile_telemetry, authenticate_and_read_first_message, drain_refusal_stream,
    failover_superseded_session, feature_announcement, handle_client_connection,
    handle_oversized_master_message, handle_session_task_message,
    handle_worker_disconnect_with_broadcast, handle_worker_disconnect_with_cause,
    handle_worker_evacuate_with_broadcast, handle_workers_revoked_with_broadcast,
    reject_master_role_claim, resolve_terminal_waiters, send_refusal_and_drain,
    serve_worker_blob_request, AbortOnDrop, BlobService, MasterAuthContext, WaiterMap,
};

/// Which inbound lane delivered a [`WorkerMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneKind {
    /// Single-stream TCP connection (accepts all `WorkerMessage` variants).
    Unified,
    /// Multiplexed QUIC control stream (`Heartbeat`, `Disconnecting`, `MobileTelemetry`,
    /// `ClaimMasterRole`, `BlobRequest`).
    Control,
    /// Multiplexed QUIC data stream (`TaskProgress`, `TaskResult`, `Checkpoint`, `BlobRequest`).
    Data,
}

impl LaneKind {
    fn eof_reason(self) -> &'static str {
        match self {
            Self::Unified => "TCP connection EOF",
            Self::Control => "Control stream EOF",
            Self::Data => "Data stream EOF",
        }
    }

    fn error_reason(self, err: &ProtocolError) -> String {
        match self {
            Self::Unified => format!("Inbound socket error: {err}"),
            Self::Control => format!("Control stream socket error: {err}"),
            Self::Data => format!("Data stream socket error: {err}"),
        }
    }

    fn cleanup_reason(self) -> &'static str {
        match self {
            Self::Unified => "Connection terminated",
            Self::Control | Self::Data => "Multiplexed connection terminated",
        }
    }

    fn eof_disconnect_cause(self) -> DisconnectCause {
        match self {
            Self::Unified => DisconnectCause::Closed,
            Self::Control | Self::Data => DisconnectCause::Silent,
        }
    }

    fn error_disconnect_cause(self, err: &ProtocolError) -> DisconnectCause {
        if self != Self::Unified {
            return DisconnectCause::Silent;
        }
        match err {
            ProtocolError::UnexpectedEof | ProtocolError::ConnectionClosed => {
                DisconnectCause::Closed
            }
            ProtocolError::Io(io_err)
                if matches!(
                    io_err.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::UnexpectedEof
                ) =>
            {
                DisconnectCause::Closed
            }
            _ => DisconnectCause::Silent,
        }
    }
}

fn build_register_ack(
    worker_id: Uuid,
    heartbeat_interval_secs: u64,
    features: ProtocolCapabilities,
    blob_store: Option<&Arc<crate::blob_store::BlobStore>>,
    session_resume_hold_secs: u64,
    master_epoch: u64,
) -> MasterMessage {
    MasterMessage::RegisterAck {
        accepted: true,
        worker_id,
        heartbeat_interval_secs,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features,
        message: Some(feature_announcement(
            blob_store,
            session_resume_hold_secs,
            master_epoch,
        )),
    }
}

/// Capacity of the per-worker outbound `BlobReply` queue (design 0132 D1).
/// Kept separate from `outbound_tx` so queued blob chunks never stall `AssignTask`,
/// `CancelTask`, or `HeartbeatAck`.
pub(crate) const BLOB_OUTBOUND_QUEUE_CAPACITY: usize = 64;

/// Capacity of the QUIC data-lane non-blob queue behind `router_task` (`AssignTask`,
/// `AssignTaskWithCheckpoint`, `CancelTask`, design 0132 D1).
pub(crate) const TASK_DATA_OUT_CAPACITY: usize = 128;

/// Capacity of the QUIC data-lane `BlobReply` channel between `router_task` and
/// `data_writer_task`. Kept at 1 so `PendingDataBuffer` accounts accurately for queued
/// blob replies up to [`MAX_PENDING_DATA_BYTES`] while keeping one chunk pre-staged.
pub(crate) const BLOB_DATA_OUT_CAPACITY: usize = 1;

/// Maximum number of outbound `BlobReply` messages buffered in `router_task` once
/// `blob_data_tx` is full (`BUG-19`, design 0132 D1).
pub(crate) const MAX_PENDING_DATA_MESSAGES: usize = 256;

/// Maximum estimated bytes of outbound `BlobReply` messages buffered in `router_task` once
/// `blob_data_tx` is full (`BUG-19`, design 0132 D1, 64 MiB).
pub(crate) const MAX_PENDING_DATA_BYTES: usize = 64 * 1024 * 1024;

/// Fixed byte estimate for non-`BlobReply` data-lane messages (`AssignTask`,
/// `AssignTaskWithCheckpoint`, `CancelTask`) in `pending_data`.
pub(crate) const ESTIMATED_DATA_MESSAGE_BYTES: usize = 1024;

/// Maximum time a single outbound frame write on the multiplexed QUIC data lane may block before
/// the master ends the worker session (`BUG-19`).
pub(crate) const DATA_LANE_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// Estimates the memory footprint of a data-lane [`MasterMessage`] buffered in `pending_data`.
/// `BlobReply` frames are sized by their payload length; task control frames use
/// [`ESTIMATED_DATA_MESSAGE_BYTES`].
pub(crate) fn estimate_data_message_bytes(msg: &MasterMessage) -> usize {
    match msg {
        MasterMessage::BlobReply { reply, .. } => match reply {
            rusty_grid_core::blob_transfer::BlobReply::Chunk { data, .. } => data.len(),
            rusty_grid_core::blob_transfer::BlobReply::Missing { ids } => {
                ids.len() * std::mem::size_of::<rusty_grid_core::blob::BlobId>()
            }
            rusty_grid_core::blob_transfer::BlobReply::Failed { message } => message.len(),
            rusty_grid_core::blob_transfer::BlobReply::Written { .. }
            | rusty_grid_core::blob_transfer::BlobReply::NotFound { .. } => {
                ESTIMATED_DATA_MESSAGE_BYTES
            }
        },
        _ => ESTIMATED_DATA_MESSAGE_BYTES,
    }
}

/// Live and high-water-mark counters for a multiplexed session's `pending_data` buffer in
/// `router_task`.
#[derive(Debug, Default)]
pub(crate) struct RouterBacklogStats {
    pending_messages: AtomicUsize,
    pending_bytes: AtomicUsize,
    max_pending_messages: AtomicUsize,
    max_pending_bytes: AtomicUsize,
}

impl RouterBacklogStats {
    fn record(&self, messages: usize, bytes: usize) {
        self.pending_messages.store(messages, Ordering::Relaxed);
        self.pending_bytes.store(bytes, Ordering::Relaxed);
        self.max_pending_messages
            .fetch_max(messages, Ordering::Relaxed);
        self.max_pending_bytes.fetch_max(bytes, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn pending_messages(&self) -> usize {
        self.pending_messages.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn pending_bytes(&self) -> usize {
        self.pending_bytes.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn max_pending_messages(&self) -> usize {
        self.max_pending_messages.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn max_pending_bytes(&self) -> usize {
        self.max_pending_bytes.load(Ordering::Relaxed)
    }
}

/// Bounded FIFO buffer for `BlobReply` messages overflowed from `blob_data_tx` inside
/// `router_task` (design 0132 D1: holds blob replies only; non-blob data frames use `task_data_tx`).
struct PendingDataBuffer {
    queue: VecDeque<(MasterMessage, usize)>,
    bytes: usize,
    stats: Arc<RouterBacklogStats>,
}

impl PendingDataBuffer {
    fn new(stats: Arc<RouterBacklogStats>) -> Self {
        Self {
            queue: VecDeque::new(),
            bytes: 0,
            stats,
        }
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn is_at_cap(&self) -> bool {
        self.queue.len() >= MAX_PENDING_DATA_MESSAGES || self.bytes >= MAX_PENDING_DATA_BYTES
    }

    fn fits(&self, msg_bytes: usize) -> bool {
        self.queue.len() < MAX_PENDING_DATA_MESSAGES
            && (self.queue.is_empty()
                || self.bytes.saturating_add(msg_bytes) <= MAX_PENDING_DATA_BYTES)
    }

    fn push_back(&mut self, msg: MasterMessage, msg_bytes: usize) {
        self.queue.push_back((msg, msg_bytes));
        self.bytes = self.bytes.saturating_add(msg_bytes);
        self.stats.record(self.queue.len(), self.bytes);
    }

    fn pop_front(&mut self) -> Option<MasterMessage> {
        let (msg, msg_bytes) = self.queue.pop_front()?;
        self.bytes = self.bytes.saturating_sub(msg_bytes);
        self.stats.record(self.queue.len(), self.bytes);
        Some(msg)
    }
}

/// Shared context needed by outbound writer tasks when a frame exceeds `MAX_FRAME_SIZE`.
struct OutboundErrorContext {
    registry: WorkerRegistry,
    queue: TaskQueue,
    scheduler_notify: Arc<tokio::sync::Notify>,
    waiters: WaiterMap,
    worker_id: Uuid,
    session_id: u64,
    blob_store: Option<Arc<BlobStore>>,
    #[cfg(feature = "dashboard")]
    broadcast_tx: Option<DashboardTx>,
}

fn try_take_shutdown(
    shutdown_flush_rx: &mut Option<oneshot::Receiver<MasterMessage>>,
) -> Option<MasterMessage> {
    let rx = shutdown_flush_rx.as_mut()?;
    match rx.try_recv() {
        Ok(msg) => {
            *shutdown_flush_rx = None;
            Some(msg)
        }
        Err(oneshot::error::TryRecvError::Empty) => None,
        Err(oneshot::error::TryRecvError::Closed) => {
            *shutdown_flush_rx = None;
            None
        }
    }
}

/// Single-stream (TCP) outbound writer task (design 0132 D1).
///
/// Serves `shutdown_flush_rx` first, then all non-`BlobReply` messages on `outbound_rx` in strict
/// FIFO order, and only writes `BlobReply` frames (`deferred_blobs` / `blob_outbound_rx`) when no
/// non-blob message is waiting. Any `BlobReply` injected onto `outbound_rx` is also demoted into
/// `deferred_blobs` (up to [`MAX_PENDING_DATA_MESSAGES`]) so non-blob frames behind it still go
/// first.
async fn single_writer_loop<C: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut writer: MessageWriter<WriteHalf<StampedStream<C>>>,
    mut ctrl_outbound_rx: mpsc::Receiver<MasterMessage>,
    mut outbound_rx: mpsc::Receiver<MasterMessage>,
    mut blob_outbound_rx: mpsc::Receiver<MasterMessage>,
    mut shutdown_flush_rx: Option<oneshot::Receiver<MasterMessage>>,
    err_ctx: OutboundErrorContext,
) {
    let mut deferred_blobs: VecDeque<MasterMessage> = VecDeque::new();
    let mut ctrl_closed = false;
    let mut blob_closed = false;

    loop {
        if let Some(msg) = try_take_shutdown(&mut shutdown_flush_rx) {
            let _ = writer.send_msg(&msg).await;
            break;
        }

        // 0. Drain any urgent control-lane message ahead of both tasks and blobs.
        let mut next_msg: Option<MasterMessage> = None;
        if !ctrl_closed {
            match ctrl_outbound_rx.try_recv() {
                Ok(msg) => next_msg = Some(msg),
                Err(mpsc::error::TryRecvError::Empty) => {}
                Err(mpsc::error::TryRecvError::Disconnected) => ctrl_closed = true,
            }
        }

        // 1. Drain any ready non-blob message from `outbound_rx` ahead of all queued blobs.
        while next_msg.is_none() {
            match outbound_rx.try_recv() {
                Ok(msg @ MasterMessage::BlobReply { .. })
                    if deferred_blobs.len() < MAX_PENDING_DATA_MESSAGES =>
                {
                    deferred_blobs.push_back(msg);
                }
                Ok(msg) => {
                    next_msg = Some(msg);
                    break;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return,
            }
        }

        // 2. If no non-blob message is ready, take the next queued `BlobReply`.
        if next_msg.is_none() {
            if let Some(blob) = deferred_blobs.pop_front() {
                next_msg = Some(blob);
            } else if !blob_closed {
                match blob_outbound_rx.try_recv() {
                    Ok(blob) => next_msg = Some(blob),
                    Err(mpsc::error::TryRecvError::Empty) => {}
                    Err(mpsc::error::TryRecvError::Disconnected) => blob_closed = true,
                }
            }
        }

        // 3. All queues empty: await the next event with strict priority order.
        let msg = match next_msg {
            Some(msg) => msg,
            None => {
                tokio::select! {
                    biased;
                    res = async {
                        match shutdown_flush_rx.as_mut() {
                            Some(rx) => rx.await.ok(),
                            None => std::future::pending().await,
                        }
                    } => {
                        shutdown_flush_rx = None;
                        if let Some(msg) = res {
                            let _ = writer.send_msg(&msg).await;
                            break;
                        }
                        continue;
                    }
                    maybe_ctrl = ctrl_outbound_rx.recv(), if !ctrl_closed => {
                        match maybe_ctrl {
                            Some(msg) => msg,
                            None => {
                                ctrl_closed = true;
                                continue;
                            }
                        }
                    }
                    maybe_msg = outbound_rx.recv() => {
                        let Some(msg) = maybe_msg else {
                            break;
                        };
                        if matches!(msg, MasterMessage::BlobReply { .. })
                            && deferred_blobs.len() < MAX_PENDING_DATA_MESSAGES
                        {
                            deferred_blobs.push_back(msg);
                            continue;
                        }
                        msg
                    }
                    maybe_blob = blob_outbound_rx.recv(), if !blob_closed => {
                        match maybe_blob {
                            Some(blob) => blob,
                            None => {
                                blob_closed = true;
                                continue;
                            }
                        }
                    }
                }
            }
        };

        match writer.send_msg(&msg).await {
            Ok(()) => {}
            Err(ProtocolError::FrameTooLarge { size, max }) => {
                handle_oversized_master_message(
                    msg,
                    size,
                    max,
                    &err_ctx.registry,
                    &err_ctx.queue,
                    &err_ctx.scheduler_notify,
                    &err_ctx.waiters,
                    err_ctx.worker_id,
                    err_ctx.session_id,
                    err_ctx.blob_store.as_ref(),
                    #[cfg(feature = "dashboard")]
                    err_ctx.broadcast_tx.as_ref(),
                )
                .await;
            }
            Err(e) => {
                debug!(error = %e, "Outbound message write failed; terminating writer task");
                break;
            }
        }
    }
}

fn enqueue_blob_reply(
    msg: MasterMessage,
    blob_data_tx: &mpsc::Sender<MasterMessage>,
    pending_blobs: &mut PendingDataBuffer,
    staged: &mut Option<(MasterMessage, usize)>,
) -> bool {
    if pending_blobs.is_empty() && staged.is_none() {
        match blob_data_tx.try_send(msg) {
            Ok(()) => return true,
            Err(mpsc::error::TrySendError::Full(blob_msg)) => {
                let bytes = estimate_data_message_bytes(&blob_msg);
                pending_blobs.push_back(blob_msg, bytes);
                return true;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    let bytes = estimate_data_message_bytes(&msg);
    if staged.is_none() && pending_blobs.fits(bytes) {
        pending_blobs.push_back(msg, bytes);
    } else {
        debug_assert!(staged.is_none());
        *staged = Some((msg, bytes));
    }
    true
}

fn promote_staged_blob(
    pending_blobs: &mut PendingDataBuffer,
    staged: &mut Option<(MasterMessage, usize)>,
) {
    if let Some((_, bytes)) = staged.as_ref() {
        if pending_blobs.fits(*bytes) {
            if let Some((msg, bytes)) = staged.take() {
                pending_blobs.push_back(msg, bytes);
            }
        }
    }
}

/// Multiplexed (QUIC) outbound router task (design 0132 D1).
///
/// Splits non-blob data frames (`AssignTask`, `AssignTaskWithCheckpoint`, `CancelTask`) onto
/// `task_data_tx` and `BlobReply` frames onto `blob_data_tx` (overflowing only `BlobReply` into
/// `PendingDataBuffer`). Control messages still route to `ctrl_out_tx`.
async fn multiplexed_router_loop(
    mut outbound_rx: mpsc::Receiver<MasterMessage>,
    mut blob_outbound_rx: mpsc::Receiver<MasterMessage>,
    ctrl_out_tx: mpsc::Sender<MasterMessage>,
    task_data_tx: mpsc::Sender<MasterMessage>,
    blob_data_tx: mpsc::Sender<MasterMessage>,
    router_backlog_stats: Arc<RouterBacklogStats>,
) {
    let mut pending_blobs = PendingDataBuffer::new(router_backlog_stats);
    let mut staged_task: Option<MasterMessage> = None;
    let mut staged_outbound_blob: Option<(MasterMessage, usize)> = None;
    let mut staged_blob: Option<(MasterMessage, usize)> = None;
    let mut outbound_closed = false;
    let mut blob_closed = false;

    loop {
        if outbound_closed && staged_task.is_none() && pending_blobs.is_empty() {
            break;
        }

        tokio::select! {
            biased;
            permit = task_data_tx.reserve(), if staged_task.is_some() => {
                match permit {
                    Ok(permit) => {
                        if let Some(msg) = staged_task.take() {
                            permit.send(msg);
                        }
                    }
                    Err(_) => break,
                }
            }
            msg_opt = outbound_rx.recv(),
                if !outbound_closed && staged_task.is_none() && staged_outbound_blob.is_none() =>
            {
                match msg_opt {
                    Some(msg @ MasterMessage::BlobReply { .. }) => {
                        if !enqueue_blob_reply(
                            msg,
                            &blob_data_tx,
                            &mut pending_blobs,
                            &mut staged_outbound_blob,
                        ) {
                            break;
                        }
                    }
                    Some(
                        msg @ (MasterMessage::AssignTask { .. }
                        | MasterMessage::AssignTaskWithCheckpoint { .. }
                        | MasterMessage::CancelTask { .. }),
                    ) => match task_data_tx.try_send(msg) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(task_msg)) => {
                            staged_task = Some(task_msg);
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => break,
                    },
                    Some(ctrl_msg) => {
                        if ctrl_out_tx.send(ctrl_msg).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        outbound_closed = true;
                    }
                }
            }
            permit = blob_data_tx.reserve(), if !pending_blobs.is_empty() => {
                match permit {
                    Ok(permit) => {
                        if let Some(msg) = pending_blobs.pop_front() {
                            permit.send(msg);
                        }
                        promote_staged_blob(&mut pending_blobs, &mut staged_outbound_blob);
                        promote_staged_blob(&mut pending_blobs, &mut staged_blob);
                    }
                    Err(_) => break,
                }
            }
            msg_opt = blob_outbound_rx.recv(),
                if !outbound_closed
                    && !blob_closed
                    && staged_blob.is_none()
                    && !pending_blobs.is_at_cap() =>
            {
                match msg_opt {
                    Some(msg) => {
                        if !enqueue_blob_reply(
                            msg,
                            &blob_data_tx,
                            &mut pending_blobs,
                            &mut staged_blob,
                        ) {
                            break;
                        }
                    }
                    None => {
                        blob_closed = true;
                    }
                }
            }
            else => break,
        }
    }
}

/// Multiplexed (QUIC) data-lane writer task (design 0132 D1).
///
/// Always drains non-blob task frames from `task_data_rx` before pulling a `BlobReply` from
/// `blob_data_rx`, keeping strict FIFO order among non-blob frames.
async fn multiplexed_data_writer_loop<D: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut data_writer: MessageWriter<WriteHalf<StampedStream<D>>>,
    mut task_data_rx: mpsc::Receiver<MasterMessage>,
    mut blob_data_rx: mpsc::Receiver<MasterMessage>,
    data_write_timeout: Duration,
    data_writer_err_tx: mpsc::Sender<ProtocolError>,
    err_ctx: OutboundErrorContext,
) {
    loop {
        let msg = match task_data_rx.try_recv() {
            Ok(msg) => msg,
            Err(_) => {
                tokio::select! {
                    biased;
                    Some(msg) = task_data_rx.recv() => msg,
                    Some(msg) = blob_data_rx.recv() => msg,
                    else => break,
                }
            }
        };

        let send_res =
            match tokio::time::timeout(data_write_timeout, data_writer.send_msg(&msg)).await {
                Ok(res) => res,
                Err(_) => {
                    let timeout_secs = data_write_timeout.as_secs();
                    warn!(
                        worker_id = %err_ctx.worker_id,
                        session_id = err_ctx.session_id,
                        variant = %msg.variant_name(),
                        timeout_secs = timeout_secs,
                        "Data lane write timed out; terminating worker session"
                    );
                    Err(ProtocolError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("data lane write timed out after {timeout_secs}s"),
                    )))
                }
            };
        match send_res {
            Ok(()) => {}
            Err(ProtocolError::FrameTooLarge { size, max }) => {
                handle_oversized_master_message(
                    msg,
                    size,
                    max,
                    &err_ctx.registry,
                    &err_ctx.queue,
                    &err_ctx.scheduler_notify,
                    &err_ctx.waiters,
                    err_ctx.worker_id,
                    err_ctx.session_id,
                    err_ctx.blob_store.as_ref(),
                    #[cfg(feature = "dashboard")]
                    err_ctx.broadcast_tx.as_ref(),
                )
                .await;
            }
            Err(e) => {
                debug!(error = %e, "Data writer send error; terminating");
                let _ = data_writer_err_tx.try_send(e);
                break;
            }
        }
    }
}

/// Pre-registration transport state before authentication and `Register` completion.
#[allow(clippy::large_enum_variant)]
pub(crate) enum PreAuthSession<
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    D: AsyncRead + AsyncWrite + Unpin + Send + 'static = tokio::io::Empty,
> {
    Single {
        transport: MessageTransport<StampedStream<C>>,
        remote_addr: SocketAddr,
        rx_clock: Arc<RxClock>,
        mapreduce_parallelism: usize,
        #[cfg(feature = "p2p")]
        p2p_conn: Option<iroh::endpoint::Connection>,
        #[cfg(feature = "p2p")]
        p2p_conns: Option<Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>>,
    },
    Multiplexed {
        ctrl_transport: MessageTransport<StampedStream<C>>,
        data_transport: MessageTransport<StampedStream<D>>,
        remote_addr: SocketAddr,
        rx_clock: Arc<RxClock>,
        data_write_timeout: Duration,
        router_backlog_stats: Arc<RouterBacklogStats>,
        #[cfg(feature = "p2p")]
        p2p_conn: Option<iroh::endpoint::Connection>,
        #[cfg(feature = "p2p")]
        p2p_conns: Option<Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>>,
    },
}

impl<C: AsyncRead + AsyncWrite + Unpin + Send + 'static> PreAuthSession<C, tokio::io::Empty> {
    pub(crate) fn new_single(
        stream: C,
        remote_addr: SocketAddr,
        wire_codec: WireCodec,
        mapreduce_parallelism: usize,
        #[cfg(feature = "p2p")] p2p_conn: Option<iroh::endpoint::Connection>,
        #[cfg(feature = "p2p")] p2p_conns: Option<
            Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>,
        >,
    ) -> Self {
        let rx_clock = RxClock::new();
        let transport =
            MessageTransport::with_codec(StampedStream::new(stream, rx_clock.clone()), wire_codec);
        Self::Single {
            transport,
            remote_addr,
            rx_clock,
            mapreduce_parallelism,
            #[cfg(feature = "p2p")]
            p2p_conn,
            #[cfg(feature = "p2p")]
            p2p_conns,
        }
    }
}

impl<
        C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        D: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    > PreAuthSession<C, D>
{
    pub(crate) fn new_multiplexed(
        ctrl_stream: C,
        data_stream: D,
        remote_addr: SocketAddr,
        wire_codec: WireCodec,
        #[cfg(feature = "p2p")] p2p_conn: Option<iroh::endpoint::Connection>,
        #[cfg(feature = "p2p")] p2p_conns: Option<
            Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>,
        >,
    ) -> Self {
        let rx_clock = RxClock::new();
        let ctrl_transport = MessageTransport::with_codec(
            StampedStream::new(ctrl_stream, rx_clock.clone()),
            wire_codec,
        );
        let data_transport = MessageTransport::with_codec(
            StampedStream::new(data_stream, rx_clock.clone()),
            wire_codec,
        );
        Self::Multiplexed {
            ctrl_transport,
            data_transport,
            remote_addr,
            rx_clock,
            data_write_timeout: DATA_LANE_WRITE_TIMEOUT,
            router_backlog_stats: Arc::new(RouterBacklogStats::default()),
            #[cfg(feature = "p2p")]
            p2p_conn,
            #[cfg(feature = "p2p")]
            p2p_conns,
        }
    }

    #[cfg(test)]
    pub(crate) fn router_backlog_stats(&self) -> Option<Arc<RouterBacklogStats>> {
        match self {
            Self::Single { .. } => None,
            Self::Multiplexed {
                router_backlog_stats,
                ..
            } => Some(Arc::clone(router_backlog_stats)),
        }
    }

    fn remote_addr(&self) -> SocketAddr {
        match self {
            Self::Single { remote_addr, .. } | Self::Multiplexed { remote_addr, .. } => {
                *remote_addr
            }
        }
    }

    fn rx_clock(&self) -> &Arc<RxClock> {
        match self {
            Self::Single { rx_clock, .. } | Self::Multiplexed { rx_clock, .. } => rx_clock,
        }
    }

    fn is_multiplexed(&self) -> bool {
        matches!(self, Self::Multiplexed { .. })
    }

    fn is_p2p(&self) -> bool {
        #[cfg(feature = "p2p")]
        {
            self.is_multiplexed() || self.p2p_conn().is_some()
        }
        #[cfg(not(feature = "p2p"))]
        {
            self.is_multiplexed()
        }
    }

    fn is_encrypted(&self) -> bool {
        match self {
            Self::Single { transport, .. } => transport.is_encrypted(),
            Self::Multiplexed { ctrl_transport, .. } => ctrl_transport.is_encrypted(),
        }
    }

    #[cfg(feature = "p2p")]
    fn p2p_conn(&self) -> Option<&iroh::endpoint::Connection> {
        match self {
            Self::Single { p2p_conn, .. } | Self::Multiplexed { p2p_conn, .. } => p2p_conn.as_ref(),
        }
    }

    #[cfg(feature = "p2p")]
    fn p2p_conns(
        &self,
    ) -> Option<&Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>> {
        match self {
            Self::Single { p2p_conns, .. } | Self::Multiplexed { p2p_conns, .. } => {
                p2p_conns.as_ref()
            }
        }
    }

    async fn send_handshake_refusal(&mut self, msg: &MasterMessage) {
        match self {
            Self::Single { transport, .. } => {
                let _ = transport.send_msg(msg).await;
            }
            Self::Multiplexed {
                ctrl_transport,
                #[cfg(feature = "p2p")]
                p2p_conn,
                ..
            } => {
                send_refusal_and_drain(
                    ctrl_transport,
                    msg,
                    #[cfg(feature = "p2p")]
                    p2p_conn.as_ref(),
                )
                .await;
            }
        }
    }

    /// Encodes everything this session sends from now on for a peer speaking `version`, on every
    /// lane (design 0083 D2: both QUIC lanes and the single TCP stream use the same value).
    fn set_peer_version(&mut self, version: u32) {
        match self {
            Self::Single { transport, .. } => transport.set_peer_version(version),
            Self::Multiplexed {
                ctrl_transport,
                data_transport,
                ..
            } => {
                ctrl_transport.set_peer_version(version);
                data_transport.set_peer_version(version);
            }
        }
    }

    async fn send_register_ack(&mut self, ack: &MasterMessage) -> Result<(), ProtocolError> {
        match self {
            Self::Single { transport, .. } => transport.send_msg(ack).await,
            Self::Multiplexed { ctrl_transport, .. } => ctrl_transport.send_msg(ack).await,
        }
    }
}

/// Active inbound readers and background outbound writers for a registered worker session.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ActiveLanes<
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    D: AsyncRead + AsyncWrite + Unpin + Send + 'static,
> {
    Single {
        reader: MessageReader<ReadHalf<StampedStream<C>>>,
        ctrl_reply_tx: mpsc::Sender<MasterMessage>,
        shutdown_flush_tx: Option<oneshot::Sender<MasterMessage>>,
        ctrl_writer_join: Option<JoinHandle<()>>,
        _writer_guard: AbortOnDrop,
    },
    Multiplexed {
        ctrl_reader: MessageReader<ReadHalf<StampedStream<C>>>,
        data_reader: MessageReader<ReadHalf<StampedStream<D>>>,
        data_writer_err_rx: mpsc::Receiver<ProtocolError>,
        ctrl_reply_tx: mpsc::Sender<MasterMessage>,
        shutdown_flush_tx: Option<oneshot::Sender<MasterMessage>>,
        ctrl_writer_join: Option<JoinHandle<()>>,
        _router_guard: AbortOnDrop,
        _ctrl_writer_guard: AbortOnDrop,
        _data_writer_guard: AbortOnDrop,
    },
}

impl<
        C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        D: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    > ActiveLanes<C, D>
{
    fn default_lane_kind(&self) -> LaneKind {
        match self {
            Self::Single { .. } => LaneKind::Unified,
            Self::Multiplexed { .. } => LaneKind::Control,
        }
    }

    fn ctrl_reply_tx(&self) -> &mpsc::Sender<MasterMessage> {
        match self {
            Self::Single { ctrl_reply_tx, .. } | Self::Multiplexed { ctrl_reply_tx, .. } => {
                ctrl_reply_tx
            }
        }
    }

    async fn send_shutdown_and_flush(&mut self, msg: MasterMessage) {
        let (tx, join) = match self {
            Self::Single {
                shutdown_flush_tx,
                ctrl_writer_join,
                ..
            }
            | Self::Multiplexed {
                shutdown_flush_tx,
                ctrl_writer_join,
                ..
            } => (shutdown_flush_tx.take(), ctrl_writer_join.take()),
        };
        if let (Some(tx), Some(join)) = (tx, join) {
            if tx.send(msg).is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(1), join).await;
            }
        }
    }

    async fn recv_next(
        &mut self,
    ) -> Result<(LaneKind, Option<WorkerMessage>), (LaneKind, ProtocolError)> {
        match self {
            Self::Single { reader, .. } => reader
                .recv_msg::<WorkerMessage>()
                .await
                .map(|msg| (LaneKind::Unified, msg))
                .map_err(|e| (LaneKind::Unified, e)),
            Self::Multiplexed {
                ctrl_reader,
                data_reader,
                data_writer_err_rx,
                ..
            } => {
                tokio::select! {
                    ctrl_res = ctrl_reader.recv_msg::<WorkerMessage>() => {
                        ctrl_res
                            .map(|msg| (LaneKind::Control, msg))
                            .map_err(|e| (LaneKind::Control, e))
                    }
                    data_res = data_reader.recv_msg::<WorkerMessage>() => {
                        data_res
                            .map(|msg| (LaneKind::Data, msg))
                            .map_err(|e| (LaneKind::Data, e))
                    }
                    Some(err) = data_writer_err_rx.recv() => {
                        Err((LaneKind::Data, err))
                    }
                }
            }
        }
    }
}

/// Active state machine for a registered worker connection.
pub(crate) struct WorkerSession<
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    D: AsyncRead + AsyncWrite + Unpin + Send + 'static = tokio::io::Empty,
> {
    worker_id: Uuid,
    session_id: u64,
    negotiated_features: ProtocolCapabilities,
    lanes: ActiveLanes<C, D>,
    outbound_tx: mpsc::Sender<MasterMessage>,
    blob_outbound_tx: mpsc::Sender<MasterMessage>,
    blob_service: Option<BlobService>,
    registry: WorkerRegistry,
    queue: TaskQueue,
    scheduler_notify: Arc<tokio::sync::Notify>,
    waiters: WaiterMap,
    blob_store: Option<Arc<BlobStore>>,
    action_cache: Option<Arc<ActionCache>>,
    shutdown_rx: watch::Receiver<bool>,
    #[cfg(feature = "dashboard")]
    broadcast_tx: Option<DashboardTx>,
    #[cfg(feature = "p2p")]
    p2p_guard: Option<P2pConnGuard>,
}

impl<
        C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        D: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    > WorkerSession<C, D>
{
    /// Authenticates `pre_auth`, dispatches client connections on single-stream transports, or
    /// registers the worker and drives its session loop until disconnect or shutdown.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_connection(
        mut pre_auth: PreAuthSession<C, D>,
        registry: WorkerRegistry,
        queue: TaskQueue,
        scheduler_notify: Arc<tokio::sync::Notify>,
        waiters: WaiterMap,
        heartbeat_interval_secs: u64,
        handshake_timeout: Duration,
        shutdown_rx: watch::Receiver<bool>,
        abort_handle: Option<AbortHandle>,
        wire_codec: WireCodec,
        cluster_secret: Option<ClusterSecret>,
        auth_ctx: MasterAuthContext,
        handshake_permit: Option<OwnedSemaphorePermit>,
        blob_store: Option<Arc<BlobStore>>,
        action_cache: Option<Arc<ActionCache>>,
        #[cfg(feature = "dashboard")] broadcast_tx: Option<DashboardTx>,
    ) -> GridResult<()> {
        // 1. Cluster authentication + handshake watchdog (Slowloris defense)
        let first_res = match &mut pre_auth {
            PreAuthSession::Single {
                transport,
                remote_addr,
                #[cfg(feature = "p2p")]
                p2p_conn,
                ..
            } => {
                #[cfg(feature = "p2p")]
                let peer_label = match p2p_conn {
                    Some(ref conn) => format!("{remote_addr} (iroh node {})", conn.remote_id()),
                    None => remote_addr.to_string(),
                };
                #[cfg(not(feature = "p2p"))]
                let peer_label = remote_addr.to_string();
                authenticate_and_read_first_message(
                    transport,
                    &peer_label,
                    cluster_secret.as_ref(),
                    &auth_ctx,
                    handshake_timeout,
                    "connection",
                )
                .await
            }
            PreAuthSession::Multiplexed {
                ctrl_transport,
                remote_addr,
                #[cfg(feature = "p2p")]
                p2p_conn,
                ..
            } => {
                #[cfg(feature = "p2p")]
                let peer_label = match p2p_conn {
                    Some(ref conn) => format!("{remote_addr} (iroh node {})", conn.remote_id()),
                    None => remote_addr.to_string(),
                };
                #[cfg(not(feature = "p2p"))]
                let peer_label = remote_addr.to_string();
                authenticate_and_read_first_message(
                    ctrl_transport,
                    &peer_label,
                    cluster_secret.as_ref(),
                    &auth_ctx,
                    handshake_timeout,
                    "control stream",
                )
                .await
            }
        };
        // Authenticated (or rejected): release the pre-auth handshake slot immediately.
        drop(handshake_permit);

        let (first_msg, detected_codec, v3_peer) = match first_res {
            Ok(triple) => triple,
            Err(e) => {
                if matches!(e, GridError::AuthFailed(_) | GridError::AuthRequired(_)) {
                    match pre_auth {
                        PreAuthSession::Single {
                            ref mut transport,
                            #[cfg(feature = "p2p")]
                            ref p2p_conn,
                            ..
                        } if {
                            #[cfg(feature = "p2p")]
                            {
                                p2p_conn.is_some()
                            }
                            #[cfg(not(feature = "p2p"))]
                            {
                                false
                            }
                        } =>
                        {
                            drain_refusal_stream(
                                transport,
                                #[cfg(feature = "p2p")]
                                p2p_conn.as_ref(),
                            )
                            .await;
                        }
                        PreAuthSession::Multiplexed {
                            ref mut ctrl_transport,
                            #[cfg(feature = "p2p")]
                            ref p2p_conn,
                            ..
                        } => {
                            drain_refusal_stream(
                                ctrl_transport,
                                #[cfg(feature = "p2p")]
                                p2p_conn.as_ref(),
                            )
                            .await;
                        }
                        _ => {}
                    }
                }
                return Err(e);
            }
        };

        if wire_codec == WireCodec::Bincode {
            match &mut pre_auth {
                PreAuthSession::Single { transport, .. } => {
                    transport.set_outbound_codec(detected_codec);
                }
                PreAuthSession::Multiplexed {
                    ctrl_transport,
                    data_transport,
                    ..
                } => {
                    ctrl_transport.set_outbound_codec(detected_codec);
                    data_transport.set_outbound_codec(detected_codec);
                }
            }
        }

        // Design 0051 D5, revocation step 1: a member connection registers itself, on whatever
        // lane, before it serves anything, and only then re-checks that its key is still a member.
        // `RevokeMember` removes the member first and closes the registry second, so a connection
        // is either cancelled by the revocation or refused here. A cancelled handler stops at its
        // next await, not at once; the worker-id claim in `register` therefore refuses a
        // non-member by itself.
        let member_conn = match v3_peer.as_ref() {
            Some(peer) if peer.purpose == HandshakePurpose::Member => {
                let over_quic = pre_auth.is_p2p();
                let lane =
                    MemberLane::classify(matches!(first_msg, InboundMessage::Worker(_)), over_quic);
                let guard = auth_ctx.member_connections.register(&peer.member_id, lane);
                if !auth_ctx.members.contains(&peer.public_key) {
                    warn!(
                        member_id = %peer.member_id,
                        lane = lane.as_str(),
                        "Closing the connection of a member revoked while it authenticated"
                    );
                    return Err(GridError::AuthFailed(MEMBER_NO_LONGER_ENROLLED.into()));
                }
                Some(guard)
            }
            _ => None,
        };
        #[cfg(feature = "p2p")]
        let member_quic_conn = member_conn
            .as_ref()
            .and_then(|_| pre_auth.p2p_conn().cloned());
        let member_conn_id = member_conn.as_ref().map(MemberConnectionGuard::id);

        let serve = async move {
            let worker_msg = match first_msg {
                InboundMessage::Client(client_msg) => match pre_auth {
                    PreAuthSession::Single {
                        transport,
                        mapreduce_parallelism,
                        #[cfg(feature = "p2p")]
                            p2p_conn: _p2p_conn,
                        #[cfg(feature = "p2p")]
                        p2p_conns,
                        ..
                    } => {
                        return handle_client_connection(
                            client_msg,
                            transport,
                            registry,
                            queue,
                            scheduler_notify,
                            waiters,
                            mapreduce_parallelism,
                            blob_store,
                            action_cache,
                            auth_ctx,
                            v3_peer,
                            member_conn_id,
                            shutdown_rx,
                            #[cfg(feature = "dashboard")]
                            broadcast_tx,
                            #[cfg(feature = "p2p")]
                            p2p_conns,
                        )
                        .await;
                    }
                    PreAuthSession::Multiplexed { .. } => {
                        return Err(GridError::HandshakeFailed(
                            "Client connection not supported over multiplexed P2P worker transport"
                                .into(),
                        ));
                    }
                },
                InboundMessage::Worker(wm) => wm,
            };

            let Some(mut session) = Self::register(
                pre_auth,
                worker_msg,
                registry,
                queue,
                scheduler_notify,
                waiters,
                heartbeat_interval_secs,
                shutdown_rx,
                abort_handle,
                blob_store,
                action_cache,
                &auth_ctx,
                v3_peer.as_ref(),
                #[cfg(feature = "dashboard")]
                broadcast_tx,
            )
            .await?
            else {
                return Ok(());
            };

            session.run().await
        };

        let Some(member_conn) = member_conn else {
            return serve.await;
        };
        // Dropping `serve` ends the connection on every lane it has: the TCP stream, or both QUIC
        // streams and the QUIC connection itself, closed explicitly so the peer learns at once. A
        // worker session's registry entry and tasks are handled by `RevokeMember` itself
        // (revocation step 3).
        tokio::select! {
            biased;
            () = member_conn.closed() => {
                info!(
                    member_id = %member_conn.member_id(),
                    lane = member_conn.lane().as_str(),
                    "Closed the connection of a revoked member"
                );
                #[cfg(feature = "p2p")]
                if let Some(conn) = member_quic_conn {
                    conn.close(0u32.into(), b"member revoked");
                }
                Err(GridError::AuthFailed("member revoked".into()))
            }
            res = serve => res,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn register(
        mut pre_auth: PreAuthSession<C, D>,
        worker_msg: WorkerMessage,
        registry: WorkerRegistry,
        queue: TaskQueue,
        scheduler_notify: Arc<tokio::sync::Notify>,
        waiters: WaiterMap,
        heartbeat_interval_secs: u64,
        shutdown_rx: watch::Receiver<bool>,
        abort_handle: Option<AbortHandle>,
        blob_store: Option<Arc<BlobStore>>,
        action_cache: Option<Arc<ActionCache>>,
        auth_ctx: &MasterAuthContext,
        v3_peer: Option<&rusty_grid_core::noise_auth::AuthenticatedV3Peer>,
        #[cfg(feature = "dashboard")] broadcast_tx: Option<DashboardTx>,
    ) -> GridResult<Option<Self>> {
        // 2. Validate Register message
        let (worker_id, capabilities, worker_features, peer_version) = match worker_msg {
            WorkerMessage::Register {
                worker_id,
                capabilities,
                protocol_version,
                features,
            } => {
                if !is_protocol_version_compatible(protocol_version) {
                    let reason = format_incompatible_version_error("worker", protocol_version);
                    let reject_ack = MasterMessage::RegisterAck {
                        accepted: false,
                        worker_id,
                        heartbeat_interval_secs: 0,
                        protocol_version: PROTOCOL_VERSION_CURRENT,
                        features: ProtocolCapabilities::empty(),
                        message: Some(reason.clone()),
                    };
                    pre_auth.send_handshake_refusal(&reject_ack).await;
                    return Err(GridError::RegistrationRejected(reason));
                }
                if capabilities.cpu_cores == 0 {
                    let reject_ack = MasterMessage::RegisterAck {
                        accepted: false,
                        worker_id,
                        heartbeat_interval_secs: 0,
                        protocol_version: PROTOCOL_VERSION_CURRENT,
                        features: ProtocolCapabilities::empty(),
                        message: Some("Invalid capability: cpu_cores must be > 0".into()),
                    };
                    pre_auth.send_handshake_refusal(&reject_ack).await;
                    return Err(GridError::RegistrationRejected(
                        "cpu_cores must be > 0".into(),
                    ));
                }
                (worker_id, capabilities, features, protocol_version)
            }
            WorkerMessage::ClaimMasterRole { ticket } => {
                let ack = reject_master_role_claim(&ticket);
                pre_auth.send_handshake_refusal(&ack).await;
                return Ok(None);
            }
            other => {
                let reject_ack = MasterMessage::RegisterAck {
                    accepted: false,
                    worker_id: Uuid::nil(),
                    heartbeat_interval_secs: 0,
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features: ProtocolCapabilities::empty(),
                    message: Some(format!(
                        "Expected Register message, received {}",
                        other.variant_name()
                    )),
                };
                pre_auth.send_handshake_refusal(&reject_ack).await;
                return Err(GridError::HandshakeFailed(format!(
                    "Expected Register message, received {}",
                    other.variant_name()
                )));
            }
        };

        // Tags only the master may set (design 0083 M1, design 0060 D3/D4, M5 Tier-5): the master
        // adds `proto:<n>`, `speed:<factor>`, `link:<path>`, `id:<uuid>`, `state:<state>`, and
        // `feat:<feature>` itself, and `opt:*` is reserved for task options except the worker-probed
        // `opt:unified-vram` marker (design 0067 D2, FEAT-9b; user `--tag` still blocks all `opt:*`),
        // so worker-supplied values for forged prefixes are dropped; `ext:*` is dropped from a worker
        // below the extension protocol, which cannot enforce an extension whatever it claims (a v0.3.0
        // worker does not reserve the prefix and may carry `--tag ext:<id>`).
        let mut capabilities = capabilities;
        let tags_before = capabilities.tags.len();
        capabilities.tags.retain(|t| {
            let ext_forged = peer_version < rusty_grid_core::task::EXTENSION_PROTOCOL_VERSION
                && t.starts_with(rusty_grid_core::placement::EXT_TAG_PREFIX);
            let opt_forged = t.starts_with(rusty_grid_core::placement::OPT_TAG_PREFIX)
                && t != rusty_grid_core::placement::OPT_UNIFIED_VRAM_TAG;
            !(t.starts_with(rusty_grid_core::placement::PROTO_TAG_PREFIX)
                || t.starts_with(rusty_grid_core::placement::SPEED_TAG_PREFIX)
                || opt_forged
                || t.starts_with(rusty_grid_core::placement::STATE_TAG_PREFIX)
                || t.starts_with(rusty_grid_core::placement::ID_TAG_PREFIX)
                || t.starts_with(rusty_grid_core::placement::LINK_TAG_PREFIX)
                || t.starts_with(rusty_grid_core::placement::FEAT_TAG_PREFIX)
                || ext_forged)
        });
        if capabilities.tags.len() != tags_before {
            warn!(
                worker_id = %worker_id,
                peer_version,
                dropped = tags_before - capabilities.tags.len(),
                "Dropped worker-supplied master-only tags (proto:*, speed:*, opt:*, state:*, \
                 id:*, link:*, feat:*, and ext:* from a worker below the extension protocol) at \
                 registration"
            );
        }

        let remote_addr = pre_auth.remote_addr();
        let rx_clock = pre_auth.rx_clock().clone();
        let is_multiplexed = pre_auth.is_multiplexed();
        let is_v2_authenticated = v3_peer.is_none() && pre_auth.is_encrypted();

        // 3. Register in WorkerRegistry (atomically checks/claims owner_member_id and MemberStore
        // under the single registry write lock). STANDBY_MASTER is negotiated ONLY for OXS-AUTH v3
        // member workers on protocol 13+ (never for cluster-secret-only sessions, design 0131 D6).
        let mut master_supported =
            ProtocolCapabilities::all_supported() | ProtocolCapabilities::WORKSPACES;
        if v3_peer.is_some()
            && peer_version >= rusty_grid_core::protocol::PROTOCOL_VERSION_REMOTE_HANDOVER_SINCE
        {
            master_supported.insert(ProtocolCapabilities::STANDBY_MASTER);
        }
        let negotiated_features = worker_features & master_supported;
        let worker_supports_resume =
            negotiated_features.contains(ProtocolCapabilities::SESSION_RESUME);

        let (outbound_tx, outbound_rx) = mpsc::channel::<MasterMessage>(128);
        let (blob_outbound_tx, blob_outbound_rx) =
            mpsc::channel::<MasterMessage>(BLOB_OUTBOUND_QUEUE_CAPACITY);
        let registration = match registry
            .register_session_with_member_store(
                worker_id,
                capabilities,
                negotiated_features,
                remote_addr,
                outbound_tx.clone(),
                abort_handle,
                v3_peer.map(|p| p.member_id.clone()),
                is_v2_authenticated,
                Some(&auth_ctx.members),
            )
            .await
        {
            Ok(reg) => reg,
            Err(err) => {
                let wire_reason = match &err {
                    GridError::AuthFailed(msg) | GridError::RegistrationRejected(msg) => {
                        msg.clone()
                    }
                    other => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            error = %other,
                            "worker registration failed due to internal master error"
                        );
                        "worker registration refused by master".to_string()
                    }
                };
                let reject_ack = MasterMessage::RegisterAck {
                    accepted: false,
                    worker_id,
                    heartbeat_interval_secs: 0,
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features: ProtocolCapabilities::empty(),
                    message: Some(wire_reason),
                };
                pre_auth.send_handshake_refusal(&reject_ack).await;
                return Err(err);
            }
        };
        let session_id = registration.session_id;

        // A `Register` whose handshake authenticated before its member was revoked (or its
        // enrollment rolled back) can reach the claim after that commit (design 0051 D5, known
        // limit 5). The claim itself refuses a non-member under the member store lock, which orders
        // it against the revocation: a claim taken before it is returned by `revoke_member`, and
        // `RevokeMember` takes this worker down. This re-check is only a backstop, and it can be
        // skipped: a revocation cancels this handler, which stops at its next await (the claim's
        // flush above, for instance) without running it.
        if let Some(peer) = v3_peer.filter(|p| !auth_ctx.members.contains(&p.public_key)) {
            warn!(
                worker_id = %worker_id,
                member_id = %peer.member_id,
                "Refusing Register from a member removed while it registered"
            );
            handle_workers_revoked_with_broadcast(
                &registry,
                &queue,
                &scheduler_notify,
                &waiters,
                &[worker_id],
                "Member removed while its worker registered",
                #[cfg(feature = "dashboard")]
                broadcast_tx.as_ref(),
            )
            .await;
            registry.release_worker_owner(&worker_id).await;
            let members = Arc::clone(&auth_ctx.members);
            let _ = tokio::task::spawn_blocking(move || members.prune_non_member_claims()).await;
            let reject_ack = MasterMessage::RegisterAck {
                accepted: false,
                worker_id,
                heartbeat_interval_secs: 0,
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::empty(),
                message: Some(MEMBER_NO_LONGER_ENROLLED.into()),
            };
            pre_auth.send_handshake_refusal(&reject_ack).await;
            return Err(GridError::AuthFailed(MEMBER_NO_LONGER_ENROLLED.into()));
        }

        // The session speaks the version the worker registered with (design 0083 D2): the accepted
        // `RegisterAck`, every task and every later message are encoded for it.
        pre_auth.set_peer_version(peer_version);
        registry
            .set_peer_version(&worker_id, session_id, peer_version)
            .await;
        registry
            .set_p2p_session(&worker_id, session_id, pre_auth.is_p2p())
            .await;
        if peer_version < PROTOCOL_VERSION_CURRENT {
            warn!(
                worker_id = %worker_id,
                peer_version,
                "worker speaks protocol {peer_version}, one version behind this master's \
                 {PROTOCOL_VERSION_CURRENT}; upgrade it before the master moves to {}",
                PROTOCOL_VERSION_CURRENT + 1
            );
        }

        queue.set_worker_session_resume(worker_id, worker_supports_resume);
        queue.set_worker_session_resume_connected(worker_id, session_id, worker_supports_resume);
        registry
            .set_rx_clock(&worker_id, session_id, rx_clock)
            .await;

        // Fail over the superseded session's tasks; `failover_superseded_session` spawns a task
        // and awaits it so the sweep finishes even if this handler is aborted (`BUG-18`).
        if let Some(old_session) = registration.superseded_session {
            failover_superseded_session(
                &queue,
                &scheduler_notify,
                &waiters,
                worker_id,
                old_session,
                session_id,
                #[cfg(feature = "dashboard")]
                broadcast_tx.as_ref(),
            )
            .await;
        }
        if !worker_supports_resume {
            let outcome = queue.adopt_session_tasks(worker_id, session_id, &[]).await;
            if !outcome.newly_failed.is_empty() {
                if let Some(ref bstore) = blob_store {
                    for tid in &outcome.newly_failed {
                        bstore.unpin_task(tid).await;
                    }
                }
                resolve_terminal_waiters(&queue, &waiters, &outcome.newly_failed, Some(worker_id))
                    .await;
            }
        }

        #[cfg(feature = "p2p")]
        let p2p_guard = match (pre_auth.p2p_conn(), pre_auth.p2p_conns()) {
            (Some(conn), Some(conns)) => {
                conns.write().await.insert(worker_id, conn.clone());
                let path_info = rusty_grid_core::transport::inspect_connection_paths(conn);
                info!(
                    worker_id = %worker_id,
                    path_info = ?path_info,
                    "Tracked P2P connection path for registered worker"
                );
                Some(P2pConnGuard::new(
                    conn.clone(),
                    Arc::clone(conns),
                    worker_id,
                ))
            }
            _ => None,
        };

        // 4. Send RegisterAck
        let ack = build_register_ack(
            worker_id,
            heartbeat_interval_secs,
            negotiated_features,
            blob_store.as_ref(),
            queue.session_resume_hold_secs(),
            auth_ctx.master_epoch,
        );
        if let Err(e) = pre_auth.send_register_ack(&ack).await {
            handle_worker_disconnect_with_broadcast(
                &registry,
                &queue,
                &scheduler_notify,
                Some(&waiters),
                &worker_id,
                Some(session_id),
                "RegisterAck delivery failed",
                true,
                #[cfg(feature = "dashboard")]
                broadcast_tx.as_ref(),
            )
            .await;
            return Err(e.into());
        }

        #[cfg(feature = "dashboard")]
        if let Some(ref b_tx) = broadcast_tx {
            if let Some(info) = registry.get_worker(worker_id).await {
                let _ = b_tx
                    .send(crate::dashboard::dto::DashboardStreamMessage::WorkerRegistered(info));
            }
        }

        if is_multiplexed {
            info!(
                worker_id = %worker_id,
                session_id = session_id,
                remote = %remote_addr,
                "Worker successfully registered with master (QUIC 2-lane multiplexed)"
            );
        } else {
            info!(
                worker_id = %worker_id,
                session_id = session_id,
                remote = %remote_addr,
                "Worker successfully registered with master"
            );
        }

        // 5. Split transport(s) and spawn outbound writer task(s)
        let lanes = match pre_auth {
            PreAuthSession::Single { transport, .. } => {
                let (writer, reader) = transport.split();
                let err_ctx = OutboundErrorContext {
                    registry: registry.clone(),
                    queue: queue.clone(),
                    scheduler_notify: Arc::clone(&scheduler_notify),
                    waiters: Arc::clone(&waiters),
                    worker_id,
                    session_id,
                    blob_store: blob_store.clone(),
                    #[cfg(feature = "dashboard")]
                    broadcast_tx: broadcast_tx.clone(),
                };
                let (ctrl_out_tx, ctrl_out_rx) = mpsc::channel::<MasterMessage>(64);
                let (shutdown_flush_tx, shutdown_flush_rx) = oneshot::channel::<MasterMessage>();
                let writer_task = tokio::spawn(single_writer_loop(
                    writer,
                    ctrl_out_rx,
                    outbound_rx,
                    blob_outbound_rx,
                    Some(shutdown_flush_rx),
                    err_ctx,
                ));
                let writer_abort = writer_task.abort_handle();
                ActiveLanes::Single {
                    reader,
                    ctrl_reply_tx: ctrl_out_tx,
                    shutdown_flush_tx: Some(shutdown_flush_tx),
                    ctrl_writer_join: Some(writer_task),
                    _writer_guard: AbortOnDrop(writer_abort),
                }
            }
            PreAuthSession::Multiplexed {
                ctrl_transport,
                data_transport,
                data_write_timeout,
                router_backlog_stats,
                ..
            } => {
                let (mut ctrl_writer, ctrl_reader) = ctrl_transport.split();
                let (data_writer, data_reader) = data_transport.split();

                let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::channel::<MasterMessage>(64);
                let (task_data_tx, task_data_rx) =
                    mpsc::channel::<MasterMessage>(TASK_DATA_OUT_CAPACITY);
                let (blob_data_tx, blob_data_rx) =
                    mpsc::channel::<MasterMessage>(BLOB_DATA_OUT_CAPACITY);
                let (data_writer_err_tx, data_writer_err_rx) = mpsc::channel::<ProtocolError>(1);
                let ctrl_reply_tx = ctrl_out_tx.clone();

                let router_task = tokio::spawn(multiplexed_router_loop(
                    outbound_rx,
                    blob_outbound_rx,
                    ctrl_out_tx,
                    task_data_tx,
                    blob_data_tx,
                    router_backlog_stats,
                ));

                let (shutdown_flush_tx, shutdown_flush_rx) = oneshot::channel::<MasterMessage>();
                let mut shutdown_flush_rx = Some(shutdown_flush_rx);
                let ctrl_writer_task = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            biased;
                            res = async {
                                match shutdown_flush_rx.as_mut() {
                                    Some(rx) => rx.await.ok(),
                                    None => std::future::pending().await,
                                }
                            } => {
                                shutdown_flush_rx = None;
                                if let Some(msg) = res {
                                    let _ = ctrl_writer.send_msg(&msg).await;
                                    break;
                                }
                            }
                            maybe_msg = ctrl_out_rx.recv() => {
                                let Some(msg) = maybe_msg else {
                                    break;
                                };
                                match ctrl_writer.send_msg(&msg).await {
                                    Ok(()) => {}
                                    Err(ProtocolError::FrameTooLarge { size, max }) => {
                                        warn!(
                                            worker_id = %worker_id,
                                            session_id = session_id,
                                            variant = %msg.variant_name(),
                                            size = size,
                                            max = max,
                                            "Control frame exceeds frame limit; dropping frame without closing session"
                                        );
                                    }
                                    Err(e) => {
                                        debug!(error = %e, "Control writer send error; terminating");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });

                let err_ctx = OutboundErrorContext {
                    registry: registry.clone(),
                    queue: queue.clone(),
                    scheduler_notify: Arc::clone(&scheduler_notify),
                    waiters: Arc::clone(&waiters),
                    worker_id,
                    session_id,
                    blob_store: blob_store.clone(),
                    #[cfg(feature = "dashboard")]
                    broadcast_tx: broadcast_tx.clone(),
                };
                let data_writer_task = tokio::spawn(multiplexed_data_writer_loop(
                    data_writer,
                    task_data_rx,
                    blob_data_rx,
                    data_write_timeout,
                    data_writer_err_tx,
                    err_ctx,
                ));

                let ctrl_writer_abort = ctrl_writer_task.abort_handle();
                ActiveLanes::Multiplexed {
                    ctrl_reader,
                    data_reader,
                    data_writer_err_rx,
                    ctrl_reply_tx,
                    shutdown_flush_tx: Some(shutdown_flush_tx),
                    ctrl_writer_join: Some(ctrl_writer_task),
                    _router_guard: AbortOnDrop(router_task.abort_handle()),
                    _ctrl_writer_guard: AbortOnDrop(ctrl_writer_abort),
                    _data_writer_guard: AbortOnDrop(data_writer_task.abort_handle()),
                }
            }
        };

        registry
            .set_control_sender(&worker_id, session_id, lanes.ctrl_reply_tx().clone())
            .await;

        let blob_service = blob_store
            .clone()
            .map(|store| BlobService::spawn(store, blob_outbound_tx.clone()));

        let sched_notify = scheduler_notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            sched_notify.notify_one();
        });

        Ok(Some(Self {
            worker_id,
            session_id,
            negotiated_features,
            lanes,
            outbound_tx,
            blob_outbound_tx,
            blob_service,
            registry,
            queue,
            scheduler_notify,
            waiters,
            blob_store,
            action_cache,
            shutdown_rx,
            #[cfg(feature = "dashboard")]
            broadcast_tx,
            #[cfg(feature = "p2p")]
            p2p_guard,
        }))
    }

    async fn send_shutdown_and_flush(&mut self) {
        self.lanes
            .send_shutdown_and_flush(MasterMessage::Shutdown {
                reason: "Master server shutting down".into(),
                grace_period_secs: Some(5),
            })
            .await;
    }

    async fn run(&mut self) -> GridResult<()> {
        let default_lane = self.lanes.default_lane_kind();
        if *self.shutdown_rx.borrow_and_update() {
            info!(worker_id = %self.worker_id, "Master shutting down; notifying worker");
            self.send_shutdown_and_flush().await;
        } else {
            loop {
                tokio::select! {
                    inbound = self.lanes.recv_next() => {
                        match inbound {
                            Ok((lane, Some(msg))) => {
                                if !self.handle_inbound_message(lane, msg).await {
                                    break;
                                }
                            }
                            Ok((lane, None)) => {
                                let reason = lane.eof_reason();
                                let cause = lane.eof_disconnect_cause();
                                info!(worker_id = %self.worker_id, ?lane, ?cause, "{reason}");
                                handle_worker_disconnect_with_cause(
                                    &self.registry,
                                    &self.queue,
                                    &self.scheduler_notify,
                                    Some(&self.waiters),
                                    &self.worker_id,
                                    Some(self.session_id),
                                    reason,
                                    false,
                                    cause,
                                    #[cfg(feature = "dashboard")]
                                    self.broadcast_tx.as_ref(),
                                )
                                .await;
                                break;
                            }
                            Err((lane, e)) => {
                                let reason = lane.error_reason(&e);
                                let cause = lane.error_disconnect_cause(&e);
                                warn!(worker_id = %self.worker_id, ?lane, ?cause, error = %e, "Worker stream read error");
                                handle_worker_disconnect_with_cause(
                                    &self.registry,
                                    &self.queue,
                                    &self.scheduler_notify,
                                    Some(&self.waiters),
                                    &self.worker_id,
                                    Some(self.session_id),
                                    &reason,
                                    false,
                                    cause,
                                    #[cfg(feature = "dashboard")]
                                    self.broadcast_tx.as_ref(),
                                )
                                .await;
                                break;
                            }
                        }
                    }
                    res = self.shutdown_rx.changed() => {
                        if res.is_ok() && *self.shutdown_rx.borrow() {
                            info!(worker_id = %self.worker_id, "Master shutting down; notifying worker");
                            self.send_shutdown_and_flush().await;
                            break;
                        } else if res.is_err() {
                            break;
                        }
                    }
                }
            }
        }

        handle_worker_disconnect_with_cause(
            &self.registry,
            &self.queue,
            &self.scheduler_notify,
            Some(&self.waiters),
            &self.worker_id,
            Some(self.session_id),
            default_lane.cleanup_reason(),
            false,
            DisconnectCause::Silent,
            #[cfg(feature = "dashboard")]
            self.broadcast_tx.as_ref(),
        )
        .await;

        #[cfg(feature = "p2p")]
        if let Some(ref guard) = self.p2p_guard {
            guard.unlist().await;
        }

        Ok(())
    }

    /// Processes one inbound [`WorkerMessage`] from `lane`. Returns `false` if the session loop
    /// should exit (`Disconnecting`).
    async fn handle_inbound_message(&mut self, lane: LaneKind, msg: WorkerMessage) -> bool {
        let worker_id = self.worker_id;
        let session_id = self.session_id;

        match (lane, msg) {
            (
                LaneKind::Unified | LaneKind::Control,
                WorkerMessage::Heartbeat {
                    worker_id: id,
                    timestamp,
                    active_tasks,
                    cpu_usage_pct,
                    ram_available_mb,
                },
            ) => {
                if id == worker_id {
                    let heartbeat = self
                        .registry
                        .record_heartbeat_session(
                            &worker_id,
                            active_tasks,
                            timestamp,
                            cpu_usage_pct,
                            ram_available_mb,
                            Some(session_id),
                        )
                        .await;
                    if let Ok(HeartbeatOutcome::Revived) = heartbeat {
                        self.scheduler_notify.notify_one();
                        #[cfg(feature = "dashboard")]
                        if let Some(ref b_tx) = self.broadcast_tx {
                            if let Some(info) = self.registry.get_worker(worker_id).await {
                                let _ = b_tx.send(
                                    crate::dashboard::dto::DashboardStreamMessage::WorkerRegistered(
                                        info,
                                    ),
                                );
                            }
                        }
                    }
                    let _ = self
                        .lanes
                        .ctrl_reply_tx()
                        .send(MasterMessage::HeartbeatAck { timestamp })
                        .await;
                    #[cfg(feature = "dashboard")]
                    if let Some(ref b_tx) = self.broadcast_tx {
                        let _ = b_tx.send(
                            crate::dashboard::dto::DashboardStreamMessage::WorkerHeartbeat {
                                worker_id: id,
                                cpu_usage_pct,
                                ram_available_mb,
                                active_tasks,
                                timestamp,
                            },
                        );
                    }
                } else {
                    warn!(expected = %worker_id, got = %id, "Heartbeat worker_id mismatch");
                }
                true
            }
            (
                LaneKind::Unified | LaneKind::Control,
                WorkerMessage::Disconnecting {
                    worker_id: id,
                    reason,
                },
            ) => {
                info!(worker_id = %id, reason = %reason, "Worker announced graceful disconnection");
                handle_worker_evacuate_with_broadcast(
                    &self.registry,
                    &self.queue,
                    &self.scheduler_notify,
                    Some(&self.waiters),
                    &worker_id,
                    Some(session_id),
                    &format!("Worker graceful disconnect: {reason}"),
                    #[cfg(feature = "dashboard")]
                    self.broadcast_tx.as_ref(),
                )
                .await;
                false
            }
            (
                LaneKind::Unified | LaneKind::Control,
                WorkerMessage::MobileTelemetry {
                    worker_id: claimed,
                    battery_pct,
                    is_charging,
                    thermal_throttled,
                    battery_temperature,
                    network_type,
                    battery_tier,
                    thermal_tier,
                },
            ) => {
                apply_mobile_telemetry(
                    &self.registry,
                    &self.scheduler_notify,
                    worker_id,
                    session_id,
                    claimed,
                    MobileLiveStatus {
                        battery_pct,
                        is_charging,
                        thermal_throttled,
                        battery_temperature,
                        network_type,
                        battery_tier,
                        thermal_tier,
                    },
                )
                .await;
                true
            }
            (LaneKind::Unified | LaneKind::Control, WorkerMessage::ClaimMasterRole { ticket }) => {
                let ack = reject_master_role_claim(&ticket);
                let _ = self.lanes.ctrl_reply_tx().send(ack).await;
                true
            }
            (
                LaneKind::Unified | LaneKind::Data,
                msg @ (WorkerMessage::TaskProgress { .. }
                | WorkerMessage::TaskResult { .. }
                | WorkerMessage::Checkpoint { .. }),
            ) => {
                handle_session_task_message(
                    msg,
                    &self.registry,
                    &self.queue,
                    &self.scheduler_notify,
                    &self.waiters,
                    worker_id,
                    session_id,
                    self.blob_store.as_ref(),
                    self.action_cache.as_ref(),
                    #[cfg(feature = "dashboard")]
                    self.broadcast_tx.as_ref(),
                )
                .await;
                true
            }
            (
                _,
                WorkerMessage::BlobRequest {
                    request_id,
                    request,
                },
            ) => {
                serve_worker_blob_request(
                    self.blob_service.as_ref(),
                    &self.blob_outbound_tx,
                    request_id,
                    request,
                )
                .await;
                true
            }
            (LaneKind::Unified, WorkerMessage::Register { .. }) => {
                warn!(worker_id = %worker_id, "Ignoring unexpected Register message on active connection");
                true
            }
            (
                LaneKind::Unified | LaneKind::Control,
                WorkerMessage::ResumeSession {
                    worker_id: claimed,
                    running,
                },
            ) => {
                if !self
                    .negotiated_features
                    .contains(ProtocolCapabilities::SESSION_RESUME)
                {
                    warn!(
                        worker_id = %worker_id,
                        session_id = session_id,
                        "Refusing ResumeSession from a session that did not negotiate SESSION_RESUME"
                    );
                    handle_worker_disconnect_with_broadcast(
                        &self.registry,
                        &self.queue,
                        &self.scheduler_notify,
                        Some(&self.waiters),
                        &worker_id,
                        Some(session_id),
                        "ResumeSession sent without negotiated SESSION_RESUME feature",
                        false,
                        #[cfg(feature = "dashboard")]
                        self.broadcast_tx.as_ref(),
                    )
                    .await;
                    return false;
                }
                if claimed != worker_id {
                    warn!(
                        expected = %worker_id,
                        got = %claimed,
                        "ResumeSession worker_id mismatch; disconnecting session"
                    );
                    handle_worker_disconnect_with_broadcast(
                        &self.registry,
                        &self.queue,
                        &self.scheduler_notify,
                        Some(&self.waiters),
                        &worker_id,
                        Some(session_id),
                        "ResumeSession worker_id mismatch",
                        false,
                        #[cfg(feature = "dashboard")]
                        self.broadcast_tx.as_ref(),
                    )
                    .await;
                    return false;
                }
                let outcome = self
                    .queue
                    .adopt_session_tasks(worker_id, session_id, &running)
                    .await;
                let mut to_bind =
                    Vec::with_capacity(outcome.newly_adopted.len() + outcome.already_owned.len());
                to_bind.extend_from_slice(&outcome.newly_adopted);
                to_bind.extend_from_slice(&outcome.already_owned);

                if !outcome.newly_adopted.is_empty() {
                    let live = match self
                        .registry
                        .add_adopted_tasks(&worker_id, session_id, outcome.newly_adopted.len())
                        .await
                    {
                        Some(live) => Some(live),
                        None => {
                            self.registry
                                .session_live_handle(&worker_id, session_id)
                                .await
                        }
                    };
                    if let Some(live) = live {
                        self.queue
                            .set_assigned_session_live(&to_bind, worker_id, session_id, live)
                            .await;
                    }
                    info!(
                        worker_id = %worker_id,
                        session_id = session_id,
                        adopted = ?outcome.newly_adopted,
                        already_owned = ?outcome.already_owned,
                        "Worker resumed session and adopted in-flight task(s)"
                    );
                } else if !outcome.already_owned.is_empty() {
                    if let Some(live) = self
                        .registry
                        .session_live_handle(&worker_id, session_id)
                        .await
                    {
                        self.queue
                            .set_assigned_session_live(&to_bind, worker_id, session_id, live)
                            .await;
                    }
                    debug!(
                        worker_id = %worker_id,
                        session_id = session_id,
                        already_owned = ?outcome.already_owned,
                        "Worker ResumeSession reported task(s) already owned by this session"
                    );
                }
                for stale_id in outcome.stale_to_cancel {
                    let _ = self
                        .outbound_tx
                        .send(MasterMessage::CancelTask {
                            task_id: stale_id,
                            reason: Some("Task is no longer assigned to this worker".into()),
                        })
                        .await;
                }
                if !outcome.newly_failed.is_empty() {
                    if let Some(ref bstore) = self.blob_store {
                        for tid in &outcome.newly_failed {
                            bstore.unpin_task(tid).await;
                        }
                    }
                    resolve_terminal_waiters(
                        &self.queue,
                        &self.waiters,
                        &outcome.newly_failed,
                        Some(worker_id),
                    )
                    .await;
                }
                #[cfg(feature = "dashboard")]
                if let Some(ref b_tx) = self.broadcast_tx {
                    for tid in outcome
                        .newly_adopted
                        .iter()
                        .chain(outcome.newly_failed.iter())
                    {
                        if let Some(info) = self.queue.get_task(tid).await {
                            let _ = b_tx.send(
                                crate::dashboard::dto::DashboardStreamMessage::TaskUpdated(info),
                            );
                        }
                    }
                    let _ = b_tx.send(crate::dashboard::dto::DashboardStreamMessage::StatsUpdated(
                        self.queue.stats().await,
                    ));
                }
                self.scheduler_notify.notify_one();
                true
            }
            (
                LaneKind::Unified | LaneKind::Data,
                WorkerMessage::TaskOutputChunk {
                    worker_id: claimed,
                    task_id,
                    stream,
                    seq,
                    bytes,
                },
            ) => {
                // Post-decode / pre-buffer chunk bound (design 0109 D1.6 & Security): a chunk
                // exceeding `MAX_LIVE_OUTPUT_CHUNK_BYTES` is a protocol violation that closes the
                // offending worker session immediately.
                if bytes.len() > rusty_grid_core::protocol::MAX_LIVE_OUTPUT_CHUNK_BYTES {
                    warn!(
                        worker_id = %worker_id,
                        session_id = session_id,
                        task_id = %task_id,
                        chunk_bytes = bytes.len(),
                        max_bytes = rusty_grid_core::protocol::MAX_LIVE_OUTPUT_CHUNK_BYTES,
                        "TaskOutputChunk exceeded MAX_LIVE_OUTPUT_CHUNK_BYTES; disconnecting worker session"
                    );
                    handle_worker_disconnect_with_broadcast(
                        &self.registry,
                        &self.queue,
                        &self.scheduler_notify,
                        Some(&self.waiters),
                        &worker_id,
                        Some(session_id),
                        "TaskOutputChunk exceeded maximum chunk size",
                        false,
                        #[cfg(feature = "dashboard")]
                        self.broadcast_tx.as_ref(),
                    )
                    .await;
                    return false;
                }
                if claimed != worker_id {
                    warn!(
                        expected = %worker_id,
                        got = %claimed,
                        task_id = %task_id,
                        "Dropping TaskOutputChunk with mismatched worker_id"
                    );
                    return true;
                }
                if !self
                    .queue
                    .is_task_owned_by_session(&task_id, worker_id, session_id)
                    .await
                {
                    debug!(
                        worker_id = %worker_id,
                        session_id = session_id,
                        task_id = %task_id,
                        "Dropping TaskOutputChunk for task not owned by this active worker session"
                    );
                    return true;
                }
                let _ = self
                    .queue
                    .output_broker()
                    .ingest(task_id, stream, seq, bytes);
                true
            }
            (LaneKind::Unified, WorkerMessage::UnknownVariant { tag, ref raw_bytes }) => {
                warn!(
                    worker_id = %worker_id,
                    tag,
                    raw_bytes_len = raw_bytes.len(),
                    "Ignoring unrecognized WorkerMessage variant from future protocol version"
                );
                true
            }
            (LaneKind::Control, other) => {
                warn!(
                    worker_id = %worker_id,
                    message = %other.variant_name(),
                    "Unexpected message on control stream"
                );
                true
            }
            (LaneKind::Data, other) => {
                warn!(
                    worker_id = %worker_id,
                    message = %other.variant_name(),
                    "Unexpected message on data stream"
                );
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::sync::RwLock;

    use rusty_grid_core::arbitrage::{MasterLeaseTicket, LEASE_VALIDITY_DURATION_MS};
    use rusty_grid_core::blob::BlobId;
    use rusty_grid_core::blob_transfer::{BlobReply, BlobRequest};
    use rusty_grid_core::capabilities::{
        BatteryTier, MobileCapabilities, ThermalTier, WorkerCapabilities,
    };
    use rusty_grid_core::task::{Bytes, Task, TaskRequirements, TaskSpec, TaskStatus};

    use crate::blob_store::{BlobStore, BlobStoreConfig, DEFAULT_BLOB_STORE_MAX_BYTES};
    use crate::queue::TaskState;

    #[allow(clippy::too_many_arguments)]
    fn spawn_test_multiplexed_session(
        ctrl_master: tokio::io::DuplexStream,
        data_master: tokio::io::DuplexStream,
        registry: WorkerRegistry,
        queue: TaskQueue,
        scheduler_notify: Arc<tokio::sync::Notify>,
        waiters: WaiterMap,
        stop_rx: watch::Receiver<bool>,
        blob_store: Option<Arc<BlobStore>>,
    ) -> tokio::task::JoinHandle<GridResult<()>> {
        let (handle, _stats) = spawn_test_multiplexed_session_with_stats(
            ctrl_master,
            data_master,
            registry,
            queue,
            scheduler_notify,
            waiters,
            stop_rx,
            blob_store,
        );
        handle
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_test_multiplexed_session_with_stats(
        ctrl_master: tokio::io::DuplexStream,
        data_master: tokio::io::DuplexStream,
        registry: WorkerRegistry,
        queue: TaskQueue,
        scheduler_notify: Arc<tokio::sync::Notify>,
        waiters: WaiterMap,
        stop_rx: watch::Receiver<bool>,
        blob_store: Option<Arc<BlobStore>>,
    ) -> (
        tokio::task::JoinHandle<GridResult<()>>,
        Arc<RouterBacklogStats>,
    ) {
        let pre_auth = PreAuthSession::new_multiplexed(
            ctrl_master,
            data_master,
            SocketAddr::from(([127, 0, 0, 1], 55_000)),
            WireCodec::Bincode,
            #[cfg(feature = "p2p")]
            None,
            #[cfg(feature = "p2p")]
            None,
        );
        let stats = pre_auth
            .router_backlog_stats()
            .expect("multiplexed PreAuthSession must carry RouterBacklogStats");
        let handle = tokio::spawn(async move {
            WorkerSession::run_connection(
                pre_auth,
                registry,
                queue,
                scheduler_notify,
                waiters,
                10,
                Duration::from_secs(5),
                stop_rx,
                None,
                WireCodec::Bincode,
                None,
                MasterAuthContext::default(),
                None,
                blob_store,
                None,
                #[cfg(feature = "dashboard")]
                None,
            )
            .await
        });
        (handle, stats)
    }

    #[tokio::test]
    async fn test_multiplexed_blob_reply_is_routed_to_data_lane() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(&BlobStoreConfig::new(
            temp_dir.path().join("blobs"),
            DEFAULT_BLOB_STORE_MAX_BYTES,
        ))
        .unwrap();
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);

        // Use a small 64-byte duplex buffer on the data lane so Phase 2 can deterministically
        // backpressure `data_out_tx` and exercise the `!pending_data.is_empty()` branch too.
        let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
        let (d_master, d_worker) = tokio::io::duplex(64);
        let session_task = spawn_test_multiplexed_session(
            c_master,
            d_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx,
            Some(Arc::clone(&store)),
        );

        let mut mux_ctrl = MessageTransport::new(c_worker);
        let mut mux_data = MessageTransport::new(d_worker);
        let worker_id = Uuid::new_v4();
        mux_ctrl
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: WorkerCapabilities::new(
                    "mux-blob-worker",
                    2,
                    4096,
                    false,
                    false,
                    None,
                ),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        match mux_ctrl.recv_msg::<MasterMessage>().await.unwrap() {
            Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
            other => panic!("expected RegisterAck, got {other:?}"),
        }

        // Phase 1 (`pending_data.is_empty()` branch in `router_task`):
        // Send a `BlobRequest` followed by a control-lane `Heartbeat`. `BlobReply` must arrive on
        // the data lane (`mux_data`) while `HeartbeatAck` arrives on the control lane (`mux_ctrl`).
        let probe_id_1 = BlobId::of(b"blob-on-data-lane-1");
        mux_data
            .send_msg(&WorkerMessage::BlobRequest {
                request_id: 101,
                request: BlobRequest::Missing {
                    ids: vec![probe_id_1],
                },
            })
            .await
            .unwrap();

        let data_reply =
            tokio::time::timeout(Duration::from_secs(2), mux_data.recv_msg::<MasterMessage>())
                .await
                .expect(
                    "BlobReply (request_id=101) must arrive on the data lane without timing out",
                )
                .expect("data lane decode must succeed")
                .expect("data lane must stay open");
        assert_eq!(
            data_reply,
            MasterMessage::BlobReply {
                request_id: 101,
                reply: BlobReply::Missing {
                    ids: vec![probe_id_1],
                },
            }
        );

        mux_ctrl
            .send_msg(&WorkerMessage::Heartbeat {
                worker_id,
                timestamp: 1_001,
                active_tasks: 0,
                cpu_usage_pct: 10.0,
                ram_available_mb: 4096,
            })
            .await
            .unwrap();
        let ctrl_reply =
            tokio::time::timeout(Duration::from_secs(2), mux_ctrl.recv_msg::<MasterMessage>())
                .await
                .expect("HeartbeatAck must arrive on the control lane")
                .expect("control lane decode must succeed")
                .expect("control lane must stay open");
        assert_eq!(ctrl_reply, MasterMessage::HeartbeatAck { timestamp: 1_001 });

        // Phase 2 (`!pending_data.is_empty()` branch in `router_task`):
        // Stop reading `mux_data` and flood 80 `AssignTask` frames so the 64-byte duplex buffer
        // and 64-slot `data_out_tx` channel fill up and overflow into `pending_data`.
        let flood_count = 80usize;
        let mut expected_task_ids = Vec::with_capacity(flood_count);
        for i in 0..flood_count {
            let task = Task::new(
                TaskSpec::Command {
                    program: "echo".into(),
                    args: vec![format!("blob-flood-{i}"), "p".repeat(1024)],
                    env: HashMap::new(),
                    working_dir: None,
                    stdin: None,
                },
                TaskRequirements::generic(1, 64),
            );
            expected_task_ids.push(task.id);
            registry
                .send_to_worker(&worker_id, MasterMessage::AssignTask { task })
                .await
                .unwrap();
        }
        // Give `router_task` a brief turn to drain `outbound_rx` into `pending_data`.
        tokio::time::sleep(Duration::from_millis(25)).await;

        let probe_id_2 = BlobId::of(b"blob-on-data-lane-2");
        mux_data
            .send_msg(&WorkerMessage::BlobRequest {
                request_id: 202,
                request: BlobRequest::Missing {
                    ids: vec![probe_id_2],
                },
            })
            .await
            .unwrap();
        // Wait briefly so `BlobService` enqueues `BlobReply(202)` onto `outbound_rx` while
        // `pending_data` is still non-empty.
        tokio::time::sleep(Duration::from_millis(25)).await;

        // A control-lane heartbeat sent now must still receive `HeartbeatAck` on `mux_ctrl`
        // (and never `BlobReply(202)`).
        mux_ctrl
            .send_msg(&WorkerMessage::Heartbeat {
                worker_id,
                timestamp: 2_002,
                active_tasks: 0,
                cpu_usage_pct: 15.0,
                ram_available_mb: 4096,
            })
            .await
            .unwrap();
        let ctrl_reply_2 =
            tokio::time::timeout(Duration::from_secs(2), mux_ctrl.recv_msg::<MasterMessage>())
                .await
                .expect(
                    "HeartbeatAck must arrive on the control lane while data lane is backpressured",
                )
                .expect("control lane decode must succeed")
                .expect("control lane must stay open");
        assert_eq!(
            ctrl_reply_2,
            MasterMessage::HeartbeatAck { timestamp: 2_002 },
            "control lane must receive HeartbeatAck, never a misrouted BlobReply"
        );

        // Now drain the 80 `AssignTask` messages and the trailing `BlobReply(202)` from `mux_data`.
        for expected_id in expected_task_ids {
            let msg =
                tokio::time::timeout(Duration::from_secs(2), mux_data.recv_msg::<MasterMessage>())
                    .await
                    .expect("queued AssignTask must drain from data lane")
                    .expect("data lane decode must succeed")
                    .expect("data lane must stay open");
            match msg {
                MasterMessage::AssignTask { task } => assert_eq!(task.id, expected_id),
                other => panic!("expected AssignTask({expected_id}), got {other:?}"),
            }
        }
        let data_reply_2 = tokio::time::timeout(
            Duration::from_secs(2),
            mux_data.recv_msg::<MasterMessage>(),
        )
        .await
        .expect("BlobReply (request_id=202) queued while pending_data was non-empty must arrive on data lane")
        .expect("data lane decode must succeed")
        .expect("data lane must stay open");
        assert_eq!(
            data_reply_2,
            MasterMessage::BlobReply {
                request_id: 202,
                reply: BlobReply::Missing {
                    ids: vec![probe_id_2],
                },
            }
        );

        let _ = stop_tx.send(true);
        session_task.abort();
    }

    /// Design 0083 D2/D3, design 0123: a worker that registers with protocol 11 on a two-lane
    /// (QUIC-shaped) session gets the same peer version on both lanes: the accepted `RegisterAck`
    /// on the control lane echoes 11, and an `AssignTask` on the data lane goes through
    /// `for_peer(12)` (removing `Master`-scope extensions while keeping non-critical ones and the
    /// stored task whole).
    #[tokio::test]
    async fn test_multiplexed_v12_worker_gets_v12_on_both_lanes() {
        use rusty_grid_core::protocol::deserialize_message_as_v12;
        use rusty_grid_core::task::Extension;

        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);

        let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
        let (d_master, d_worker) = tokio::io::duplex(64 * 1024);
        let session_task = spawn_test_multiplexed_session(
            c_master,
            d_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx,
            None,
        );

        let mut mux_ctrl = MessageTransport::new(c_worker);
        let mut mux_data = MessageTransport::new(d_worker);
        let worker_id = Uuid::new_v4();
        mux_ctrl
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: WorkerCapabilities::new(
                    "mux-v12-worker",
                    2,
                    4096,
                    false,
                    false,
                    None,
                ),
                protocol_version: 12,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        let ack = mux_ctrl
            .recv_raw_frame()
            .await
            .unwrap()
            .expect("RegisterAck");
        match deserialize_message_as_v12::<MasterMessage>(&ack).unwrap().0 {
            MasterMessage::RegisterAck {
                accepted: true,
                protocol_version: 12,
                ..
            } => {}
            other => panic!("expected a RegisterAck stamped 12, got {other:?}"),
        }
        // Only the peer's own version (12) was echoed, not PROTOCOL_VERSION_CURRENT (13).
        let (raw_ack, _) =
            rusty_grid_core::protocol::deserialize_message::<MasterMessage>(&ack).unwrap();
        assert!(matches!(
            raw_ack,
            MasterMessage::RegisterAck {
                protocol_version: 12,
                ..
            }
        ));
        let info = registry.get_worker(worker_id).await.unwrap();
        assert!(
            info.capabilities.tags.contains(&"proto:12".to_string()),
            "{:?}",
            info.capabilities.tags
        );

        let session_id = info.session_id;
        let (outbound_tx, _) = registry
            .reserve_dispatch(&worker_id, session_id)
            .await
            .unwrap();
        let mut task = Task::new(
            TaskSpec::Command {
                program: "echo".into(),
                args: vec!["v12".into()],
                env: HashMap::new(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 64),
        );
        task.extensions = vec![
            Extension {
                id: 0x8001,
                critical: false,
                bytes: vec![1],
            },
            Extension {
                id: 0x8003,
                critical: true,
                bytes: vec![2],
            },
        ];
        outbound_tx
            .send(MasterMessage::AssignTask { task: task.clone() })
            .await
            .unwrap();

        let frame = tokio::time::timeout(Duration::from_secs(5), mux_data.recv_raw_frame())
            .await
            .expect("AssignTask must arrive on the data lane")
            .unwrap()
            .expect("a frame");
        match deserialize_message_as_v12::<MasterMessage>(&frame)
            .unwrap()
            .0
        {
            MasterMessage::AssignTask { task: received } => {
                assert_eq!(received.id, task.id);
                assert_eq!(received.extensions.len(), 1);
                assert_eq!(received.extensions[0].id, 0x8001);
            }
            other => panic!("expected AssignTask, got {other:?}"),
        }

        let _ = stop_tx.send(true);
        session_task.abort();
    }

    #[tokio::test]
    async fn test_multiplexed_inbound_lane_separation_ignores_wrong_lane_messages() {
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);

        let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
        let (d_master, d_worker) = tokio::io::duplex(64 * 1024);
        let session_task = spawn_test_multiplexed_session(
            c_master,
            d_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx,
            None,
        );

        let mut mux_ctrl = MessageTransport::new(c_worker);
        let mut mux_data = MessageTransport::new(d_worker);
        let worker_id = Uuid::new_v4();
        let mut caps = WorkerCapabilities::new("mux-lane-sep-worker", 2, 4096, false, false, None);
        caps.mobile = Some(MobileCapabilities {
            soc_model: "Pixel-Test".into(),
            os_version: "15".into(),
            battery_pct: Some(90),
            is_charging: Some(true),
            thermal_throttled: false,
        });
        mux_ctrl
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: caps,
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        match mux_ctrl.recv_msg::<MasterMessage>().await.unwrap() {
            Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
            other => panic!("expected RegisterAck, got {other:?}"),
        }

        let before = registry.get_worker(worker_id).await.unwrap();
        assert_eq!(before.active_tasks, 0);
        assert_eq!(before.cpu_usage_pct, 0.0);
        assert_ne!(before.last_heartbeat_timestamp, 999_999);
        assert_eq!(
            before
                .capabilities
                .mobile
                .as_ref()
                .and_then(|m| m.battery_pct),
            Some(90)
        );

        // 1. Send control-only messages (`Heartbeat`, `MobileTelemetry`, `ClaimMasterRole`,
        //    `Disconnecting`) on the DATA lane, followed by a `BlobRequest` barrier on the data
        //    lane so we know the session loop has already read and processed all four messages.
        let secret = ClusterSecret::generate().unwrap();
        let ticket = MasterLeaseTicket::issue(
            Uuid::new_v4(),
            Uuid::new_v4(),
            1,
            5_000,
            1_000,
            Duration::from_millis(LEASE_VALIDITY_DURATION_MS),
            &secret,
        );
        mux_data
            .send_msg(&WorkerMessage::Heartbeat {
                worker_id,
                timestamp: 999_999,
                active_tasks: 7,
                cpu_usage_pct: 88.0,
                ram_available_mb: 512,
            })
            .await
            .unwrap();
        mux_data
            .send_msg(&WorkerMessage::MobileTelemetry {
                worker_id,
                battery_pct: Some(15),
                is_charging: Some(false),
                thermal_throttled: true,
                battery_temperature: Some(46.0),
                network_type: Some("cellular".into()),
                battery_tier: Some(BatteryTier::Critical),
                thermal_tier: Some(ThermalTier::Critical),
            })
            .await
            .unwrap();
        mux_data
            .send_msg(&WorkerMessage::ClaimMasterRole { ticket })
            .await
            .unwrap();
        mux_data
            .send_msg(&WorkerMessage::Disconnecting {
                worker_id,
                reason: "wrong-lane disconnect".into(),
            })
            .await
            .unwrap();
        mux_data
            .send_msg(&WorkerMessage::BlobRequest {
                request_id: 1,
                request: BlobRequest::Missing { ids: vec![] },
            })
            .await
            .unwrap();

        let barrier_reply = tokio::time::timeout(
            Duration::from_secs(2),
            mux_data.recv_msg::<MasterMessage>(),
        )
        .await
        .expect("data-lane BlobRequest barrier must be answered; Disconnecting on data lane must not close session")
        .expect("data lane decode must succeed")
        .expect("data lane must stay open");
        assert!(matches!(
            barrier_reply,
            MasterMessage::BlobReply { request_id: 1, .. }
        ));

        let after_wrong_data = registry
            .get_worker(worker_id)
            .await
            .expect("worker must remain registered after wrong-lane Disconnecting on data stream");
        assert_eq!(
            after_wrong_data.active_tasks, 0,
            "Heartbeat on data lane must not update active_tasks"
        );
        assert_eq!(
            after_wrong_data.cpu_usage_pct, 0.0,
            "Heartbeat on data lane must not update cpu_usage_pct"
        );
        assert_eq!(
            after_wrong_data.last_heartbeat_timestamp, before.last_heartbeat_timestamp,
            "Heartbeat on data lane must not update last_heartbeat_timestamp"
        );
        assert_eq!(
            after_wrong_data
                .capabilities
                .mobile
                .as_ref()
                .and_then(|m| m.battery_pct),
            Some(90),
            "MobileTelemetry on data lane must not update mobile capabilities"
        );

        // No `HeartbeatAck` (for timestamp 999_999) or `RoleHandoverAck` may have been sent on `mux_ctrl`.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                mux_ctrl.recv_msg::<MasterMessage>(),
            )
            .await
            .is_err(),
            "Heartbeat and ClaimMasterRole on data lane must not produce any reply on the control lane"
        );

        // 2. Send data-only messages (`TaskProgress`, `Checkpoint`, `TaskResult`) on the CONTROL
        //    lane, followed by a valid `Heartbeat` barrier on the control lane.
        let session_id = after_wrong_data.session_id;
        let task = Task::new(
            TaskSpec::command("echo", vec!["lane-check".into()]),
            TaskRequirements::generic(1, 64),
        );
        let task_id = queue.submit(task).await.unwrap();
        queue
            .schedule_tasks_batch_in_sessions(&[(task_id, worker_id, session_id)])
            .await;

        mux_ctrl
            .send_msg(&WorkerMessage::TaskProgress {
                worker_id,
                task_id,
                status: TaskStatus::Running,
            })
            .await
            .unwrap();
        mux_ctrl
            .send_msg(&WorkerMessage::Checkpoint {
                task_id,
                sequence: 1,
                delta_state: Bytes::from_static(b"wrong-lane-cp"),
            })
            .await
            .unwrap();
        mux_ctrl
            .send_msg(&WorkerMessage::TaskResult {
                worker_id,
                task_id,
                exit_code: 0,
                stdout: Bytes::from_static(b"wrong-lane-result"),
                stderr: Bytes::new(),
                execution_time_ms: 5,
                is_gpu_executed: false,
                device_name: None,
                error: None,
                asset_bytes: None,
                artifacts: vec![],
                outputs: vec![],
            })
            .await
            .unwrap();
        mux_ctrl
            .send_msg(&WorkerMessage::Heartbeat {
                worker_id,
                timestamp: 123_456,
                active_tasks: 1,
                cpu_usage_pct: 42.0,
                ram_available_mb: 2048,
            })
            .await
            .unwrap();

        let ctrl_ack =
            tokio::time::timeout(Duration::from_secs(2), mux_ctrl.recv_msg::<MasterMessage>())
                .await
                .expect("valid control-lane Heartbeat must receive HeartbeatAck")
                .expect("control lane decode must succeed")
                .expect("control lane must stay open");
        assert_eq!(ctrl_ack, MasterMessage::HeartbeatAck { timestamp: 123_456 });

        let task_info = queue.get_task(&task_id).await.unwrap();
        assert_eq!(
            task_info.state,
            TaskState::Scheduled,
            "TaskProgress/TaskResult on control lane must be ignored and leave task in Scheduled state"
        );
        assert!(
            queue.get_result(&task_id).await.is_none(),
            "TaskResult on control lane must not record a result"
        );

        let _ = stop_tx.send(true);
        session_task.abort();
    }

    #[tokio::test]
    async fn test_register_call_site_supersede_sweep_survives_session_abort() {
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);
        let worker_id = Uuid::new_v4();

        // 1. Register session 1 via `WorkerSession::run_connection` and put a running task on it.
        let (c1_master, c1_worker) = tokio::io::duplex(64 * 1024);
        let (d1_master, _d1_worker) = tokio::io::duplex(64 * 1024);
        let session1_task = spawn_test_multiplexed_session(
            c1_master,
            d1_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx.clone(),
            None,
        );
        let mut ctrl1 = MessageTransport::new(c1_worker);
        ctrl1
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: WorkerCapabilities::new(
                    "supersede-worker",
                    2,
                    4096,
                    false,
                    false,
                    None,
                ),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        match ctrl1.recv_msg::<MasterMessage>().await.unwrap() {
            Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
            other => panic!("expected session 1 RegisterAck, got {other:?}"),
        }
        assert_eq!(
            registry.get_worker(worker_id).await.map(|w| w.session_id),
            Some(1)
        );

        let task = Task::new(
            TaskSpec::command("echo", vec!["supersede-call-site".into()]),
            TaskRequirements::generic(1, 30),
        );
        let task_id = queue.submit(task).await.unwrap();
        queue
            .schedule_tasks_batch_in_sessions(&[(task_id, worker_id, 1)])
            .await;
        queue
            .mark_running_from(worker_id, Some(1), &task_id)
            .await
            .unwrap();

        // 2. Hold the queue write lock, then start session 2's `WorkerSession::run_connection`
        //    so it registers session 2 in `WorkerRegistry` and parks at the `session.rs`
        //    `failover_superseded_session` call site waiting for the queue write lock.
        let lock = queue.hold_write_lock_for_test().await;
        let (c2_master, c2_worker) = tokio::io::duplex(64 * 1024);
        let (d2_master, _d2_worker) = tokio::io::duplex(64 * 1024);
        let session2_task = spawn_test_multiplexed_session(
            c2_master,
            d2_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx,
            None,
        );
        let mut ctrl2 = MessageTransport::new(c2_worker);
        ctrl2
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: WorkerCapabilities::new(
                    "supersede-worker",
                    2,
                    4096,
                    false,
                    false,
                    None,
                ),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while registry.get_worker(worker_id).await.map(|w| w.session_id) != Some(2) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session 2 did not reach WorkerRegistry::register_session"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Let session 2 enter `failover_superseded_session` and spawn its inner sweep task.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Abort session 2's connection handler while it is parked in `failover_superseded_session`,
        // then release the queue write lock. Session 1's task must still fail over to `Queued`.
        session2_task.abort();
        assert!(session2_task.await.unwrap_err().is_cancelled());
        drop(lock);

        let failover_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while queue.get_state(&task_id).await != Some(TaskState::Queued) {
            assert!(
                tokio::time::Instant::now() < failover_deadline,
                "session 1's task stayed in {:?} after session 2 was aborted mid-sweep",
                queue.get_state(&task_id).await
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(queue.get_task(&task_id).await.unwrap().retry_count, 1);

        let _ = stop_tx.send(true);
        session1_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rv158_probe_quic_buffered_result_races_resume_session() {
        let mut lost = 0usize;
        let mut completed = 0usize;
        let rounds = 60usize;
        for _ in 0..rounds {
            let registry = WorkerRegistry::new();
            let queue = TaskQueue::new();
            queue.set_session_resume_hold(Duration::from_secs(30)).await;
            let scheduler_notify = Arc::new(tokio::sync::Notify::new());
            let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
            let (_stop_tx, stop_rx) = watch::channel(false);
            let worker_id = Uuid::new_v4();
            let register = || WorkerMessage::Register {
                worker_id,
                capabilities: WorkerCapabilities::new("rv158", 2, 4096, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            };

            let (c1m, c1w) = tokio::io::duplex(64 * 1024);
            let (d1m, d1w) = tokio::io::duplex(64 * 1024);
            let s1 = spawn_test_multiplexed_session(
                c1m,
                d1m,
                registry.clone(),
                queue.clone(),
                Arc::clone(&scheduler_notify),
                Arc::clone(&waiters),
                stop_rx.clone(),
                None,
            );
            let mut ctrl1 = MessageTransport::new(c1w);
            ctrl1.send_msg(&register()).await.unwrap();
            match ctrl1.recv_msg::<MasterMessage>().await.unwrap() {
                Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
                other => panic!("expected RegisterAck, got {other:?}"),
            }
            let sid1 = registry.get_worker(worker_id).await.unwrap().session_id;
            let task = Task::new(
                TaskSpec::command("echo", vec!["rv158".into()]),
                TaskRequirements::generic(1, 64),
            );
            let task_id = queue.submit(task).await.unwrap();
            queue
                .schedule_tasks_batch_in_sessions(&[(task_id, worker_id, sid1)])
                .await;
            queue
                .mark_running_from(worker_id, Some(sid1), &task_id)
                .await
                .unwrap();
            drop(ctrl1);
            drop(d1w);
            let _ = tokio::time::timeout(Duration::from_secs(2), s1).await;
            let held = queue.get_task(&task_id).await.unwrap();
            assert_eq!(
                held.state,
                TaskState::Queued,
                "task must be held after drop"
            );

            let (c2m, c2w) = tokio::io::duplex(64 * 1024);
            let (d2m, d2w) = tokio::io::duplex(64 * 1024);
            let s2 = spawn_test_multiplexed_session(
                c2m,
                d2m,
                registry.clone(),
                queue.clone(),
                Arc::clone(&scheduler_notify),
                Arc::clone(&waiters),
                stop_rx.clone(),
                None,
            );
            let mut ctrl2 = MessageTransport::new(c2w);
            let mut data2 = MessageTransport::new(d2w);
            ctrl2.send_msg(&register()).await.unwrap();
            match ctrl2.recv_msg::<MasterMessage>().await.unwrap() {
                Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
                other => panic!("expected RegisterAck, got {other:?}"),
            }
            ctrl2
                .send_msg(&WorkerMessage::ResumeSession {
                    worker_id,
                    running: vec![task_id],
                })
                .await
                .unwrap();
            data2
                .send_msg(&WorkerMessage::TaskResult {
                    worker_id,
                    task_id,
                    exit_code: 0,
                    stdout: Bytes::from_static(b"done-while-disconnected"),
                    stderr: Bytes::new(),
                    execution_time_ms: 5,
                    is_gpu_executed: false,
                    device_name: None,
                    error: None,
                    asset_bytes: None,
                    artifacts: vec![],
                    outputs: vec![],
                })
                .await
                .unwrap();

            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            let mut state = queue.get_task(&task_id).await.unwrap().state;
            while state != TaskState::Completed && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
                state = queue.get_task(&task_id).await.unwrap().state;
            }
            match state {
                TaskState::Completed => completed += 1,
                TaskState::Running => lost += 1,
                other => panic!("unexpected state {other:?}"),
            }
            drop(ctrl2);
            drop(data2);
            s2.abort();
        }
        eprintln!(
            "RV158 PROBE P1: rounds={rounds} completed={completed} stuck_running_result_lost={lost}"
        );
        assert_eq!(
            lost, 0,
            "a buffered TaskResult flushed after ResumeSession was dropped as stale in {lost}/{rounds} rounds; the adopted task stays Running forever"
        );
    }

    #[tokio::test]
    async fn test_resume_session_rejected_when_capability_not_negotiated() {
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        queue.set_session_resume_hold(Duration::from_secs(30)).await;
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (_stop_tx, stop_rx) = watch::channel(false);
        let worker_id = Uuid::new_v4();

        let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
        let (d_master, _d_worker) = tokio::io::duplex(64 * 1024);
        let session_task = spawn_test_multiplexed_session(
            c_master,
            d_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx,
            None,
        );
        let mut ctrl = MessageTransport::new(c_worker);
        let mut features = ProtocolCapabilities::all_supported();
        features.remove(ProtocolCapabilities::SESSION_RESUME);
        ctrl.send_msg(&WorkerMessage::Register {
            worker_id,
            capabilities: WorkerCapabilities::new("no-resume", 2, 4096, false, false, None),
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features,
        })
        .await
        .unwrap();
        match ctrl.recv_msg::<MasterMessage>().await.unwrap() {
            Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
            other => panic!("expected RegisterAck, got {other:?}"),
        }
        ctrl.send_msg(&WorkerMessage::ResumeSession {
            worker_id,
            running: vec![],
        })
        .await
        .unwrap();

        let res = tokio::time::timeout(Duration::from_secs(2), session_task)
            .await
            .expect("session must terminate when ResumeSession is sent without SESSION_RESUME")
            .unwrap();
        assert!(res.is_ok());
        assert_eq!(
            registry.get_worker(worker_id).await.unwrap().status,
            crate::registry::WorkerStatus::Disconnected
        );
    }

    #[tokio::test]
    async fn test_multiplexed_data_lane_backlog_capped_by_messages_and_bytes() {
        use rusty_grid_core::blob_transfer::BLOB_CHUNK_BYTES;

        // Part 1: Message-count cap (`MAX_PENDING_DATA_MESSAGES = 256`) on `PendingDataBuffer`,
        // which holds `BlobReply` frames only (design 0132 D1), when the data lane is never
        // drained.
        {
            let registry = WorkerRegistry::new();
            let queue = TaskQueue::new();
            let scheduler_notify = Arc::new(tokio::sync::Notify::new());
            let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
            let (stop_tx, stop_rx) = watch::channel(false);

            let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
            // 64-byte data duplex buffer so the very first ~300 B `BlobReply` blocks inside
            // `data_writer_task` while `_d_worker` is never read.
            let (d_master, _d_worker) = tokio::io::duplex(64);
            let (session_task, stats) = spawn_test_multiplexed_session_with_stats(
                c_master,
                d_master,
                registry.clone(),
                queue.clone(),
                Arc::clone(&scheduler_notify),
                Arc::clone(&waiters),
                stop_rx,
                None,
            );

            let mut mux_ctrl = MessageTransport::new(c_worker);
            let worker_id = Uuid::new_v4();
            mux_ctrl
                .send_msg(&WorkerMessage::Register {
                    worker_id,
                    capabilities: WorkerCapabilities::new(
                        "bug19-msg-cap-worker",
                        4,
                        4096,
                        false,
                        false,
                        None,
                    ),
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features: ProtocolCapabilities::all_supported(),
                })
                .await
                .unwrap();
            match mux_ctrl.recv_msg::<MasterMessage>().await.unwrap() {
                Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
                other => panic!("expected RegisterAck, got {other:?}"),
            }
            let session_id = registry.get_worker(worker_id).await.unwrap().session_id;
            let (outbound_tx, _) = registry
                .reserve_dispatch(&worker_id, session_id)
                .await
                .unwrap();

            // Send enough `BlobReply` messages to fill:
            //   1 in `data_writer_task` (blocked writing to 64 B `d_master`),
            //   1 in `blob_data_tx` (`BLOB_DATA_OUT_CAPACITY`),
            // 256 in `pending_blobs` (`MAX_PENDING_DATA_MESSAGES`),
            //   1 in `staged_outbound_blob`,
            // 128 in `outbound_rx` (capacity 128).
            let blob_id = BlobId::of(b"bug19-msg-cap-blob");
            let total_capacity = 1 + BLOB_DATA_OUT_CAPACITY + MAX_PENDING_DATA_MESSAGES + 1 + 128;
            let mut accepted = 0usize;
            for i in 0..(total_capacity + 32) {
                let make_msg = |req_id: u64| {
                    if req_id == 0 {
                        // Oversize past the 64-byte duplex pipe so `data_writer_task` blocks.
                        MasterMessage::BlobReply {
                            request_id: req_id,
                            reply: BlobReply::Failed {
                                message: "b".repeat(256),
                            },
                        }
                    } else {
                        MasterMessage::BlobReply {
                            request_id: req_id,
                            reply: BlobReply::NotFound { id: blob_id },
                        }
                    }
                };
                match outbound_tx.try_send(make_msg(i as u64)) {
                    Ok(()) => {
                        accepted += 1;
                        tokio::task::yield_now().await;
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Full(retry_msg)) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        if outbound_tx.try_send(retry_msg).is_ok() {
                            accepted += 1;
                        } else {
                            break;
                        }
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        panic!("outbound_tx closed unexpectedly");
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;

            assert_eq!(
                stats.pending_messages(),
                MAX_PENDING_DATA_MESSAGES,
                "router pending_blobs must stop at MAX_PENDING_DATA_MESSAGES"
            );
            assert_eq!(
                stats.max_pending_messages(),
                MAX_PENDING_DATA_MESSAGES,
                "router pending_blobs count must never exceed MAX_PENDING_DATA_MESSAGES"
            );
            assert_eq!(
                stats.pending_bytes(),
                MAX_PENDING_DATA_MESSAGES * ESTIMATED_DATA_MESSAGE_BYTES
            );
            assert!(stats.max_pending_bytes() <= MAX_PENDING_DATA_BYTES);
            assert_eq!(
                accepted, total_capacity,
                "once data_writer (1) + blob_data_tx ({BLOB_DATA_OUT_CAPACITY}) + pending_blobs ({MAX_PENDING_DATA_MESSAGES}) + staged (1) + outbound_rx (128) are full, outbound_tx must backpressure further sends"
            );
            assert!(
                matches!(
                    outbound_tx.try_send(MasterMessage::CancelTask {
                        task_id: rusty_grid_core::task::TaskId::new(),
                        reason: None,
                    }),
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_))
                ),
                "outbound_tx must remain full and reject additional messages while data lane is undrained"
            );

            // Control-lane heartbeats continue flowing unimpeded via `ctrl_reply_tx` ->
            // `ctrl_out_tx` while `pending_blobs` is at its cap.
            for ts in [3_001_u64, 3_002, 3_003] {
                mux_ctrl
                    .send_msg(&WorkerMessage::Heartbeat {
                        worker_id,
                        timestamp: ts,
                        active_tasks: 0,
                        cpu_usage_pct: 20.0,
                        ram_available_mb: 4096,
                    })
                    .await
                    .unwrap();
                let ack = tokio::time::timeout(
                    Duration::from_secs(2),
                    mux_ctrl.recv_msg::<MasterMessage>(),
                )
                .await
                .expect(
                    "HeartbeatAck must arrive on control lane while pending_blobs is at message cap",
                )
                .expect("control lane decode must succeed")
                .expect("control lane must stay open");
                assert_eq!(ack, MasterMessage::HeartbeatAck { timestamp: ts });
            }

            let _ = stop_tx.send(true);
            session_task.abort();
        }

        // Part 1b: Non-blob `AssignTask` messages bypass `PendingDataBuffer` (`stats` stays 0)
        // and still backpressure cleanly once `task_data_tx` + `staged_task` + `outbound_rx` fill.
        {
            let registry = WorkerRegistry::new();
            let queue = TaskQueue::new();
            let scheduler_notify = Arc::new(tokio::sync::Notify::new());
            let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
            let (stop_tx, stop_rx) = watch::channel(false);

            let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
            let (d_master, _d_worker) = tokio::io::duplex(64);
            let (session_task, stats) = spawn_test_multiplexed_session_with_stats(
                c_master,
                d_master,
                registry.clone(),
                queue.clone(),
                Arc::clone(&scheduler_notify),
                Arc::clone(&waiters),
                stop_rx,
                None,
            );

            let mut mux_ctrl = MessageTransport::new(c_worker);
            let worker_id = Uuid::new_v4();
            mux_ctrl
                .send_msg(&WorkerMessage::Register {
                    worker_id,
                    capabilities: WorkerCapabilities::new(
                        "bug19-task-cap-worker",
                        4,
                        4096,
                        false,
                        false,
                        None,
                    ),
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features: ProtocolCapabilities::all_supported(),
                })
                .await
                .unwrap();
            match mux_ctrl.recv_msg::<MasterMessage>().await.unwrap() {
                Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
                other => panic!("expected RegisterAck, got {other:?}"),
            }
            let session_id = registry.get_worker(worker_id).await.unwrap().session_id;
            let (outbound_tx, _) = registry
                .reserve_dispatch(&worker_id, session_id)
                .await
                .unwrap();

            let task_capacity = 1 + TASK_DATA_OUT_CAPACITY + 1 + 128;
            let mut accepted = 0usize;
            for i in 0..(task_capacity + 32) {
                let make_task = || MasterMessage::AssignTask {
                    task: Task::new(
                        TaskSpec::Command {
                            program: "echo".into(),
                            args: vec![format!("task-cap-{i}"), "t".repeat(256)],
                            env: HashMap::new(),
                            working_dir: None,
                            stdin: None,
                        },
                        TaskRequirements::generic(1, 64),
                    ),
                };
                match outbound_tx.try_send(make_task()) {
                    Ok(()) => {
                        accepted += 1;
                        tokio::task::yield_now().await;
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Full(retry_msg)) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        if outbound_tx.try_send(retry_msg).is_ok() {
                            accepted += 1;
                        } else {
                            break;
                        }
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        panic!("outbound_tx closed unexpectedly");
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            assert_eq!(
                stats.pending_messages(),
                0,
                "PendingDataBuffer must hold BlobReply frames only, never AssignTask"
            );
            assert_eq!(accepted, task_capacity);

            let _ = stop_tx.send(true);
            session_task.abort();
        }

        // Part 2: Byte cap (`MAX_PENDING_DATA_BYTES = 64 MiB`) when the data lane is never
        // drained, including a leading small `BlobReply::NotFound` (1 KiB) so a 4 MiB
        // `BlobReply::Chunk` at the boundary cannot push `pending_bytes` above
        // `MAX_PENDING_DATA_BYTES`.
        {
            let registry = WorkerRegistry::new();
            let queue = TaskQueue::new();
            let scheduler_notify = Arc::new(tokio::sync::Notify::new());
            let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
            let (stop_tx, stop_rx) = watch::channel(false);

            let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
            let (d_master, _d_worker) = tokio::io::duplex(64);
            let (session_task, stats) = spawn_test_multiplexed_session_with_stats(
                c_master,
                d_master,
                registry.clone(),
                queue.clone(),
                Arc::clone(&scheduler_notify),
                Arc::clone(&waiters),
                stop_rx,
                None,
            );

            let mut mux_ctrl = MessageTransport::new(c_worker);
            let worker_id = Uuid::new_v4();
            mux_ctrl
                .send_msg(&WorkerMessage::Register {
                    worker_id,
                    capabilities: WorkerCapabilities::new(
                        "bug19-byte-cap-worker",
                        4,
                        4096,
                        false,
                        false,
                        None,
                    ),
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features: ProtocolCapabilities::all_supported(),
                })
                .await
                .unwrap();
            match mux_ctrl.recv_msg::<MasterMessage>().await.unwrap() {
                Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
                other => panic!("expected RegisterAck, got {other:?}"),
            }
            let session_id = registry.get_worker(worker_id).await.unwrap().session_id;
            let (outbound_tx, _) = registry
                .reserve_dispatch(&worker_id, session_id)
                .await
                .unwrap();

            // Share one 4 MiB `Bytes` buffer across all `BlobReply::Chunk` messages so the test
            // exercises the 64 MiB byte cap without allocating hundreds of MiB.
            let shared_chunk = Bytes::from(vec![0x5A_u8; BLOB_CHUNK_BYTES]);
            let blob_id = BlobId::of(b"bug19-byte-cap-blob");

            // First block `data_writer_task` (1 frame > 64 B), fill `blob_data_tx` (1 frame),
            // and place 1 small `BlobReply::NotFound` (1024 B) into `pending_blobs`.
            // Because 1024 B + 16 * 4 MiB > 64 MiB, `pending_blobs` may accept at most 15 of the
            // 4 MiB chunks (16 messages total: 1024 B + 60 MiB < 64 MiB) and must hold the 16th
            // 4 MiB chunk in `staged_outbound_blob` without exceeding `MAX_PENDING_DATA_BYTES`.
            outbound_tx
                .send(MasterMessage::BlobReply {
                    request_id: 9_000,
                    reply: BlobReply::Failed {
                        message: "s".repeat(256),
                    },
                })
                .await
                .unwrap();
            for seed_req in 9_001..=(9_000 + BLOB_DATA_OUT_CAPACITY as u64 + 1) {
                outbound_tx
                    .send(MasterMessage::BlobReply {
                        request_id: seed_req,
                        reply: BlobReply::NotFound { id: blob_id },
                    })
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(stats.pending_messages(), 1);
            assert_eq!(stats.pending_bytes(), ESTIMATED_DATA_MESSAGE_BYTES);

            let mut sent_chunks = 0usize;
            for req_id in 0..200_u64 {
                let msg = MasterMessage::BlobReply {
                    request_id: req_id,
                    reply: BlobReply::Chunk {
                        id: blob_id,
                        offset: 0,
                        total_size: BLOB_CHUNK_BYTES as u64,
                        data: shared_chunk.clone(),
                    },
                };
                match outbound_tx.try_send(msg) {
                    Ok(()) => {
                        sent_chunks += 1;
                        tokio::task::yield_now().await;
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Full(retry_msg)) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        if outbound_tx.try_send(retry_msg).is_ok() {
                            sent_chunks += 1;
                        } else {
                            break;
                        }
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        panic!("outbound_tx closed unexpectedly");
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;

            assert!(
                stats.pending_messages() < MAX_PENDING_DATA_MESSAGES,
                "byte cap must trigger well below MAX_PENDING_DATA_MESSAGES (got {})",
                stats.pending_messages()
            );
            assert_eq!(
                stats.pending_messages(),
                16,
                "1 small BlobReply (1 KiB) + 15 BlobReply chunks (60 MiB) fit in pending_blobs while the 16th 4 MiB chunk waits for blob_data_tx room"
            );
            assert_eq!(
                stats.pending_bytes(),
                ESTIMATED_DATA_MESSAGE_BYTES + 15 * BLOB_CHUNK_BYTES
            );
            assert!(
                stats.pending_bytes() <= MAX_PENDING_DATA_BYTES,
                "pending_bytes ({}) must not exceed MAX_PENDING_DATA_BYTES ({MAX_PENDING_DATA_BYTES})",
                stats.pending_bytes()
            );
            assert!(
                stats.max_pending_bytes() <= MAX_PENDING_DATA_BYTES,
                "max_pending_bytes ({}) must never exceed MAX_PENDING_DATA_BYTES ({MAX_PENDING_DATA_BYTES})",
                stats.max_pending_bytes()
            );
            assert!(
                sent_chunks >= 16 + 128,
                "15 chunks in pending_blobs + 1 staged chunk + 128 in outbound_rx must fill outbound_tx"
            );

            // Heartbeats on the control lane must still be answered while `pending_blobs` is
            // blocked at the byte cap.
            mux_ctrl
                .send_msg(&WorkerMessage::Heartbeat {
                    worker_id,
                    timestamp: 4_004,
                    active_tasks: 0,
                    cpu_usage_pct: 25.0,
                    ram_available_mb: 4096,
                })
                .await
                .unwrap();
            let ack = tokio::time::timeout(
                Duration::from_secs(2),
                mux_ctrl.recv_msg::<MasterMessage>(),
            )
            .await
            .expect("HeartbeatAck must arrive on control lane while pending_blobs is at byte cap")
            .expect("control lane decode must succeed")
            .expect("control lane must stay open");
            assert_eq!(ack, MasterMessage::HeartbeatAck { timestamp: 4_004 });

            let _ = stop_tx.send(true);
            session_task.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_multiplexed_data_lane_write_timeout_ends_session_and_requeues_tasks() {
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (_stop_tx, stop_rx) = watch::channel(false);

        let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
        // 64-byte duplex buffer on the data stream so a ~1 KiB `AssignTask` frame blocks inside
        // `data_writer.send_msg` when `_d_worker` is never read.
        let (d_master, _d_worker) = tokio::io::duplex(64);
        let session_task = spawn_test_multiplexed_session(
            c_master,
            d_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx,
            None,
        );

        let mut mux_ctrl = MessageTransport::new(c_worker);
        let worker_id = Uuid::new_v4();
        mux_ctrl
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: WorkerCapabilities::new(
                    "bug19-write-timeout-worker",
                    2,
                    4096,
                    false,
                    false,
                    None,
                ),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        match mux_ctrl.recv_msg::<MasterMessage>().await.unwrap() {
            Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
            other => panic!("expected RegisterAck, got {other:?}"),
        }
        let session_id = registry.get_worker(worker_id).await.unwrap().session_id;

        // Schedule and start a task on this session, then enqueue an `AssignTask` frame that
        // exceeds the 64-byte duplex buffer so `data_writer.send_msg` blocks mid-frame.
        let task = Task::new(
            TaskSpec::Command {
                program: "echo".into(),
                args: vec!["stalled-data-write".into(), "p".repeat(1024)],
                env: HashMap::new(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 64),
        );
        let task_id = queue.submit(task.clone()).await.unwrap();
        queue
            .schedule_tasks_batch_in_sessions(&[(task_id, worker_id, session_id)])
            .await;
        queue
            .mark_running_from(worker_id, Some(session_id), &task_id)
            .await
            .unwrap();
        registry
            .send_to_worker(&worker_id, MasterMessage::AssignTask { task })
            .await
            .unwrap();

        // Let `router_task` forward the message to `data_writer_task` and start the blocked write.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        // Halfway through `DATA_LANE_WRITE_TIMEOUT` (30 s), the session must still be alive.
        tokio::time::advance(DATA_LANE_WRITE_TIMEOUT / 2).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            registry.get_worker(worker_id).await.unwrap().status,
            crate::registry::WorkerStatus::Connected,
            "session must remain connected before DATA_LANE_WRITE_TIMEOUT elapses"
        );
        assert_eq!(queue.get_state(&task_id).await, Some(TaskState::Running));

        // Advance past `DATA_LANE_WRITE_TIMEOUT` (60 s total): `data_writer_task` times out,
        // signals the session loop through `data_writer_err_rx`, and ends the session through
        // `handle_worker_disconnect_with_broadcast`, requeuing `task_id`.
        tokio::time::advance(DATA_LANE_WRITE_TIMEOUT / 2 + Duration::from_secs(1)).await;
        let res = session_task
            .await
            .expect("session task must not panic on data lane write timeout");
        assert!(res.is_ok());

        let worker_after = registry.get_worker(worker_id).await.unwrap();
        assert_eq!(
            worker_after.status,
            crate::registry::WorkerStatus::Disconnected,
            "worker session must be marked Disconnected after data lane write timeout"
        );
        // `handle_worker_disconnect_with_broadcast` fails the running task over with
        // `immediate_reschedule = false`, unassigning the dead worker and moving the task into
        // `Retrying` with the data-lane timeout recorded in `retry_history`.
        let task_after = queue.get_task(&task_id).await.unwrap();
        assert_eq!(
            task_after.state,
            TaskState::Retrying,
            "failover sweep must transition the session's in-flight task out of Running when data lane write times out"
        );
        assert_eq!(task_after.assigned_worker_id, None);
        assert_eq!(task_after.retry_count, 1);
        assert_eq!(task_after.failover_count, 1);
        let history = queue.get_retry_history(&task_id).await.unwrap();
        assert_eq!(history.len(), 1);
        assert!(
            history[0]
                .reason
                .contains("Data stream socket error: I/O error: data lane write timed out"),
            "expected disconnect reason from LaneKind::Data error path, got: {}",
            history[0].reason
        );
    }

    #[tokio::test]
    async fn tier5_wire_register_strips_all_master_reserved_tags() {
        use rusty_grid_core::protocol::ProtocolCapabilities;

        // 1. Current-protocol (v11) peer: strips opt:*, speed:*, proto:*, state:*, id:*, link:*,
        //    feat:*, while preserving ext:32770, slots:4, and user:legit.
        let (ctrl_master, ctrl_worker) = tokio::io::duplex(64 * 1024);
        let (data_master, _data_worker) = tokio::io::duplex(64 * 1024);
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);
        let temp = tempfile::tempdir().unwrap();
        let blob_store = BlobStore::open(&BlobStoreConfig::new(
            temp.path().join("blobs"),
            DEFAULT_BLOB_STORE_MAX_BYTES,
        ))
        .unwrap();

        let handle = spawn_test_multiplexed_session(
            ctrl_master,
            data_master,
            registry.clone(),
            queue.clone(),
            notify.clone(),
            waiters.clone(),
            stop_rx,
            Some(Arc::clone(&blob_store)),
        );

        let worker_id = Uuid::new_v4();
        let victim_id = Uuid::new_v4();
        let mut caps = WorkerCapabilities::new("spoof-wire-worker", 4, 4096, false, false, None);
        caps.tags = vec![
            "opt:repeatable".into(),
            "speed:0.01".into(),
            "proto:99".into(),
            "state:disconnected".into(),
            format!("id:{victim_id}"),
            "link:Relay (DERP):999.0ms".into(),
            "feat:workspaces".into(),
            "ext:32770".into(),
            "slots:4".into(),
            "user:legit".into(),
        ];

        let mut worker_transport = MessageTransport::with_codec(ctrl_worker, WireCodec::Json);
        worker_transport
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: caps.clone(),
                protocol_version: rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::empty(),
            })
            .await
            .unwrap();

        let ack = worker_transport.recv_msg::<MasterMessage>().await.unwrap();
        assert!(matches!(
            ack,
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));

        let stored = registry
            .get_worker(worker_id)
            .await
            .expect("worker registered");
        for forbidden in [
            "opt:", "speed:", "proto:99", "state:", "id:", "link:", "feat:",
        ] {
            assert!(
                !stored
                    .capabilities
                    .tags
                    .iter()
                    .any(|t| t.starts_with(forbidden)),
                "forged prefix `{forbidden}` survived Register sanitization: {:?}",
                stored.capabilities.tags
            );
        }
        assert!(stored.capabilities.tags.iter().any(|t| t == "ext:32770"));
        assert!(stored.capabilities.tags.iter().any(|t| t == "slots:4"));
        assert!(stored.capabilities.tags.iter().any(|t| t == "user:legit"));
        assert!(stored.capabilities.tags.iter().any(|t| {
            t == &format!(
                "proto:{}",
                rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
            )
        }));

        let _ = stop_tx.send(true);
        let _ = handle.await;

        // 2. Minimum compatible peer (`PROTOCOL_VERSION_MIN_COMPATIBLE` = v10): strips
        //    `opt:*`, `speed:*`, `proto:*`, `state:*`, `id:*`, `link:*`, `feat:*`, while
        //    preserving `ext:32770` (since v10 >= EXTENSION_PROTOCOL_VERSION), `slots:4`, and
        //    `user:legit`, and stamps `proto:<min_compatible>`.
        let (ctrl_master_min, ctrl_worker_min) = tokio::io::duplex(64 * 1024);
        let (data_master_min, _data_worker_min) = tokio::io::duplex(64 * 1024);
        let (stop_tx_min, stop_rx_min) = watch::channel(false);
        let pre_auth_min = PreAuthSession::new_multiplexed(
            ctrl_master_min,
            data_master_min,
            SocketAddr::from(([127, 0, 0, 1], 55_001)),
            WireCodec::Json,
            #[cfg(feature = "p2p")]
            None,
            #[cfg(feature = "p2p")]
            None,
        );
        let reg_min = registry.clone();
        let q_min = queue.clone();
        let n_min = notify.clone();
        let w_min = waiters.clone();
        let b_min = Arc::clone(&blob_store);
        let handle_min = tokio::spawn(async move {
            WorkerSession::run_connection(
                pre_auth_min,
                reg_min,
                q_min,
                n_min,
                w_min,
                10,
                Duration::from_secs(5),
                stop_rx_min,
                None,
                WireCodec::Json,
                None,
                MasterAuthContext::default(),
                None,
                Some(b_min),
                None,
                #[cfg(feature = "dashboard")]
                None,
            )
            .await
        });

        let wid_min = Uuid::new_v4();
        let mut wt_min = MessageTransport::with_codec(ctrl_worker_min, WireCodec::Json);
        wt_min
            .send_msg(&WorkerMessage::Register {
                worker_id: wid_min,
                capabilities: caps,
                protocol_version: rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE,
                features: ProtocolCapabilities::empty(),
            })
            .await
            .unwrap();
        let ack_min = wt_min.recv_msg::<MasterMessage>().await.unwrap();
        assert!(matches!(
            ack_min,
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));
        let stored_min = registry
            .get_worker(wid_min)
            .await
            .expect("min compatible worker registered");
        for forbidden in [
            "opt:", "speed:", "proto:99", "state:", "id:", "link:", "feat:",
        ] {
            assert!(
                !stored_min
                    .capabilities
                    .tags
                    .iter()
                    .any(|t| t.starts_with(forbidden)),
                "min-compatible forged prefix `{forbidden}` survived Register sanitization: {:?}",
                stored_min.capabilities.tags
            );
        }
        assert!(stored_min
            .capabilities
            .tags
            .iter()
            .any(|t| t == "ext:32770"));
        assert!(stored_min.capabilities.tags.iter().any(|t| t == "slots:4"));
        assert!(stored_min
            .capabilities
            .tags
            .iter()
            .any(|t| t == "user:legit"));
        assert!(stored_min.capabilities.tags.iter().any(|t| {
            t == &format!(
                "proto:{}",
                rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE
            )
        }));

        let _ = stop_tx_min.send(true);
        let _ = handle_min.await;
    }

    #[tokio::test]
    async fn test_worker_session_run_entry_sends_shutdown_when_already_signaled() {
        use rusty_grid_core::protocol::ProtocolCapabilities;

        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));

        let (stop_tx, stop_rx) = watch::channel(false);
        stop_tx.send(true).unwrap();

        // 1. Single-stream (TCP) transport: clone `stop_rx` AFTER `stop_tx.send(true)` so `true`
        //    is already marked as seen by the cloned `watch::Receiver`.
        let (single_master, single_worker) = tokio::io::duplex(64 * 1024);
        let single_pre_auth = PreAuthSession::new_single(
            single_master,
            SocketAddr::from(([127, 0, 0, 1], 55_100)),
            WireCodec::Json,
            1,
            #[cfg(feature = "p2p")]
            None,
            #[cfg(feature = "p2p")]
            None,
        );
        let single_handle = tokio::spawn({
            let reg = registry.clone();
            let q = queue.clone();
            let n = Arc::clone(&notify);
            let w = Arc::clone(&waiters);
            let conn_stop_rx = stop_rx.clone();
            async move {
                WorkerSession::run_connection(
                    single_pre_auth,
                    reg,
                    q,
                    n,
                    w,
                    10,
                    Duration::from_secs(5),
                    conn_stop_rx,
                    None,
                    WireCodec::Json,
                    None,
                    MasterAuthContext::default(),
                    None,
                    None,
                    None,
                    #[cfg(feature = "dashboard")]
                    None,
                )
                .await
            }
        });

        let wid_single = Uuid::new_v4();
        let mut wt_single = MessageTransport::with_codec(single_worker, WireCodec::Json);
        wt_single
            .send_msg(&WorkerMessage::Register {
                worker_id: wid_single,
                capabilities: WorkerCapabilities::new("single-shut", 2, 2048, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        let ack_single = tokio::time::timeout(
            Duration::from_secs(2),
            wt_single.recv_msg::<MasterMessage>(),
        )
        .await
        .expect("single RegisterAck timeout")
        .unwrap();
        assert!(matches!(
            ack_single,
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));
        let shut_single = tokio::time::timeout(
            Duration::from_secs(2),
            wt_single.recv_msg::<MasterMessage>(),
        )
        .await
        .expect("single Shutdown timeout")
        .unwrap();
        assert!(
            matches!(shut_single, Some(MasterMessage::Shutdown { .. })),
            "single transport must receive MasterMessage::Shutdown on entry when shutdown_rx is already true, got {shut_single:?}"
        );
        let res_single = tokio::time::timeout(Duration::from_secs(2), single_handle)
            .await
            .expect("single session exit timeout")
            .unwrap();
        assert!(res_single.is_ok());
        assert_eq!(
            registry.get_worker(wid_single).await.unwrap().status,
            crate::registry::WorkerStatus::Disconnected
        );

        // 2. Multiplexed (QUIC) transport: same pre-signaled `stop_rx.clone()`.
        let (ctrl_master, ctrl_worker) = tokio::io::duplex(64 * 1024);
        let (data_master, _data_worker) = tokio::io::duplex(64 * 1024);
        let mux_handle = spawn_test_multiplexed_session(
            ctrl_master,
            data_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&notify),
            Arc::clone(&waiters),
            stop_rx.clone(),
            None,
        );

        let wid_mux = Uuid::new_v4();
        let mut wt_mux = MessageTransport::with_codec(ctrl_worker, WireCodec::Bincode);
        wt_mux
            .send_msg(&WorkerMessage::Register {
                worker_id: wid_mux,
                capabilities: WorkerCapabilities::new("mux-shut", 2, 2048, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        let ack_mux =
            tokio::time::timeout(Duration::from_secs(2), wt_mux.recv_msg::<MasterMessage>())
                .await
                .expect("mux RegisterAck timeout")
                .unwrap();
        assert!(matches!(
            ack_mux,
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));
        let shut_mux =
            tokio::time::timeout(Duration::from_secs(2), wt_mux.recv_msg::<MasterMessage>())
                .await
                .expect("mux Shutdown timeout")
                .unwrap();
        assert!(
            matches!(shut_mux, Some(MasterMessage::Shutdown { .. })),
            "multiplexed transport must receive MasterMessage::Shutdown on entry when shutdown_rx is already true, got {shut_mux:?}"
        );
        let res_mux = tokio::time::timeout(Duration::from_secs(2), mux_handle)
            .await
            .expect("mux session exit timeout")
            .unwrap();
        assert!(res_mux.is_ok());
        assert_eq!(
            registry.get_worker(wid_mux).await.unwrap().status,
            crate::registry::WorkerStatus::Disconnected
        );
    }

    #[tokio::test]
    async fn register_preserves_opt_unified_vram_and_strips_forged_opt_tags() {
        use rusty_grid_core::placement::{OPT_UNIFIED_VRAM_TAG, OPT_USABLE_VRAM_MB_PREFIX};
        use rusty_grid_core::protocol::ProtocolCapabilities;

        let (ctrl_master, ctrl_worker) = tokio::io::duplex(64 * 1024);
        let (data_master, _data_worker) = tokio::io::duplex(64 * 1024);
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);
        let blob_dir = tempfile::tempdir().unwrap();
        let blob_store = BlobStore::open(&BlobStoreConfig::new(
            blob_dir.path().join("blobs"),
            DEFAULT_BLOB_STORE_MAX_BYTES,
        ))
        .unwrap();

        let mut worker_transport = MessageTransport::with_codec(ctrl_worker, WireCodec::Json);
        let reg_clone = registry.clone();
        let handle = spawn_test_multiplexed_session(
            ctrl_master,
            data_master,
            reg_clone,
            queue,
            notify,
            waiters,
            stop_rx,
            Some(blob_store),
        );

        let worker_id = Uuid::new_v4();
        let caps = WorkerCapabilities::new("mac-metal", 10, 32_768, true, false, None)
            .with_vram_mb(Some(25_559))
            .with_tags(vec![
                OPT_UNIFIED_VRAM_TAG.to_string(),
                format!("{OPT_USABLE_VRAM_MB_PREFIX}99999"),
                "opt:repeatable".to_string(),
                "slots:4".to_string(),
            ]);
        worker_transport
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: caps,
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();

        let ack = worker_transport.recv_msg::<MasterMessage>().await.unwrap();
        assert!(matches!(
            ack,
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));

        let stored = registry
            .get_worker(worker_id)
            .await
            .expect("worker registered");
        assert!(
            stored
                .capabilities
                .tags
                .iter()
                .any(|t| t == OPT_UNIFIED_VRAM_TAG),
            "opt:unified-vram must survive Register sanitization: {:?}",
            stored.capabilities.tags
        );
        assert!(
            !stored
                .capabilities
                .tags
                .iter()
                .any(|t| t.starts_with(OPT_USABLE_VRAM_MB_PREFIX) || t == "opt:repeatable"),
            "forged opt:* tags must be stripped: {:?}",
            stored.capabilities.tags
        );

        registry
            .record_heartbeat_session(&worker_id, 0, 1001, 10.0, 8_192, Some(stored.session_id))
            .await
            .unwrap();
        let updated = registry
            .get_worker(worker_id)
            .await
            .expect("worker after heartbeat");
        assert_eq!(updated.usable_vram_mb(), Some(8_192));

        let _ = stop_tx.send(true);
        let _ = handle.await;
    }

    #[test]
    fn lane_kind_messages_data_size_estimates_and_pending_data_buffer_caps() {
        let eof_err = ProtocolError::UnexpectedEof;
        assert_eq!(LaneKind::Unified.eof_reason(), "TCP connection EOF");
        assert_eq!(LaneKind::Control.eof_reason(), "Control stream EOF");
        assert_eq!(LaneKind::Data.eof_reason(), "Data stream EOF");
        assert!(LaneKind::Unified
            .error_reason(&eof_err)
            .starts_with("Inbound socket error:"));
        assert!(LaneKind::Control
            .error_reason(&eof_err)
            .starts_with("Control stream socket error:"));
        assert!(LaneKind::Data
            .error_reason(&eof_err)
            .starts_with("Data stream socket error:"));
        assert_eq!(LaneKind::Unified.cleanup_reason(), "Connection terminated");
        assert_eq!(
            LaneKind::Control.cleanup_reason(),
            "Multiplexed connection terminated"
        );
        assert_eq!(
            LaneKind::Data.cleanup_reason(),
            "Multiplexed connection terminated"
        );

        let id = BlobId::of(b"estimate");
        assert_eq!(
            estimate_data_message_bytes(&MasterMessage::BlobReply {
                request_id: 1,
                reply: BlobReply::Chunk {
                    id,
                    offset: 0,
                    total_size: 12,
                    data: rusty_grid_core::task::Bytes::from(vec![0u8; 12]),
                },
            }),
            12
        );
        assert_eq!(
            estimate_data_message_bytes(&MasterMessage::BlobReply {
                request_id: 2,
                reply: BlobReply::Missing { ids: vec![id, id] },
            }),
            2 * std::mem::size_of::<BlobId>()
        );
        assert_eq!(
            estimate_data_message_bytes(&MasterMessage::BlobReply {
                request_id: 3,
                reply: BlobReply::Failed {
                    message: "denied".into(),
                },
            }),
            6
        );
        assert_eq!(
            estimate_data_message_bytes(&MasterMessage::BlobReply {
                request_id: 4,
                reply: BlobReply::Written {
                    id,
                    received: 10,
                    complete: true,
                },
            }),
            ESTIMATED_DATA_MESSAGE_BYTES
        );
        assert_eq!(
            estimate_data_message_bytes(&MasterMessage::BlobReply {
                request_id: 5,
                reply: BlobReply::NotFound { id },
            }),
            ESTIMATED_DATA_MESSAGE_BYTES
        );
        assert_eq!(
            estimate_data_message_bytes(&MasterMessage::HeartbeatAck { timestamp: 1 }),
            ESTIMATED_DATA_MESSAGE_BYTES
        );

        // PendingDataBuffer enforces message-count and byte caps while tracking high-water marks.
        let stats = Arc::new(RouterBacklogStats::default());
        let mut buf = PendingDataBuffer::new(Arc::clone(&stats));
        assert!(buf.is_empty());
        assert!(!buf.is_at_cap());
        // An empty buffer accepts even a single oversized message, then marks itself at cap.
        assert!(buf.fits(MAX_PENDING_DATA_BYTES + 1));
        buf.push_back(
            MasterMessage::HeartbeatAck { timestamp: 1 },
            MAX_PENDING_DATA_BYTES,
        );
        assert!(!buf.is_empty());
        assert!(buf.is_at_cap());
        assert!(!buf.fits(1));
        assert_eq!(stats.pending_messages(), 1);
        assert_eq!(stats.pending_bytes(), MAX_PENDING_DATA_BYTES);
        assert_eq!(stats.max_pending_messages(), 1);
        assert_eq!(stats.max_pending_bytes(), MAX_PENDING_DATA_BYTES);
        assert!(buf.pop_front().is_some());
        assert!(buf.is_empty());
        assert_eq!(stats.pending_messages(), 0);
        assert_eq!(stats.pending_bytes(), 0);
        assert_eq!(stats.max_pending_bytes(), MAX_PENDING_DATA_BYTES);

        // Message-count cap at MAX_PENDING_DATA_MESSAGES.
        for i in 0..MAX_PENDING_DATA_MESSAGES {
            assert!(buf.fits(1));
            buf.push_back(
                MasterMessage::HeartbeatAck {
                    timestamp: i as u64,
                },
                1,
            );
        }
        assert!(buf.is_at_cap());
        assert!(!buf.fits(1));
        assert_eq!(stats.max_pending_messages(), MAX_PENDING_DATA_MESSAGES);
    }

    #[tokio::test]
    async fn session_control_lane_heartbeat_revive_mismatch_claim_role_and_graceful_disconnect() {
        let (ctrl_worker, ctrl_master) = tokio::io::duplex(64 * 1024);
        let (_data_worker, data_master) = tokio::io::duplex(64 * 1024);

        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (_stop_tx, stop_rx) = watch::channel(false);

        let handle = spawn_test_multiplexed_session(
            ctrl_master,
            data_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&notify),
            waiters,
            stop_rx,
            None,
        );

        let mut ctrl = MessageTransport::with_codec(ctrl_worker, WireCodec::Bincode);
        let worker_id = Uuid::new_v4();
        ctrl.send_msg(&WorkerMessage::Register {
            worker_id,
            capabilities: WorkerCapabilities::new("ctrl-test", 4, 8192, false, false, None),
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::empty(),
        })
        .await
        .unwrap();
        assert!(matches!(
            ctrl.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));

        // Heartbeat with wrong worker_id is ignored (no ack); matching worker_id gets HeartbeatAck.
        ctrl.send_msg(&WorkerMessage::Heartbeat {
            worker_id: Uuid::new_v4(),
            timestamp: 111,
            active_tasks: 0,
            cpu_usage_pct: 5.0,
            ram_available_mb: 4096,
        })
        .await
        .unwrap();
        ctrl.send_msg(&WorkerMessage::Heartbeat {
            worker_id,
            timestamp: 777,
            active_tasks: 0,
            cpu_usage_pct: 5.0,
            ram_available_mb: 4096,
        })
        .await
        .unwrap();
        assert!(matches!(
            ctrl.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::HeartbeatAck { timestamp: 777 })
        ));

        // Mark worker Disconnected as if reaped, then send a live Heartbeat -> revives worker!
        assert!(registry.mark_disconnected(&worker_id).await.unwrap());
        assert_eq!(
            registry.get_worker(worker_id).await.unwrap().status,
            crate::WorkerStatus::Disconnected
        );
        ctrl.send_msg(&WorkerMessage::Heartbeat {
            worker_id,
            timestamp: 888,
            active_tasks: 0,
            cpu_usage_pct: 10.0,
            ram_available_mb: 4096,
        })
        .await
        .unwrap();
        assert!(matches!(
            ctrl.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::HeartbeatAck { timestamp: 888 })
        ));
        assert_eq!(
            registry.get_worker(worker_id).await.unwrap().status,
            crate::WorkerStatus::Connected
        );

        // ClaimMasterRole receives RoleHandoverAck { accepted: false, .. }.
        let ticket = MasterLeaseTicket::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            1,
            100,
            LEASE_VALIDITY_DURATION_MS,
        );
        ctrl.send_msg(&WorkerMessage::ClaimMasterRole { ticket })
            .await
            .unwrap();
        assert!(matches!(
            ctrl.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RoleHandoverAck {
                accepted: false,
                ..
            })
        ));

        // Assign a task to this session, then send Disconnecting -> task is evacuated and session exits.
        let session_id = registry.get_worker(worker_id).await.unwrap().session_id;
        let task = rusty_grid_core::task::Task::new(
            rusty_grid_core::task::TaskSpec::new_command("echo", vec!["evac".into()]),
            rusty_grid_core::task::TaskRequirements::generic(1, 60),
        );
        let task_id = queue.submit(task).await.unwrap();
        queue
            .schedule_tasks_batch_in_sessions(&[(task_id, worker_id, session_id)])
            .await;

        ctrl.send_msg(&WorkerMessage::Disconnecting {
            worker_id,
            reason: "planned maintenance".into(),
        })
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("session must exit after Disconnecting")
            .expect("session task must not panic")
            .expect("graceful disconnect returns Ok");
        assert_eq!(
            registry.get_worker(worker_id).await.unwrap().status,
            crate::WorkerStatus::Disconnected
        );
        let info = queue.get_task(&task_id).await.unwrap();
        assert!(
            matches!(info.state, TaskState::Queued | TaskState::Retrying),
            "evacuated task must return to queue, got {:?}",
            info.state
        );
    }

    #[tokio::test]
    async fn session_resume_mismatch_disconnects_and_stale_task_triggers_cancel() {
        // Part A: ResumeSession with mismatched worker_id terminates the session and marks Disconnected.
        let (ctrl_worker_a, ctrl_master_a) = tokio::io::duplex(64 * 1024);
        let (_data_worker_a, data_master_a) = tokio::io::duplex(64 * 1024);
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (_stop_tx_a, stop_rx_a) = watch::channel(false);

        let handle_a = spawn_test_multiplexed_session(
            ctrl_master_a,
            data_master_a,
            registry.clone(),
            queue.clone(),
            Arc::clone(&notify),
            Arc::clone(&waiters),
            stop_rx_a,
            None,
        );

        let mut ctrl_a = MessageTransport::with_codec(ctrl_worker_a, WireCodec::Bincode);
        let wid_a = Uuid::new_v4();
        ctrl_a
            .send_msg(&WorkerMessage::Register {
                worker_id: wid_a,
                capabilities: WorkerCapabilities::new("resume-a", 4, 8192, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::SESSION_RESUME,
            })
            .await
            .unwrap();
        assert!(matches!(
            ctrl_a.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));
        ctrl_a
            .send_msg(&WorkerMessage::ResumeSession {
                worker_id: Uuid::new_v4(),
                running: Vec::new(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle_a)
            .await
            .expect("session must exit on mismatched ResumeSession worker_id")
            .expect("session task must not panic")
            .expect("session closes cleanly");
        assert_eq!(
            registry.get_worker(wid_a).await.unwrap().status,
            crate::WorkerStatus::Disconnected
        );

        // Part B: ResumeSession reporting an unknown/stale task triggers CancelTask on the data lane.
        let (ctrl_worker_b, ctrl_master_b) = tokio::io::duplex(64 * 1024);
        let (data_worker_b, data_master_b) = tokio::io::duplex(64 * 1024);
        let (stop_tx_b, stop_rx_b) = watch::channel(false);

        let handle_b = spawn_test_multiplexed_session(
            ctrl_master_b,
            data_master_b,
            registry.clone(),
            queue.clone(),
            Arc::clone(&notify),
            waiters,
            stop_rx_b,
            None,
        );

        let mut ctrl_b = MessageTransport::with_codec(ctrl_worker_b, WireCodec::Bincode);
        let mut data_b = MessageTransport::with_codec(data_worker_b, WireCodec::Bincode);
        let wid_b = Uuid::new_v4();
        ctrl_b
            .send_msg(&WorkerMessage::Register {
                worker_id: wid_b,
                capabilities: WorkerCapabilities::new("resume-b", 4, 8192, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::SESSION_RESUME,
            })
            .await
            .unwrap();
        assert!(matches!(
            ctrl_b.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));

        let stale_tid = rusty_grid_core::task::TaskId::new();
        ctrl_b
            .send_msg(&WorkerMessage::ResumeSession {
                worker_id: wid_b,
                running: vec![stale_tid],
            })
            .await
            .unwrap();

        match tokio::time::timeout(Duration::from_secs(5), data_b.recv_msg::<MasterMessage>())
            .await
            .expect("CancelTask for stale resumed task must arrive on data lane")
            .unwrap()
        {
            Some(MasterMessage::CancelTask { task_id, reason }) => {
                assert_eq!(task_id, stale_tid);
                assert_eq!(
                    reason.as_deref(),
                    Some("Task is no longer assigned to this worker")
                );
            }
            other => panic!("expected CancelTask for stale task, got {other:?}"),
        }

        let _ = stop_tx_b.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle_b).await;
    }

    #[test]
    fn sched6_d1_lane_disconnect_cause_classification() {
        assert_eq!(
            LaneKind::Unified.eof_disconnect_cause(),
            DisconnectCause::Closed
        );
        assert_eq!(
            LaneKind::Control.eof_disconnect_cause(),
            DisconnectCause::Silent
        );
        assert_eq!(
            LaneKind::Data.eof_disconnect_cause(),
            DisconnectCause::Silent
        );

        for err in [
            ProtocolError::UnexpectedEof,
            ProtocolError::ConnectionClosed,
            ProtocolError::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
            ProtocolError::Io(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)),
            ProtocolError::Io(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
            ProtocolError::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
        ] {
            assert_eq!(
                LaneKind::Unified.error_disconnect_cause(&err),
                DisconnectCause::Closed,
                "expected Closed on Unified for {err:?}"
            );
            assert_eq!(
                LaneKind::Control.error_disconnect_cause(&err),
                DisconnectCause::Silent,
                "QUIC Control lane must stay Silent for {err:?}"
            );
            assert_eq!(
                LaneKind::Data.error_disconnect_cause(&err),
                DisconnectCause::Silent,
                "QUIC Data lane must stay Silent for {err:?}"
            );
        }

        for err in [
            ProtocolError::Violation("AEAD integrity check failed".into()),
            ProtocolError::InvalidFormatTag(0x99),
            ProtocolError::FrameTooLarge { size: 99, max: 10 },
            ProtocolError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
            ProtocolError::Io(std::io::Error::other("write failed")),
        ] {
            assert_eq!(
                LaneKind::Unified.error_disconnect_cause(&err),
                DisconnectCause::Silent,
                "expected Silent on Unified for {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn sched6_single_lane_eof_uses_closed_hold_and_multiplexed_eof_uses_full_hold() {
        let full_hold = Duration::from_secs(30);
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        queue.set_session_resume_hold(full_hold).await;
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);

        // 1. Single-stream TCP session closing with EOF gets the 12 s closed-connection cap.
        let (s_master, s_worker) = tokio::io::duplex(64 * 1024);
        let pre_auth = PreAuthSession::new_single(
            s_master,
            SocketAddr::from(([127, 0, 0, 1], 55_101)),
            WireCodec::Bincode,
            4,
            #[cfg(feature = "p2p")]
            None,
            #[cfg(feature = "p2p")]
            None,
        );
        let single_task = tokio::spawn({
            let registry = registry.clone();
            let queue = queue.clone();
            let scheduler_notify = Arc::clone(&scheduler_notify);
            let waiters = Arc::clone(&waiters);
            let stop_rx = stop_rx.clone();
            async move {
                WorkerSession::run_connection(
                    pre_auth,
                    registry,
                    queue,
                    scheduler_notify,
                    waiters,
                    10,
                    Duration::from_secs(5),
                    stop_rx,
                    None,
                    WireCodec::Bincode,
                    None,
                    MasterAuthContext::default(),
                    None,
                    None,
                    None,
                    #[cfg(feature = "dashboard")]
                    None,
                )
                .await
            }
        });

        let mut single_cli = MessageTransport::new(s_worker);
        let w_tcp = Uuid::new_v4();
        single_cli
            .send_msg(&WorkerMessage::Register {
                worker_id: w_tcp,
                capabilities: WorkerCapabilities::new("tcp-w", 2, 1024, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        assert!(matches!(
            single_cli.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));
        let tcp_session_id = registry.get_worker(w_tcp).await.unwrap().session_id;
        let tcp_tid = queue
            .submit(Task::new(
                TaskSpec::new_command("echo", vec!["tcp".into()]),
                TaskRequirements::generic(1, 64),
            ))
            .await
            .unwrap();
        queue
            .schedule_tasks_batch_in_sessions(&[(tcp_tid, w_tcp, tcp_session_id)])
            .await;
        queue.mark_running(&tcp_tid, w_tcp).await.unwrap();

        let before_tcp = std::time::Instant::now();
        drop(single_cli);
        let _ = tokio::time::timeout(Duration::from_secs(5), single_task).await;
        let after_tcp = std::time::Instant::now();

        let (_, tcp_until) = queue
            .task_adoptable_by(&tcp_tid)
            .await
            .expect("TCP EOF task must be held");
        assert!(
            tcp_until >= before_tcp + crate::queue::CLOSED_CONNECTION_HOLD
                && tcp_until <= after_tcp + crate::queue::CLOSED_CONNECTION_HOLD,
            "TCP EOF must cap hold at 12 s, got {:?}",
            tcp_until.saturating_duration_since(before_tcp)
        );

        // 2. Multiplexed (QUIC-shaped) session closing with EOF keeps the full 30 s hold.
        let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
        let (d_master, d_worker) = tokio::io::duplex(64 * 1024);
        let mux_task = spawn_test_multiplexed_session(
            c_master,
            d_master,
            registry.clone(),
            queue.clone(),
            Arc::clone(&scheduler_notify),
            Arc::clone(&waiters),
            stop_rx,
            None,
        );
        let mut mux_ctrl = MessageTransport::new(c_worker);
        let _mux_data = MessageTransport::new(d_worker);
        let w_quic = Uuid::new_v4();
        mux_ctrl
            .send_msg(&WorkerMessage::Register {
                worker_id: w_quic,
                capabilities: WorkerCapabilities::new("quic-w", 2, 1024, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        assert!(matches!(
            mux_ctrl.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));
        let quic_session_id = registry.get_worker(w_quic).await.unwrap().session_id;
        let quic_tid = queue
            .submit(Task::new(
                TaskSpec::new_command("echo", vec!["quic".into()]),
                TaskRequirements::generic(1, 64),
            ))
            .await
            .unwrap();
        queue
            .schedule_tasks_batch_in_sessions(&[(quic_tid, w_quic, quic_session_id)])
            .await;
        queue.mark_running(&quic_tid, w_quic).await.unwrap();

        let before_quic = std::time::Instant::now();
        drop(mux_ctrl);
        let _ = tokio::time::timeout(Duration::from_secs(5), mux_task).await;
        let after_quic = std::time::Instant::now();

        let (_, quic_until) = queue
            .task_adoptable_by(&quic_tid)
            .await
            .expect("QUIC EOF task must be held");
        assert!(
            quic_until >= before_quic + full_hold && quic_until <= after_quic + full_hold,
            "QUIC EOF must keep full 30 s hold, got {:?}",
            quic_until.saturating_duration_since(before_quic)
        );

        let _ = stop_tx.send(true);
    }

    /// Deterministic write gate for NET-11 D1 tests: parks the writer inside `poll_write`
    /// without timers or timing assertions until released by the test.
    struct HoldGate {
        held: std::sync::atomic::AtomicBool,
        parked_tx: watch::Sender<bool>,
        waker: std::sync::Mutex<Option<std::task::Waker>>,
    }

    impl HoldGate {
        fn new(held: bool) -> Arc<Self> {
            let (parked_tx, _) = watch::channel(false);
            Arc::new(Self {
                held: std::sync::atomic::AtomicBool::new(held),
                parked_tx,
                waker: std::sync::Mutex::new(None),
            })
        }

        fn hold(&self) {
            let _ = self.parked_tx.send(false);
            self.held.store(true, Ordering::SeqCst);
        }

        fn release(&self) {
            self.held.store(false, Ordering::SeqCst);
            let _ = self.parked_tx.send(false);
            if let Some(w) = self.waker.lock().unwrap().take() {
                w.wake();
            }
        }

        async fn wait_parked(&self) {
            let mut rx = self.parked_tx.subscribe();
            let _ = rx.wait_for(|&p| p).await;
        }
    }

    struct HoldableStream {
        inner: tokio::io::DuplexStream,
        gate: Arc<HoldGate>,
    }

    impl AsyncRead for HoldableStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for HoldableStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.gate.held.load(Ordering::SeqCst) {
                *self.gate.waker.lock().unwrap() = Some(cx.waker().clone());
                if self.gate.held.load(Ordering::SeqCst) {
                    let _ = self.gate.parked_tx.send(true);
                    return std::task::Poll::Pending;
                }
            }
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn test_net11_tcp_task_and_cancel_go_ahead_of_16_queued_blob_replies() {
        let (master_raw, worker_raw) = tokio::io::duplex(256 * 1024);
        let gate = HoldGate::new(true);
        let rx_clock = RxClock::new();
        let transport = MessageTransport::with_codec(
            StampedStream::new(
                HoldableStream {
                    inner: master_raw,
                    gate: Arc::clone(&gate),
                },
                rx_clock,
            ),
            WireCodec::Bincode,
        );
        let (writer, _reader) = transport.split();
        let (outbound_tx, outbound_rx) = mpsc::channel(128);
        let (blob_outbound_tx, blob_outbound_rx) = mpsc::channel(BLOB_OUTBOUND_QUEUE_CAPACITY);
        let err_ctx = OutboundErrorContext {
            registry: WorkerRegistry::new(),
            queue: TaskQueue::new(),
            scheduler_notify: Arc::new(tokio::sync::Notify::new()),
            waiters: Arc::new(RwLock::new(HashMap::new())),
            worker_id: Uuid::new_v4(),
            session_id: 1,
            blob_store: None,
            #[cfg(feature = "dashboard")]
            broadcast_tx: None,
        };
        let (_ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let writer_task = tokio::spawn(single_writer_loop(
            writer,
            ctrl_rx,
            outbound_rx,
            blob_outbound_rx,
            None,
            err_ctx,
        ));
        let mut peer = MessageTransport::with_codec(worker_raw, WireCodec::Bincode);

        let blob_id = BlobId::of(b"net11-tcp-blob");
        let make_chunk = |req_id: u64| MasterMessage::BlobReply {
            request_id: req_id,
            reply: BlobReply::Chunk {
                id: blob_id,
                offset: req_id * 1024,
                total_size: 17 * 1024,
                data: Bytes::from(vec![0x5Au8; 1024]),
            },
        };

        // Chunk 0 enters `poll_write` and parks behind the hold gate.
        blob_outbound_tx.send(make_chunk(0)).await.unwrap();
        gate.wait_parked().await;

        // Queue 16 more chunks in `blob_outbound_tx`, then a task + its cancel + a heartbeat ack
        // on `outbound_tx`.
        for req_id in 1..=16_u64 {
            blob_outbound_tx.send(make_chunk(req_id)).await.unwrap();
        }
        let task = Task::new(
            TaskSpec::Command {
                program: "echo".into(),
                args: vec!["probe".into()],
                env: HashMap::new(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 64),
        );
        let task_id = task.id;
        outbound_tx
            .send(MasterMessage::AssignTask { task })
            .await
            .unwrap();
        outbound_tx
            .send(MasterMessage::CancelTask {
                task_id,
                reason: Some("cancel after assign".into()),
            })
            .await
            .unwrap();
        outbound_tx
            .send(MasterMessage::HeartbeatAck { timestamp: 777 })
            .await
            .unwrap();

        gate.release();

        let mut labels = Vec::new();
        for _ in 0..20 {
            let msg = peer
                .recv_msg::<MasterMessage>()
                .await
                .unwrap()
                .expect("frame");
            labels.push(match msg {
                MasterMessage::BlobReply { request_id, .. } => format!("blob:{request_id}"),
                MasterMessage::AssignTask { task } => {
                    assert_eq!(task.id, task_id);
                    "assign".to_string()
                }
                MasterMessage::CancelTask { task_id: cid, .. } => {
                    assert_eq!(cid, task_id);
                    "cancel".to_string()
                }
                MasterMessage::HeartbeatAck { timestamp } => format!("hb:{timestamp}"),
                other => panic!("unexpected frame: {other:?}"),
            });
        }

        let mut expected = vec![
            "blob:0".to_string(),
            "assign".to_string(),
            "cancel".to_string(),
            "hb:777".to_string(),
        ];
        for req_id in 1..=16_u64 {
            expected.push(format!("blob:{req_id}"));
        }
        assert_eq!(labels, expected);

        drop(outbound_tx);
        drop(blob_outbound_tx);
        let _ = writer_task.await;
    }

    #[tokio::test]
    async fn test_net11_quic_task_and_cancel_go_ahead_of_16_queued_blob_replies() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(&BlobStoreConfig::new(
            temp_dir.path().join("blobs"),
            DEFAULT_BLOB_STORE_MAX_BYTES,
        ))
        .unwrap();
        let payload = vec![0xA5u8; 4096];
        let blob_id = store.put(&payload).await.unwrap();

        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let waiters: WaiterMap = Arc::new(RwLock::new(HashMap::new()));
        let (stop_tx, stop_rx) = watch::channel(false);

        let (c_master, c_worker) = tokio::io::duplex(64 * 1024);
        let (d_master_raw, d_worker) = tokio::io::duplex(256 * 1024);
        let gate = HoldGate::new(false);
        let pre_auth = PreAuthSession::new_multiplexed(
            c_master,
            HoldableStream {
                inner: d_master_raw,
                gate: Arc::clone(&gate),
            },
            SocketAddr::from(([127, 0, 0, 1], 55_011)),
            WireCodec::Bincode,
            #[cfg(feature = "p2p")]
            None,
            #[cfg(feature = "p2p")]
            None,
        );
        let stats = pre_auth
            .router_backlog_stats()
            .expect("multiplexed session carries RouterBacklogStats");
        let session_task = tokio::spawn({
            let registry = registry.clone();
            let queue = queue.clone();
            let scheduler_notify = Arc::clone(&scheduler_notify);
            let waiters = Arc::clone(&waiters);
            let store = Arc::clone(&store);
            async move {
                WorkerSession::run_connection(
                    pre_auth,
                    registry,
                    queue,
                    scheduler_notify,
                    waiters,
                    10,
                    Duration::from_secs(5),
                    stop_rx,
                    None,
                    WireCodec::Bincode,
                    None,
                    MasterAuthContext::default(),
                    None,
                    Some(store),
                    None,
                    #[cfg(feature = "dashboard")]
                    None,
                )
                .await
            }
        });

        let mut mux_ctrl = MessageTransport::new(c_worker);
        let mut mux_data = MessageTransport::new(d_worker);
        let worker_id = Uuid::new_v4();
        mux_ctrl
            .send_msg(&WorkerMessage::Register {
                worker_id,
                capabilities: WorkerCapabilities::new(
                    "net11-quic-worker",
                    4,
                    4096,
                    false,
                    false,
                    None,
                ),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        assert!(matches!(
            mux_ctrl.recv_msg::<MasterMessage>().await.unwrap(),
            Some(MasterMessage::RegisterAck { accepted: true, .. })
        ));
        let session_id = registry.get_worker(worker_id).await.unwrap().session_id;
        let (outbound_tx, _) = registry
            .reserve_dispatch(&worker_id, session_id)
            .await
            .unwrap();

        // Hold data-lane writes, then request chunk 0 and wait until `data_writer_task` parks
        // inside `poll_write` on chunk 0.
        gate.hold();
        mux_data
            .send_msg(&WorkerMessage::BlobRequest {
                request_id: 0,
                request: BlobRequest::Read {
                    id: blob_id,
                    offset: 0,
                    max_len: 1024,
                },
            })
            .await
            .unwrap();
        gate.wait_parked().await;

        // Request 16 more chunks through the real `BlobService` -> `blob_outbound_rx` ->
        // `router_task` path and wait deterministically until all 16 have reached `blob_data_tx`
        // (1) + `PendingDataBuffer` (15).
        for req_id in 1..=16_u64 {
            mux_data
                .send_msg(&WorkerMessage::BlobRequest {
                    request_id: req_id,
                    request: BlobRequest::Read {
                        id: blob_id,
                        offset: 0,
                        max_len: 1024,
                    },
                })
                .await
                .unwrap();
        }
        while stats.pending_messages() < 16 - BLOB_DATA_OUT_CAPACITY {
            tokio::task::yield_now().await;
        }

        // Now queue `AssignTask` followed by `CancelTask` on `outbound_tx` behind the 16 chunks,
        // and wait until `router_task` has moved both into `task_data_tx`.
        let task = Task::new(
            TaskSpec::Command {
                program: "echo".into(),
                args: vec!["quic-probe".into()],
                env: HashMap::new(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 64),
        );
        let task_id = task.id;
        outbound_tx
            .send(MasterMessage::AssignTask { task })
            .await
            .unwrap();
        outbound_tx
            .send(MasterMessage::CancelTask {
                task_id,
                reason: Some("cancel after assign".into()),
            })
            .await
            .unwrap();
        while outbound_tx.capacity() < outbound_tx.max_capacity() {
            tokio::task::yield_now().await;
        }

        gate.release();

        let mut labels = Vec::new();
        for _ in 0..19 {
            let msg = mux_data
                .recv_msg::<MasterMessage>()
                .await
                .unwrap()
                .expect("data lane frame");
            labels.push(match msg {
                MasterMessage::BlobReply { request_id, .. } => format!("blob:{request_id}"),
                MasterMessage::AssignTask { task } => {
                    assert_eq!(task.id, task_id);
                    "assign".to_string()
                }
                MasterMessage::CancelTask { task_id: cid, .. } => {
                    assert_eq!(cid, task_id);
                    "cancel".to_string()
                }
                other => panic!("unexpected data lane frame: {other:?}"),
            });
        }

        let mut expected = vec![
            "blob:0".to_string(),
            "assign".to_string(),
            "cancel".to_string(),
        ];
        for req_id in 1..=16_u64 {
            expected.push(format!("blob:{req_id}"));
        }
        assert_eq!(labels, expected);

        let _ = stop_tx.send(true);
        session_task.abort();
    }

    #[test]
    fn test_pre_auth_is_p2p_matches_multiplexed_and_single_tcp() {
        let (s_master, _s_peer) = tokio::io::duplex(1024);
        let single_tcp = PreAuthSession::new_single(
            s_master,
            SocketAddr::from(([127, 0, 0, 1], 55_020)),
            WireCodec::Bincode,
            1,
            #[cfg(feature = "p2p")]
            None,
            #[cfg(feature = "p2p")]
            None,
        );
        assert!(!single_tcp.is_p2p());

        let (c_master, _c_peer) = tokio::io::duplex(1024);
        let (d_master, _d_peer) = tokio::io::duplex(1024);
        let mux = PreAuthSession::new_multiplexed(
            c_master,
            d_master,
            SocketAddr::from(([127, 0, 0, 1], 55_021)),
            WireCodec::Bincode,
            #[cfg(feature = "p2p")]
            None,
            #[cfg(feature = "p2p")]
            None,
        );
        assert!(mux.is_p2p());
    }
}
