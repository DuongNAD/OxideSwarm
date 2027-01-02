//! Plain-data types returned by [`crate::client::ControlClient`] and serialized over JNI
//! (design 0130 D3–D5).

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::noise_auth::{
    InviteSummary, MemberEntry, MemberRole, PendingEnrollmentInfo, PublicKey,
};

use crate::handover::ClientHandoverEvent;
use crate::invite::sanitize_terminal_text;

/// Target cluster address(es) and pinned master identity for [`crate::client::ControlClient`].
#[derive(Clone, PartialEq, Eq)]
pub struct ControlTarget {
    /// Optional LAN address (`host:port` or bare host). Tried first when present.
    pub lan_addr: Option<String>,
    /// Optional iroh P2P ticket. Used directly when `lan_addr` is absent or as fallback if LAN
    /// connection fails.
    pub p2p_ticket: Option<String>,
    /// Master's pinned static OXS-AUTH v3 X25519 public key.
    pub master_key: PublicKey,
    /// Optional custom HTTPS iroh relay URL.
    pub relay_url: Option<String>,
}

impl fmt::Debug for ControlTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlTarget")
            .field("lan_addr", &self.lan_addr)
            .field("p2p_ticket", &self.p2p_ticket.as_ref().map(|_| "<present>"))
            .field("master_key", &self.master_key)
            .field("relay_url", &self.relay_url)
            .finish()
    }
}

/// Which transport route answered a control request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionKind {
    Lan,
    P2p,
}

/// Plain-data representation of an authenticated master handover redirect (design 0127 D6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverUpdate {
    pub old_master_addr: String,
    pub new_master_addr: String,
    pub epoch: u64,
    pub all_addrs: Vec<String>,
}

impl From<&ClientHandoverEvent> for HandoverUpdate {
    fn from(ev: &ClientHandoverEvent) -> Self {
        Self {
            old_master_addr: ev.old_master_addr.clone(),
            new_master_addr: ev.new_master_addr.clone(),
            epoch: ev.epoch,
            all_addrs: ev.all_addrs.clone(),
        }
    }
}

/// Connection metadata returned alongside every [`ControlOutcome`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlCallMeta {
    pub via: ConnectionKind,
    pub connected_addr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<HandoverUpdate>,
}

/// Result wrapper carrying plain data and connection/handover metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlOutcome<T> {
    pub data: T,
    pub meta: ControlCallMeta,
}

/// Machine-readable error category surfaced by [`ControlError`] and JNI JSON error envelopes
/// (design 0130 CT2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlErrorKind {
    AuthFailed,
    AuthRequired,
    HandshakeFailed,
    ConnectionFailed,
    Timeout,
    IncompatibleVersion,
    /// The master answered `ClientResponse::Error` (policy or state refusal, distinct from local
    /// typing/validation errors).
    Refused,
    InvalidInput,
    NotUnlocked,
    Internal,
}

impl ControlErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthFailed => "auth_failed",
            Self::AuthRequired => "auth_required",
            Self::HandshakeFailed => "handshake_failed",
            Self::ConnectionFailed => "connection_failed",
            Self::Timeout => "timeout",
            Self::IncompatibleVersion => "incompatible_version",
            Self::Refused => "refused",
            Self::InvalidInput => "invalid_input",
            Self::NotUnlocked => "not_unlocked",
            Self::Internal => "internal",
        }
    }

    pub fn from_grid_error(err: &GridError) -> Self {
        match err {
            GridError::AuthFailed(_) => Self::AuthFailed,
            GridError::AuthRequired(_) => Self::AuthRequired,
            GridError::HandshakeFailed(_) => Self::HandshakeFailed,
            GridError::ConnectionFailed(_) | GridError::ConnectionClosed | GridError::Io(_) => {
                Self::ConnectionFailed
            }
            GridError::Timeout { .. } => Self::Timeout,
            GridError::IncompatibleVersion(_) => Self::IncompatibleVersion,
            GridError::Config(_) => Self::InvalidInput,
            _ => Self::Internal,
        }
    }
}

/// Structured error returned by [`crate::client::ControlClient`], distinguishing master refusals
/// (`Refused`) from local input errors (`InvalidInput`) and preserving any authenticated master
/// handover that occurred before a post-hop failure (design 0130 CT2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlError {
    pub kind: ControlErrorKind,
    pub message: String,
    pub handover: Option<HandoverUpdate>,
}

impl ControlError {
    pub fn new(kind: ControlErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            handover: None,
        }
    }

    pub fn refused(message: impl Into<String>, handover: Option<HandoverUpdate>) -> Self {
        Self {
            kind: ControlErrorKind::Refused,
            message: message.into(),
            handover,
        }
    }

    pub fn with_handover(mut self, handover: Option<HandoverUpdate>) -> Self {
        if self.handover.is_none() {
            self.handover = handover;
        }
        self
    }
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ControlError {}

impl From<GridError> for ControlError {
    fn from(err: GridError) -> Self {
        Self {
            kind: ControlErrorKind::from_grid_error(&err),
            message: err.to_string(),
            handover: None,
        }
    }
}

