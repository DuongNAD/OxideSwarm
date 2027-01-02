//! Admin-only dashboard HTTP handlers for OXS-AUTH v3 cluster members, pending enrollments,
//! active member connections, and invite tokens (`ENROLL-1d`, design 0051).

use std::collections::HashSet;
use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::{rejection::JsonRejection, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
    Extension,
};
use serde::{Deserialize, Serialize};

use rusty_grid_core::noise_auth::{
    invite_payload_check_hex, MemberEntry, MemberRole, PendingEnrollmentInfo,
};
use rusty_grid_core::GridError;

use crate::auth::AuthIdentity;
use crate::member_connections::ActiveMemberConnection;
use crate::server::{revoke_member_with_teardown, run_member_store_blocking, AdminCaller};

use super::{json_error, WebUiState};

const INVITE_PREFIX: &str = "oxs1-invite:";

/// Name of the dashboard caller for the audit log: the token name, or `local` for the loopback
/// bypass.
fn actor(identity: &Option<Extension<AuthIdentity>>) -> &str {
    match identity {
        Some(Extension(id)) if id.is_bypassed => "local",
        Some(Extension(id)) => id.name.as_str(),
        None => "unknown",
    }
}
const MAX_FIELD_LEN: usize = 2048;
const DEFAULT_INVITE_EXPIRES_SECS: u64 = 24 * 3600;

#[derive(Debug, Serialize)]
struct MemberDto {
    id: String,
    name: String,
    public_key: rusty_grid_core::noise_auth::PublicKey,
    fingerprint: String,
    roles: Vec<MemberRole>,
    enrolled_at: Option<u64>,
    last_seen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    via_invite: Option<String>,
}

impl From<MemberEntry> for MemberDto {
    fn from(entry: MemberEntry) -> Self {
        let fingerprint = entry.public_key.fingerprint();
        Self {
            id: entry.id,
            name: entry.name,
            public_key: entry.public_key,
            fingerprint,
            roles: entry.roles,
            enrolled_at: entry.enrolled_at,
            last_seen: entry.last_seen,
            via_invite: entry.via_invite,
        }
    }
}

#[derive(Debug, Serialize)]
struct MembersListResponse {
    members: Vec<MemberDto>,
    pending: Vec<PendingEnrollmentInfo>,
    active_connections: Vec<ActiveMemberConnection>,
    auth_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    master_fingerprint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApproveMemberPayload {
    pairing_code: String,
    #[serde(default)]
    fingerprint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RenameMemberPayload {
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInvitePayload {
    #[serde(default)]
    roles: Option<Vec<MemberRole>>,
    #[serde(default)]
    max_uses: Option<u32>,
    #[serde(default)]
    expires_in_secs: Option<u64>,
    #[serde(default)]
    require_approval: Option<bool>,
    #[serde(default)]
    master_addr: Option<String>,
}

#[derive(Debug, Serialize)]
struct InviteCreatedResponse {
    invite: String,
    invite_id: String,
    roles: Vec<MemberRole>,
    max_uses: u32,
    uses_remaining: u32,
    expires_at: u64,
    require_approval: bool,
    master_fingerprint: String,
}

#[derive(Debug, Serialize)]
struct InvitePayloadJson<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    m: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    t: Option<&'a str>,
    mk: String,
    id: &'a str,
    s: String,
    exp: u64,
    r: &'a [MemberRole],
    ap: bool,
}

fn parse_json<T>(payload: Result<Json<T>, JsonRejection>) -> Result<T, (StatusCode, String)> {
    match payload {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => {
            let status = match rejection.status() {
                StatusCode::UNPROCESSABLE_ENTITY | StatusCode::UNSUPPORTED_MEDIA_TYPE => {
                    StatusCode::BAD_REQUEST
                }
                other => other,
            };
            Err((status, rejection.body_text()))
        }
    }
}

fn map_member_store_error(err: GridError, not_found_prefix: &str) -> Response {
    match err {
        GridError::AuthFailed(inner) => json_error(StatusCode::FORBIDDEN, inner),
        GridError::Config(inner) if inner.starts_with(not_found_prefix) => {
            json_error(StatusCode::NOT_FOUND, inner)
        }
        GridError::Config(inner) => json_error(StatusCode::BAD_REQUEST, inner),
        other => json_error(StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
    }
}

fn normalize_pairing_code(raw: &str) -> Result<String, String> {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect();
    if clean.len() != 6 || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return Err("pairing_code must be exactly 6 digits".into());
    }
    Ok(clean)
}

fn normalize_fingerprint(raw: &str) -> Result<String, String> {
    let clean: String = raw.trim().replace('-', "").to_ascii_lowercase();
    if clean.len() != 16 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("fingerprint must be 16 hexadecimal characters".into());
    }
    Ok(clean)
}

fn field_ok(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_FIELD_LEN && !value.chars().any(char::is_whitespace)
}

fn resolve_invite_master_addr(
    server_addr: SocketAddr,
    override_addr: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(raw) = override_addr {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if !field_ok(trimmed) {
                return Err(
                    "master_addr must not contain whitespace or exceed 2048 characters".into(),
                );
            }
            return Ok(Some(trimmed.to_string()));
        }
    }
    let ip = if server_addr.ip().is_unspecified() {
        rusty_grid_core::discovery::get_local_ip_or_loopback()
    } else {
        server_addr.ip()
    };
    Ok(Some(SocketAddr::new(ip, server_addr.port()).to_string()))
}

