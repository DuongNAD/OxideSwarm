//! Connection authentication (v2 and v3), refusal draining, connection dispatch, and rendezvous.

#[cfg(feature = "p2p")]
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{watch, OwnedSemaphorePermit};
use tokio::task::AbortHandle;
use tracing::{debug, warn};
#[cfg(feature = "p2p")]
use uuid::Uuid;

use rusty_grid_core::cluster_auth::{
    peek_hello_version, recv_auth_frame, reject_peer, send_reject, server_handshake_from_hello,
    ClusterSecret, AUTH_VERSION, AUTH_VERSION_V3, REJECT_AUTH_FAILED, REJECT_AUTH_REQUIRED,
    REJECT_MEMBERS_ONLY, REJECT_NO_SECRET, WIRE_FORMAT_AUTH,
};
use rusty_grid_core::noise_auth::{
    v3_server_confirm_first_record, v3_server_handshake_from_hello, AuthenticatedV3Peer,
    HandshakePurpose, NodeKeypair, PublicKey,
};
use rusty_grid_core::protocol::{
    format_incompatible_version_error, is_protocol_version_compatible, ClientMessage,
    ClientResponse, EndpointRole, InboundMessage, ProtocolCapabilities, ProtocolError,
    PROTOCOL_VERSION_CURRENT, WIRE_FORMAT_JSON,
};
use rusty_grid_core::{
    GridError, GridResult, MasterMessage, MessageTransport, WireCodec, WorkerMessage,
};

use crate::action_cache::ActionCache;
use crate::blob_store::BlobStore;
use crate::member_connections::MemberConnections;
use crate::queue::TaskQueue;
use crate::registry::WorkerRegistry;

use super::client_and_members::ENROLL_CONFIRM_TIMEOUT_SECS;
use super::members::{self, AuthMode, MemberStore};
use super::WaiterMap;
use crate::worker_pauses::{WorkerPauseStore, DEFAULT_REMOTE_PAUSE_CONFIRM_TIMEOUT};

#[derive(Clone)]
pub(crate) struct MasterAuthContext {
    pub auth_mode: AuthMode,
    pub master_noise_key: Option<NodeKeypair>,
    pub master_noise_key_path: Option<PathBuf>,
    pub local_node_key_path: Option<PathBuf>,
    pub ephemeral_without_state_dir: bool,
    pub members: Arc<MemberStore>,
    /// Live connections of each v3 member, closed together when the member is revoked (design
    /// 0051 D5). One registry per master, shared by its TCP and QUIC accept loops.
    pub member_connections: MemberConnections,
    pub p2p_ticket: Option<String>,
    pub enroll_confirm_timeout: Duration,
    /// Persistent remote worker pause orders and in-flight confirm waiters (design 0131 D4).
    pub worker_pauses: WorkerPauseStore,
    /// Maximum wait for a worker to confirm `MasterMessage::SetPause` (default 10 s).
    pub remote_pause_confirm_timeout: Duration,
}

impl Default for MasterAuthContext {
    fn default() -> Self {
        Self {
            auth_mode: AuthMode::default(),
            master_noise_key: None,
            master_noise_key_path: None,
            local_node_key_path: None,
            ephemeral_without_state_dir: false,
            members: Arc::default(),
            member_connections: MemberConnections::default(),
            p2p_ticket: None,
            enroll_confirm_timeout: Duration::from_secs(ENROLL_CONFIRM_TIMEOUT_SECS),
            worker_pauses: WorkerPauseStore::in_memory(),
            remote_pause_confirm_timeout: DEFAULT_REMOTE_PAUSE_CONFIRM_TIMEOUT,
        }
    }
}

impl MasterAuthContext {
    pub(crate) fn from_server_config(
        config: &super::ServerConfig,
        p2p_ticket: Option<String>,
    ) -> GridResult<Self> {
        let worker_pauses = WorkerPauseStore::load_from_dir(config.state_dir.as_deref())?;
        Ok(Self {
            auth_mode: config.auth_mode,
            master_noise_key: config.master_noise_key.clone(),
            master_noise_key_path: config.master_noise_key_path.clone(),
            local_node_key_path: config.local_node_key_path.clone(),
            ephemeral_without_state_dir: config.ephemeral_key && config.state_dir.is_none(),
            members: Arc::clone(&config.members),
            member_connections: MemberConnections::default(),
            p2p_ticket,
            enroll_confirm_timeout: Duration::from_secs(ENROLL_CONFIRM_TIMEOUT_SECS),
            worker_pauses,
            remote_pause_confirm_timeout: config.remote_pause_confirm_timeout,
        })
    }
    /// Ensures `master_noise.key` is persisted on disk and the local host `node.key` is enrolled as
    /// `local-host` (`admin`) before `CreateInvite` hands out the master's v3 public key.
    pub fn ensure_v3_key_persisted(&self) -> GridResult<PublicKey> {
        let Some(ref master_key) = self.master_noise_key else {
            return Err(GridError::Config(
                "Master has no OXS-AUTH v3 key (master_noise.key) configured".into(),
            ));
        };
        if self.ephemeral_without_state_dir
            || (self.members.has_save_path() && self.master_noise_key_path.is_none())
        {
            return Err(GridError::Config(
                "cannot create an invite when the master is running with --ephemeral-key and no --state-dir".into(),
            ));
        }
        if let Some(ref key_path) = self.master_noise_key_path {
            if key_path.is_file() {
                let existing = NodeKeypair::load_file(key_path)?;
                if existing.public_key() != master_key.public_key() {
                    return Err(GridError::Config(format!(
                        "existing master_noise.key at '{}' has a different public key ({}) than the running master ({}); restart the master so it uses the key on disk",
                        key_path.display(),
                        existing.public_key().fingerprint(),
                        master_key.public_key().fingerprint(),
                    )));
                }
            } else {
                master_key.save_file(key_path, false)?;
            }
            if !self.members.has_save_path() {
                if let Some(dir) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    self.members
                        .set_save_path(Some(dir.join(members::MEMBERS_FILE_NAME)));
                }
            }
        }
        if let Some(ref node_key_path) = self.local_node_key_path {
            let (host_node_kp, _) = NodeKeypair::load_or_generate_file(node_key_path)?;
            self.members
                .ensure_local_host_admin(*host_node_kp.public_key(), "local-host", true)?;
        }
        Ok(*master_key.public_key())
    }
}