/// Result alias for [`crate::client::ControlClient`] operations.
pub type ControlResult<T> = Result<T, ControlError>;

/// Plain-data view of a connected worker machine (design 0130 D4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerInfoData {
    pub name: String,
    pub cpu_cores: usize,
    pub ram_mb: u64,
    pub has_gpu: bool,
    pub is_simulated_gpu: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_mb: Option<u64>,
    pub has_cuda: bool,
    pub has_blender: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blender_version: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_soc_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_battery_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_is_charging: Option<bool>,
    #[serde(default)]
    pub mobile_thermal_throttled: bool,
}

impl From<WorkerCapabilities> for WorkerInfoData {
    fn from(w: WorkerCapabilities) -> Self {
        let (os_ver, soc, bat, chg, thr) = match w.mobile {
            Some(m) => (
                Some(sanitize_terminal_text(&m.os_version)).filter(|s| !s.is_empty()),
                Some(sanitize_terminal_text(&m.soc_model)).filter(|s| !s.is_empty()),
                m.battery_pct,
                m.is_charging,
                m.thermal_throttled,
            ),
            None => (None, None, None, None, false),
        };
        Self {
            name: sanitize_terminal_text(&w.name),
            cpu_cores: w.cpu_cores,
            ram_mb: w.ram_mb,
            has_gpu: w.has_gpu,
            is_simulated_gpu: w.is_simulated_gpu,
            gpu_device_name: w.gpu_device_name.map(|s| sanitize_terminal_text(&s)),
            vram_mb: w.vram_mb,
            has_cuda: w.has_cuda,
            has_blender: w.has_blender,
            blender_version: w.blender_version.map(|s| sanitize_terminal_text(&s)),
            tags: w
                .tags
                .into_iter()
                .map(|t| sanitize_terminal_text(&t))
                .collect(),
            mobile_os_version: os_ver,
            mobile_soc_model: soc,
            mobile_battery_pct: bat,
            mobile_is_charging: chg,
            mobile_thermal_throttled: thr,
        }
    }
}

/// Plain-data cluster overview returned by [`crate::client::ControlClient::cluster_status`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterSummary {
    pub total_tasks: usize,
    pub pending_tasks: usize,
    pub running_tasks: usize,
    pub completed_tasks: usize,
    pub failed_tasks: usize,
    pub cancelled_tasks: usize,
    pub active_bytes: usize,
    pub max_active_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_error: Option<String>,
    pub workers: Vec<WorkerInfoData>,
}

/// Result of cancelling a task by ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelTaskOutcome {
    pub task_id: String,
    pub cancelled: bool,
}

/// Plain-data invite returned by [`crate::client::ControlClient::create_invite`].
///
/// `Debug` redacts `invite_token` and `p2p_ticket` so secrets never leak into logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedInvite {
    pub invite_id: String,
    pub invite_token: String,
    pub roles: Vec<MemberRole>,
    pub max_uses: u32,
    pub expires_at: u64,
    pub require_approval: bool,
    pub master_key_hex: String,
    pub master_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p2p_ticket: Option<String>,
}

impl fmt::Debug for CreatedInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedInvite")
            .field("invite_id", &self.invite_id)
            .field("invite_token", &"<redacted>")
            .field("roles", &self.roles)
            .field("max_uses", &self.max_uses)
            .field("expires_at", &self.expires_at)
            .field("require_approval", &self.require_approval)
            .field("master_key_hex", &self.master_key_hex)
            .field("master_fingerprint", &self.master_fingerprint)
            .field("p2p_ticket", &self.p2p_ticket.as_ref().map(|_| "<present>"))
            .finish()
    }
}

/// Plain-data summary of an active or revoked invite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteItem {
    pub invite_id: String,
    pub roles: Vec<MemberRole>,
    pub uses_remaining: u32,
    pub max_uses: u32,
    pub expires_at: u64,
    pub require_approval: bool,
    pub revoked: bool,
}

impl From<InviteSummary> for InviteItem {
    fn from(s: InviteSummary) -> Self {
        Self {
            invite_id: s.invite_id,
            roles: s.roles,
            uses_remaining: s.uses_remaining,
            max_uses: s.max_uses,
            expires_at: s.expires_at,
            require_approval: s.require_approval,
            revoked: s.revoked,
        }
    }
}

/// Plain-data view of a pending machine enrollment waiting for approval (design 0130 D4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRequestItem {
    pub pending_id: String,
    pub member_id: String,
    pub public_key_hex: String,
    pub fingerprint: String,
    pub name: String,
    pub os: String,
    pub arch: String,
    pub roles: Vec<MemberRole>,
    pub invite_id: String,
    pub master_fingerprint: String,
    pub remote_addr: String,
    pub requested_at: u64,
    pub expires_at: u64,
}

