//! High-level control client and D3/D5 device identity & pairing flows (design 0130).
//!
//! Uses [`crate::connect::connect_control_target`] so all operations share the exact same
//! LAN-first / P2P-fallback, pinned-key Noise `IK` handshake, and authenticated handover follow
//! logic as `rusty_grid_cli`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::watch;
use uuid::Uuid;
use zeroize::Zeroizing;

use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::noise_auth::{
    compute_enroll_proof, derive_pairing_code, v3_client_handshake_with_hash, HandshakePurpose,
    MemberRole, NodeKeypair, RedactedString, KEY_LEN,
};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse, EndpointRole, MessageTransport};
use rusty_grid_core::TaskId;

use crate::connect::{
    connect_control_target, open_raw_master_stream_with_options, resolve_client_wire_codec,
    AUTH_TIMEOUT,
};
use crate::handover::{ClientHandoverCallback, ClientHandoverEvent};
use crate::invite::InviteToken;
use crate::types::{
    normalize_approval_code, ApprovedMember, CancelTaskOutcome, ClusterSummary, ConnectionKind,
    ControlCallMeta, ControlOutcome, ControlTarget, CreatedInvite, DeviceIdentity, EnrollState,
    EnrolledResult, GeneratedKeypair, InviteItem, MemberItem, PairingPromptInfo,
    ParsedInvitePreview, PendingRequestItem, RenameOutcome, RevokeOutcome, WorkerInfoData,
};

/// Maximum wait for a single RPC reply after the connection and `Hello` check succeed.
pub const CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum wait for a pending enrollment approval (matches master 10 min pending TTL + slack).
const ENROLL_WAIT_TIMEOUT: Duration = Duration::from_secs(600);

/// Generates a fresh 32-byte X25519 device key pair from the OS CSPRNG (design 0130 D3).
///
/// The returned private bytes live in [`Zeroizing`] memory so the caller (e.g., Android Keystore
/// wrapper) can encrypt them and wipe them promptly.
pub fn generate_device_keypair() -> GridResult<GeneratedKeypair> {
    let mut raw = Zeroizing::new([0u8; KEY_LEN]);
    SystemRandom::new()
        .fill(&mut *raw)
        .map_err(|_| GridError::Config("OS CSPRNG failed".into()))?;
    let kp = NodeKeypair::from_private_bytes(*raw)?;
    let identity = DeviceIdentity {
        public_key_hex: kp.public_key_hex(),
        member_id: kp.member_id(),
        fingerprint: kp.fingerprint(),
    };
    Ok(GeneratedKeypair {
        private_bytes: raw,
        identity,
    })
}

/// Derives the public [`DeviceIdentity`] from a 32-byte X25519 private key.
pub fn derive_device_identity(private_bytes: &[u8; KEY_LEN]) -> GridResult<DeviceIdentity> {
    let kp = NodeKeypair::from_private_bytes(*private_bytes)?;
    Ok(DeviceIdentity {
        public_key_hex: kp.public_key_hex(),
        member_id: kp.member_id(),
        fingerprint: kp.fingerprint(),
    })
}

/// Parses an `oxs1-invite:...` string into a non-secret [`ParsedInvitePreview`] for UI display.
pub fn parse_invite_token(raw_token: &str) -> GridResult<ParsedInvitePreview> {
    let token = InviteToken::decode(raw_token).map_err(|e| GridError::Config(e.to_string()))?;
    Ok(ParsedInvitePreview {
        master: token.master.clone(),
        has_ticket: token.ticket.is_some(),
        master_key_hex: token.master_key.to_hex(),
        master_fingerprint: token.master_key.fingerprint(),
        invite_id: token.invite_id.clone(),
        expires_at: token.expires_at,
        expired: token.is_expired(),
        roles: token.roles.clone(),
        require_approval: token.require_approval,
    })
}

