//! Android JNI bridge for OxideSwarm Control (`liboxidecontrol.so`, design 0130 CT2).
//!
//! Exports `Java_com_oxideswarm_control_bridge_OxideControlBridge_*` entry points using `jni 0.22`
//! (`EnvUnowned`). All calls return structured UTF-8 JSON envelopes so Kotlin receives typed
//! results, handover address updates, and structured error kinds without crossing FFI with
//! exceptions or panics.
//!
//! Security (design 0130 D3):
//! - Private key material is accepted as `jbyteArray`, copied into `Zeroizing<[u8; 32]>`, and
//!   never logged.
//! - `nativeClearSession` drops the in-memory `ControlClient` immediately (called when the app is
//!   locked or 5 minutes after backgrounding).

use std::sync::{Mutex, OnceLock};

use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jstring, JNI_TRUE};
use jni::{Env, EnvUnowned};
use serde::Serialize;
use uuid::Uuid;
use zeroize::Zeroizing;

use rusty_grid_core::error::GridError;
use rusty_grid_core::noise_auth::{MemberRole, NodeKeypair, PublicKey, KEY_LEN};

use crate::client::{
    derive_device_identity, generate_device_keypair, parse_invite_token, ControlClient,
    EnrollSession,
};
use crate::types::{ControlCallMeta, ControlOutcome, ControlTarget, EnrollState};

static CONTROL_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static CONTROL_SESSION: Mutex<Option<ControlClient>> = Mutex::new(None);
static ENROLL_SESSION: Mutex<Option<EnrollSession>> = Mutex::new(None);

fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    if let Some(rt) = CONTROL_RUNTIME.get() {
        return Ok(rt);
    }
    let created = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("oxidecontrol-rt")
        .enable_all()
        .build()
        .map_err(|e| format!("failed to create Tokio runtime: {e}"))?;
    let _ = CONTROL_RUNTIME.set(created);
    CONTROL_RUNTIME
        .get()
        .ok_or_else(|| "Tokio runtime initialization failed".to_string())
}

/// Maps a [`GridError`] to a stable machine-readable `error_kind` string for mobile UI handling.
pub fn classify_error(err: &GridError) -> &'static str {
    match err {
        GridError::AuthFailed(_) => "auth_failed",
        GridError::AuthRequired(_) => "auth_required",
        GridError::HandshakeFailed(_) => "handshake_failed",
        GridError::ConnectionFailed(_) | GridError::ConnectionClosed | GridError::Io(_) => {
            "connection_failed"
        }
        GridError::Timeout { .. } => "timeout",
        GridError::IncompatibleVersion(_) => "incompatible_version",
        GridError::Config(_) => "invalid_input",
        _ => "internal",
    }
}

#[derive(Serialize)]
struct OkEnvelope<'a, T: Serialize> {
    ok: bool,
    data: &'a T,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<&'a ControlCallMeta>,
}

#[derive(Serialize)]
struct ErrEnvelope<'a> {
    ok: bool,
    error_kind: &'a str,
    message: &'a str,
}

fn encode_ok<T: Serialize>(data: &T, meta: Option<&ControlCallMeta>) -> String {
    serde_json::to_string(&OkEnvelope {
        ok: true,
        data,
        meta,
    })
    .unwrap_or_else(|e| encode_err("internal", &format!("serialization failed: {e}")))
}

fn encode_outcome<T: Serialize>(res: Result<ControlOutcome<T>, GridError>) -> String {
    match res {
        Ok(outcome) => encode_ok(&outcome.data, Some(&outcome.meta)),
        Err(err) => encode_err(classify_error(&err), &err.to_string()),
    }
}

fn encode_err(error_kind: &str, message: &str) -> String {
    serde_json::to_string(&ErrEnvelope {
        ok: false,
        error_kind,
        message,
    })
    .unwrap_or_else(|_| {
        r#"{"ok":false,"error_kind":"internal","message":"failed to encode error"}"#.to_string()
    })
}

fn current_client() -> Result<ControlClient, String> {
    CONTROL_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| "control session is locked; unlock with device key first".to_string())
}

fn parse_roles_csv(raw: &str) -> Result<Vec<MemberRole>, String> {
    let mut roles = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let role = match part.to_ascii_lowercase().as_str() {
            "worker" => MemberRole::Worker,
            "client" => MemberRole::Client,
            "admin" => MemberRole::Admin,
            other => {
                return Err(format!(
                    "unknown role '{other}' (expected worker, client, or admin)"
                ))
            }
        };
        if !roles.contains(&role) {
            roles.push(role);
        }
    }
    if roles.is_empty() {
        return Err("at least one role is required".into());
    }
    Ok(roles)
}