pub(super) fn check_v3_client_message_role(
    auth_ctx: &MasterAuthContext,
    public_key: &PublicKey,
    msg: &ClientMessage,
) -> Result<(), (&'static str, String)> {
    let Some(member) = auth_ctx.members.get(public_key) else {
        return Err((
            "Refusing client message from un-enrolled or revoked v3 member",
            "member is no longer enrolled".to_string(),
        ));
    };
    match msg {
        ClientMessage::Hello
        | ClientMessage::ClusterStatus
        | ClientMessage::ListWorkers
        | ClientMessage::ListWorkspaces => {
            if member.has_any_role() {
                Ok(())
            } else {
                Err((
                    "Refusing client connection from v3 member with no roles",
                    "member has no roles".to_string(),
                ))
            }
        }
        ClientMessage::SubmitTask { .. }
        | ClientMessage::GetTaskStatus { .. }
        | ClientMessage::CancelTask { .. }
        | ClientMessage::SubmitMapReduce { .. }
        | ClientMessage::GetTaskResult { .. }
        | ClientMessage::BlobRequest { .. }
        | ClientMessage::SubscribeTaskOutput { .. } => {
            if member.has_client_role() {
                Ok(())
            } else {
                Err((
                    "Refusing client connection from v3 member without the client role",
                    "member does not have the client role".to_string(),
                ))
            }
        }
        ClientMessage::CreateInvite { .. }
        | ClientMessage::ListInvites
        | ClientMessage::RevokeInvite { .. }
        | ClientMessage::ListMembers
        | ClientMessage::ListPendingEnrollments
        | ClientMessage::ApproveEnrollment { .. }
        | ClientMessage::RejectEnrollment { .. }
        | ClientMessage::RevokeMember { .. }
        | ClientMessage::RenameMember { .. }
        | ClientMessage::ReleaseWorkerId { .. } => {
            if member.has_admin_role() {
                Ok(())
            } else {
                Err((
                    "Refusing admin command from v3 member without the admin role",
                    "member does not have the admin role".to_string(),
                ))
            }
        }
        ClientMessage::SetWorkerPause { .. } => {
            if auth_ctx.members.is_owner_or_local_host(public_key) {
                Ok(())
            } else {
                Err((
                    "Refusing remote worker pause from caller that is neither an owner device nor the master machine",
                    "Remote worker pause/resume requires an owner device key or the master machine's key".to_string(),
                ))
            }
        }
        ClientMessage::Enroll { .. } => Err((
            "Refusing ClientMessage::Enroll on a member session",
            "ClientMessage::Enroll requires an enroll handshake".to_string(),
        )),
    }
}

async fn run_v3_auth_from_hello<S>(
    transport: &mut MessageTransport<S>,
    peer: &str,
    lane: &str,
    hello_frame: &[u8],
    auth_ctx: &MasterAuthContext,
    deadline: tokio::time::Instant,
    handshake_timeout: Duration,
) -> GridResult<(InboundMessage, WireCodec, Option<AuthenticatedV3Peer>)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let timed_out = || GridError::Timeout {
        operation: "handshake".into(),
        duration_secs: handshake_timeout.as_secs(),
    };
    if !auth_ctx.auth_mode.allows_members() {
        let err = tokio::time::timeout_at(
            deadline,
            reject_peer(
                transport,
                REJECT_AUTH_FAILED,
                "peer attempted OXS-AUTH v3 on a master configured with --auth secret",
            ),
        )
        .await
        .unwrap_or_else(|_| timed_out());
        warn!(remote = %peer, lane, error = %err, "Cluster authentication failed; dropping connection");
        return Err(err);
    }
    let Some(ref master_key) = auth_ctx.master_noise_key else {
        let err = tokio::time::timeout_at(
            deadline,
            reject_peer(
                transport,
                REJECT_AUTH_FAILED,
                "peer attempted OXS-AUTH v3 but master has no master_noise.key configured",
            ),
        )
        .await
        .unwrap_or_else(|_| timed_out());
        warn!(remote = %peer, lane, error = %err, "Cluster authentication failed; dropping connection");
        return Err(err);
    };
    let members = Arc::clone(&auth_ctx.members);
    let pending = match tokio::time::timeout_at(
        deadline,
        v3_server_handshake_from_hello(transport, hello_frame, master_key, |pk| {
            members.contains(pk)
        }),
    )
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e @ (GridError::ConnectionClosed | GridError::Io(_)))) => {
            debug!(remote = %peer, lane, error = %e, "Peer disconnected during OXS-AUTH v3 handshake");
            return Err(e);
        }
        Ok(Err(e)) => {
            warn!(remote = %peer, lane, error = %e, "OXS-AUTH v3 handshake failed; dropping connection");
            return Err(e);
        }
        Err(_) => {
            warn!(remote = %peer, lane, timeout_secs = handshake_timeout.as_secs(), "OXS-AUTH v3 handshake timed out; dropping connection");
            return Err(timed_out());
        }
    };

    let (mut auth_peer, first_msg, codec) = match tokio::time::timeout_at(
        deadline,
        v3_server_confirm_first_record::<_, InboundMessage>(transport, pending),
    )
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(GridError::IncompatibleVersion(message))) => {
            warn!(
                remote = %peer,
                lane,
                error = %message,
                "Refusing v3 client connection with incompatible protocol version"
            );
            if let Some(detected) = transport.last_detected_codec() {
                transport.set_outbound_codec(detected);
            }
            let err_resp = ClientResponse::Error {
                message: message.clone(),
            };
            let _ =
                tokio::time::timeout(REFUSAL_DRAIN_TIMEOUT, transport.send_msg(&err_resp)).await;
            return Err(GridError::IncompatibleVersion(message));
        }
        Ok(Err(e @ (GridError::ConnectionClosed | GridError::Io(_)))) => {
            debug!(remote = %peer, lane, error = %e, "Peer closed connection before first encrypted v3 record");
            return Err(e);
        }
        Ok(Err(e)) => {
            warn!(remote = %peer, lane, error = %e, "First encrypted v3 record failed to decrypt or decode; dropping connection");
            return Err(e);
        }
        Err(_) => {
            warn!(remote = %peer, lane, timeout_secs = handshake_timeout.as_secs(), "Handshake watchdog timed out waiting for first v3 record");
            return Err(timed_out());
        }
    };

    auth_peer.remote_addr = peer.to_string();

    debug!(
        remote = %peer,
        lane,
        member_id = %auth_peer.member_id,
        purpose = ?auth_peer.purpose,
        "Peer authenticated with OXS-AUTH v3 (Noise IK)"
    );

    if auth_peer.purpose == HandshakePurpose::Enroll {
        if !matches!(
            first_msg,
            InboundMessage::Client(ClientMessage::Enroll { .. })
        ) {
            let reason = "enroll handshake may only send ClientMessage::Enroll".to_string();
            warn!(
                remote = %peer,
                lane,
                member_id = %auth_peer.member_id,
                "Refusing non-Enroll first message on OXS-AUTH v3 enroll handshake"
            );
            return Err(GridError::AuthFailed(reason));
        }
        return Ok((first_msg, codec, Some(auth_peer)));
    }

    auth_ctx.members.touch_last_seen(&auth_peer.public_key);

    match &first_msg {
        InboundMessage::Worker(WorkerMessage::Register {
            worker_id,
            capabilities,
            protocol_version,
            ..
        }) => {
            let has_worker_role = auth_ctx
                .members
                .get(&auth_peer.public_key)
                .is_some_and(|m| m.has_worker_role());
            if !has_worker_role {
                let reason = "member does not have the worker role".to_string();
                warn!(
                    remote = %peer,
                    lane,
                    member_id = %auth_peer.member_id,
                    worker_id = %worker_id,
                    "Refusing Register from v3 member without the worker role"
                );
                if codec == WireCodec::Json {
                    transport.set_outbound_codec(WireCodec::Json);
                }
                let reject_ack = MasterMessage::RegisterAck {
                    accepted: false,
                    worker_id: *worker_id,
                    heartbeat_interval_secs: 0,
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features: ProtocolCapabilities::empty(),
                    message: Some(reason.clone()),
                };
                let _ =
                    tokio::time::timeout(REFUSAL_DRAIN_TIMEOUT, transport.send_msg(&reject_ack))
                        .await;
                return Err(GridError::AuthFailed(reason));
            }
            if is_protocol_version_compatible(*protocol_version) && capabilities.cpu_cores > 0 {
                if let Err(err) = auth_ctx
                    .members
                    .check_worker_id_owner(*worker_id, Some(&auth_peer.member_id))
                {
                    let reason = err.to_string();
                    warn!(
                        remote = %peer,
                        lane,
                        member_id = %auth_peer.member_id,
                        worker_id = %worker_id,
                        error = %reason,
                        "Refusing Register from v3 member for worker_id owned by another member"
                    );
                    if codec == WireCodec::Json {
                        transport.set_outbound_codec(WireCodec::Json);
                    }
                    let reject_ack = MasterMessage::RegisterAck {
                        accepted: false,
                        worker_id: *worker_id,
                        heartbeat_interval_secs: 0,
                        protocol_version: PROTOCOL_VERSION_CURRENT,
                        features: ProtocolCapabilities::empty(),
                        message: Some(reason),
                    };
                    let _ = tokio::time::timeout(
                        REFUSAL_DRAIN_TIMEOUT,
                        transport.send_msg(&reject_ack),
                    )
                    .await;
                    return Err(err);
                }
            }
        }
        InboundMessage::Worker(_) => {
            let has_worker_role = auth_ctx
                .members
                .get(&auth_peer.public_key)
                .is_some_and(|m| m.has_worker_role());
            if !has_worker_role {
                let reason = "member does not have the worker role".to_string();
                warn!(
                    remote = %peer,
                    lane,
                    member_id = %auth_peer.member_id,
                    "Refusing worker connection from v3 member without the worker role"
                );
                return Err(GridError::AuthFailed(reason));
            }
        }
        InboundMessage::Client(client_msg) => {
            if let Err((log_msg, wire_reason)) =
                check_v3_client_message_role(auth_ctx, &auth_peer.public_key, client_msg)
            {
                warn!(
                    remote = %peer,
                    lane,
                    member_id = %auth_peer.member_id,
                    "{log_msg}"
                );
                if codec == WireCodec::Json {
                    transport.set_outbound_codec(WireCodec::Json);
                }
                let err_resp = ClientResponse::Error {
                    message: format!("Authentication failed: {wire_reason}"),
                };
                let _ = tokio::time::timeout(REFUSAL_DRAIN_TIMEOUT, transport.send_msg(&err_resp))
                    .await;
                return Err(GridError::AuthFailed(wire_reason));
            }
        }
    }

    Ok((first_msg, codec, Some(auth_peer)))
}

