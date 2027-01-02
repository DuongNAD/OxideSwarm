//! Lightweight authenticated signpost listener for a moved or mid-move master (design 0127 D5-D6).
//!
//! When a master's state directory has `handover.json` with `role: moved` (or during steps 4-5 of
//! `handover give`), this listener accepts TCP connections on the old grid port, performs the
//! normal OXS-AUTH v2/v3 cluster handshake with the cluster's identity, and answers every worker
//! registration and client request with the D6 refusal text.
//!
//! By design (D5), the signpost **never** starts a P2P iroh endpoint, UDP discovery beacon,
//! rendezvous registration, dashboard/Web UI, scheduler, reaper, or `TaskStore`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};
use uuid::Uuid;

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::handover::{
    format_moved_refusal, format_moving_refusal, now_unix_secs, HandoverError, HandoverRole,
    HandoverSeenWorkers, HandoverState,
};
use rusty_grid_core::noise_auth::{master_noise_key_path, HandshakePurpose, NodeKeypair};
use rusty_grid_core::protocol::{
    ClientResponse, InboundMessage, MasterMessage, MessageTransport, ProtocolCapabilities,
    WireCodec, PROTOCOL_VERSION_CURRENT,
};
use rusty_grid_core::transport::configure_tcp_stream;
use rusty_grid_core::{GridError, GridResult};

use crate::server::{
    authenticate_and_read_first_message, drain_refusal_stream, remove_port_file, write_port_file,
    AcceptBackoff, AuthMode, MasterAuthContext, MemberStore, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_MAX_PENDING_HANDSHAKES,
};