fn opt_non_empty(s: String) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

// ==============================================================================
// Pure-Rust JSON bridge entry points (called by JNI and directly tested in Rust)
// ==============================================================================

pub fn unlock_session_json(
    lan_addr: Option<String>,
    p2p_ticket: Option<String>,
    master_key_hex: &str,
    relay_url: Option<String>,
    private_bytes: Zeroizing<[u8; KEY_LEN]>,
) -> String {
    let master_key = match PublicKey::from_hex(master_key_hex.trim()) {
        Ok(pk) => pk,
        Err(e) => return encode_err("invalid_input", &e.to_string()),
    };
    let node_key = match NodeKeypair::from_private_bytes(*private_bytes) {
        Ok(kp) => kp,
        Err(e) => return encode_err("invalid_input", &e.to_string()),
    };
    let target = ControlTarget {
        lan_addr: lan_addr.and_then(opt_non_empty),
        p2p_ticket: p2p_ticket.and_then(opt_non_empty),
        master_key,
        relay_url: relay_url.and_then(opt_non_empty),
    };
    let client = match ControlClient::new(target, node_key) {
        Ok(c) => c,
        Err(e) => return encode_err(classify_error(&e), &e.to_string()),
    };
    let identity = client.identity();
    *CONTROL_SESSION.lock().unwrap_or_else(|e| e.into_inner()) = Some(client);
    encode_ok(&identity, None)
}