/// Authenticates a freshly accepted peer and reads its first protocol message, all inside one
/// `handshake_timeout` window.
///
/// With a `cluster_secret` or enrolled `members`, the OXS-AUTH v2 or v3 handshake runs first and
/// only an authenticated peer gets to send a first `InboundMessage`; until then frames are capped
/// at 1 KiB. Failures are logged with the peer address and the (secret-free) reason, and the
/// connection is dropped, so no task is created and no worker registered.
///
/// Without a secret or required members, the first message is read as before, except that a peer
/// that opens with a v2 authentication HELLO is told `REJECT("server has no secret configured")`
/// instead of being silently dropped, so a misconfigured worker gets an actionable error.
///
/// `lane` only labels the log lines ("connection" for TCP, "control stream" for QUIC).
pub(crate) async fn authenticate_and_read_first_message<S>(
    transport: &mut MessageTransport<S>,
    peer: &str,
    cluster_secret: Option<&ClusterSecret>,
    auth_ctx: &MasterAuthContext,
    handshake_timeout: Duration,
    lane: &str,
) -> GridResult<(InboundMessage, WireCodec, Option<AuthenticatedV3Peer>)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + handshake_timeout;
    let timed_out = || GridError::Timeout {
        operation: "handshake".into(),
        duration_secs: handshake_timeout.as_secs(),
    };
    let effective_secret = if auth_ctx.auth_mode.allows_secret() {
        cluster_secret
    } else {
        None
    };
    let requires_auth = effective_secret.is_some()
        || auth_ctx.auth_mode == AuthMode::Members
        || (auth_ctx.auth_mode.allows_members() && auth_ctx.members.has_non_host_members());

    if requires_auth {
        let hello_frame = match tokio::time::timeout_at(deadline, recv_auth_frame(transport)).await
        {
            Ok(Ok(Some(frame))) => frame,
            Ok(Ok(None)) => {
                debug!(remote = %peer, lane, "Peer disconnected during cluster authentication");
                return Err(GridError::ConnectionClosed);
            }
            Ok(Err(ProtocolError::FrameTooLarge { max, .. })) => {
                let err = tokio::time::timeout_at(
                    deadline,
                    reject_peer(
                        transport,
                        REJECT_AUTH_REQUIRED,
                        format!("first frame exceeds the {max} byte pre-authentication limit"),
                    ),
                )
                .await
                .unwrap_or_else(|_| timed_out());
                warn!(remote = %peer, lane, error = %err, "Cluster authentication failed; dropping connection");
                return Err(err);
            }
            Ok(Err(e)) => {
                let err: GridError = e.into();
                if matches!(err, GridError::ConnectionClosed | GridError::Io(_)) {
                    debug!(remote = %peer, lane, error = %err, "Peer disconnected during cluster authentication");
                } else {
                    warn!(remote = %peer, lane, error = %err, "Cluster authentication failed; dropping connection");
                }
                return Err(err);
            }
            Err(_) => {
                warn!(remote = %peer, lane, timeout_secs = handshake_timeout.as_secs(), "Cluster authentication timed out; dropping connection");
                return Err(timed_out());
            }
        };

        match peek_hello_version(&hello_frame) {
            Some(AUTH_VERSION_V3) => {
                return run_v3_auth_from_hello(
                    transport,
                    peer,
                    lane,
                    &hello_frame,
                    auth_ctx,
                    deadline,
                    handshake_timeout,
                )
                .await;
            }
            Some(AUTH_VERSION) if auth_ctx.auth_mode == AuthMode::Members => {
                let err = tokio::time::timeout_at(
                    deadline,
                    reject_peer(
                        transport,
                        REJECT_MEMBERS_ONLY,
                        "peer attempted OXS-AUTH v2 on a master configured with --auth members",
                    ),
                )
                .await
                .unwrap_or_else(|_| timed_out());
                warn!(remote = %peer, lane, error = %err, "Cluster authentication failed; dropping connection");
                return Err(err);
            }
            Some(AUTH_VERSION) if effective_secret.is_none() => {
                warn!(remote = %peer, lane, "Peer attempted cluster authentication but this master has no cluster secret configured; rejecting");
                let _ = tokio::time::timeout(
                    REFUSAL_DRAIN_TIMEOUT,
                    send_reject(transport, REJECT_NO_SECRET),
                )
                .await;
                return Err(GridError::AuthFailed(
                    "peer requested cluster authentication but this master has no secret configured"
                        .into(),
                ));
            }
            _ => {
                if let Some(secret) = effective_secret {
                    match tokio::time::timeout_at(
                        deadline,
                        server_handshake_from_hello(transport, &hello_frame, secret),
                    )
                    .await
                    {
                        Ok(Ok(session_key)) => {
                            debug!(remote = %peer, lane, "Peer authenticated with the cluster secret");
                            transport.enable_encryption(&session_key, EndpointRole::Server);
                        }
                        Ok(Err(e @ (GridError::ConnectionClosed | GridError::Io(_)))) => {
                            debug!(remote = %peer, lane, error = %e, "Peer disconnected during cluster authentication");
                            return Err(e);
                        }
                        Ok(Err(e)) => {
                            warn!(remote = %peer, lane, error = %e, "Cluster authentication failed; dropping connection");
                            return Err(e);
                        }
                        Err(_) => {
                            warn!(remote = %peer, lane, timeout_secs = handshake_timeout.as_secs(), "Cluster authentication timed out; dropping connection");
                            return Err(timed_out());
                        }
                    }
                } else {
                    let err = tokio::time::timeout_at(
                        deadline,
                        reject_peer(
                            transport,
                            REJECT_AUTH_REQUIRED,
                            "first frame was not an authentication HELLO",
                        ),
                    )
                    .await
                    .unwrap_or_else(|_| timed_out());
                    warn!(remote = %peer, lane, error = %err, "Cluster authentication failed; dropping connection");
                    return Err(err);
                }
            }
        }

        match tokio::time::timeout_at(deadline, transport.recv_msg_with_codec::<InboundMessage>())
            .await
        {
            Ok(Ok(Some((first, codec)))) => Ok((first, codec, None)),
            Ok(Ok(None)) => {
                debug!(remote = %peer, lane, "Peer closed connection before handshake");
                Err(GridError::ConnectionClosed)
            }
            Ok(Err(ProtocolError::IncompatibleVersion { peer_version, .. })) => {
                let message = format_incompatible_version_error("client", peer_version);
                warn!(
                    remote = %peer,
                    lane,
                    peer_version,
                    error = %message,
                    "Refusing client connection with incompatible protocol version"
                );
                if let Some(detected) = transport.last_detected_codec() {
                    transport.set_outbound_codec(detected);
                }
                let err_resp = ClientResponse::Error {
                    message: message.clone(),
                };
                let _ = tokio::time::timeout(REFUSAL_DRAIN_TIMEOUT, transport.send_msg(&err_resp))
                    .await;
                Err(GridError::IncompatibleVersion(message))
            }
            Ok(Err(e)) => {
                warn!(remote = %peer, lane, error = %e, "Protocol error during handshake");
                Err(e.into())
            }
            Err(_) => {
                warn!(remote = %peer, lane, timeout_secs = handshake_timeout.as_secs(), "Handshake watchdog timed out");
                Err(timed_out())
            }
        }
    } else {
        let raw_frame = match tokio::time::timeout_at(deadline, transport.recv_raw_frame()).await {
            Ok(Ok(Some(frame))) => frame,
            Ok(Ok(None)) => {
                debug!(remote = %peer, lane, "Peer closed connection before handshake");
                return Err(GridError::ConnectionClosed);
            }
            Ok(Err(e)) => {
                warn!(remote = %peer, lane, error = %e, "Protocol error during handshake");
                return Err(e.into());
            }
            Err(_) => {
                warn!(remote = %peer, lane, timeout_secs = handshake_timeout.as_secs(), "Handshake watchdog timed out");
                return Err(timed_out());
            }
        };

        if raw_frame.first() == Some(&WIRE_FORMAT_AUTH) {
            if peek_hello_version(&raw_frame) == Some(AUTH_VERSION_V3) {
                return run_v3_auth_from_hello(
                    transport,
                    peer,
                    lane,
                    &raw_frame,
                    auth_ctx,
                    deadline,
                    handshake_timeout,
                )
                .await;
            }
            warn!(remote = %peer, lane, "Peer attempted cluster authentication but this master has no cluster secret configured; rejecting");
            let _ = tokio::time::timeout(
                REFUSAL_DRAIN_TIMEOUT,
                send_reject(transport, REJECT_NO_SECRET),
            )
            .await;
            return Err(GridError::AuthFailed(
                "peer requested cluster authentication but this master has no secret configured"
                    .into(),
            ));
        }

        match rusty_grid_core::protocol::deserialize_message_with_version::<InboundMessage>(
            &raw_frame,
        ) {
            Ok((first, codec, version)) => {
                if let Some(version) = version {
                    transport.note_peer_version(version);
                }
                Ok((first, codec, None))
            }
            Err(ProtocolError::IncompatibleVersion { peer_version, .. }) => {
                let message = format_incompatible_version_error("client", peer_version);
                warn!(
                    remote = %peer,
                    lane,
                    peer_version,
                    error = %message,
                    "Refusing client connection with incompatible protocol version"
                );
                if matches!(
                    raw_frame.first().copied(),
                    Some(WIRE_FORMAT_JSON | b'{' | b' ' | b'\t' | b'\r' | b'\n')
                ) {
                    transport.set_outbound_codec(WireCodec::Json);
                }
                let err_resp = ClientResponse::Error {
                    message: message.clone(),
                };
                let _ = tokio::time::timeout(REFUSAL_DRAIN_TIMEOUT, transport.send_msg(&err_resp))
                    .await;
                Err(GridError::IncompatibleVersion(message))
            }
            Err(e) => {
                warn!(remote = %peer, lane, error = %e, "Protocol error during handshake");
                Err(e.into())
            }
        }
    }
}

