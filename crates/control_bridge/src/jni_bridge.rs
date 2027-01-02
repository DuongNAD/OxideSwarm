//! Android JNI bridge for OxideSwarm Control (`liboxidecontrol.so`, design 0130 CT2).
//!
//! Exports `Java_com_oxideswarm_control_bridge_OxideControlBridge_*` entry points using `jni 0.22`
//! (`EnvUnowned`). All calls wrap execution in [`std::panic::catch_unwind`] so no Rust panic ever
//! crosses `extern "system"`, returning structured UTF-8 JSON envelopes with typed `error_kind`
//! (distinguishing master `refused` from `invalid_input`) and preserving any authenticated
//! master `handover` update in both success and error envelopes.
//!
//! Security (design 0130 D3):
//! - Private key material is accepted as `jbyteArray`, copied into `Zeroizing<[u8; 32]>`, and
//!   never logged.
//! - `nativeClearSession` closes the persistent connection and drops the in-memory `ControlClient`
//!   immediately (called when the app is locked or 5 minutes after backgrounding).

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, OnceLock};

use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::{Env, EnvUnowned};
use serde::Serialize;
use uuid::Uuid;
use zeroize::Zeroizing;

use rusty_grid_control::{
    derive_device_identity, generate_device_keypair, parse_invite_token, ControlCallMeta,
    ControlClient, ControlError, ControlErrorKind, ControlOutcome, ControlResult, ControlTarget,
    EnrollSession, EnrollState, HandoverUpdate,
};
use rusty_grid_core::error::GridError;
use rusty_grid_core::noise_auth::{MemberRole, NodeKeypair, PublicKey, KEY_LEN};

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
    ControlErrorKind::from_grid_error(err).as_str()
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
    #[serde(skip_serializing_if = "Option::is_none")]
    handover: Option<&'a HandoverUpdate>,
}

fn encode_ok<T: Serialize>(data: &T, meta: Option<&ControlCallMeta>) -> String {
    serde_json::to_string(&OkEnvelope {
        ok: true,
        data,
        meta,
    })
    .unwrap_or_else(|e| encode_err("internal", &format!("serialization failed: {e}"), None))
}

fn encode_outcome<T: Serialize>(res: ControlResult<ControlOutcome<T>>) -> String {
    match res {
        Ok(outcome) => encode_ok(&outcome.data, Some(&outcome.meta)),
        Err(err) => encode_err(err.kind.as_str(), &err.message, err.handover.as_ref()),
    }
}

fn encode_err(error_kind: &str, message: &str, handover: Option<&HandoverUpdate>) -> String {
    serde_json::to_string(&ErrEnvelope {
        ok: false,
        error_kind,
        message,
        handover,
    })
    .unwrap_or_else(|_| {
        r#"{"ok":false,"error_kind":"internal","message":"failed to encode error"}"#.to_string()
    })
}

/// Runs `f` inside [`catch_unwind`] so no panic crosses the JNI boundary.
pub fn catch_json_panic(f: impl FnOnce() -> String) -> String {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(json) => json,
        Err(_) => encode_err(
            "internal",
            "unexpected internal panic in control bridge",
            None,
        ),
    }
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
    catch_json_panic(|| {
        let master_key = match PublicKey::from_hex(master_key_hex.trim()) {
            Ok(pk) => pk,
            Err(e) => return encode_err("invalid_input", &e.to_string(), None),
        };
        let node_key = match NodeKeypair::from_private_bytes(*private_bytes) {
            Ok(kp) => kp,
            Err(e) => return encode_err("invalid_input", &e.to_string(), None),
        };
        let target = ControlTarget {
            lan_addr: lan_addr.and_then(opt_non_empty),
            p2p_ticket: p2p_ticket.and_then(opt_non_empty),
            master_key,
            relay_url: relay_url.and_then(opt_non_empty),
        };
        let client = match ControlClient::new(target, node_key) {
            Ok(c) => c,
            Err(e) => return encode_err(classify_error(&e), &e.to_string(), None),
        };
        let identity = client.identity();
        let prev = CONTROL_SESSION
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(client);
        if let Some(old) = prev {
            old.cancel();
        }
        encode_ok(&identity, None)
    })
}