pub fn clear_session() {
    *CONTROL_SESSION.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn update_target_json(
    lan_addr: Option<String>,
    p2p_ticket: Option<String>,
    relay_url: Option<String>,
) -> String {
    let client = match current_client() {
        Ok(c) => c,
        Err(msg) => return encode_err("not_unlocked", &msg),
    };
    match client.update_target_addresses(lan_addr, p2p_ticket, relay_url) {
        Ok(()) => encode_ok(&serde_json::json!({ "updated": true }), None),
        Err(e) => encode_err(classify_error(&e), &e.to_string()),
    }
}

pub fn derive_identity_json(private_bytes: Zeroizing<[u8; KEY_LEN]>) -> String {
    match derive_device_identity(&private_bytes) {
        Ok(id) => encode_ok(&id, None),
        Err(e) => encode_err(classify_error(&e), &e.to_string()),
    }
}

pub fn parse_invite_json(raw_token: &str) -> String {
    match parse_invite_token(raw_token) {
        Ok(preview) => encode_ok(&preview, None),
        Err(e) => encode_err(classify_error(&e), &e.to_string()),
    }
}

fn run_with_client<T, F, Fut>(op: F) -> String
where
    T: Serialize,
    F: FnOnce(ControlClient) -> Fut,
    Fut: std::future::Future<Output = Result<ControlOutcome<T>, GridError>>,
{
    let client = match current_client() {
        Ok(c) => c,
        Err(msg) => return encode_err("not_unlocked", &msg),
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(msg) => return encode_err("internal", &msg),
    };
    encode_outcome(rt.block_on(op(client)))
}

pub fn cluster_status_json() -> String {
    run_with_client(|c| async move { c.cluster_status().await })
}

pub fn list_workers_json() -> String {
    run_with_client(|c| async move { c.list_workers().await })
}

pub fn cancel_task_json(task_id: &str) -> String {
    let parsed = match Uuid::parse_str(task_id.trim()) {
        Ok(id) => id,
        Err(e) => return encode_err("invalid_input", &format!("invalid task_id UUID: {e}")),
    };
    run_with_client(|c| async move { c.cancel_task(parsed).await })
}

pub fn create_invite_json(
    roles_csv: &str,
    max_uses: u32,
    expires_in_secs: u64,
    require_approval: bool,
) -> String {
    let roles = match parse_roles_csv(roles_csv) {
        Ok(r) => r,
        Err(msg) => return encode_err("invalid_input", &msg),
    };
    run_with_client(|c| async move {
        c.create_invite(roles, max_uses, expires_in_secs, require_approval)
            .await
    })
}

pub fn list_invites_json() -> String {
    run_with_client(|c| async move { c.list_invites().await })
}

pub fn revoke_invite_json(invite_id: &str) -> String {
    let id = invite_id.to_string();
    run_with_client(|c| async move {
        let out = c.revoke_invite(&id).await?;
        Ok(ControlOutcome {
            data: serde_json::json!({ "invite_id": out.data }),
            meta: out.meta,
        })
    })
}

pub fn list_pending_enrollments_json() -> String {
    run_with_client(|c| async move { c.list_pending_enrollments().await })
}

pub fn approve_enrollment_json(
    pending_id: &str,
    pairing_code: &str,
    master_fingerprint: Option<&str>,
) -> String {
    let pid = pending_id.to_string();
    let code = pairing_code.to_string();
    let fp = master_fingerprint.map(str::to_string);
    run_with_client(|c| async move { c.approve_enrollment(&pid, &code, fp.as_deref()).await })
}

pub fn reject_enrollment_json(pending_id: &str) -> String {
    let pid = pending_id.to_string();
    run_with_client(|c| async move {
        let out = c.reject_enrollment(&pid).await?;
        Ok(ControlOutcome {
            data: serde_json::json!({ "pending_id": out.data }),
            meta: out.meta,
        })
    })
}

pub fn list_members_json() -> String {
    run_with_client(|c| async move { c.list_members().await })
}

pub fn revoke_member_json(target: &str) -> String {
    let target = target.to_string();
    run_with_client(|c| async move { c.revoke_member(&target).await })
}

pub fn rename_member_json(target: &str, new_name: &str) -> String {
    let target = target.to_string();
    let new_name = new_name.to_string();
    run_with_client(|c| async move { c.rename_member(&target, &new_name).await })
}

pub fn release_worker_id_json(worker_id: &str) -> String {
    let parsed = match Uuid::parse_str(worker_id.trim()) {
        Ok(id) => id,
        Err(e) => return encode_err("invalid_input", &format!("invalid worker_id UUID: {e}")),
    };
    run_with_client(|c| async move {
        let out = c.release_worker_id(parsed).await?;
        Ok(ControlOutcome {
            data: serde_json::json!({ "worker_id": out.data.to_string() }),
            meta: out.meta,
        })
    })
}

pub fn start_enroll_json(
    raw_invite: String,
    private_bytes: Zeroizing<[u8; KEY_LEN]>,
    device_name: String,
    os: String,
    arch: String,
    relay_url: Option<String>,
) -> String {
    if let Err(e) = parse_invite_token(&raw_invite) {
        return encode_err(classify_error(&e), &e.to_string());
    }
    let node_key = match NodeKeypair::from_private_bytes(*private_bytes) {
        Ok(kp) => kp,
        Err(e) => return encode_err("invalid_input", &e.to_string()),
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(msg) => return encode_err("internal", &msg),
    };
    let mut guard = ENROLL_SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = guard.take() {
        prev.cancel();
    }
    let session = EnrollSession::start(
        rt.handle(),
        raw_invite,
        node_key,
        device_name,
        os,
        arch,
        relay_url.and_then(opt_non_empty),
        classify_error,
    );
    let snap = session.snapshot();
    *guard = Some(session);
    encode_ok(&snap, None)
}

pub fn poll_enroll_json() -> String {
    let snap = ENROLL_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(EnrollState::Idle, EnrollSession::snapshot);
    encode_ok(&snap, None)
}

pub fn cancel_enroll_json() -> String {
    if let Some(session) = ENROLL_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        session.cancel();
    }
    encode_ok(&EnrollState::Cancelled, None)
}

// ==============================================================================
// JNI helpers (jni 0.22: EnvUnowned -> Env)
// ==============================================================================

fn with_jni_env<'local, T>(
    env: &mut EnvUnowned<'local>,
    f: impl FnOnce(&mut Env<'local>) -> jni::errors::Result<T>,
) -> jni::errors::Result<T> {
    match env.with_env_no_catch(f).into_outcome() {
        jni::Outcome::Ok(value) => Ok(value),
        jni::Outcome::Err(err) => Err(err),
        jni::Outcome::Panic(_) => Err(jni::errors::Error::JniCall(jni::errors::JniError::Unknown)),
    }
}

fn jstring_to_opt(env: &mut EnvUnowned<'_>, s: &JString<'_>) -> Result<Option<String>, String> {
    if s.is_null() {
        return Ok(None);
    }
    let raw = with_jni_env(env, |e| s.try_to_string(e))
        .map_err(|e| format!("failed to read JNI string: {e}"))?;
    Ok(opt_non_empty(raw))
}

fn jstring_to_req(env: &mut EnvUnowned<'_>, s: &JString<'_>, name: &str) -> Result<String, String> {
    jstring_to_opt(env, s)?.ok_or_else(|| format!("{name} must not be null or empty"))
}