/// Aborts a spawned helper task when the connection handler that owns it ends, including when the
/// handler itself is aborted by the reaper or by the worker re-registering.
pub(crate) struct AbortOnDrop(pub(crate) tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Owns the QUIC side of a registered P2P worker: closes the connection when the handler ends and
/// unlists it from the active-connection map.
///
/// Aborting the handler task (the reaper, `unregister`, a re-registration) only drops its own
/// clone of the connection; the map holds another, so without an explicit close the worker would
/// stay connected to a master that has long written it off and never get the chance to reconnect.
#[cfg(feature = "p2p")]
pub(crate) struct P2pConnGuard {
    conn: iroh::endpoint::Connection,
    conns: Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>,
    worker_id: Uuid,
}

#[cfg(feature = "p2p")]
impl P2pConnGuard {
    pub(crate) fn new(
        conn: iroh::endpoint::Connection,
        conns: Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>,
        worker_id: Uuid,
    ) -> Self {
        Self {
            conn,
            conns,
            worker_id,
        }
    }

    /// Removes this guard's connection from the map, unless the same worker has since
    /// re-registered over a newer connection that took the slot.
    pub(crate) async fn unlist(&self) {
        let mut guard = self.conns.write().await;
        if guard
            .get(&self.worker_id)
            .is_some_and(|c| c.stable_id() == self.conn.stable_id())
        {
            guard.remove(&self.worker_id);
        }
    }
}

#[cfg(feature = "p2p")]
impl Drop for P2pConnGuard {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"session ended by master");
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let conns = Arc::clone(&self.conns);
            let worker_id = self.worker_id;
            let stable_id = self.conn.stable_id();
            runtime.spawn(async move {
                let mut guard = conns.write().await;
                if guard
                    .get(&worker_id)
                    .is_some_and(|c| c.stable_id() == stable_id)
                {
                    guard.remove(&worker_id);
                }
            });
        }
    }
}