/// Cancels any in-flight request immediately and wipes the in-memory `ControlClient` without
/// blocking (design 0130 D3 / CT2).
pub fn clear_session() {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let prev = CONTROL_SESSION
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(client) = prev {
            client.cancel();
        }
    }));
}

/// Drops the cached connection and forgets the remembered route while keeping the unlocked
/// session intact (called when the OS reports a network change, design 0130a). Never blocks on a
/// stalled request.
pub fn reset_connection_json() -> String {
    catch_json_panic(|| {
        let client = match current_client() {
            Ok(c) => c,
            Err(msg) => return encode_err("not_unlocked", &msg, None),
        };
        client.reset_connection();
        encode_ok(&serde_json::json!({ "reset": true }), None)
    })
}

pub fn update_target_json(
    lan_addr: Option<String>,
    p2p_ticket: Option<String>,
    relay_url: Option<String>,
) -> String {
    catch_json_panic(|| {
        let client = match current_client() {
            Ok(c) => c,
            Err(msg) => return encode_err("not_unlocked", &msg, None),
        };
        match client.update_target_addresses(lan_addr, p2p_ticket, relay_url) {
            Ok(()) => encode_ok(&serde_json::json!({ "updated": true }), None),
            Err(e) => encode_err(classify_error(&e), &e.to_string(), None),
        }
    })
}

pub fn derive_identity_json(private_bytes: Zeroizing<[u8; KEY_LEN]>) -> String {
    catch_json_panic(|| match derive_device_identity(&private_bytes) {
        Ok(id) => encode_ok(&id, None),
        Err(e) => encode_err(classify_error(&e), &e.to_string(), None),
    })
}

pub fn parse_invite_json(raw_token: &str) -> String {
    catch_json_panic(|| match parse_invite_token(raw_token) {
        Ok(preview) => encode_ok(&preview, None),
        Err(e) => encode_err(classify_error(&e), &e.to_string(), None),
    })
}

fn run_with_client<T, F, Fut>(op: F) -> String
where
    T: Serialize,
    F: FnOnce(ControlClient) -> Fut,
    Fut: std::future::Future<Output = ControlResult<ControlOutcome<T>>>,
{
    catch_json_panic(|| {
        let client = match current_client() {
            Ok(c) => c,
            Err(msg) => return encode_err("not_unlocked", &msg, None),
        };
        let rt = match runtime() {
            Ok(rt) => rt,
            Err(msg) => return encode_err("internal", &msg, None),
        };
        encode_outcome(rt.block_on(op(client)))
    })
}

pub fn cluster_status_json() -> String {
    run_with_client(|c| async move { c.cluster_status().await })
}

pub fn list_workers_json() -> String {
    run_with_client(|c| async move { c.list_workers().await })
}

pub fn cancel_task_json(task_id: &str) -> String {
    catch_json_panic(|| {
        let parsed = match Uuid::parse_str(task_id.trim()) {
            Ok(id) => id,
            Err(e) => {
                return encode_err("invalid_input", &format!("invalid task_id UUID: {e}"), None)
            }
        };
        run_with_client(|c| async move { c.cancel_task(parsed).await })
    })
}