/// Encodes `bytes` using RFC 4648 URL-safe base64 without padding (`=` omitted), matching
/// `base64::engine::general_purpose::URL_SAFE_NO_PAD`.
fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

/// `GET /api/members`: returns enrolled members (with public key fingerprints, never private keys),
/// pending enrollment requests (never `pairing_code`), and active member connections (never
/// `CancellationToken`).
pub(super) async fn api_get_members(State(state): State<WebUiState>) -> Response {
    let members: Vec<MemberDto> = state
        .auth_ctx
        .members
        .list_members()
        .into_iter()
        .map(MemberDto::from)
        .collect();
    let pending = state.auth_ctx.members.list_pending();
    let active_connections = state.auth_ctx.member_connections.list_active();
    let master_fingerprint = state
        .auth_ctx
        .master_noise_key
        .as_ref()
        .map(|kp| kp.fingerprint());

    Json(MembersListResponse {
        members,
        pending,
        active_connections,
        auth_mode: state.auth_ctx.auth_mode.to_string(),
        master_fingerprint,
    })
    .into_response()
}

/// `POST /api/members/{target}/approve`: verifies the 6-digit pairing code (and optional master key
/// fingerprint) and enrolls the pending machine.
pub(super) async fn api_approve_member(
    State(state): State<WebUiState>,
    Path(target): Path<String>,
    identity: Option<Extension<AuthIdentity>>,
    payload: Result<Json<ApproveMemberPayload>, JsonRejection>,
) -> Response {
    let payload = match parse_json(payload) {
        Ok(p) => p,
        Err((status, msg)) => return json_error(status, msg),
    };
    let clean_code = match normalize_pairing_code(&payload.pairing_code) {
        Ok(code) => code,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };
    let formatted_code = match payload
        .fingerprint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(fp) => match normalize_fingerprint(fp) {
            Ok(clean_fp) => format!("{clean_code}@{clean_fp}"),
            Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
        },
        None => clean_code,
    };

    let members_store = state.auth_ctx.members.clone();
    match run_member_store_blocking(move || {
        members_store.approve_pending(&target, &formatted_code, AdminCaller::Dashboard)
    })
    .await
    {
        Ok(entry) => {
            tracing::info!(actor = actor(&identity), member = %entry.id, name = %entry.name, "dashboard: member approved");
            (StatusCode::OK, Json(MemberDto::from(entry))).into_response()
        }
        Err(err) => map_member_store_error(err, "no pending"),
    }
}

/// `POST /api/members/{target}/reject`: rejects a pending enrollment without consuming invite uses.
pub(super) async fn api_reject_member(
    State(state): State<WebUiState>,
    Path(target): Path<String>,
    identity: Option<Extension<AuthIdentity>>,
) -> Response {
    let members_store = state.auth_ctx.members.clone();
    match run_member_store_blocking(move || members_store.reject_pending(&target)).await {
        Ok(resolved_id) => {
            tracing::info!(actor = actor(&identity), pending = %resolved_id, "dashboard: enrollment rejected");
            (
                StatusCode::OK,
                Json(serde_json::json!({ "rejected": resolved_id })),
            )
                .into_response()
        }
        Err(err) => map_member_store_error(err, "no pending"),
    }
}

/// `POST /api/members/{target}/revoke`: revokes an enrolled member, closes all of its live
/// connections across TCP/P2P lanes, and requeues any tasks on its workers immediately.
pub(super) async fn api_revoke_member(
    State(state): State<WebUiState>,
    Path(target): Path<String>,
    identity: Option<Extension<AuthIdentity>>,
) -> Response {
    match revoke_member_with_teardown(
        target,
        AdminCaller::Dashboard,
        None,
        &state.auth_ctx,
        &state.registry,
        &state.queue,
        &state.scheduler_notify,
        &state.waiters,
        Some(&state.broadcast_tx),
    )
    .await
    {
        Ok(outcome) => {
            tracing::info!(actor = actor(&identity), member = %outcome.member_id, "dashboard: member revoked");
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "member_id": outcome.member_id,
                    "name": outcome.name,
                    "disconnected_sessions": outcome.disconnected_sessions,
                    "revoked_workers": outcome.revoked_workers,
                })),
            )
                .into_response()
        }
        Err(err) => map_member_store_error(err, "no member"),
    }
}