pub(crate) fn reject_master_role_claim(
    ticket: &rusty_grid_core::arbitrage::MasterLeaseTicket,
) -> MasterMessage {
    warn!(
        claimant_master_id = %ticket.master_id,
        authority_score = ticket.authority_score,
        "Refusing ClaimMasterRole: automatic master failover is not supported"
    );
    MasterMessage::RoleHandoverAck {
        accepted: false,
        reason: Some(
            "Automatic master failover is not supported; use manual role switching".into(),
        ),
        task_queue_snapshot: Vec::new(),
        connected_workers: Vec::new(),
    }
}

/// Maximum time the master spends writing a handshake refusal, finishing the control send stream,
/// and waiting for the peer to close the QUIC connection before dropping it (`BUG-17`).
pub(super) const REFUSAL_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

async fn finish_and_wait_for_peer_close<T: AsyncRead + AsyncWrite + Unpin>(
    transport: &mut MessageTransport<T>,
    #[cfg(feature = "p2p")] p2p_conn: Option<&iroh::endpoint::Connection>,
) {
    let _ = tokio::io::AsyncWriteExt::shutdown(transport.get_mut()).await;
    #[cfg(feature = "p2p")]
    if let Some(conn) = p2p_conn {
        conn.closed().await;
    }
}

/// Finishes the control send stream after an authentication `REJECT` frame has been written and
/// waits up to [`REFUSAL_DRAIN_TIMEOUT`] for the peer to close the QUIC connection (`BUG-17`).
pub(crate) async fn drain_refusal_stream<T: AsyncRead + AsyncWrite + Unpin>(
    transport: &mut MessageTransport<T>,
    #[cfg(feature = "p2p")] p2p_conn: Option<&iroh::endpoint::Connection>,
) {
    let _ = tokio::time::timeout(
        REFUSAL_DRAIN_TIMEOUT,
        finish_and_wait_for_peer_close(
            transport,
            #[cfg(feature = "p2p")]
            p2p_conn,
        ),
    )
    .await;
}

/// Sends a handshake refusal message (`RegisterAck { accepted: false, .. }` or
/// `RoleHandoverAck { accepted: false, .. }`), finishes the control send stream, and waits up to
/// [`REFUSAL_DRAIN_TIMEOUT`] (`1 s`) in total for the peer to close before dropping the QUIC
/// connection handle (`BUG-17`).
pub(crate) async fn send_refusal_and_drain<T: AsyncRead + AsyncWrite + Unpin>(
    transport: &mut MessageTransport<T>,
    msg: &MasterMessage,
    #[cfg(feature = "p2p")] p2p_conn: Option<&iroh::endpoint::Connection>,
) {
    let _ = tokio::time::timeout(REFUSAL_DRAIN_TIMEOUT, async {
        if transport.send_msg(msg).await.is_ok() {
            finish_and_wait_for_peer_close(
                transport,
                #[cfg(feature = "p2p")]
                p2p_conn,
            )
            .await;
        }
    })
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    remote_addr: SocketAddr,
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
    mapreduce_parallelism: usize,
    blob_store: Option<Arc<BlobStore>>,
    action_cache: Option<Arc<ActionCache>>,
    #[cfg(feature = "dashboard")] broadcast_tx: Option<
        tokio::sync::broadcast::Sender<crate::dashboard::dto::DashboardStreamMessage>,
    >,
    #[cfg(feature = "p2p")] p2p_conn: Option<iroh::endpoint::Connection>,
    #[cfg(feature = "p2p")] p2p_conns: Option<
        Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>,
    >,
) -> GridResult<()> {
    let pre_auth = crate::session::PreAuthSession::new_single(
        stream,
        remote_addr,
        wire_codec,
        mapreduce_parallelism,
        #[cfg(feature = "p2p")]
        p2p_conn,
        #[cfg(feature = "p2p")]
        p2p_conns,
    );
    crate::session::WorkerSession::run_connection(
        pre_auth,
        registry,
        queue,
        scheduler_notify,
        waiters,
        heartbeat_interval_secs,
        handshake_timeout,
        shutdown_rx,
        abort_handle,
        wire_codec,
        cluster_secret,
        auth_ctx,
        handshake_permit,
        blob_store,
        action_cache,
        #[cfg(feature = "dashboard")]
        broadcast_tx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(feature = "p2p"), allow(dead_code))]