const SIGNPOST_REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const SEEN_WORKERS_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Operating mode of a [`SignpostServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignpostMode {
    /// Steps 4-5 of `handover give`: master stopped, transferring state, not yet committed.
    Moving,
    /// Committed move (step 7+ or restarted moved state directory): points peers to `moved_to`.
    Moved { epoch: u64, moved_to: Vec<String> },
}

impl SignpostMode {
    /// Formats and validates the refusal text answered to peers in this mode.
    pub fn refusal_text(&self) -> Result<String, HandoverError> {
        match self {
            Self::Moving => Ok(format_moving_refusal().to_string()),
            Self::Moved { epoch, moved_to } => format_moved_refusal(*epoch, moved_to),
        }
    }
}

/// Configuration for [`SignpostServer::spawn`].
#[derive(Debug, Clone)]
pub struct SignpostConfig {
    pub bind_addr: SocketAddr,
    pub state_dir: Option<PathBuf>,
    pub port_file: Option<PathBuf>,
    pub handshake_timeout_secs: u64,
    pub max_connections: usize,
    pub max_pending_handshakes: usize,
    pub wire_codec: WireCodec,
    pub cluster_secret: Option<ClusterSecret>,
    pub auth_mode: AuthMode,
    pub master_noise_key: Option<NodeKeypair>,
    pub members: Arc<MemberStore>,
    pub mode: SignpostMode,
}

impl SignpostConfig {
    /// Creates a signpost config listening on `bind_addr` with the given `mode`.
    pub fn new(bind_addr: SocketAddr, mode: SignpostMode) -> Self {
        Self {
            bind_addr,
            state_dir: None,
            port_file: None,
            handshake_timeout_secs: 5,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_pending_handshakes: DEFAULT_MAX_PENDING_HANDSHAKES,
            wire_codec: WireCodec::Bincode,
            cluster_secret: None,
            auth_mode: AuthMode::Both,
            master_noise_key: None,
            members: Arc::new(MemberStore::new()),
            mode,
        }
    }

    pub fn with_state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(dir.into());
        self
    }

    pub fn with_port_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.port_file = Some(path.into());
        self
    }

    pub fn with_handshake_timeout_secs(mut self, secs: u64) -> Self {
        self.handshake_timeout_secs = secs.max(1);
        self
    }

    pub fn with_wire_codec(mut self, codec: WireCodec) -> Self {
        self.wire_codec = codec;
        self
    }

    pub fn with_cluster_secret(mut self, secret: ClusterSecret) -> Self {
        self.cluster_secret = Some(secret);
        self
    }

    pub fn with_auth_mode(mut self, mode: AuthMode) -> Self {
        self.auth_mode = mode;
        self
    }

    pub fn with_master_noise_key(mut self, key: NodeKeypair) -> Self {
        self.master_noise_key = Some(key);
        self
    }

    pub fn with_members(mut self, members: Arc<MemberStore>) -> Self {
        self.members = members;
        self
    }

    /// Loads `handover.json`, `members.json`, and `master_noise.key` (read-only) from a moved
    /// state directory to build a [`SignpostConfig`] ready for [`SignpostServer::spawn`].
    pub fn from_moved_state_dir(
        bind_addr: SocketAddr,
        state_dir: &Path,
        cluster_secret: Option<ClusterSecret>,
        auth_mode: AuthMode,
    ) -> GridResult<Self> {
        let state = HandoverState::load(state_dir)
            .map_err(|e| GridError::Config(format!("Cannot load handover.json: {e}")))?;
        if state.role != HandoverRole::Moved {
            return Err(GridError::Config(format!(
                "Cannot start signpost on '{}': handover role is '{}' (expected 'moved')",
                state_dir.display(),
                state.role
            )));
        }
        let members = if auth_mode.allows_members() {
            let store = MemberStore::load_from_dir(Some(state_dir))?;
            store.set_auth_mode(auth_mode);
            Arc::new(store)
        } else {
            let store = MemberStore::new();
            store.set_auth_mode(auth_mode);
            Arc::new(store)
        };
        let master_noise_key = if auth_mode.allows_members() {
            if let Some(key_path) = master_noise_key_path(Some(state_dir)) {
                if key_path.is_file() {
                    Some(NodeKeypair::load_file(&key_path)?)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let mut cfg = Self::new(
            bind_addr,
            SignpostMode::Moved {
                epoch: state.epoch,
                moved_to: state.moved_to,
            },
        )
        .with_state_dir(state_dir)
        .with_auth_mode(auth_mode)
        .with_members(members);
        if let Some(secret) = cluster_secret {
            cfg = cfg.with_cluster_secret(secret);
        }
        if let Some(kp) = master_noise_key {
            cfg = cfg.with_master_noise_key(kp);
        }
        Ok(cfg)
    }
}

/// Handle to a running [`SignpostServer`].
pub struct SignpostHandle {
    local_addr: SocketAddr,
    refusal_text: Arc<RwLock<String>>,
    seen_workers: Arc<RwLock<HandoverSeenWorkers>>,
    shutdown_tx: watch::Sender<bool>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
    port_file: Option<PathBuf>,
}

impl SignpostHandle {
    /// Bound TCP address of the signpost listener.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Current refusal message returned to connecting workers and clients.
    pub fn current_refusal_text(&self) -> String {
        self.refusal_text
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Atomically updates the signpost mode (for example switching from [`SignpostMode::Moving`]
    /// to [`SignpostMode::Moved`] at commit time without closing the listening socket).
    pub fn set_mode(&self, mode: SignpostMode) -> Result<(), HandoverError> {
        let next = mode.refusal_text()?;
        *self.refusal_text.write().unwrap_or_else(|e| e.into_inner()) = next;
        Ok(())
    }

    /// Snapshot of worker IDs that have contacted this signpost and their last-seen Unix timestamp
    /// in seconds (used by `handover status`, design 0127 D7).
    pub fn seen_workers(&self) -> BTreeMap<Uuid, u64> {
        self.seen_workers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .seen_workers
            .clone()
    }

    /// Requests a graceful stop of the signpost accept loop.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Stops the signpost and waits for the listener task to exit.
    pub async fn stop(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.await;
        }
        if let Some(ref path) = self.port_file {
            remove_port_file(path).await;
        }
    }
}

impl Drop for SignpostHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Validates a master state directory's filesystem permissions and `handover.json` role before an
/// active [`crate::server::MasterServer`] opens `TaskStore` (design 0127 D5).
///
/// Returns the active handover epoch (`max(handover.json epoch, explicit_epoch)`), or refuses
/// `role: incoming` (naming `handover take --finish`) and `role: moved` (directing callers to the
/// signpost or `handover retire`).
pub(crate) fn validate_master_state_dir(
    state_dir: Option<&Path>,
    explicit_epoch: u64,
) -> GridResult<u64> {
    let Some(dir) = state_dir else {
        return Ok(explicit_epoch);
    };
    rusty_grid_core::private_file::ensure_volume_keeps_permissions(dir, "state directory")
        .map_err(GridError::Config)?;
    let state = HandoverState::load(dir)
        .map_err(|e| GridError::Config(format!("Cannot load handover.json: {e}")))?;
    match state.role {
        HandoverRole::Active => Ok(state.epoch.max(explicit_epoch)),
        HandoverRole::Incoming => Err(GridError::Config(format!(
            "Refusing to start master on '{}': handover is incomplete (role: incoming, epoch {}). \
             Run `oxideswarm handover take --finish` only if the old master committed or will never run again.",
            dir.display(),
            state.epoch
        ))),
        HandoverRole::Moved => Err(GridError::Config(format!(
            "Refusing to start active master on '{}': this master moved to {} (epoch {}). \
             Use `oxideswarm master` to run the signpost, or `oxideswarm handover retire` once all peers have moved.",
            dir.display(),
            state.moved_to.join(", "),
            state.epoch
        ))),
    }
}

/// Lightweight TCP signpost server (design 0127 D5-D6).
pub struct SignpostServer;

impl SignpostServer {
    /// Binds and starts the signpost TCP listener (no P2P, discovery, rendezvous, dashboard, or
    /// task store).
    pub async fn spawn(config: SignpostConfig) -> GridResult<SignpostHandle> {
        let initial_text = config
            .mode
            .refusal_text()
            .map_err(|e| GridError::Config(format!("Invalid signpost configuration: {e}")))?;
        let listener = TcpListener::bind(config.bind_addr)
            .await
            .map_err(GridError::Io)?;
        let local_addr = listener.local_addr().map_err(GridError::Io)?;
        if let Some(ref port_path) = config.port_file {
            write_port_file(port_path, local_addr.port()).await?;
        }

        let initial_seen = match config.state_dir.as_deref() {
            Some(dir) => match HandoverSeenWorkers::load(dir) {
                Ok(table) => table,
                Err(e) => {
                    warn!(
                        state_dir = %dir.display(),
                        error = %e,
                        "Could not load existing handover_seen.json; starting with empty seen-workers table"
                    );
                    HandoverSeenWorkers::new()
                }
            },
            None => HandoverSeenWorkers::new(),
        };

        let refusal_text = Arc::new(RwLock::new(initial_text));
        let seen_workers = Arc::new(RwLock::new(initial_seen));
        let seen_dirty = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let conn_limit = Arc::new(Semaphore::new(config.max_connections.max(1)));
        let handshake_limit = Arc::new(Semaphore::new(config.max_pending_handshakes.max(1)));
        let handshake_timeout = Duration::from_secs(config.handshake_timeout_secs.max(1));
        let wire_codec = config.wire_codec;
        let cluster_secret = config.cluster_secret.clone();
        let persist_state_dir = config.state_dir.clone();
        config.members.set_auth_mode(config.auth_mode);
        let auth_ctx = MasterAuthContext {
            auth_mode: config.auth_mode,
            master_noise_key: config.master_noise_key.clone(),
            master_noise_key_path: None,
            local_node_key_path: None,
            ephemeral_without_state_dir: true,
            members: Arc::clone(&config.members),
            member_connections: crate::member_connections::MemberConnections::default(),
            p2p_ticket: None,
            enroll_confirm_timeout: Duration::from_secs(1),
            master_epoch: 0,
            remote_handover: Arc::new(crate::remote_handover::RemoteHandoverCoordinator::new(
                None, None, None, 0,
            )),
        };

        info!(
            addr = %local_addr,
            auth_mode = %config.auth_mode,
            has_secret = cluster_secret.is_some(),
            has_noise_key = auth_ctx.master_noise_key.is_some(),
            "Master handover signpost listening (TCP only; P2P, discovery, rendezvous, and queue disabled)"
        );

        let loop_refusal = Arc::clone(&refusal_text);
        let loop_seen = Arc::clone(&seen_workers);
        let loop_dirty = Arc::clone(&seen_dirty);
        let join_handle = tokio::spawn(async move {
            let mut accept_backoff = AcceptBackoff::new();
            let mut flush_tick = tokio::time::interval_at(
                tokio::time::Instant::now() + SEEN_WORKERS_FLUSH_INTERVAL,
                SEEN_WORKERS_FLUSH_INTERVAL,
            );
            flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = flush_tick.tick(), if persist_state_dir.is_some() => {
                        flush_seen_workers_if_dirty(
                            persist_state_dir.as_deref(),
                            &loop_seen,
                            &loop_dirty,
                        )
                        .await;
                    }
                    accepted = listener.accept() => {
                        let (stream, peer_addr) = match accepted {
                            Ok(pair) => {
                                accept_backoff.reset();
                                pair
                            }
                            Err(e) => {
                                let pause = accept_backoff.failure();
                                warn!(
                                    error = %e,
                                    retry_in_ms = pause.as_millis() as u64,
                                    "Signpost TCP accept error"
                                );
                                tokio::select! {
                                    biased;
                                    changed = shutdown_rx.changed() => {
                                        if changed.is_err() || *shutdown_rx.borrow() {
                                            break;
                                        }
                                    }
                                    _ = tokio::time::sleep(pause) => {}
                                }
                                continue;
                            }
                        };
                        let Ok(conn_permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                            debug!(remote = %peer_addr, "Signpost connection cap reached; dropping peer");
                            continue;
                        };
                        let Ok(hs_permit) = Arc::clone(&handshake_limit).try_acquire_owned() else {
                            debug!(remote = %peer_addr, "Signpost pending-handshake cap reached; dropping peer");
                            continue;
                        };
                        let _ = configure_tcp_stream(&stream);
                        let refusal = Arc::clone(&loop_refusal);
                        let seen = Arc::clone(&loop_seen);
                        let dirty = Arc::clone(&loop_dirty);
                        let secret = cluster_secret.clone();
                        let ctx = auth_ctx.clone();
                        tokio::spawn(async move {
                            handle_signpost_connection(
                                stream,
                                peer_addr,
                                wire_codec,
                                secret,
                                ctx,
                                handshake_timeout,
                                refusal,
                                seen,
                                dirty,
                                conn_permit,
                                hs_permit,
                            )
                            .await;
                        });
                    }
                }
            }
            flush_seen_workers_if_dirty(persist_state_dir.as_deref(), &loop_seen, &loop_dirty)
                .await;
            info!(addr = %local_addr, "Master handover signpost stopped");
        });

        Ok(SignpostHandle {
            local_addr,
            refusal_text,
            seen_workers,
            shutdown_tx,
            join_handle: Some(join_handle),
            port_file: config.port_file,
        })
    }
}

async fn flush_seen_workers_if_dirty(
    state_dir: Option<&Path>,
    seen_workers: &Arc<RwLock<HandoverSeenWorkers>>,
    seen_dirty: &Arc<AtomicBool>,
) {
    let Some(dir) = state_dir else {
        return;
    };
    if !seen_dirty.swap(false, Ordering::AcqRel) {
        return;
    }
    let snapshot = seen_workers
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let dir_owned = dir.to_path_buf();
    let res = tokio::task::spawn_blocking(move || snapshot.save(&dir_owned)).await;
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            warn!(
                state_dir = %dir.display(),
                error = %e,
                "Failed to persist handover_seen.json"
            );
            seen_dirty.store(true, Ordering::Release);
        }
        Err(e) => {
            warn!(
                state_dir = %dir.display(),
                error = %e,
                "Background task persisting handover_seen.json panicked"
            );
            seen_dirty.store(true, Ordering::Release);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_signpost_connection(
    stream: tokio::net::TcpStream,
    peer_addr: SocketAddr,
    wire_codec: WireCodec,
    cluster_secret: Option<ClusterSecret>,
    auth_ctx: MasterAuthContext,
    handshake_timeout: Duration,
    refusal_text: Arc<RwLock<String>>,
    seen_workers: Arc<RwLock<HandoverSeenWorkers>>,
    seen_dirty: Arc<AtomicBool>,
    _conn_permit: OwnedSemaphorePermit,
    hs_permit: OwnedSemaphorePermit,
) {
    let mut transport = MessageTransport::with_codec(stream, wire_codec);
    let peer = peer_addr.to_string();
    let (first_msg, detected_codec, v3_peer) = match authenticate_and_read_first_message(
        &mut transport,
        &peer,
        cluster_secret.as_ref(),
        &auth_ctx,
        handshake_timeout,
        "signpost",
    )
    .await
    {
        Ok(res) => res,
        Err(e) => {
            debug!(remote = %peer, error = %e, "Signpost handshake did not complete");
            return;
        }
    };
    drop(hs_permit);

    if detected_codec == WireCodec::Json {
        transport.set_outbound_codec(WireCodec::Json);
    }
    let peer_version = transport
        .last_peer_version()
        .unwrap_or(PROTOCOL_VERSION_CURRENT);
    if let Some(version) = transport.last_peer_version() {
        transport.set_peer_version(version);
    }
    let message = refusal_text
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    if v3_peer
        .as_ref()
        .is_some_and(|p| p.purpose == HandshakePurpose::Enroll)
    {
        let reply = ClientResponse::Error { message };
        let _ = tokio::time::timeout(SIGNPOST_REPLY_TIMEOUT, transport.send_msg(&reply)).await;
        #[cfg(feature = "p2p")]
        drain_refusal_stream(&mut transport, None).await;
        #[cfg(not(feature = "p2p"))]
        drain_refusal_stream(&mut transport).await;
        return;
    }

    match first_msg {
        InboundMessage::Worker(worker_msg) => {
            let worker_id = worker_msg.worker_id();
            if !worker_id.is_nil() {
                seen_workers
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .record(worker_id, now_unix_secs());
                seen_dirty.store(true, Ordering::Release);
            }
            let reply = MasterMessage::RegisterAck {
                accepted: false,
                worker_id,
                heartbeat_interval_secs: 0,
                protocol_version: peer_version,
                features: ProtocolCapabilities::empty(),
                message: Some(message),
            };
            let _ = tokio::time::timeout(SIGNPOST_REPLY_TIMEOUT, transport.send_msg(&reply)).await;
            #[cfg(feature = "p2p")]
            drain_refusal_stream(&mut transport, None).await;
            #[cfg(not(feature = "p2p"))]
            drain_refusal_stream(&mut transport).await;
        }
        InboundMessage::Client(_) => {
            let reply = ClientResponse::Error { message };
            let _ = tokio::time::timeout(SIGNPOST_REPLY_TIMEOUT, transport.send_msg(&reply)).await;
            #[cfg(feature = "p2p")]
            drain_refusal_stream(&mut transport, None).await;
            #[cfg(not(feature = "p2p"))]
            drain_refusal_stream(&mut transport).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::cluster_auth::client_handshake;
    use rusty_grid_core::handover::{parse_handover_notice, HandoverNotice, MovedNotice};
    use rusty_grid_core::noise_auth::v3_client_handshake;
    use rusty_grid_core::protocol::{ClientMessage, EndpointRole, WorkerMessage};
    use rusty_grid_core::WorkerCapabilities;
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn signpost_answers_worker_and_client_over_v2_secret_and_switches_mode() {
        let secret = ClusterSecret::from_bytes(&[0x5a; 32]).expect("secret");
        let cfg = SignpostConfig::new("127.0.0.1:0".parse().unwrap(), SignpostMode::Moving)
            .with_auth_mode(AuthMode::Secret)
            .with_cluster_secret(secret.clone());
        let handle = SignpostServer::spawn(cfg).await.expect("spawn signpost");
        let addr = handle.local_addr();

        // 1. Worker receives [oxs-moving v1] and is recorded in seen_workers.
        let wid = Uuid::new_v4();
        let stream = TcpStream::connect(addr).await.expect("connect");
        let mut transport = MessageTransport::new(stream);
        let key = client_handshake(&mut transport, &secret)
            .await
            .expect("v2 handshake");
        transport.enable_encryption(&key, EndpointRole::Client);
        transport
            .send_msg(&WorkerMessage::Register {
                worker_id: wid,
                capabilities: WorkerCapabilities::new("w1", 2, 1024, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .expect("send register");
        let ack: MasterMessage = transport
            .recv_msg()
            .await
            .expect("recv ack")
            .expect("some ack");
        match ack {
            MasterMessage::RegisterAck {
                accepted, message, ..
            } => {
                assert!(!accepted);
                assert_eq!(
                    parse_handover_notice(message.as_deref().unwrap_or("")),
                    Some(HandoverNotice::Moving)
                );
            }
            other => panic!("expected RegisterAck, got {other:?}"),
        }
        assert!(handle.seen_workers().contains_key(&wid));

        // 2. Switch atomically to Moved and verify client Hello receives exact D6 text.
        handle
            .set_mode(SignpostMode::Moved {
                epoch: 3,
                moved_to: vec!["192.0.2.10:8088".into()],
            })
            .expect("set moved");

        let stream2 = TcpStream::connect(addr).await.expect("connect client");
        let mut transport2 = MessageTransport::new(stream2);
        let key2 = client_handshake(&mut transport2, &secret)
            .await
            .expect("v2 handshake client");
        transport2.enable_encryption(&key2, EndpointRole::Client);
        transport2
            .send_msg(&ClientMessage::Hello)
            .await
            .expect("send hello");
        let resp: ClientResponse = transport2
            .recv_msg()
            .await
            .expect("recv resp")
            .expect("some resp");
        match resp {
            ClientResponse::Error { message } => {
                assert_eq!(
                    parse_handover_notice(&message),
                    Some(HandoverNotice::Moved(MovedNotice {
                        epoch: 3,
                        to: vec!["192.0.2.10:8088".into()],
                    }))
                );
            }
            other => panic!("expected ClientResponse::Error, got {other:?}"),
        }

        handle.stop().await;
    }

    #[tokio::test]
    async fn signpost_authenticates_v3_member_and_rejects_wrong_key() {
        let master_kp = NodeKeypair::generate().expect("master kp");
        let member_kp = NodeKeypair::generate().expect("member kp");
        let stranger_kp = NodeKeypair::generate().expect("stranger kp");
        let members = Arc::new(MemberStore::new());
        members
            .ensure_local_host_admin(*member_kp.public_key(), "m1", false)
            .expect("add member");

        let cfg = SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 2,
                moved_to: vec!["192.0.2.20:8088".into()],
            },
        )
        .with_auth_mode(AuthMode::Members)
        .with_master_noise_key(master_kp.clone())
        .with_members(members);
        let handle = SignpostServer::spawn(cfg).await.expect("spawn v3 signpost");
        let addr = handle.local_addr();

        // Enrolled member gets the moved refusal over AEAD.
        let s1 = TcpStream::connect(addr).await.expect("connect");
        let mut t1 = MessageTransport::new(s1);
        let k1 = v3_client_handshake(
            &mut t1,
            &member_kp,
            master_kp.public_key(),
            HandshakePurpose::Member,
        )
        .await
        .expect("v3 handshake");
        t1.enable_encryption(&k1, EndpointRole::Client);
        t1.send_msg(&ClientMessage::Hello).await.expect("hello");
        let resp: ClientResponse = t1.recv_msg().await.expect("recv").expect("some");
        assert!(matches!(
            resp,
            ClientResponse::Error { ref message }
                if parse_handover_notice(message) == Some(HandoverNotice::Moved(MovedNotice {
                    epoch: 2,
                    to: vec!["192.0.2.20:8088".into()],
                }))
        ));

        // Unenrolled stranger is rejected at handshake.
        let s2 = TcpStream::connect(addr).await.expect("connect stranger");
        let mut t2 = MessageTransport::new(s2);
        let err = v3_client_handshake(
            &mut t2,
            &stranger_kp,
            master_kp.public_key(),
            HandshakePurpose::Member,
        )
        .await;
        assert!(err.is_err(), "unenrolled peer must fail v3 handshake");

        handle.stop().await;
    }

    #[test]
    fn validate_master_state_dir_handles_active_incoming_and_moved() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Missing handover.json -> epoch 0 active.
        assert_eq!(
            validate_master_state_dir(Some(dir.path()), 0).expect("missing"),
            0
        );

        // Active epoch 4 -> returns 4.
        HandoverState::active(4, 100)
            .save(dir.path())
            .expect("save active");
        assert_eq!(
            validate_master_state_dir(Some(dir.path()), 0).expect("active"),
            4
        );

        // Incoming -> refused naming handover take --finish.
        HandoverState::incoming(5, 101)
            .save(dir.path())
            .expect("save incoming");
        let err_in = validate_master_state_dir(Some(dir.path()), 0).unwrap_err();
        assert!(
            err_in.to_string().contains("handover take --finish"),
            "err={err_in}"
        );

        // Moved -> refused as active master.
        HandoverState::moved(5, vec!["192.0.2.10:8088".into()], 102)
            .unwrap()
            .save(dir.path())
            .expect("save moved");
        let err_mv = validate_master_state_dir(Some(dir.path()), 0).unwrap_err();
        assert!(
            err_mv.to_string().contains("192.0.2.10:8088"),
            "err={err_mv}"
        );
    }

    #[tokio::test]
    async fn signpost_persists_seen_workers_to_disk_and_reloads_on_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let secret = ClusterSecret::from_bytes(&[0x33; 32]).expect("secret");
        let cfg = SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 2,
                moved_to: vec!["192.0.2.10:8088".into()],
            },
        )
        .with_state_dir(dir.path())
        .with_auth_mode(AuthMode::Secret)
        .with_cluster_secret(secret.clone());
        let handle = SignpostServer::spawn(cfg).await.expect("spawn signpost");
        let addr = handle.local_addr();

        let wid = Uuid::new_v4();
        let stream = TcpStream::connect(addr).await.expect("connect");
        let mut transport = MessageTransport::new(stream);
        let key = client_handshake(&mut transport, &secret)
            .await
            .expect("v2 handshake");
        transport.enable_encryption(&key, EndpointRole::Client);
        transport
            .send_msg(&WorkerMessage::Register {
                worker_id: wid,
                capabilities: WorkerCapabilities::new("w-persist", 2, 1024, false, false, None),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .expect("send register");
        let _: Option<MasterMessage> = transport.recv_msg().await.expect("recv ack");
        assert!(handle.seen_workers().contains_key(&wid));

        // Stopping flushes handover_seen.json atomically as a private file.
        handle.stop().await;
        let seen_path = dir
            .path()
            .join(rusty_grid_core::handover::HANDOVER_SEEN_FILE);
        assert!(
            seen_path.is_file(),
            "handover_seen.json must be flushed on stop"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&seen_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let persisted = HandoverSeenWorkers::load(dir.path()).expect("load persisted");
        assert!(persisted.seen_workers.contains_key(&wid));

        // A restarted signpost reloads the persisted table.
        let handle2 = SignpostServer::spawn(
            SignpostConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                SignpostMode::Moved {
                    epoch: 2,
                    moved_to: vec!["192.0.2.10:8088".into()],
                },
            )
            .with_state_dir(dir.path())
            .with_auth_mode(AuthMode::Secret)
            .with_cluster_secret(secret),
        )
        .await
        .expect("respawn signpost");
        assert!(handle2.seen_workers().contains_key(&wid));
        handle2.stop().await;
    }

    #[tokio::test]
    async fn signpost_answers_v11_submit_and_status_clients_with_moved_sentence() {
        use rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE;
        use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};

        let secret = ClusterSecret::from_bytes(&[0x77; 32]).expect("secret");
        let cfg = SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 4,
                moved_to: vec!["192.0.2.40:8088".into()],
            },
        )
        .with_auth_mode(AuthMode::Secret)
        .with_cluster_secret(secret.clone());
        let handle = SignpostServer::spawn(cfg).await.expect("spawn signpost");
        let addr = handle.local_addr();

        // Simulate a 0.4.11 (v11) `status` client and `submit` client.
        let client_msgs = [
            ClientMessage::ClusterStatus,
            ClientMessage::SubmitTask {
                task: Task::new(
                    TaskSpec::new_command("echo", vec!["hi".into()]),
                    TaskRequirements::generic(1, 64),
                ),
                wait: false,
            },
        ];
        for msg in client_msgs {
            let stream = TcpStream::connect(addr).await.expect("connect v11");
            let mut transport = MessageTransport::new(stream);
            transport.set_peer_version(PROTOCOL_VERSION_MIN_COMPATIBLE);
            let key = client_handshake(&mut transport, &secret)
                .await
                .expect("v2 handshake");
            transport.enable_encryption(&key, EndpointRole::Client);
            transport.send_msg(&msg).await.expect("send v11 client msg");
            let resp: ClientResponse = transport
                .recv_msg()
                .await
                .expect("v11 client must decode moved sentence cleanly without version error")
                .expect("some response");
            match resp {
                ClientResponse::Error { message } => {
                    assert!(
                        message.contains("This master moved to 192.0.2.40:8088."),
                        "expected moved sentence, got: {message}"
                    );
                    assert_eq!(
                        parse_handover_notice(&message),
                        Some(HandoverNotice::Moved(MovedNotice {
                            epoch: 4,
                            to: vec!["192.0.2.40:8088".into()],
                        }))
                    );
                }
                other => panic!("expected ClientResponse::Error, got {other:?}"),
            }
        }

        handle.stop().await;
    }
}