/// `POST /api/members/{target}/rename`: renames an enrolled member by ID, prefix, or current name.
pub(super) async fn api_rename_member(
    State(state): State<WebUiState>,
    Path(target): Path<String>,
    identity: Option<Extension<AuthIdentity>>,
    payload: Result<Json<RenameMemberPayload>, JsonRejection>,
) -> Response {
    let payload = match parse_json(payload) {
        Ok(p) => p,
        Err((status, msg)) => return json_error(status, msg),
    };
    let members_store = state.auth_ctx.members.clone();
    match run_member_store_blocking(move || {
        members_store.rename_member(&target, &payload.name, AdminCaller::Dashboard)
    })
    .await
    {
        Ok(entry) => {
            tracing::info!(actor = actor(&identity), member = %entry.id, name = %entry.name, "dashboard: member renamed");
            (StatusCode::OK, Json(MemberDto::from(entry))).into_response()
        }
        Err(err) => map_member_store_error(err, "no member"),
    }
}

/// `GET /api/invites`: lists cluster invites (`InviteSummary`; never exposes `invite_secret` or the
/// encoded `oxs1-invite:...` string).
pub(super) async fn api_list_invites(State(state): State<WebUiState>) -> Response {
    let invites = state.auth_ctx.members.list_invites();
    Json(serde_json::json!({ "invites": invites })).into_response()
}

/// `POST /api/invites`: creates an invite token (returned once in the response as `invite`),
/// enforcing `--auth members|both`, persisted `master_noise.key`, and Admin single-use/approval
/// constraints.
pub(super) async fn api_create_invite(
    State(state): State<WebUiState>,
    identity: Option<Extension<AuthIdentity>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = if body.iter().all(|b| b.is_ascii_whitespace()) {
        CreateInvitePayload {
            roles: None,
            max_uses: None,
            expires_in_secs: None,
            require_approval: None,
            master_addr: None,
        }
    } else {
        let is_json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| {
                ct.split(';')
                    .next()
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
            });
        if !is_json {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Expected request with `Content-Type: application/json`",
            );
        }
        match serde_json::from_slice::<CreateInvitePayload>(&body) {
            Ok(p) => p,
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
        }
    };

    if !state.auth_ctx.auth_mode.allows_members() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "cannot create an invite when the master is configured with --auth secret",
        );
    }

    let raw_roles = payload.roles.unwrap_or_else(|| vec![MemberRole::Worker]);
    let mut seen = HashSet::new();
    let mut roles = Vec::with_capacity(raw_roles.len());
    for role in raw_roles {
        if seen.insert(role) {
            roles.push(role);
        }
    }
    if roles.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invite must grant at least one role",
        );
    }

    let max_uses = payload.max_uses.unwrap_or(1);
    let expires_in_secs = payload
        .expires_in_secs
        .unwrap_or(DEFAULT_INVITE_EXPIRES_SECS);
    let require_approval = payload.require_approval.unwrap_or(true);

    let master_addr =
        match resolve_invite_master_addr(state.server_addr, payload.master_addr.as_deref()) {
            Ok(addr) => addr,
            Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
        };
    let p2p_ticket = state
        .auth_ctx
        .p2p_ticket
        .clone()
        .or_else(|| state.p2p_ticket.clone());
    if p2p_ticket.as_deref().is_some_and(|t| !field_ok(t)) {
        return json_error(StatusCode::BAD_REQUEST, "invalid master p2p_ticket");
    }

    let auth_ctx = state.auth_ctx.clone();
    let create_res = run_member_store_blocking(move || {
        let pk = auth_ctx.ensure_v3_key_persisted()?;
        let rec = auth_ctx.members.create_invite(
            roles,
            max_uses,
            expires_in_secs,
            require_approval,
            AdminCaller::Dashboard,
        )?;
        Ok((pk, rec))
    })
    .await;

    let (master_key, rec) = match create_res {
        Ok(res) => res,
        Err(err) => return map_member_store_error(err, "no invite"),
    };

    let payload_json = InvitePayloadJson {
        m: master_addr.as_deref(),
        t: p2p_ticket.as_deref(),
        mk: master_key.to_hex(),
        id: &rec.invite_id,
        s: rec.invite_secret.to_hex(),
        exp: rec.expires_at,
        r: &rec.roles,
        ap: rec.require_approval,
    };
    let json_bytes = match serde_json::to_vec(&payload_json) {
        Ok(bytes) => bytes,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    tracing::info!(
        actor = actor(&identity),
        invite = %rec.invite_id,
        roles = ?rec.roles,
        max_uses = rec.max_uses,
        require_approval = rec.require_approval,
        "dashboard: invite created"
    );
    let encoded_payload = base64url_encode(&json_bytes);
    let check = invite_payload_check_hex(&encoded_payload);
    let invite = format!("{INVITE_PREFIX}{encoded_payload}.{check}");

    (
        StatusCode::OK,
        Json(InviteCreatedResponse {
            invite,
            invite_id: rec.invite_id,
            roles: rec.roles,
            max_uses: rec.max_uses,
            uses_remaining: rec.max_uses,
            expires_at: rec.expires_at,
            require_approval: rec.require_approval,
            master_fingerprint: master_key.fingerprint(),
        }),
    )
        .into_response()
}