impl From<PendingEnrollmentInfo> for PendingRequestItem {
    fn from(p: PendingEnrollmentInfo) -> Self {
        Self {
            pending_id: p.pending_id,
            member_id: p.member_id,
            public_key_hex: p.public_key.to_hex(),
            fingerprint: p.public_key.fingerprint(),
            name: sanitize_terminal_text(&p.name),
            os: sanitize_terminal_text(&p.os),
            arch: sanitize_terminal_text(&p.arch),
            roles: p.roles,
            invite_id: p.invite_id,
            master_fingerprint: p.master_fingerprint,
            remote_addr: sanitize_terminal_text(&p.remote_addr),
            requested_at: p.requested_at,
            expires_at: p.expires_at,
        }
    }
}

/// Plain-data result of approving a pending enrollment request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedMember {
    pub pending_id: String,
    pub member_id: String,
    pub name: String,
    pub roles: Vec<MemberRole>,
}

/// Plain-data view of an enrolled cluster member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberItem {
    pub id: String,
    pub name: String,
    pub public_key_hex: String,
    pub fingerprint: String,
    pub roles: Vec<MemberRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_invite: Option<String>,
}

impl From<MemberEntry> for MemberItem {
    fn from(m: MemberEntry) -> Self {
        Self {
            id: m.id,
            name: sanitize_terminal_text(&m.name),
            public_key_hex: m.public_key.to_hex(),
            fingerprint: m.public_key.fingerprint(),
            roles: m.roles,
            enrolled_at: m.enrolled_at,
            last_seen: m.last_seen,
            via_invite: m.via_invite.map(|s| sanitize_terminal_text(&s)),
        }
    }
}

/// Plain-data result of revoking a member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeOutcome {
    pub member_id: String,
    pub disconnected_sessions: usize,
}

/// Plain-data result of renaming a member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameOutcome {
    pub member_id: String,
    pub name: String,
}

/// Public identity derived from a device's X25519 private key (safe to display and store in UI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub public_key_hex: String,
    pub member_id: String,
    pub fingerprint: String,
}

/// Freshly generated X25519 device key pair (design 0130 D3).
///
/// The private bytes are held in [`Zeroizing`] memory and never appear in `Debug`.
pub struct GeneratedKeypair {
    pub private_bytes: Zeroizing<[u8; 32]>,
    pub identity: DeviceIdentity,
}

impl fmt::Debug for GeneratedKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeneratedKeypair")
            .field("private_bytes", &"<redacted>")
            .field("identity", &self.identity)
            .finish()
    }
}

/// Non-secret summary of a parsed `oxs1-invite:...` token for UI confirmation before connecting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedInvitePreview {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master: Option<String>,
    pub has_ticket: bool,
    pub master_key_hex: String,
    pub master_fingerprint: String,
    pub invite_id: String,
    pub expires_at: u64,
    pub expired: bool,
    pub roles: Vec<MemberRole>,
    pub require_approval: bool,
}

/// Information displayed on the phone while waiting for admin approval (design 0130 D5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingPromptInfo {
    pub pending_id: String,
    pub pairing_code: String,
    pub master_fingerprint: String,
    pub via: ConnectionKind,
    pub connected_addr: String,
}

/// Result returned when device enrollment completes (design 0130 D5).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrolledResult {
    pub member_id: String,
    pub roles: Vec<MemberRole>,
    pub master_key_hex: String,
    pub master_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p2p_ticket: Option<String>,
    pub via: ConnectionKind,
}

impl fmt::Debug for EnrolledResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrolledResult")
            .field("member_id", &self.member_id)
            .field("roles", &self.roles)
            .field("master_key_hex", &self.master_key_hex)
            .field("master_fingerprint", &self.master_fingerprint)
            .field("lan_addr", &self.lan_addr)
            .field("p2p_ticket", &self.p2p_ticket.as_ref().map(|_| "<present>"))
            .field("via", &self.via)
            .finish()
    }
}

/// Snapshot of a background D5 enrollment session polled by the UI / JNI layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EnrollState {
    Idle,
    Connecting,
    Pending(PairingPromptInfo),
    Enrolled(EnrolledResult),
    Failed { error_kind: String, message: String },
    Cancelled,
}

/// Validates a 6-digit pairing code and optional 16-hex master fingerprint, returning the
/// normalized wire payload (`"123456"` or `"123456@1234-5678-9abc-def0"`).
pub fn normalize_approval_code(
    pairing_code: &str,
    expected_master_fingerprint: Option<&str>,
) -> GridResult<String> {
    let clean_code: String = pairing_code.trim().chars().filter(|c| *c != '-').collect();
    if clean_code.len() != 6 || !clean_code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(GridError::Config(
            "expected a 6-digit pairing code shown on the joining machine (for example 123456)"
                .into(),
        ));
    }
    if let Some(fp) = expected_master_fingerprint
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clean_fp: String = fp.chars().filter(|c| *c != '-').collect();
        if clean_fp.len() != 16 || !clean_fp.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(GridError::Config(
                "expected a 16-hex-character master key fingerprint (for example 1234-5678-9abc-def0)"
                    .into(),
            ));
        }
        return Ok(format!("{clean_code}@{fp}"));
    }
    Ok(clean_code)
}