/// Authenticated control client for the owner's device (design 0130 D4).
#[derive(Clone)]
pub struct ControlClient {
    target: Arc<Mutex<ControlTarget>>,
    node_key: NodeKeypair,
    on_handover: Option<ClientHandoverCallback>,
}

impl std::fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlClient")
            .field("target", &self.target())
            .field("member_id", &self.node_key.member_id())
            .finish()
    }
}

impl ControlClient {
    /// Creates a new [`ControlClient`] authenticated with `node_key` against `target`.
    pub fn new(target: ControlTarget, node_key: NodeKeypair) -> GridResult<Self> {
        let has_lan = target
            .lan_addr
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_ticket = target
            .p2p_ticket
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if !has_lan && !has_ticket {
            return Err(GridError::Config(
                "ControlClient requires at least a LAN address or a P2P ticket".into(),
            ));
        }
        Ok(Self {
            target: Arc::new(Mutex::new(target)),
            node_key,
            on_handover: None,
        })
    }

    /// Attaches a callback invoked whenever an authenticated handover redirect updates the master
    /// address (design 0127 D6).
    pub fn with_handover_callback(mut self, callback: ClientHandoverCallback) -> Self {
        self.on_handover = Some(callback);
        self
    }

    /// Returns a snapshot of the current target (including any updated LAN address learned via
    /// master handover).
    pub fn target(&self) -> ControlTarget {
        self.target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Replaces the mutable LAN address, P2P ticket, and/or relay URL while keeping the pinned
    /// `master_key`.
    pub fn update_target_addresses(
        &self,
        lan_addr: Option<String>,
        p2p_ticket: Option<String>,
        relay_url: Option<String>,
    ) -> GridResult<()> {
        let has_lan = lan_addr.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_ticket = p2p_ticket.as_deref().is_some_and(|s| !s.trim().is_empty());
        if !has_lan && !has_ticket {
            return Err(GridError::Config(
                "target must keep at least a LAN address or a P2P ticket".into(),
            ));
        }
        let mut guard = self.target.lock().unwrap_or_else(|e| e.into_inner());
        guard.lan_addr = lan_addr.filter(|s| !s.trim().is_empty());
        guard.p2p_ticket = p2p_ticket.filter(|s| !s.trim().is_empty());
        guard.relay_url = relay_url.filter(|s| !s.trim().is_empty());
        Ok(())
    }

    /// Returns this client's public device identity.
    pub fn identity(&self) -> DeviceIdentity {
        DeviceIdentity {
            public_key_hex: self.node_key.public_key_hex(),
            member_id: self.node_key.member_id(),
            fingerprint: self.node_key.fingerprint(),
        }
    }

    async fn rpc<T>(
        &self,
        msg: &ClientMessage,
        parse: impl FnOnce(ClientResponse, &ControlCallMeta) -> GridResult<T>,
    ) -> GridResult<ControlOutcome<T>> {
        let target = self.target();
        let (mut transport, meta) = connect_control_target(&target, &self.node_key).await?;

        if let Some(ref handover) = meta.handover {
            {
                let mut guard = self.target.lock().unwrap_or_else(|e| e.into_inner());
                guard.lan_addr = Some(handover.new_master_addr.clone());
            }
            if let Some(ref cb) = self.on_handover {
                let ev = ClientHandoverEvent {
                    old_master_addr: handover.old_master_addr.clone(),
                    new_master_addr: handover.new_master_addr.clone(),
                    epoch: handover.epoch,
                    all_addrs: handover.all_addrs.clone(),
                };
                (cb.0)(&ev);
            }
        }

        let reply = tokio::time::timeout(CONTROL_RPC_TIMEOUT, async {
            transport.send_msg(msg).await?;
            transport.recv_msg::<ClientResponse>().await
        })
        .await
        .map_err(|_| GridError::Timeout {
            operation: "control_rpc".into(),
            duration_secs: CONTROL_RPC_TIMEOUT.as_secs(),
        })??
        .ok_or(GridError::ConnectionClosed)?;

        if let ClientResponse::Error { message } = reply {
            return Err(GridError::Config(message));
        }
        let data = parse(reply, &meta)?;
        Ok(ControlOutcome { data, meta })
    }

    /// Fetches overall cluster task counts and connected worker snapshots (design 0130 D4).
    pub async fn cluster_status(&self) -> GridResult<ControlOutcome<ClusterSummary>> {
        self.rpc(&ClientMessage::ClusterStatus, |resp, _| match resp {
            ClientResponse::ClusterStatus {
                total_tasks,
                pending_tasks,
                running_tasks,
                completed_tasks,
                failed_tasks,
                cancelled_tasks,
                active_bytes,
                max_active_bytes,
                store_error,
                workers,
            } => Ok(ClusterSummary {
                total_tasks,
                pending_tasks,
                running_tasks,
                completed_tasks,
                failed_tasks,
                cancelled_tasks,
                active_bytes,
                max_active_bytes,
                store_error,
                workers: workers.into_iter().map(WorkerInfoData::from).collect(),
            }),
            other => Err(GridError::UnexpectedMessage {
                expected: "ClusterStatus".into(),
                actual: format!("{other:?}"),
            }),
        })
        .await
    }

    /// Lists connected workers (design 0130 D4).
    pub async fn list_workers(&self) -> GridResult<ControlOutcome<Vec<WorkerInfoData>>> {
        self.rpc(&ClientMessage::ListWorkers, |resp, _| match resp {
            ClientResponse::WorkerList { workers } => {
                Ok(workers.into_iter().map(WorkerInfoData::from).collect())
            }
            other => Err(GridError::UnexpectedMessage {
                expected: "WorkerList".into(),
                actual: format!("{other:?}"),
            }),
        })
        .await
    }

    /// Cancels a queued or running task by ID (kept in the library per design 0130 D4).
    pub async fn cancel_task(
        &self,
        task_id: Uuid,
    ) -> GridResult<ControlOutcome<CancelTaskOutcome>> {
        self.rpc(
            &ClientMessage::CancelTask {
                task_id: TaskId::from_uuid(task_id),
            },
            |resp, _| match resp {
                ClientResponse::TaskCancelled { task_id, success } => Ok(CancelTaskOutcome {
                    task_id: task_id.to_string(),
                    cancelled: success,
                }),
                other => Err(GridError::UnexpectedMessage {
                    expected: "TaskCancelled".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Creates a new enrollment invite and returns its encoded `oxs1-invite:...` token (D4).
    pub async fn create_invite(
        &self,
        roles: Vec<MemberRole>,
        max_uses: u32,
        expires_in_secs: u64,
        require_approval: bool,
    ) -> GridResult<ControlOutcome<CreatedInvite>> {
        let target_snapshot = self.target();
        self.rpc(
            &ClientMessage::CreateInvite {
                roles,
                max_uses,
                expires_in_secs,
                require_approval,
            },
            move |resp, meta| match resp {
                ClientResponse::InviteCreated {
                    invite_id,
                    invite_secret,
                    roles,
                    max_uses,
                    expires_at,
                    require_approval,
                    master_key,
                    p2p_ticket,
                } => {
                    let lan = if meta.via == ConnectionKind::Lan {
                        Some(meta.connected_addr.clone())
                    } else {
                        target_snapshot.lan_addr.clone()
                    };
                    let ticket = p2p_ticket.or(target_snapshot.p2p_ticket);
                    let token = InviteToken {
                        master: lan,
                        ticket: ticket.clone(),
                        master_key,
                        invite_id: invite_id.clone(),
                        invite_secret,
                        expires_at,
                        roles: roles.clone(),
                        require_approval,
                    };
                    Ok(CreatedInvite {
                        invite_id,
                        invite_token: token.encode(),
                        roles,
                        max_uses,
                        expires_at,
                        require_approval,
                        master_key_hex: master_key.to_hex(),
                        master_fingerprint: master_key.fingerprint(),
                        p2p_ticket: ticket,
                    })
                }
                other => Err(GridError::UnexpectedMessage {
                    expected: "InviteCreated".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Lists all active and revoked invites (D4).
    pub async fn list_invites(&self) -> GridResult<ControlOutcome<Vec<InviteItem>>> {
        self.rpc(&ClientMessage::ListInvites, |resp, _| match resp {
            ClientResponse::InvitesList { invites } => {
                Ok(invites.into_iter().map(InviteItem::from).collect())
            }
            other => Err(GridError::UnexpectedMessage {
                expected: "InvitesList".into(),
                actual: format!("{other:?}"),
            }),
        })
        .await
    }

    /// Revokes an invite by ID or unique prefix (D4).
    pub async fn revoke_invite(&self, invite_id: &str) -> GridResult<ControlOutcome<String>> {
        let trimmed = invite_id.trim();
        if trimmed.is_empty() {
            return Err(GridError::Config("invite_id cannot be empty".into()));
        }
        self.rpc(
            &ClientMessage::RevokeInvite {
                invite_id: trimmed.to_string(),
            },
            |resp, _| match resp {
                ClientResponse::InviteRevoked { invite_id } => Ok(invite_id),
                other => Err(GridError::UnexpectedMessage {
                    expected: "InviteRevoked".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Lists pending enrollment requests waiting for approval (D4).
    pub async fn list_pending_enrollments(
        &self,
    ) -> GridResult<ControlOutcome<Vec<PendingRequestItem>>> {
        self.rpc(
            &ClientMessage::ListPendingEnrollments,
            |resp, _| match resp {
                ClientResponse::PendingEnrollmentsList { pending } => {
                    Ok(pending.into_iter().map(PendingRequestItem::from).collect())
                }
                other => Err(GridError::UnexpectedMessage {
                    expected: "PendingEnrollmentsList".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Approves a pending enrollment request after verifying the 6-digit pairing code (D4).
    pub async fn approve_enrollment(
        &self,
        pending_id: &str,
        pairing_code: &str,
        expected_master_fingerprint: Option<&str>,
    ) -> GridResult<ControlOutcome<ApprovedMember>> {
        let pid = pending_id.trim();
        if pid.is_empty() {
            return Err(GridError::Config("pending_id cannot be empty".into()));
        }
        let wire_code = normalize_approval_code(pairing_code, expected_master_fingerprint)?;
        self.rpc(
            &ClientMessage::ApproveEnrollment {
                pending_id: pid.to_string(),
                pairing_code: RedactedString(wire_code),
            },
            |resp, _| match resp {
                ClientResponse::EnrollmentApproved {
                    pending_id,
                    member_id,
                    name,
                    roles,
                } => Ok(ApprovedMember {
                    pending_id,
                    member_id,
                    name,
                    roles,
                }),
                other => Err(GridError::UnexpectedMessage {
                    expected: "EnrollmentApproved".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Rejects a pending enrollment request (D4).
    pub async fn reject_enrollment(&self, pending_id: &str) -> GridResult<ControlOutcome<String>> {
        let pid = pending_id.trim();
        if pid.is_empty() {
            return Err(GridError::Config("pending_id cannot be empty".into()));
        }
        self.rpc(
            &ClientMessage::RejectEnrollment {
                pending_id: pid.to_string(),
            },
            |resp, _| match resp {
                ClientResponse::EnrollmentRejected { pending_id } => Ok(pending_id),
                other => Err(GridError::UnexpectedMessage {
                    expected: "EnrollmentRejected".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Lists enrolled cluster members (D4).
    pub async fn list_members(&self) -> GridResult<ControlOutcome<Vec<MemberItem>>> {
        self.rpc(&ClientMessage::ListMembers, |resp, _| match resp {
            ClientResponse::MembersList { members } => {
                Ok(members.into_iter().map(MemberItem::from).collect())
            }
            other => Err(GridError::UnexpectedMessage {
                expected: "MembersList".into(),
                actual: format!("{other:?}"),
            }),
        })
        .await
    }

    /// Revokes an enrolled member by ID, unique prefix, or name (D4).
    pub async fn revoke_member(&self, target: &str) -> GridResult<ControlOutcome<RevokeOutcome>> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(GridError::Config("target cannot be empty".into()));
        }
        self.rpc(
            &ClientMessage::RevokeMember {
                target: trimmed.to_string(),
            },
            |resp, _| match resp {
                ClientResponse::MemberRevoked {
                    member_id,
                    disconnected_sessions,
                } => Ok(RevokeOutcome {
                    member_id,
                    disconnected_sessions,
                }),
                other => Err(GridError::UnexpectedMessage {
                    expected: "MemberRevoked".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Renames an enrolled member by ID, unique prefix, or name (D4).
    pub async fn rename_member(
        &self,
        target: &str,
        new_name: &str,
    ) -> GridResult<ControlOutcome<RenameOutcome>> {
        let trimmed = target.trim();
        let clean_name = new_name.trim();
        if trimmed.is_empty() {
            return Err(GridError::Config("target cannot be empty".into()));
        }
        if clean_name.is_empty() {
            return Err(GridError::Config("new_name cannot be empty".into()));
        }
        self.rpc(
            &ClientMessage::RenameMember {
                target: trimmed.to_string(),
                new_name: clean_name.to_string(),
            },
            |resp, _| match resp {
                ClientResponse::MemberRenamed { member_id, name } => {
                    Ok(RenameOutcome { member_id, name })
                }
                other => Err(GridError::UnexpectedMessage {
                    expected: "MemberRenamed".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }

    /// Releases a stopped worker's persisted ID claim (D4).
    pub async fn release_worker_id(&self, worker_id: Uuid) -> GridResult<ControlOutcome<Uuid>> {
        self.rpc(
            &ClientMessage::ReleaseWorkerId { worker_id },
            |resp, _| match resp {
                ClientResponse::WorkerIdReleased { worker_id } => Ok(worker_id),
                other => Err(GridError::UnexpectedMessage {
                    expected: "WorkerIdReleased".into(),
                    actual: format!("{other:?}"),
                }),
            },
        )
        .await
    }
}

async fn open_enroll_stream(
    token: &InviteToken,
    relay_url: Option<&str>,
) -> GridResult<(
    String,
    rusty_grid_core::transport::GridStream,
    ConnectionKind,
)> {
    let lan = token
        .master
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ticket = token
        .ticket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(lan_addr) = lan {
        match open_raw_master_stream_with_options(lan_addr, None, relay_url, false).await {
            Ok((addr, stream, via_p2p)) => {
                let kind = if via_p2p {
                    ConnectionKind::P2p
                } else {
                    ConnectionKind::Lan
                };
                return Ok((addr, stream, kind));
            }
            Err(lan_err) => {
                let Some(p2p_ticket) = ticket else {
                    return Err(lan_err);
                };
                let (addr, stream, _) =
                    open_raw_master_stream_with_options(p2p_ticket, None, relay_url, false)
                        .await
                        .map_err(|p2p_err| {
                            GridError::ConnectionFailed(format!(
                        "LAN ({lan_addr}) failed ({lan_err}); P2P fallback also failed ({p2p_err})"
                    ))
                        })?;
                return Ok((addr, stream, ConnectionKind::P2p));
            }
        }
    }
    let p2p_ticket = ticket.ok_or_else(|| {
        GridError::Config("invite has neither a master address nor a P2P ticket".into())
    })?;
    let (addr, stream, _) =
        open_raw_master_stream_with_options(p2p_ticket, None, relay_url, false).await?;
    Ok((addr, stream, ConnectionKind::P2p))
}

/// Redeems an `oxs1-invite:...` string with `node_key` (design 0130 D5).
///
/// Connects LAN-first then P2P with the invite's pinned `master_key`, derives the 6-digit pairing
/// code from the Noise handshake hash, invokes `on_pending` so the caller can show the 6 digits
/// while waiting for admin approval, confirms enrollment with `Hello`, and returns the enrolled
/// cluster details. Setting `*cancel_rx` to `true` aborts waiting cleanly.
#[allow(clippy::too_many_arguments)]
pub async fn enroll_with_invite(
    raw_invite: &str,
    node_key: &NodeKeypair,
    device_name: &str,
    os: &str,
    arch: &str,
    relay_url: Option<&str>,
    mut cancel_rx: Option<watch::Receiver<bool>>,
    on_pending: impl FnOnce(PairingPromptInfo),
) -> GridResult<EnrolledResult> {
    let token = InviteToken::decode(raw_invite).map_err(|e| GridError::Config(e.to_string()))?;
    if token.is_expired() {
        return Err(GridError::AuthFailed("this invite has expired".into()));
    }
    let clean_name = device_name.trim();
    if clean_name.is_empty() {
        return Err(GridError::Config("device name cannot be empty".into()));
    }

    let codec = resolve_client_wire_codec()?;
    let (connected_addr, stream, via) = open_enroll_stream(&token, relay_url).await?;
    let mut transport = MessageTransport::with_codec(stream, codec);

    let (session_key, hs_hash) = tokio::time::timeout(
        AUTH_TIMEOUT,
        v3_client_handshake_with_hash(
            &mut transport,
            node_key,
            &token.master_key,
            HandshakePurpose::Enroll,
        ),
    )
    .await
    .map_err(|_| GridError::Timeout {
        operation: "enroll_handshake".into(),
        duration_secs: AUTH_TIMEOUT.as_secs(),
    })??;
    transport.enable_encryption(&session_key, EndpointRole::Client);

    let pairing_code = derive_pairing_code(&hs_hash).as_str().to_string();
    let proof = compute_enroll_proof(&token.invite_secret.0, &hs_hash);

    transport
        .send_msg(&ClientMessage::Enroll {
            invite_id: token.invite_id.clone(),
            proof,
            name: clean_name.to_string(),
            os: os.trim().to_string(),
            arch: arch.trim().to_string(),
        })
        .await?;

    let mut pending_notified = Some(on_pending);
    let deadline = tokio::time::Instant::now() + ENROLL_WAIT_TIMEOUT;
    let (member_id, roles) = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(GridError::Timeout {
                operation: "enroll_approval".into(),
                duration_secs: ENROLL_WAIT_TIMEOUT.as_secs(),
            });
        }
        let next_msg = if let Some(ref mut rx) = cancel_rx {
            tokio::select! {
                res = rx.changed() => {
                    if res.is_err() || *rx.borrow_and_update() {
                        return Err(GridError::Config("enrollment cancelled".into()));
                    }
                    continue;
                }
                res = tokio::time::timeout(remaining, transport.recv_msg::<ClientResponse>()) => res,
            }
        } else {
            tokio::time::timeout(remaining, transport.recv_msg::<ClientResponse>()).await
        };
        let reply = next_msg
            .map_err(|_| GridError::Timeout {
                operation: "enroll_approval".into(),
                duration_secs: ENROLL_WAIT_TIMEOUT.as_secs(),
            })??
            .ok_or(GridError::ConnectionClosed)?;

        match reply {
            ClientResponse::EnrollPending { pending_id } => {
                if let Some(cb) = pending_notified.take() {
                    cb(PairingPromptInfo {
                        pending_id,
                        pairing_code: pairing_code.clone(),
                        master_fingerprint: token.master_key.fingerprint(),
                        via,
                        connected_addr: connected_addr.clone(),
                    });
                }
            }
            ClientResponse::EnrollKeepalive => {}
            ClientResponse::Enrolled { member_id, roles } => break (member_id, roles),
            ClientResponse::EnrollRejected { message } | ClientResponse::Error { message } => {
                return Err(GridError::AuthFailed(message));
            }
            other => {
                return Err(GridError::UnexpectedMessage {
                    expected: "EnrollPending/Enrolled".into(),
                    actual: format!("{other:?}"),
                });
            }
        }
    };

    // Confirm enrollment on the same stream so the master commits the pending approval (0051 D4).
    let confirm_reply = tokio::time::timeout(AUTH_TIMEOUT, async {
        transport.send_msg(&ClientMessage::Hello).await?;
        transport.recv_msg::<ClientResponse>().await
    })
    .await
    .map_err(|_| GridError::Timeout {
        operation: "enroll_confirm".into(),
        duration_secs: AUTH_TIMEOUT.as_secs(),
    })??;
    match confirm_reply {
        Some(ClientResponse::Hello { .. }) => {}
        Some(ClientResponse::Error { message }) => return Err(GridError::AuthFailed(message)),
        Some(other) => {
            return Err(GridError::UnexpectedMessage {
                expected: "Hello".into(),
                actual: format!("{other:?}"),
            });
        }
        None => return Err(GridError::ConnectionClosed),
    }

    Ok(EnrolledResult {
        member_id,
        roles,
        master_key_hex: token.master_key.to_hex(),
        master_fingerprint: token.master_key.fingerprint(),
        lan_addr: if via == ConnectionKind::Lan {
            Some(connected_addr)
        } else {
            token.master
        },
        p2p_ticket: token.ticket,
        via,
    })
}

/// Non-blocking handle for a D5 pairing session, polled by UI / JNI callers so threads never
/// block while waiting for admin approval.
pub struct EnrollSession {
    state: Arc<Mutex<EnrollState>>,
    cancel_tx: watch::Sender<bool>,
}

impl EnrollSession {
    /// Spawns a background enrollment task on `handle`.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        handle: &tokio::runtime::Handle,
        raw_invite: String,
        node_key: NodeKeypair,
        device_name: String,
        os: String,
        arch: String,
        relay_url: Option<String>,
        classify_error: fn(&GridError) -> &'static str,
    ) -> Self {
        let state = Arc::new(Mutex::new(EnrollState::Connecting));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let state_task = Arc::clone(&state);
        let state_cb = Arc::clone(&state);
        handle.spawn(async move {
            let res = enroll_with_invite(
                &raw_invite,
                &node_key,
                &device_name,
                &os,
                &arch,
                relay_url.as_deref(),
                Some(cancel_rx),
                move |info| {
                    if let Ok(mut g) = state_cb.lock() {
                        *g = EnrollState::Pending(info);
                    }
                },
            )
            .await;
            if let Ok(mut g) = state_task.lock() {
                if matches!(*g, EnrollState::Cancelled) {
                    return;
                }
                *g = match res {
                    Ok(enrolled) => EnrollState::Enrolled(enrolled),
                    Err(GridError::Config(ref msg)) if msg == "enrollment cancelled" => {
                        EnrollState::Cancelled
                    }
                    Err(e) => EnrollState::Failed {
                        error_kind: classify_error(&e).to_string(),
                        message: e.to_string(),
                    },
                };
            }
        });
        Self { state, cancel_tx }
    }

    /// Returns a snapshot of the current enrollment state.
    pub fn snapshot(&self) -> EnrollState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Cancels the background enrollment task cleanly.
    pub fn cancel(&self) {
        if let Ok(mut g) = self.state.lock() {
            if matches!(*g, EnrollState::Connecting | EnrollState::Pending(_)) {
                *g = EnrollState::Cancelled;
            }
        }
        let _ = self.cancel_tx.send(true);
    }
}