pub(super) async fn handle_multiplexed_connection<
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    D: AsyncRead + AsyncWrite + Unpin + Send + 'static,
>(
    ctrl_stream: C,
    data_stream: D,
    remote_addr: SocketAddr,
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
    #[cfg(feature = "dashboard")] broadcast_tx: Option<
        tokio::sync::broadcast::Sender<crate::dashboard::dto::DashboardStreamMessage>,
    >,
    #[cfg(feature = "p2p")] p2p_conn: Option<iroh::endpoint::Connection>,
    #[cfg(feature = "p2p")] p2p_conns: Option<
        Arc<tokio::sync::RwLock<HashMap<Uuid, iroh::endpoint::Connection>>>,
    >,
) -> GridResult<()> {
    let pre_auth = crate::session::PreAuthSession::new_multiplexed(
        ctrl_stream,
        data_stream,
        remote_addr,
        wire_codec,
        #[cfg(feature = "p2p")]
        p2p_conn,
        #[cfg(feature = "p2p")]
        p2p_conns,
    );
    crate::session::WorkerSession::run_connection(
        pre_auth,
        registry,
        queue,
        scheduler_notify,
        waiters,
        heartbeat_interval_secs,
        handshake_timeout,
        shutdown_rx,
        abort_handle,
        wire_codec,
        cluster_secret,
        auth_ctx,
        handshake_permit,
        blob_store,
        action_cache,
        #[cfg(feature = "dashboard")]
        broadcast_tx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_master_rendezvous_registration(
    rendezvous_url: String,
    cluster_addr: String,
    web_ui_url: String,
    hostname: String,
    p2p_ticket: Option<String>,
    registry: WorkerRegistry,
    cluster_secret: Option<ClusterSecret>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if let Err(e) = rusty_grid_core::discovery::parse_rendezvous_url(&rendezvous_url) {
        tracing::error!(
            url = %rendezvous_url,
            error = %e,
            "Invalid Master rendezvous URL; disabling rendezvous registration"
        );
        return;
    }

    let cluster_addr = if let Ok(parsed) = cluster_addr.parse::<std::net::SocketAddr>() {
        if parsed.ip().is_unspecified() {
            let local_ip = rusty_grid_core::discovery::get_local_ip_or_loopback();
            format!("{}:{}", local_ip, parsed.port())
        } else {
            cluster_addr
        }
    } else {
        cluster_addr
    };

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let workers_count = registry.list_workers().await.len();
        let mut lease = rusty_grid_core::discovery::RendezvousLease::new(
            &cluster_addr,
            &web_ui_url,
            &hostname,
            p2p_ticket.clone(),
            workers_count,
            120,
        );
        if let Some(ref secret) = cluster_secret {
            lease.sign(secret);
        }
        let retry_delay = match rusty_grid_core::discovery::register_rendezvous_lease(
            &rendezvous_url,
            &lease,
        )
        .await
        {
            Ok(()) => {
                debug!(url = %rendezvous_url, "Successfully renewed Master lease in rendezvous registry");
                Duration::from_secs(30)
            }
            Err(e) => {
                warn!(url = %rendezvous_url, error = %e, "Failed to register Master lease with rendezvous registry");
                Duration::from_secs(2)
            }
        };

        tokio::select! {
            _ = tokio::time::sleep(retry_delay) => {}
            res = shutdown_rx.changed() => {
                if (res.is_ok() && *shutdown_rx.borrow()) || res.is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::arbitrage::MasterLeaseTicket;
    use rusty_grid_core::capabilities::WorkerCapabilities;
    use rusty_grid_core::cluster_auth::client_handshake;
    use rusty_grid_core::noise_auth::{
        v3_client_handshake, MemberEntry, MemberRole, RedactedBytes32,
    };
    use rusty_grid_core::TaskId;
    use uuid::Uuid;

    fn sample_register(worker_id: Uuid) -> WorkerMessage {
        WorkerMessage::Register {
            worker_id,
            capabilities: WorkerCapabilities::default(),
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::empty(),
        }
    }

    #[test]
    fn ensure_v3_key_persisted_validates_config_persists_keys_and_rejects_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        // 1. Missing master_noise_key fails.
        let err = MasterAuthContext::default()
            .ensure_v3_key_persisted()
            .unwrap_err();
        assert!(err.to_string().contains("no OXS-AUTH v3 key"));

        // 2. Ephemeral without state dir fails.
        let kp1 = NodeKeypair::generate().unwrap();
        let ephemeral_ctx = MasterAuthContext {
            master_noise_key: Some(kp1.clone()),
            ephemeral_without_state_dir: true,
            ..Default::default()
        };
        let err = ephemeral_ctx.ensure_v3_key_persisted().unwrap_err();
        assert!(err.to_string().contains("--ephemeral-key"));

        // 3. Members store has save path but master_noise_key_path is None fails.
        let store_with_path = MemberStore::new();
        store_with_path.set_save_path(Some(state_dir.join("members.json")));
        let missing_key_path_ctx = MasterAuthContext {
            master_noise_key: Some(kp1.clone()),
            members: Arc::new(store_with_path),
            ..Default::default()
        };
        assert!(missing_key_path_ctx.ensure_v3_key_persisted().is_err());

        // 4. First persistence saves master_noise.key, sets members save path, and enrolls local-host admin.
        let key_path = state_dir.join("master_noise.key");
        let node_key_path = state_dir.join("node.key");
        let ctx = MasterAuthContext {
            master_noise_key: Some(kp1.clone()),
            master_noise_key_path: Some(key_path.clone()),
            local_node_key_path: Some(node_key_path.clone()),
            ..Default::default()
        };
        let pub_key = ctx.ensure_v3_key_persisted().unwrap();
        assert_eq!(pub_key, *kp1.public_key());
        assert!(key_path.is_file());
        assert!(node_key_path.is_file());
        assert!(ctx.members.has_save_path());
        let host_kp = NodeKeypair::load_file(&node_key_path).unwrap();
        let host_member = ctx.members.get(host_kp.public_key()).unwrap();
        assert!(host_member.has_admin_role());

        // 5. Idempotent second call with the same key succeeds.
        assert_eq!(ctx.ensure_v3_key_persisted().unwrap(), *kp1.public_key());

        // 6. Different in-memory key vs persisted key on disk is refused.
        let kp2 = NodeKeypair::generate().unwrap();
        let mismatch_ctx = MasterAuthContext {
            master_noise_key: Some(kp2),
            master_noise_key_path: Some(key_path),
            ..Default::default()
        };
        let err = mismatch_ctx.ensure_v3_key_persisted().unwrap_err();
        assert!(err.to_string().contains("different public key"));
    }

    #[test]
    fn check_v3_client_message_role_enforces_status_client_admin_and_enroll_rules() {
        let kp_unknown = NodeKeypair::generate().unwrap();
        let kp_empty = NodeKeypair::generate().unwrap();
        let kp_worker = NodeKeypair::generate().unwrap();
        let kp_client = NodeKeypair::generate().unwrap();
        let kp_admin = NodeKeypair::generate().unwrap();

        let store = MemberStore::from_entries(vec![
            MemberEntry::new("empty", *kp_empty.public_key(), vec![]),
            MemberEntry::new("worker", *kp_worker.public_key(), vec![MemberRole::Worker]),
            MemberEntry::new("client", *kp_client.public_key(), vec![MemberRole::Client]),
            MemberEntry::new("admin", *kp_admin.public_key(), vec![MemberRole::Admin]),
        ]);
        let ctx = MasterAuthContext {
            members: Arc::new(store),
            ..Default::default()
        };

        // Un-enrolled key is refused on every command.
        let (_, reason) =
            check_v3_client_message_role(&ctx, kp_unknown.public_key(), &ClientMessage::Hello)
                .unwrap_err();
        assert!(reason.contains("no longer enrolled"));

        // Member with no roles is refused even for read-only ClusterStatus.
        let (_, reason) = check_v3_client_message_role(
            &ctx,
            kp_empty.public_key(),
            &ClientMessage::ClusterStatus,
        )
        .unwrap_err();
        assert!(reason.contains("no roles"));

        // Worker-only member: status commands allowed, client/admin/enroll refused.
        assert!(check_v3_client_message_role(
            &ctx,
            kp_worker.public_key(),
            &ClientMessage::ListWorkers
        )
        .is_ok());
        let (_, reason) = check_v3_client_message_role(
            &ctx,
            kp_worker.public_key(),
            &ClientMessage::GetTaskStatus {
                task_id: TaskId::new(),
            },
        )
        .unwrap_err();
        assert!(reason.contains("client role"));
        let (_, reason) =
            check_v3_client_message_role(&ctx, kp_worker.public_key(), &ClientMessage::ListMembers)
                .unwrap_err();
        assert!(reason.contains("admin role"));
        let (_, reason) = check_v3_client_message_role(
            &ctx,
            kp_worker.public_key(),
            &ClientMessage::Enroll {
                invite_id: "inv".into(),
                proof: RedactedBytes32([0u8; 32]),
                name: "n".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
            },
        )
        .unwrap_err();
        assert!(reason.contains("enroll handshake"));

        // Client-only member: task commands allowed, admin commands refused.
        assert!(check_v3_client_message_role(
            &ctx,
            kp_client.public_key(),
            &ClientMessage::CancelTask {
                task_id: TaskId::new(),
            }
        )
        .is_ok());
        assert!(check_v3_client_message_role(
            &ctx,
            kp_client.public_key(),
            &ClientMessage::ListInvites
        )
        .is_err());

        // Admin-only member: status, client, and admin commands allowed; Enroll still refused.
        assert!(check_v3_client_message_role(
            &ctx,
            kp_admin.public_key(),
            &ClientMessage::ListInvites
        )
        .is_ok());
        assert!(check_v3_client_message_role(
            &ctx,
            kp_admin.public_key(),
            &ClientMessage::GetTaskResult {
                task_id: TaskId::new(),
            }
        )
        .is_ok());
    }

    #[tokio::test]
    async fn authenticate_and_read_first_message_handles_open_v2_and_mode_mismatches() {
        let timeout = Duration::from_secs(5);

        // 1. Open mode accepts plaintext ClientMessage::ClusterStatus.
        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let open_ctx = MasterAuthContext::default();
        let client_fut = async {
            client_t
                .send_msg(&InboundMessage::Client(ClientMessage::ClusterStatus))
                .await
                .unwrap();
        };
        let (srv_res, _) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:1",
                None,
                &open_ctx,
                timeout,
                "test"
            ),
            client_fut
        );
        let (msg, codec, v3_peer) = srv_res.unwrap();
        assert!(matches!(
            msg,
            InboundMessage::Client(ClientMessage::ClusterStatus)
        ));
        assert_eq!(codec, WireCodec::Bincode);
        assert!(v3_peer.is_none());

        // 2. Open mode rejects peer sending OXS-AUTH v2 HELLO with REJECT_NO_SECRET.
        let secret = ClusterSecret::generate().unwrap();
        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:2",
                None,
                &open_ctx,
                timeout,
                "test"
            ),
            client_handshake(&mut client_t, &secret)
        );
        assert!(matches!(srv_res, Err(GridError::AuthFailed(_))));
        assert!(cli_res
            .unwrap_err()
            .to_string()
            .contains("no cluster secret configured"));

        // 3. Open mode returns ConnectionClosed on immediate EOF.
        let (server_io, client_io) = tokio::io::duplex(256);
        drop(client_io);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let err = authenticate_and_read_first_message(
            &mut server_t,
            "127.0.0.1:3",
            None,
            &open_ctx,
            timeout,
            "test",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GridError::ConnectionClosed));

        // 4. Secret mode authenticates valid v2 peer and decrypts first message.
        let secret_ctx = MasterAuthContext {
            auth_mode: AuthMode::Secret,
            ..Default::default()
        };
        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:4",
                Some(&secret),
                &secret_ctx,
                timeout,
                "test"
            ),
            async {
                let key = client_handshake(&mut client_t, &secret).await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Client(ClientMessage::Hello))
                    .await?;
                Ok::<(), GridError>(())
            }
        );
        cli_res.unwrap();
        let (msg, _, v3_peer) = srv_res.unwrap();
        assert!(matches!(msg, InboundMessage::Client(ClientMessage::Hello)));
        assert!(v3_peer.is_none());

        // 5. Secret mode rejects v3 HELLO, and oversized pre-auth frame gets REJECT_AUTH_REQUIRED.
        let master_kp = NodeKeypair::generate().unwrap();
        let peer_kp = NodeKeypair::generate().unwrap();
        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:5",
                Some(&secret),
                &secret_ctx,
                timeout,
                "test"
            ),
            v3_client_handshake(
                &mut client_t,
                &peer_kp,
                master_kp.public_key(),
                HandshakePurpose::Member
            )
        );
        assert!(matches!(srv_res, Err(GridError::AuthFailed(_))));
        assert!(cli_res.is_err());

        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let oversized = vec![b'x'; 1024 + 64];
        let (srv_res, _) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:6",
                Some(&secret),
                &secret_ctx,
                timeout,
                "test"
            ),
            async {
                let _ = client_t.send_raw_frame(oversized.into()).await;
                let _ = client_t.recv_raw_frame().await;
            }
        );
        assert!(srv_res.is_err());

        // 6. Members-only mode rejects v2 HELLO with REJECT_MEMBERS_ONLY and missing master key with AuthFailed.
        let members_only_no_key = MasterAuthContext {
            auth_mode: AuthMode::Members,
            ..Default::default()
        };
        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:7",
                Some(&secret),
                &members_only_no_key,
                timeout,
                "test"
            ),
            client_handshake(&mut client_t, &secret)
        );
        assert!(matches!(srv_res, Err(GridError::AuthFailed(_))));
        assert!(cli_res
            .unwrap_err()
            .to_string()
            .contains(REJECT_MEMBERS_ONLY));

        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, _) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:8",
                None,
                &members_only_no_key,
                timeout,
                "test"
            ),
            v3_client_handshake(
                &mut client_t,
                &peer_kp,
                master_kp.public_key(),
                HandshakePurpose::Member
            )
        );
        assert!(matches!(srv_res, Err(GridError::AuthFailed(_))));

        // 7. Members-only mode rejects plaintext non-HELLO frame with REJECT_AUTH_REQUIRED.
        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, _) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:9",
                None,
                &members_only_no_key,
                timeout,
                "test"
            ),
            async {
                let _ = client_t
                    .send_msg(&InboundMessage::Client(ClientMessage::Hello))
                    .await;
                let _ = client_t.recv_raw_frame().await;
            }
        );
        assert!(srv_res.is_err());
    }

    #[tokio::test]
    async fn authenticate_v3_enforces_enroll_purpose_roles_and_worker_id_ownership() {
        let timeout = Duration::from_secs(5);
        let master_kp = NodeKeypair::generate().unwrap();
        let worker_kp = NodeKeypair::generate().unwrap();
        let other_worker_kp = NodeKeypair::generate().unwrap();
        let client_kp = NodeKeypair::generate().unwrap();
        let enrollee_kp = NodeKeypair::generate().unwrap();

        let store = MemberStore::from_entries(vec![
            MemberEntry::new("w1", *worker_kp.public_key(), vec![MemberRole::Worker]),
            MemberEntry::new(
                "w2",
                *other_worker_kp.public_key(),
                vec![MemberRole::Worker],
            ),
            MemberEntry::new("c1", *client_kp.public_key(), vec![MemberRole::Client]),
        ]);
        let claimed_wid = Uuid::new_v4();
        store
            .claim_worker_id(claimed_wid, &other_worker_kp.member_id())
            .unwrap();

        let ctx = MasterAuthContext {
            auth_mode: AuthMode::Members,
            master_noise_key: Some(master_kp.clone()),
            members: Arc::new(store),
            ..Default::default()
        };

        // 1. Enroll handshake sending non-Enroll first message is rejected.
        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:10",
                None,
                &ctx,
                timeout,
                "test"
            ),
            async {
                let key = v3_client_handshake(
                    &mut client_t,
                    &enrollee_kp,
                    master_kp.public_key(),
                    HandshakePurpose::Enroll,
                )
                .await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Client(ClientMessage::ClusterStatus))
                    .await?;
                Ok::<(), GridError>(())
            }
        );
        cli_res.unwrap();
        let err = srv_res.unwrap_err();
        assert!(err
            .to_string()
            .contains("enroll handshake may only send ClientMessage::Enroll"));

        // 2. Enroll handshake sending ClientMessage::Enroll succeeds.
        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:11",
                None,
                &ctx,
                timeout,
                "test"
            ),
            async {
                let key = v3_client_handshake(
                    &mut client_t,
                    &enrollee_kp,
                    master_kp.public_key(),
                    HandshakePurpose::Enroll,
                )
                .await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Client(ClientMessage::Enroll {
                        invite_id: "inv-1".into(),
                        proof: RedactedBytes32([7u8; 32]),
                        name: "new-box".into(),
                        os: "windows".into(),
                        arch: "x86_64".into(),
                    }))
                    .await?;
                Ok::<(), GridError>(())
            }
        );
        cli_res.unwrap();
        let (msg, _, peer) = srv_res.unwrap();
        assert!(matches!(
            msg,
            InboundMessage::Client(ClientMessage::Enroll { .. })
        ));
        assert_eq!(peer.unwrap().purpose, HandshakePurpose::Enroll);

        // 3. Client-only member sending WorkerMessage::Register receives RegisterAck{accepted:false}.
        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Json);
        let reg_wid = Uuid::new_v4();
        let (srv_res, ack_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:12",
                None,
                &ctx,
                timeout,
                "test"
            ),
            async {
                let key = v3_client_handshake(
                    &mut client_t,
                    &client_kp,
                    master_kp.public_key(),
                    HandshakePurpose::Member,
                )
                .await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Worker(sample_register(reg_wid)))
                    .await?;
                Ok::<Option<MasterMessage>, GridError>(client_t.recv_msg().await?)
            }
        );
        assert!(matches!(srv_res, Err(GridError::AuthFailed(_))));
        match ack_res.unwrap().unwrap() {
            MasterMessage::RegisterAck {
                accepted, message, ..
            } => {
                assert!(!accepted);
                assert!(message.unwrap().contains("worker role"));
            }
            other => panic!("expected RegisterAck refusal, got {other:?}"),
        }

        // 4. Client-only member sending non-Register WorkerMessage is rejected.
        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:13",
                None,
                &ctx,
                timeout,
                "test"
            ),
            async {
                let key = v3_client_handshake(
                    &mut client_t,
                    &client_kp,
                    master_kp.public_key(),
                    HandshakePurpose::Member,
                )
                .await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Worker(WorkerMessage::Disconnecting {
                        worker_id: Uuid::new_v4(),
                        reason: "test".into(),
                    }))
                    .await?;
                Ok::<(), GridError>(())
            }
        );
        cli_res.unwrap();
        assert!(matches!(srv_res, Err(GridError::AuthFailed(_))));

        // 5. Worker-only member trying to hijack another member's worker_id gets RegisterAck refusal.
        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Json);
        let (srv_res, ack_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:14",
                None,
                &ctx,
                timeout,
                "test"
            ),
            async {
                let key = v3_client_handshake(
                    &mut client_t,
                    &worker_kp,
                    master_kp.public_key(),
                    HandshakePurpose::Member,
                )
                .await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Worker(sample_register(claimed_wid)))
                    .await?;
                Ok::<Option<MasterMessage>, GridError>(client_t.recv_msg().await?)
            }
        );
        assert!(srv_res.is_err());
        match ack_res.unwrap().unwrap() {
            MasterMessage::RegisterAck { accepted, .. } => assert!(!accepted),
            other => panic!("expected RegisterAck refusal, got {other:?}"),
        }

        // 6. Worker-only member sending admin ClientMessage gets ClientResponse::Error.
        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Json);
        let (srv_res, resp_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:15",
                None,
                &ctx,
                timeout,
                "test"
            ),
            async {
                let key = v3_client_handshake(
                    &mut client_t,
                    &worker_kp,
                    master_kp.public_key(),
                    HandshakePurpose::Member,
                )
                .await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Client(ClientMessage::ListMembers))
                    .await?;
                Ok::<Option<ClientResponse>, GridError>(client_t.recv_msg().await?)
            }
        );
        assert!(matches!(srv_res, Err(GridError::AuthFailed(_))));
        match resp_res.unwrap().unwrap() {
            ClientResponse::Error { message } => {
                assert!(message.contains("admin role"));
            }
            other => panic!("expected ClientResponse::Error, got {other:?}"),
        }

        // 7. Worker-only member registering an unowned worker_id succeeds and updates last_seen.
        let (server_io, client_io) = tokio::io::duplex(8192);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let free_wid = Uuid::new_v4();
        let (srv_res, cli_res) = tokio::join!(
            authenticate_and_read_first_message(
                &mut server_t,
                "127.0.0.1:16",
                None,
                &ctx,
                timeout,
                "test"
            ),
            async {
                let key = v3_client_handshake(
                    &mut client_t,
                    &worker_kp,
                    master_kp.public_key(),
                    HandshakePurpose::Member,
                )
                .await?;
                client_t.enable_encryption(&key, EndpointRole::Client);
                client_t
                    .send_msg(&InboundMessage::Worker(sample_register(free_wid)))
                    .await?;
                Ok::<(), GridError>(())
            }
        );
        cli_res.unwrap();
        let (msg, _, auth_peer) = srv_res.unwrap();
        assert!(matches!(
            msg,
            InboundMessage::Worker(WorkerMessage::Register { worker_id, .. }) if worker_id == free_wid
        ));
        assert_eq!(auth_peer.unwrap().member_id, worker_kp.member_id());
        assert!(ctx
            .members
            .get(worker_kp.public_key())
            .unwrap()
            .last_seen
            .is_some());
    }

    #[tokio::test]
    async fn reject_master_role_claim_abort_on_drop_and_refusal_drain() {
        let ticket = MasterLeaseTicket {
            cluster_id: Uuid::new_v4(),
            master_id: Uuid::new_v4(),
            lease_sequence: 4,
            authority_score: 3000,
            issued_at_epoch_ms: 1000,
            expires_at_epoch_ms: 2000,
            signature: vec![0u8; 32],
        };
        match reject_master_role_claim(&ticket) {
            MasterMessage::RoleHandoverAck {
                accepted,
                reason,
                task_queue_snapshot,
                connected_workers,
            } => {
                assert!(!accepted);
                assert!(reason.unwrap().contains("not supported"));
                assert!(task_queue_snapshot.is_empty());
                assert!(connected_workers.is_empty());
            }
            other => panic!("expected RoleHandoverAck, got {other:?}"),
        }

        // AbortOnDrop cancels its spawned task on drop.
        let handle = tokio::spawn(std::future::pending::<()>());
        let guard = AbortOnDrop(handle.abort_handle());
        drop(guard);
        assert!(handle.await.unwrap_err().is_cancelled());

        // send_refusal_and_drain delivers the refusal frame and shuts down cleanly.
        let (server_io, client_io) = tokio::io::duplex(4096);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        let mut client_t = MessageTransport::with_codec(client_io, WireCodec::Bincode);
        let refusal = reject_master_role_claim(&ticket);
        let ((), received) = tokio::join!(
            send_refusal_and_drain(
                &mut server_t,
                &refusal,
                #[cfg(feature = "p2p")]
                None,
            ),
            async {
                let msg: Option<MasterMessage> = client_t.recv_msg().await.unwrap();
                drop(client_t);
                msg
            }
        );
        assert_eq!(received, Some(refusal));

        // drain_refusal_stream completes cleanly when peer drops.
        let (server_io, client_io) = tokio::io::duplex(256);
        let mut server_t = MessageTransport::with_codec(server_io, WireCodec::Bincode);
        drop(client_io);
        drain_refusal_stream(
            &mut server_t,
            #[cfg(feature = "p2p")]
            None,
        )
        .await;
    }
}