fn jbytes_to_key32(
    env: &mut EnvUnowned<'_>,
    arr: &JByteArray<'_>,
) -> Result<Zeroizing<[u8; KEY_LEN]>, String> {
    if arr.is_null() {
        return Err("private key byte array must not be null".into());
    }
    let vec = Zeroizing::new(
        with_jni_env(env, |e| e.convert_byte_array(arr))
            .map_err(|e| format!("failed to read private key bytes: {e}"))?,
    );
    if vec.len() != KEY_LEN {
        return Err(format!(
            "private key must be exactly {KEY_LEN} bytes, got {}",
            vec.len()
        ));
    }
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    out.copy_from_slice(&vec);
    Ok(out)
}

fn to_jstring(env: &mut EnvUnowned<'_>, text: &str) -> jstring {
    with_jni_env(env, |e| e.new_string(text).map(JString::into_raw)).unwrap_or(std::ptr::null_mut())
}

// ==============================================================================
// JNI exports: com.oxideswarm.control.bridge.OxideControlBridge
// ==============================================================================

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeGenerateKeypair<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jbyteArray {
    let Ok(generated) = generate_device_keypair() else {
        return std::ptr::null_mut();
    };
    with_jni_env(&mut env, |e| {
        e.byte_array_from_slice(&*generated.private_bytes)
            .map(JByteArray::into_raw)
    })
    .unwrap_or(std::ptr::null_mut())
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeDeriveIdentity<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    private_key_bytes: JByteArray<'local>,
) -> jstring {
    let out = match jbytes_to_key32(&mut env, &private_key_bytes) {
        Ok(key) => derive_identity_json(key),
        Err(msg) => encode_err("invalid_input", &msg),
    };
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeUnlockSession<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    lan_addr: JString<'local>,
    p2p_ticket: JString<'local>,
    master_key_hex: JString<'local>,
    relay_url: JString<'local>,
    private_key_bytes: JByteArray<'local>,
) -> jstring {
    let out = (|| -> Result<String, String> {
        let lan = jstring_to_opt(&mut env, &lan_addr)?;
        let ticket = jstring_to_opt(&mut env, &p2p_ticket)?;
        let mk = jstring_to_req(&mut env, &master_key_hex, "master_key_hex")?;
        let relay = jstring_to_opt(&mut env, &relay_url)?;
        let key = jbytes_to_key32(&mut env, &private_key_bytes)?;
        Ok(unlock_session_json(lan, ticket, &mk, relay, key))
    })()
    .unwrap_or_else(|msg| encode_err("invalid_input", &msg));
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeClearSession<
    'local,
>(
    _env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jboolean {
    clear_session();
    JNI_TRUE
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeUpdateTarget<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    lan_addr: JString<'local>,
    p2p_ticket: JString<'local>,
    relay_url: JString<'local>,
) -> jstring {
    let out = (|| -> Result<String, String> {
        let lan = jstring_to_opt(&mut env, &lan_addr)?;
        let ticket = jstring_to_opt(&mut env, &p2p_ticket)?;
        let relay = jstring_to_opt(&mut env, &relay_url)?;
        Ok(update_target_json(lan, ticket, relay))
    })()
    .unwrap_or_else(|msg| encode_err("invalid_input", &msg));
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeClusterStatus<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = cluster_status_json();
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeListWorkers<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = list_workers_json();
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeCancelTask<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    task_id: JString<'local>,
) -> jstring {
    let out = match jstring_to_req(&mut env, &task_id, "task_id") {
        Ok(id) => cancel_task_json(&id),
        Err(msg) => encode_err("invalid_input", &msg),
    };
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeCreateInvite<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    roles_csv: JString<'local>,
    max_uses: jint,
    expires_in_secs: jlong,
    require_approval: jboolean,
) -> jstring {
    let out = (|| -> Result<String, String> {
        let roles = jstring_to_req(&mut env, &roles_csv, "roles_csv")?;
        if max_uses <= 0 {
            return Err("max_uses must be >= 1".into());
        }
        if expires_in_secs <= 0 {
            return Err("expires_in_secs must be >= 1".into());
        }
        Ok(create_invite_json(
            &roles,
            max_uses as u32,
            expires_in_secs as u64,
            require_approval,
        ))
    })()
    .unwrap_or_else(|msg| encode_err("invalid_input", &msg));
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeListInvites<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = list_invites_json();
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeRevokeInvite<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    invite_id: JString<'local>,
) -> jstring {
    let out = match jstring_to_req(&mut env, &invite_id, "invite_id") {
        Ok(id) => revoke_invite_json(&id),
        Err(msg) => encode_err("invalid_input", &msg),
    };
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeListPendingEnrollments<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = list_pending_enrollments_json();
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeApproveEnrollment<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    pending_id: JString<'local>,
    pairing_code: JString<'local>,
    master_fingerprint: JString<'local>,
) -> jstring {
    let out = (|| -> Result<String, String> {
        let pid = jstring_to_req(&mut env, &pending_id, "pending_id")?;
        let code = jstring_to_req(&mut env, &pairing_code, "pairing_code")?;
        let fp = jstring_to_opt(&mut env, &master_fingerprint)?;
        Ok(approve_enrollment_json(&pid, &code, fp.as_deref()))
    })()
    .unwrap_or_else(|msg| encode_err("invalid_input", &msg));
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeRejectEnrollment<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    pending_id: JString<'local>,
) -> jstring {
    let out = match jstring_to_req(&mut env, &pending_id, "pending_id") {
        Ok(pid) => reject_enrollment_json(&pid),
        Err(msg) => encode_err("invalid_input", &msg),
    };
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeListMembers<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = list_members_json();
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeRevokeMember<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    target: JString<'local>,
) -> jstring {
    let out = match jstring_to_req(&mut env, &target, "target") {
        Ok(t) => revoke_member_json(&t),
        Err(msg) => encode_err("invalid_input", &msg),
    };
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeRenameMember<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    target: JString<'local>,
    new_name: JString<'local>,
) -> jstring {
    let out = (|| -> Result<String, String> {
        let t = jstring_to_req(&mut env, &target, "target")?;
        let n = jstring_to_req(&mut env, &new_name, "new_name")?;
        Ok(rename_member_json(&t, &n))
    })()
    .unwrap_or_else(|msg| encode_err("invalid_input", &msg));
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeReleaseWorkerId<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    worker_id: JString<'local>,
) -> jstring {
    let out = match jstring_to_req(&mut env, &worker_id, "worker_id") {
        Ok(id) => release_worker_id_json(&id),
        Err(msg) => encode_err("invalid_input", &msg),
    };
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeParseInvite<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    invite_token: JString<'local>,
) -> jstring {
    let out = match jstring_to_req(&mut env, &invite_token, "invite_token") {
        Ok(tok) => parse_invite_json(&tok),
        Err(msg) => encode_err("invalid_input", &msg),
    };
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeStartEnroll<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    invite_token: JString<'local>,
    private_key_bytes: JByteArray<'local>,
    device_name: JString<'local>,
    os: JString<'local>,
    arch: JString<'local>,
    relay_url: JString<'local>,
) -> jstring {
    let out = (|| -> Result<String, String> {
        let tok = jstring_to_req(&mut env, &invite_token, "invite_token")?;
        let key = jbytes_to_key32(&mut env, &private_key_bytes)?;
        let name = jstring_to_req(&mut env, &device_name, "device_name")?;
        let os_s = jstring_to_opt(&mut env, &os)?.unwrap_or_else(|| "android".into());
        let arch_s = jstring_to_opt(&mut env, &arch)?.unwrap_or_else(|| "aarch64".into());
        let relay = jstring_to_opt(&mut env, &relay_url)?;
        Ok(start_enroll_json(tok, key, name, os_s, arch_s, relay))
    })()
    .unwrap_or_else(|msg| encode_err("invalid_input", &msg));
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativePollEnroll<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = poll_enroll_json();
    to_jstring(&mut env, &out)
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeCancelEnroll<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let out = cancel_enroll_json();
    to_jstring(&mut env, &out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jni_json_helpers_reject_locked_session_and_validate_inputs() {
        clear_session();
        let locked: serde_json::Value = serde_json::from_str(&cluster_status_json()).unwrap();
        assert_eq!(locked["ok"], false);
        assert_eq!(locked["error_kind"], "not_unlocked");

        let bad_uuid: serde_json::Value =
            serde_json::from_str(&cancel_task_json("not-a-uuid")).unwrap();
        assert_eq!(bad_uuid["ok"], false);
        assert_eq!(bad_uuid["error_kind"], "invalid_input");

        let bad_roles: serde_json::Value =
            serde_json::from_str(&create_invite_json("superuser", 1, 60, true)).unwrap();
        assert_eq!(bad_roles["ok"], false);
        assert_eq!(bad_roles["error_kind"], "invalid_input");

        let gen = generate_device_keypair().unwrap();
        let derived: serde_json::Value =
            serde_json::from_str(&derive_identity_json(gen.private_bytes)).unwrap();
        assert_eq!(derived["ok"], true);
        assert_eq!(derived["data"]["member_id"], gen.identity.member_id);
        assert_eq!(derived["data"]["fingerprint"], gen.identity.fingerprint);
    }
}