/// `DELETE /api/invites/{id}`: revokes an invite by exact ID or unique `>= 4`-hex prefix.
pub(super) async fn api_revoke_invite(
    State(state): State<WebUiState>,
    Path(id): Path<String>,
    identity: Option<Extension<AuthIdentity>>,
) -> Response {
    let members_store = state.auth_ctx.members.clone();
    match run_member_store_blocking(move || members_store.revoke_invite(&id)).await {
        Ok(resolved_id) => {
            tracing::info!(actor = actor(&identity), invite = %resolved_id, "dashboard: invite revoked");
            (
                StatusCode::OK,
                Json(serde_json::json!({ "revoked": resolved_id })),
            )
                .into_response()
        }
        Err(err) => map_member_store_error(err, "no invite"),
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) mod fuzzing {
    use super::*;

    /// Exercises member-management REST JSON DTOs and pairing/fingerprint/field normalizers.
    pub fn fuzz_member_parsers(bytes: &[u8]) {
        if let Ok(approve) = serde_json::from_slice::<ApproveMemberPayload>(bytes) {
            let _ = normalize_pairing_code(&approve.pairing_code);
            if let Some(fp) = &approve.fingerprint {
                let _ = normalize_fingerprint(fp);
            }
        }
        if let Ok(rename) = serde_json::from_slice::<RenameMemberPayload>(bytes) {
            let _ = field_ok(&rename.name);
        }
        if let Ok(create) = serde_json::from_slice::<CreateInvitePayload>(bytes) {
            if let Some(addr) = &create.master_addr {
                let _ = field_ok(addr);
            }
        }
        let text = String::from_utf8_lossy(bytes);
        let _ = normalize_pairing_code(&text);
        let _ = normalize_fingerprint(&text);
        let _ = field_ok(&text);
        let encoded = base64url_encode(bytes);
        assert!(!encoded.contains(['+', '/', '=']));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_encode_matches_rfc4648_no_pad() {
        assert_eq!(base64url_encode(b""), "");
        assert_eq!(base64url_encode(b"f"), "Zg");
        assert_eq!(base64url_encode(b"fo"), "Zm8");
        assert_eq!(base64url_encode(b"foo"), "Zm9v");
        assert_eq!(base64url_encode(b"foob"), "Zm9vYg");
        assert_eq!(base64url_encode(b"fooba"), "Zm9vYmE");
        assert_eq!(base64url_encode(b"foobar"), "Zm9vYmFy");
        // Verify URL-safe alphabet (+ -> -, / -> _).
        assert_eq!(base64url_encode(&[0xfb, 0xff, 0xbf]), "-_-_");
    }

    #[test]
    fn normalize_pairing_code_and_fingerprint_validate_strictly() {
        assert_eq!(normalize_pairing_code("418 302").unwrap(), "418302");
        assert_eq!(normalize_pairing_code("418-302").unwrap(), "418302");
        assert!(normalize_pairing_code("12345").is_err());
        assert!(normalize_pairing_code("12345a").is_err());

        assert_eq!(
            normalize_fingerprint("ABCD-1234-ef56-7890").unwrap(),
            "abcd1234ef567890"
        );
        assert!(normalize_fingerprint("short").is_err());
        assert!(normalize_fingerprint("zzzz123456789012").is_err());
    }

    #[test]
    fn ma3_members_dto_parsing_and_helpers_reject_unknown_fields_and_invalid_values() {
        // Strict `deny_unknown_fields` and type checks on all three dashboard JSON DTOs.
        assert!(serde_json::from_str::<ApproveMemberPayload>(
            r#"{"pairing_code":"123456","extra":true}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ApproveMemberPayload>(r#"{}"#).is_err());
        assert!(
            serde_json::from_str::<RenameMemberPayload>(r#"{"name":"node-1","unexpected":1}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<RenameMemberPayload>(r#"{}"#).is_err());
        assert!(serde_json::from_str::<CreateInvitePayload>(r#"{"unknown_key":1}"#).is_err());
        assert!(
            serde_json::from_str::<CreateInvitePayload>(r#"{"roles":["superadmin"]}"#).is_err()
        );
        assert!(serde_json::from_str::<CreateInvitePayload>(r#"{"max_uses":"two"}"#).is_err());

        // `field_ok` length and whitespace bounds.
        assert!(!field_ok(""));
        assert!(!field_ok("127.0.0.1 50051"));
        assert!(!field_ok("127.0.0.1\t:50051"));
        assert!(!field_ok("127.0.0.1\n:50051"));
        assert!(field_ok(&"a".repeat(MAX_FIELD_LEN)));
        assert!(!field_ok(&"a".repeat(MAX_FIELD_LEN + 1)));

        // `resolve_invite_master_addr` overrides and fallback formatting.
        let v4_addr: SocketAddr = "192.0.2.10:50051".parse().unwrap();
        let v6_addr: SocketAddr = "[2001:db8::1]:50051".parse().unwrap();
        let unspec: SocketAddr = "0.0.0.0:50051".parse().unwrap();
        assert_eq!(
            resolve_invite_master_addr(v4_addr, Some("  grid.example:50051  ")).unwrap(),
            Some("grid.example:50051".to_string())
        );
        assert!(resolve_invite_master_addr(v4_addr, Some("bad host:50051")).is_err());
        assert!(resolve_invite_master_addr(v4_addr, Some(&"x".repeat(MAX_FIELD_LEN + 1))).is_err());
        assert_eq!(
            resolve_invite_master_addr(v4_addr, Some("   ")).unwrap(),
            Some("192.0.2.10:50051".to_string())
        );
        assert_eq!(
            resolve_invite_master_addr(v6_addr, None).unwrap(),
            Some("[2001:db8::1]:50051".to_string())
        );
        let fallback = resolve_invite_master_addr(unspec, None).unwrap().unwrap();
        assert!(fallback.ends_with(":50051"), "fallback={fallback}");
        assert!(!fallback.starts_with("0.0.0.0:"), "fallback={fallback}");

        // `map_member_store_error` status mapping.
        assert_eq!(
            map_member_store_error(
                GridError::Config("no pending enrollment".into()),
                "no pending"
            )
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_member_store_error(
                GridError::Config("invalid pairing code".into()),
                "no pending"
            )
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            map_member_store_error(GridError::Storage("disk offline".into()), "no pending")
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn ma3_api_create_invite_rejects_bad_content_type_json_auth_mode_roles_and_addrs() {
        use std::sync::Arc;

        let make_state = |auth_mode: crate::server::AuthMode| {
            let mut state = super::super::create_web_ui_state(
                crate::registry::WorkerRegistry::new(),
                crate::queue::TaskQueue::new(),
                Arc::new(tokio::sync::Notify::new()),
                None,
                None,
            );
            state.auth_ctx.auth_mode = auth_mode;
            state
        };

        let members_state = make_state(crate::server::AuthMode::Members);

        // 1. Non-empty body without `Content-Type: application/json` -> 400.
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        let resp = api_create_invite(
            State(members_state.clone()),
            None,
            headers,
            Bytes::from_static(br#"{"max_uses":1}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 2. Unknown JSON field with valid Content-Type + charset -> 400.
        let mut json_headers = HeaderMap::new();
        json_headers.insert(
            header::CONTENT_TYPE,
            "application/json; charset=utf-8".parse().unwrap(),
        );
        let resp = api_create_invite(
            State(members_state.clone()),
            None,
            json_headers.clone(),
            Bytes::from_static(br#"{"bogus":true}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 3. Empty roles array -> 400.
        let resp = api_create_invite(
            State(members_state.clone()),
            None,
            json_headers.clone(),
            Bytes::from_static(br#"{"roles":[]}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 4. Invalid master_addr containing whitespace -> 400.
        let resp = api_create_invite(
            State(members_state),
            None,
            json_headers,
            Bytes::from_static(br#"{"master_addr":"bad host:50051"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 5. Invalid p2p_ticket on state -> 400.
        let mut bad_ticket_state = make_state(crate::server::AuthMode::Members);
        bad_ticket_state.p2p_ticket = Some("ticket with space".to_string());
        let resp = api_create_invite(
            State(bad_ticket_state),
            None,
            HeaderMap::new(),
            Bytes::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 6. `--auth secret` rejects invite creation -> 400.
        let secret_state = make_state(crate::server::AuthMode::Secret);
        let resp =
            api_create_invite(State(secret_state), None, HeaderMap::new(), Bytes::new()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn ma3_api_approve_and_rename_reject_bad_json_codes_fingerprints_and_missing_targets() {
        use axum::extract::FromRequest;
        use std::sync::Arc;

        let state = super::super::create_web_ui_state(
            crate::registry::WorkerRegistry::new(),
            crate::queue::TaskQueue::new(),
            Arc::new(tokio::sync::Notify::new()),
            None,
            None,
        );

        // 1. Approve with wrong Content-Type, unknown field, bad code, or bad fingerprint -> 400.
        for (ct, body) in [
            ("text/plain", r#"{"pairing_code":"123456"}"#),
            ("application/json", r#"{"pairing_code":"123456","x":1}"#),
            ("application/json", r#"{"pairing_code":"12"}"#),
            (
                "application/json",
                r#"{"pairing_code":"123456","fingerprint":"not-hex"}"#,
            ),
        ] {
            let req = axum::http::Request::builder()
                .method("POST")
                .uri("/api/members/missing/approve")
                .header(header::CONTENT_TYPE, ct)
                .body(axum::body::Body::from(body))
                .unwrap();
            let extracted = Json::<ApproveMemberPayload>::from_request(req, &()).await;
            let resp = api_approve_member(
                State(state.clone()),
                Path("missing".to_string()),
                None,
                extracted,
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "ct={ct} body={body}"
            );
        }

        // 2. Approve with valid pairing code + fingerprint on non-existent pending -> 404.
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/members/missing/approve")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                r#"{"pairing_code":"123-456","fingerprint":"ABCD-1234-ef56-7890"}"#,
            ))
            .unwrap();
        let extracted = Json::<ApproveMemberPayload>::from_request(req, &()).await;
        let resp = api_approve_member(
            State(state.clone()),
            Path("missing".to_string()),
            None,
            extracted,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // 3. Rename with unknown field -> 400; valid payload on missing member -> 404.
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/members/missing/rename")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"{"name":"new","extra":1}"#))
            .unwrap();
        let extracted = Json::<RenameMemberPayload>::from_request(req, &()).await;
        let resp = api_rename_member(
            State(state.clone()),
            Path("missing".to_string()),
            None,
            extracted,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/members/missing/rename")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"{"name":"new-name"}"#))
            .unwrap();
        let extracted = Json::<RenameMemberPayload>::from_request(req, &()).await;
        let resp =
            api_rename_member(State(state), Path("missing".to_string()), None, extracted).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn actor_error_mapping_field_bounds_and_master_addr_resolution() {
        let mut scopes = HashSet::new();
        scopes.insert(crate::auth::AuthScope::Admin);
        let bypassed = Some(Extension(AuthIdentity {
            name: "ignored".into(),
            scopes: scopes.clone(),
            is_bypassed: true,
        }));
        let named = Some(Extension(AuthIdentity {
            name: "ops-admin".into(),
            scopes,
            is_bypassed: false,
        }));
        assert_eq!(actor(&None), "unknown");
        assert_eq!(actor(&bypassed), "local");
        assert_eq!(actor(&named), "ops-admin");

        assert_eq!(
            map_member_store_error(GridError::Config("no member: deadbeef".into()), "no member")
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_member_store_error(GridError::Config("invalid name".into()), "no member").status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            map_member_store_error(GridError::Storage("disk io".into()), "no member").status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );

        assert!(!field_ok(""));
        assert!(field_ok(&"a".repeat(MAX_FIELD_LEN)));
        assert!(!field_ok(&"a".repeat(MAX_FIELD_LEN + 1)));
        assert!(!field_ok("host with space"));
        assert!(!field_ok("host\nnewline"));

        let explicit_addr: SocketAddr = "127.0.0.1:18088".parse().unwrap();
        assert_eq!(
            resolve_invite_master_addr(explicit_addr, Some("  10.0.0.5:8088  ")).unwrap(),
            Some("10.0.0.5:8088".into())
        );
        assert_eq!(
            resolve_invite_master_addr(explicit_addr, Some("   ")).unwrap(),
            Some("127.0.0.1:18088".into())
        );
        assert!(resolve_invite_master_addr(explicit_addr, Some("bad addr")).is_err());

        let unspec: SocketAddr = "0.0.0.0:18088".parse().unwrap();
        let resolved = resolve_invite_master_addr(unspec, None).unwrap().unwrap();
        let parsed: SocketAddr = resolved.parse().unwrap();
        assert_eq!(parsed.port(), 18088);
        assert!(!parsed.ip().is_unspecified());
    }

    async fn response_json(resp: Response) -> (StatusCode, serde_json::Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes).unwrap();
        (status, val)
    }

    fn members_test_state(
        auth_mode: crate::server::AuthMode,
        members: crate::server::MemberStore,
        with_master_key: bool,
    ) -> WebUiState {
        let mut state = super::super::create_web_ui_state(
            crate::registry::WorkerRegistry::new(),
            crate::queue::TaskQueue::new(),
            std::sync::Arc::new(tokio::sync::Notify::new()),
            None,
            None,
        );
        state.server_addr = "127.0.0.1:18088".parse().unwrap();
        state.auth_ctx = crate::server::MasterAuthContext {
            auth_mode,
            master_noise_key: with_master_key
                .then(|| rusty_grid_core::noise_auth::NodeKeypair::generate().unwrap()),
            members: std::sync::Arc::new(members),
            ..Default::default()
        };
        state
    }

    #[tokio::test]
    async fn api_create_list_and_revoke_invite_validation_and_roundtrip() {
        let mut json_headers = HeaderMap::new();
        json_headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json; charset=utf-8"),
        );

        let state = members_test_state(
            crate::server::AuthMode::Both,
            crate::server::MemberStore::new(),
            true,
        );

        // 1. Non-JSON content-type with non-empty body -> 400.
        let mut text_headers = HeaderMap::new();
        text_headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/plain"),
        );
        let (st, _) = response_json(
            api_create_invite(
                State(state.clone()),
                None,
                text_headers,
                Bytes::from_static(b"{}"),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 2. Unknown field triggers deny_unknown_fields -> 400.
        let (st, _) = response_json(
            api_create_invite(
                State(state.clone()),
                None,
                json_headers.clone(),
                Bytes::from_static(br#"{"unexpected": 1}"#),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 3. Empty roles list -> 400.
        let (st, body) = response_json(
            api_create_invite(
                State(state.clone()),
                None,
                json_headers.clone(),
                Bytes::from_static(br#"{"roles": []}"#),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("at least one role"));

        // 4. Invalid master_addr with whitespace -> 400.
        let (st, _) = response_json(
            api_create_invite(
                State(state.clone()),
                None,
                json_headers.clone(),
                Bytes::from_static(br#"{"master_addr": "bad host:8088"}"#),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 5. Invalid p2p_ticket on state -> 400.
        let mut bad_ticket_state = state.clone();
        bad_ticket_state.p2p_ticket = Some("ticket with space".into());
        let (st, _) = response_json(
            api_create_invite(
                State(bad_ticket_state),
                None,
                HeaderMap::new(),
                Bytes::from_static(b"   "),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 6. --auth secret mode refuses invite creation -> 400.
        let secret_only = members_test_state(
            crate::server::AuthMode::Secret,
            crate::server::MemberStore::new(),
            true,
        );
        let (st, body) = response_json(
            api_create_invite(
                State(secret_only),
                None,
                HeaderMap::new(),
                Bytes::from_static(b""),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body["message"].as_str().unwrap().contains("--auth secret"));

        // 7. Duplicate roles are deduplicated and invite carries valid prefix + check hex.
        let (st, created) = response_json(
            api_create_invite(
                State(state.clone()),
                None,
                json_headers,
                Bytes::from_static(br#"{"roles": ["worker", "worker", "client"], "max_uses": 2}"#),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let invite_str = created["invite"].as_str().unwrap();
        let invite_id = created["invite_id"].as_str().unwrap().to_string();
        assert!(invite_str.starts_with(INVITE_PREFIX));
        let (encoded, check) = invite_str
            .strip_prefix(INVITE_PREFIX)
            .unwrap()
            .split_once('.')
            .unwrap();
        assert_eq!(check, invite_payload_check_hex(encoded));
        assert_eq!(created["roles"].as_array().unwrap().len(), 2);
        assert_eq!(created["max_uses"], 2);
        assert_eq!(created["require_approval"], true);

        // 8. api_list_invites returns summary without leaking invite secret or raw invite token.
        let (st, list) = response_json(api_list_invites(State(state.clone())).await).await;
        assert_eq!(st, StatusCode::OK);
        let list_text = list.to_string();
        assert!(list_text.contains(&invite_id));
        assert!(!list_text.contains(INVITE_PREFIX));

        // 9. api_revoke_invite revokes existing invite (200) and returns 404 for unknown id.
        let (st, revoked) = response_json(
            api_revoke_invite(State(state.clone()), Path(invite_id.clone()), None).await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(revoked["revoked"], invite_id);

        let (st, _) =
            response_json(api_revoke_invite(State(state), Path("deadbeef".into()), None).await)
                .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn api_member_handlers_validate_and_handle_rename_revoke_and_not_found() {
        let peer_kp = rusty_grid_core::noise_auth::NodeKeypair::generate().unwrap();
        let entry = MemberEntry::new("alpha-box", *peer_kp.public_key(), vec![MemberRole::Worker]);
        let member_id = entry.id.clone();
        let state = members_test_state(
            crate::server::AuthMode::Both,
            crate::server::MemberStore::from_entries(vec![entry]),
            true,
        );

        // 1. GET /api/members exposes member fingerprint & auth_mode.
        let (st, listed) = response_json(api_get_members(State(state.clone())).await).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(listed["auth_mode"], "both");
        assert!(listed["master_fingerprint"].as_str().is_some());
        assert_eq!(listed["members"].as_array().unwrap().len(), 1);
        assert_eq!(listed["members"][0]["id"], member_id);

        // 2. Approve rejects malformed pairing_code (400), malformed fingerprint (400), and missing pending (404).
        let (st, _) = response_json(
            api_approve_member(
                State(state.clone()),
                Path("pending-1".into()),
                None,
                Ok(Json(ApproveMemberPayload {
                    pairing_code: "123".into(),
                    fingerprint: None,
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _) = response_json(
            api_approve_member(
                State(state.clone()),
                Path("pending-1".into()),
                None,
                Ok(Json(ApproveMemberPayload {
                    pairing_code: "123-456".into(),
                    fingerprint: Some("not-hex!".into()),
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _) = response_json(
            api_approve_member(
                State(state.clone()),
                Path("pending-missing".into()),
                None,
                Ok(Json(ApproveMemberPayload {
                    pairing_code: "123456".into(),
                    fingerprint: Some("0123-4567-89ab-cdef".into()),
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // 3. Reject missing pending -> 404.
        let (st, _) = response_json(
            api_reject_member(State(state.clone()), Path("pending-missing".into()), None).await,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // 4. Rename existing member -> 200; rename missing member -> 404.
        let (st, renamed) = response_json(
            api_rename_member(
                State(state.clone()),
                Path(member_id.clone()),
                None,
                Ok(Json(RenameMemberPayload {
                    name: "beta-box".into(),
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(renamed["name"], "beta-box");

        let (st, _) = response_json(
            api_rename_member(
                State(state.clone()),
                Path("missing-member".into()),
                None,
                Ok(Json(RenameMemberPayload {
                    name: "gamma".into(),
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // 5. Revoke existing member -> 200; second revoke -> 404.
        let (st, revoked) = response_json(
            api_revoke_member(State(state.clone()), Path(member_id.clone()), None).await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(revoked["member_id"], member_id);
        assert_eq!(revoked["name"], "beta-box");

        let (st, _) =
            response_json(api_revoke_member(State(state), Path(member_id), None).await).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ct1_dashboard_refuses_all_four_admin_ops_when_owner_is_set_and_protects_last_admin() {
        use rusty_grid_core::noise_auth::{compute_enroll_proof, derive_pairing_code, NodeKeypair};

        let host_kp = NodeKeypair::generate().unwrap();
        let phone_kp = NodeKeypair::generate().unwrap();
        let other_admin_kp = NodeKeypair::generate().unwrap();
        let worker_kp = NodeKeypair::generate().unwrap();

        let store = crate::server::MemberStore::from_entries(vec![
            MemberEntry::new("local-host", *host_kp.public_key(), vec![MemberRole::Admin]),
            MemberEntry::new("phone", *phone_kp.public_key(), vec![MemberRole::Admin]),
            MemberEntry::new(
                "other-admin",
                *other_admin_kp.public_key(),
                vec![MemberRole::Admin],
            ),
            MemberEntry::new(
                "worker-1",
                *worker_kp.public_key(),
                vec![MemberRole::Worker],
            ),
        ]);
        store.set_owner("phone").unwrap();

        // Queue a pending admin enrollment so we can test dashboard approve refusal.
        let admin_inv = store
            .create_invite(
                vec![MemberRole::Admin],
                1,
                3600,
                true,
                AdminCaller::LocalHost,
            )
            .unwrap();
        let cand_kp = NodeKeypair::generate().unwrap();
        let hash = [0x42u8; 32];
        let proof = compute_enroll_proof(&admin_inv.invite_secret.0, &hash);
        let (pending_id, _rx) = match store
            .handle_enroll_request(
                *cand_kp.public_key(),
                &hash,
                "1111-2222-3333-4444",
                "127.0.0.1:47000",
                &admin_inv.invite_id,
                &proof,
                "cand-admin".into(),
                "linux".into(),
                "x86_64".into(),
            )
            .unwrap()
        {
            crate::server::members::EnrollOutcome::Pending {
                pending_id,
                decision_rx,
            } => (pending_id, decision_rx),
            _ => panic!("expected Pending"),
        };
        let code = derive_pairing_code(&hash).as_str().to_string();

        let state = members_test_state(crate::server::AuthMode::Both, store.clone(), true);
        let mut json_headers = HeaderMap::new();
        json_headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );

        // 1. Create admin invite -> 403 FORBIDDEN naming the owner's device.
        let (st, body) = response_json(
            api_create_invite(
                State(state.clone()),
                None,
                json_headers.clone(),
                Bytes::from_static(br#"{"roles": ["admin"], "max_uses": 1}"#),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(body["message"].as_str().unwrap().contains("owner's device"));

        // 2. Approve admin enrollment -> 403 FORBIDDEN naming the owner's device.
        let (st, body) = response_json(
            api_approve_member(
                State(state.clone()),
                Path(pending_id),
                None,
                Ok(Json(ApproveMemberPayload {
                    pairing_code: code,
                    fingerprint: None,
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(body["message"].as_str().unwrap().contains("owner's device"));

        // 3. Rename admin -> 403 FORBIDDEN naming the owner's device.
        let (st, body) = response_json(
            api_rename_member(
                State(state.clone()),
                Path(other_admin_kp.member_id()),
                None,
                Ok(Json(RenameMemberPayload {
                    name: "renamed-by-dash".into(),
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(body["message"].as_str().unwrap().contains("owner's device"));

        // 4. Revoke admin (and revoke owner) -> 403 FORBIDDEN.
        let (st, body) = response_json(
            api_revoke_member(State(state.clone()), Path(other_admin_kp.member_id()), None).await,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(body["message"].as_str().unwrap().contains("owner's device"));

        let (st, body) = response_json(
            api_revoke_member(State(state.clone()), Path(phone_kp.member_id()), None).await,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(body["message"].as_str().unwrap().contains("from afar"));

        // 5. Worker operations still succeed from the dashboard.
        let (st, _) = response_json(
            api_create_invite(
                State(state.clone()),
                None,
                json_headers,
                Bytes::from_static(br#"{"roles": ["worker"], "max_uses": 1}"#),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = response_json(
            api_rename_member(
                State(state.clone()),
                Path(worker_kp.member_id()),
                None,
                Ok(Json(RenameMemberPayload {
                    name: "worker-renamed".into(),
                })),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) =
            response_json(api_revoke_member(State(state), Path(worker_kp.member_id()), None).await)
                .await;
        assert_eq!(st, StatusCode::OK);

        // 6. With no owner set, dashboard cannot revoke the last admin -> 400 BAD_REQUEST.
        let sole_store = crate::server::MemberStore::from_entries(vec![MemberEntry::new(
            "sole-admin",
            *host_kp.public_key(),
            vec![MemberRole::Admin],
        )]);
        let sole_state = members_test_state(crate::server::AuthMode::Both, sole_store, true);
        let (st, body) = response_json(
            api_revoke_member(State(sole_state), Path(host_kp.member_id()), None).await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("enrol another admin first"));
    }
}