pub fn create_invite_json(
    roles_csv: &str,
    max_uses: u32,
    expires_in_secs: u64,
    require_approval: bool,
) -> String {
    catch_json_panic(|| {
        let roles = match parse_roles_csv(roles_csv) {
            Ok(r) => r,
            Err(msg) => return encode_err("invalid_input", &msg, None),
        };
        run_with_client(|c| async move {
            c.create_invite(roles, max_uses, expires_in_secs, require_approval)
                .await
        })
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
    catch_json_panic(|| {
        let parsed = match Uuid::parse_str(worker_id.trim()) {
            Ok(id) => id,
            Err(e) => {
                return encode_err(
                    "invalid_input",
                    &format!("invalid worker_id UUID: {e}"),
                    None,
                )
            }
        };
        run_with_client(|c| async move {
            let out = c.release_worker_id(parsed).await?;
            Ok(ControlOutcome {
                data: serde_json::json!({ "worker_id": out.data.to_string() }),
                meta: out.meta,
            })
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
    catch_json_panic(|| {
        if let Err(e) = parse_invite_token(&raw_invite) {
            return encode_err(classify_error(&e), &e.to_string(), None);
        }
        let node_key = match NodeKeypair::from_private_bytes(*private_bytes) {
            Ok(kp) => kp,
            Err(e) => return encode_err("invalid_input", &e.to_string(), None),
        };
        let rt = match runtime() {
            Ok(rt) => rt,
            Err(msg) => return encode_err("internal", &msg, None),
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
    })
}

pub fn poll_enroll_json() -> String {
    catch_json_panic(|| {
        let snap = ENROLL_SESSION
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(EnrollState::Idle, EnrollSession::snapshot);
        encode_ok(&snap, None)
    })
}

pub fn cancel_enroll_json() -> String {
    catch_json_panic(|| {
        let final_state = ENROLL_SESSION
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .map_or(EnrollState::Cancelled, |session| session.cancel());
        encode_ok(&final_state, None)
    })
}

/// Helper used by tests and golden envelope checks to serialize any `OkEnvelope`.
pub fn encode_ok_for_testing<T: serde::Serialize>(
    data: &T,
    meta: Option<&ControlCallMeta>,
) -> String {
    encode_ok(data, meta)
}

/// Helper used by tests to serialize a [`ControlError`] with the exact JNI error envelope.
pub fn encode_control_error_for_testing(err: &ControlError) -> String {
    encode_err(err.kind.as_str(), &err.message, err.handover.as_ref())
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

fn jni_json_entry<'local>(
    env: &mut EnvUnowned<'local>,
    f: impl FnOnce(&mut EnvUnowned<'local>) -> Result<String, String>,
) -> jstring {
    let out = match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(Ok(json)) => json,
        Ok(Err(msg)) => encode_err("invalid_input", &msg, None),
        Err(_) => encode_err(
            "internal",
            "unexpected internal panic in control bridge",
            None,
        ),
    };
    match catch_unwind(AssertUnwindSafe(|| to_jstring(env, &out))) {
        Ok(ptr) => ptr,
        Err(_) => std::ptr::null_mut(),
    }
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
    match catch_unwind(AssertUnwindSafe(|| {
        let Ok(generated) = generate_device_keypair() else {
            return std::ptr::null_mut();
        };
        with_jni_env(&mut env, |e| {
            e.byte_array_from_slice(&*generated.private_bytes)
                .map(JByteArray::into_raw)
        })
        .unwrap_or(std::ptr::null_mut())
    })) {
        Ok(ptr) => ptr,
        Err(_) => std::ptr::null_mut(),
    }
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
    jni_json_entry(&mut env, |e| {
        let key = jbytes_to_key32(e, &private_key_bytes)?;
        Ok(derive_identity_json(key))
    })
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
    jni_json_entry(&mut env, |e| {
        let lan = jstring_to_opt(e, &lan_addr)?;
        let ticket = jstring_to_opt(e, &p2p_ticket)?;
        let mk = jstring_to_req(e, &master_key_hex, "master_key_hex")?;
        let relay = jstring_to_opt(e, &relay_url)?;
        let key = jbytes_to_key32(e, &private_key_bytes)?;
        Ok(unlock_session_json(lan, ticket, &mk, relay, key))
    })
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
    match catch_unwind(AssertUnwindSafe(clear_session)) {
        Ok(()) => JNI_TRUE,
        Err(_) => JNI_FALSE,
    }
}

// LV-4: JNI C ABI export requires an unmangled symbol (`unsafe_code`).
#[allow(unsafe_code)]
#[no_mangle]
pub extern "system" fn Java_com_oxideswarm_control_bridge_OxideControlBridge_nativeResetConnection<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    jni_json_entry(&mut env, |_| Ok(reset_connection_json()))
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
    jni_json_entry(&mut env, |e| {
        let lan = jstring_to_opt(e, &lan_addr)?;
        let ticket = jstring_to_opt(e, &p2p_ticket)?;
        let relay = jstring_to_opt(e, &relay_url)?;
        Ok(update_target_json(lan, ticket, relay))
    })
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
    jni_json_entry(&mut env, |_| Ok(cluster_status_json()))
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
    jni_json_entry(&mut env, |_| Ok(list_workers_json()))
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
    jni_json_entry(&mut env, |e| {
        let id = jstring_to_req(e, &task_id, "task_id")?;
        Ok(cancel_task_json(&id))
    })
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
    jni_json_entry(&mut env, |e| {
        let roles = jstring_to_req(e, &roles_csv, "roles_csv")?;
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
    })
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
    jni_json_entry(&mut env, |_| Ok(list_invites_json()))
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
    jni_json_entry(&mut env, |e| {
        let id = jstring_to_req(e, &invite_id, "invite_id")?;
        Ok(revoke_invite_json(&id))
    })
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
    jni_json_entry(&mut env, |_| Ok(list_pending_enrollments_json()))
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
    jni_json_entry(&mut env, |e| {
        let pid = jstring_to_req(e, &pending_id, "pending_id")?;
        let code = jstring_to_req(e, &pairing_code, "pairing_code")?;
        let fp = jstring_to_opt(e, &master_fingerprint)?;
        Ok(approve_enrollment_json(&pid, &code, fp.as_deref()))
    })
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
    jni_json_entry(&mut env, |e| {
        let pid = jstring_to_req(e, &pending_id, "pending_id")?;
        Ok(reject_enrollment_json(&pid))
    })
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
    jni_json_entry(&mut env, |_| Ok(list_members_json()))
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
    jni_json_entry(&mut env, |e| {
        let t = jstring_to_req(e, &target, "target")?;
        Ok(revoke_member_json(&t))
    })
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
    jni_json_entry(&mut env, |e| {
        let t = jstring_to_req(e, &target, "target")?;
        let n = jstring_to_req(e, &new_name, "new_name")?;
        Ok(rename_member_json(&t, &n))
    })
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
    jni_json_entry(&mut env, |e| {
        let id = jstring_to_req(e, &worker_id, "worker_id")?;
        Ok(release_worker_id_json(&id))
    })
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
    jni_json_entry(&mut env, |e| {
        let tok = jstring_to_req(e, &invite_token, "invite_token")?;
        Ok(parse_invite_json(&tok))
    })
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
    jni_json_entry(&mut env, |e| {
        let tok = jstring_to_req(e, &invite_token, "invite_token")?;
        let key = jbytes_to_key32(e, &private_key_bytes)?;
        let name = jstring_to_req(e, &device_name, "device_name")?;
        let os_s = jstring_to_opt(e, &os)?.unwrap_or_else(|| "android".into());
        let arch_s = jstring_to_opt(e, &arch)?.unwrap_or_else(|| "aarch64".into());
        let relay = jstring_to_opt(e, &relay_url)?;
        Ok(start_enroll_json(tok, key, name, os_s, arch_s, relay))
    })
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
    jni_json_entry(&mut env, |_| Ok(poll_enroll_json()))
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
    jni_json_entry(&mut env, |_| Ok(cancel_enroll_json()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jni_json_helpers_catch_panics_reject_locked_session_and_encode_handover_on_error() {
        clear_session();
        let locked: serde_json::Value = serde_json::from_str(&cluster_status_json()).unwrap();
        assert_eq!(locked["ok"], false);
        assert_eq!(locked["error_kind"], "not_unlocked");

        let panic_out: serde_json::Value =
            serde_json::from_str(&catch_json_panic(|| panic!("boom"))).unwrap();
        assert_eq!(panic_out["ok"], false);
        assert_eq!(panic_out["error_kind"], "internal");

        let err = ControlError::refused(
            "only admin members can list members",
            Some(HandoverUpdate {
                old_master_addr: "127.0.0.1:8088".into(),
                new_master_addr: "127.0.0.1:8099".into(),
                epoch: 3,
                all_addrs: vec!["127.0.0.1:8099".into()],
            }),
        );
        let env: serde_json::Value =
            serde_json::from_str(&encode_control_error_for_testing(&err)).unwrap();
        assert_eq!(env["ok"], false);
        assert_eq!(env["error_kind"], "refused");
        assert_eq!(env["handover"]["new_master_addr"], "127.0.0.1:8099");
        assert_eq!(env["handover"]["epoch"], 3);

        let gen = generate_device_keypair().unwrap();
        let derived: serde_json::Value =
            serde_json::from_str(&derive_identity_json(gen.private_bytes)).unwrap();
        assert_eq!(derived["ok"], true);
        assert_eq!(derived["data"]["member_id"], gen.identity.member_id);
        assert_eq!(derived["data"]["fingerprint"], gen.identity.fingerprint);
    }
}
