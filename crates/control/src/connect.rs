//! Shared client plumbing for talking to a Master: address defaults and normalisation, LAN
//! auto-discovery, P2P ticket/relay connections, OXS-AUTH v2/v3 handshakes, and authenticated
//! master handover redirect following (design 0127 D6).
//!
//! Used by both `rusty_grid_cli` and [`crate::client::ControlClient`] so there is a single copy
//! of the client connection and handover-follow logic across the workspace (design 0130 CT2).
//!
//! Ports: the Master's grid port is **8088** (workers and clients connect there); the dashboard /
//! REST / WebSocket port is 8080 and is never a valid `--master` target.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpStream;
use tracing::info;

use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::handover::HandoverNotice;
use rusty_grid_core::noise_auth::{
    default_node_key_path, v3_client_handshake, HandshakePurpose, NodeKeypair, PublicKey,
};
use rusty_grid_core::protocol::{EndpointRole, MessageTransport};
use rusty_grid_core::transport::{configure_tcp_stream, GridStream};

use crate::handover::{
    auth_identity_key, client_check_and_reserve_move, client_record_epoch, notify_client_handover,
    ClientHandoverEvent,
};
use crate::types::{ConnectionKind, ControlCallMeta, ControlTarget, HandoverUpdate};

static CLIENT_P2P_MINIMAL_FOR_TESTING: AtomicBool = AtomicBool::new(false);
static DEFAULT_CLIENT_V3_AUTH: Mutex<Option<(NodeKeypair, PublicKey)>> = Mutex::new(None);
static DEFAULT_CLIENT_LOCAL_V3_FALLBACK: Mutex<Option<(NodeKeypair, PublicKey)>> = Mutex::new(None);
static CLI_MASTER_KEY_FLAG: Mutex<Option<String>> = Mutex::new(None);

/// Environment variable naming the Master's pinned static X25519 public key (64 hex chars).
pub const MASTER_KEY_ENV: &str = "RUSTY_GRID_MASTER_KEY";

tokio::task_local! {
    static CLIENT_RELAY_URL: Option<String>;
    static CLIENT_V3_AUTH: Option<(NodeKeypair, PublicKey)>;
    static CLIENT_LOCAL_V3_FALLBACK: Option<(NodeKeypair, PublicKey)>;
    static CLIENT_PREFER_LOCAL_V3: bool;
}

/// Scopes whether loopback client connections should authenticate with this machine's own
/// `node.key` (from `active_client_local_v3_fallback`) before falling back to a default
/// `cluster.secret` (design 0130 D2, used by `members`, `invite`, and `usb create`).
pub async fn with_client_prefer_local_v3<F>(prefer: bool, fut: F) -> F::Output
where
    F: std::future::Future,
{
    CLIENT_PREFER_LOCAL_V3.scope(prefer, fut).await
}

fn client_prefers_local_v3() -> bool {
    CLIENT_PREFER_LOCAL_V3.try_with(|v| *v).unwrap_or(false)
}

/// Records the global `--master-key <HEX>` CLI flag value for the current CLI invocation.
pub fn set_cli_master_key_flag(master_key: Option<String>) {
    if let Ok(mut guard) = CLI_MASTER_KEY_FLAG.lock() {
        *guard = master_key;
    }
}

/// Returns the global `--master-key <HEX>` CLI flag value, if one was passed.
pub fn cli_master_key_flag() -> Option<String> {
    CLI_MASTER_KEY_FLAG.lock().ok().and_then(|g| g.clone())
}

/// Sets the process-wide default client OXS-AUTH v3 credentials resolved by `client_secret`
/// (`--master-key` > `RUSTY_GRID_MASTER_KEY` > config `master_key`).
pub fn set_default_client_v3_auth(v3: Option<(NodeKeypair, PublicKey)>) {
    if let Ok(mut guard) = DEFAULT_CLIENT_V3_AUTH.lock() {
        *guard = v3;
    }
}

/// Sets the process-wide loopback local-host OXS-AUTH v3 fallback credentials resolved by
/// `client_secret` when targeting a loopback master without an explicit `master_key` or secret flag.
pub fn set_default_client_local_v3_fallback(v3: Option<(NodeKeypair, PublicKey)>) {
    if let Ok(mut guard) = DEFAULT_CLIENT_LOCAL_V3_FALLBACK.lock() {
        *guard = v3;
    }
}

/// Scopes loopback local-host OXS-AUTH v3 fallback credentials across an async client call
/// (useful in tests without mutating process-global state).
pub async fn with_client_local_v3_fallback<F>(
    v3: Option<(NodeKeypair, PublicKey)>,
    fut: F,
) -> F::Output
where
    F: std::future::Future,
{
    CLIENT_LOCAL_V3_FALLBACK.scope(v3, fut).await
}

/// Returns the loopback local-host OXS-AUTH v3 fallback credentials, if any.
pub fn active_client_local_v3_fallback() -> Option<(NodeKeypair, PublicKey)> {
    if let Ok(val) = CLIENT_LOCAL_V3_FALLBACK.try_with(Clone::clone) {
        return val;
    }
    DEFAULT_CLIENT_LOCAL_V3_FALLBACK
        .lock()
        .ok()
        .and_then(|g| g.clone())
}

/// Scopes a resolved client OXS-AUTH v3 identity (`(node_key, pinned_master_key)`) across a client
/// command's async execution so every inner [`connect_master`] call authenticates with v3.
pub async fn with_client_v3_auth<F>(v3: Option<(NodeKeypair, PublicKey)>, fut: F) -> F::Output
where
    F: std::future::Future,
{
    CLIENT_V3_AUTH.scope(v3, fut).await
}

/// Returns the active client OXS-AUTH v3 credentials from the task-local scope, the CLI-resolved
/// default, or `RUSTY_GRID_MASTER_KEY` in the environment (loading/creating
/// `~/.oxideswarm/node.key`) when called outside [`with_client_v3_auth`].
pub fn active_client_v3_auth() -> GridResult<Option<(NodeKeypair, PublicKey)>> {
    if let Ok(val) = CLIENT_V3_AUTH.try_with(|v| v.clone()) {
        return Ok(val);
    }
    if let Ok(guard) = DEFAULT_CLIENT_V3_AUTH.lock() {
        if let Some(ref val) = *guard {
            return Ok(Some(val.clone()));
        }
    }
    let Some(raw_master_key) = std::env::var(MASTER_KEY_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let master_pub = PublicKey::from_hex(&raw_master_key)?;
    let node_path = default_node_key_path().ok_or_else(|| {
        GridError::Config("Could not determine home directory for ~/.oxideswarm/node.key".into())
    })?;
    let (node_key, _) = NodeKeypair::load_or_generate_file(&node_path)?;
    Ok(Some((node_key, master_pub)))
}

/// Scopes a resolved client `relay_url` (`--relay-url` > `RUSTY_GRID_RELAY_URL` > config
/// `relay_url`) across a client command's async execution so every inner [`connect_master`] call
/// (including blob transfers and `doctor` probes) uses it.
pub async fn with_client_relay_url<F>(relay_url: Option<String>, fut: F) -> F::Output
where
    F: std::future::Future,
{
    CLIENT_RELAY_URL.scope(relay_url, fut).await
}

/// Returns the active client `relay_url` from the task-local scope, or falls back to
/// `RUSTY_GRID_RELAY_URL` from the environment when called outside [`with_client_relay_url`].
pub fn active_client_relay_url() -> Option<String> {
    match CLIENT_RELAY_URL.try_with(|v| v.clone()) {
        Ok(val) => val,
        Err(_) => std::env::var(rusty_grid_core::transport::RELAY_URL_ENV)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    }
}

/// Parses an optional `RUSTY_GRID_P2P_MINIMAL` string (`1`, `true`, `yes`, or `on`, case-insensitive).
pub fn resolve_p2p_minimal_from(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Reads `RUSTY_GRID_P2P_MINIMAL` from the process environment.
pub fn resolve_p2p_minimal() -> bool {
    resolve_p2p_minimal_from(std::env::var("RUSTY_GRID_P2P_MINIMAL").ok().as_deref())
}

/// Forces client P2P connections in [`connect_master`] to use `iroh::endpoint::presets::Minimal`
/// during in-process integration tests.
pub fn set_client_p2p_minimal_preset_for_testing(enabled: bool) {
    CLIENT_P2P_MINIMAL_FOR_TESTING.store(enabled, Ordering::Relaxed);
}

/// Returns `true` when minimal P2P preset was explicitly requested via test hook or environment.
pub fn client_p2p_minimal_requested() -> bool {
    CLIENT_P2P_MINIMAL_FOR_TESTING.load(Ordering::Relaxed) || resolve_p2p_minimal()
}

/// TCP port of the Master's grid listener (workers and clients).
pub const DEFAULT_MASTER_PORT: u16 = 8088;
/// Where `worker`, `submit`, `status`, `workers` and `mapreduce` look for a Master by default.
pub const DEFAULT_MASTER_ADDR: &str = "127.0.0.1:8088";
/// TCP port of the Master's dashboard / REST API (default when `--listen` is the default).
pub const DEFAULT_DASHBOARD_PORT: u16 = 8080;
/// How long a client waits for the TCP connection to the Master.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client waits for the cluster authentication handshake to finish.
pub const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client waits for LAN auto-discovery (`--master auto`).
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
/// Process exit code for an authentication failure (`GridError::exit_code` of the auth errors).
pub const AUTH_EXIT_CODE: u8 = 6;

fn is_auto(addr: &str) -> bool {
    addr.eq_ignore_ascii_case("auto") || addr.to_ascii_lowercase().starts_with("auto:")
}

/// Returns `true` when `addr` is an iroh P2P ticket (`EndpointAddr` JSON starting with `{`,
/// bech32 `node1...` ticket, or any string accepted by `parse_p2p_ticket`).
pub fn is_p2p_ticket(addr: &str) -> bool {
    let trimmed = addr.trim();
    trimmed.starts_with('{')
        || (trimmed.starts_with("node1")
            && trimmed.len() > 32
            && !trimmed.contains(':')
            && !trimmed.contains('.'))
        || (!trimmed.is_empty() && rusty_grid_core::transport::parse_p2p_ticket(trimmed).is_ok())
}

/// Whether a worker or client must hold a credential (a cluster secret or a pinned master key +
/// `node.key`) to talk to `master_addr`.
pub fn master_requires_secret(master_addr: &str, via_p2p_ticket: bool) -> bool {
    if via_p2p_ticket || is_p2p_ticket(master_addr) {
        return true;
    }
    let addr = normalize_master_addr(master_addr);
    if addr.is_empty() || is_auto(&addr) {
        return true;
    }
    if let Ok(socket) = addr.parse::<SocketAddr>() {
        return !socket.ip().is_loopback();
    }
    let host = addr.rsplit_once(':').map_or(addr.as_str(), |(h, _)| h);
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.');
    if let Ok(ip) = host.parse::<IpAddr>() {
        return !ip.is_loopback();
    }
    let host = host.to_ascii_lowercase();
    !(host == "localhost" || host.ends_with(".localhost"))
}

/// Completes a `--master` value: a bare host or IP gets the default grid port (`192.168.1.5` ->
/// `192.168.1.5:8088`, `::1` -> `[::1]:8088`). `host:port`, `[v6]:port`, P2P tickets, and the
/// discovery keywords `auto` / `auto:<udp port>` are returned unchanged (trimmed), as is an empty
/// string.
pub fn normalize_master_addr(addr: &str) -> String {
    let addr = addr.trim();
    if addr.is_empty() || is_auto(addr) || is_p2p_ticket(addr) || addr.parse::<SocketAddr>().is_ok()
    {
        return addr.to_string();
    }
    if let Ok(ip) = addr.parse::<IpAddr>() {
        return SocketAddr::new(ip, DEFAULT_MASTER_PORT).to_string();
    }
    if addr.starts_with('[') && addr.ends_with(']') {
        return format!("{addr}:{DEFAULT_MASTER_PORT}");
    }
    if addr.contains(':') {
        return addr.to_string();
    }
    format!("{addr}:{DEFAULT_MASTER_PORT}")
}

/// Resolves and validates an optional rendezvous registry URL (`cli_flag` >
/// `OXIDESWARM_RENDEZVOUS` > `RUSTY_GRID_RENDEZVOUS`).
pub fn resolve_and_validate_rendezvous_url(
    cli_flag: Option<&str>,
) -> Result<Option<String>, String> {
    let candidate = cli_flag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var(rusty_grid_core::discovery::RENDEZVOUS_ENV)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::env::var("RUSTY_GRID_RENDEZVOUS")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(ref url) = candidate {
        rusty_grid_core::discovery::parse_rendezvous_url(url)?;
    }
    Ok(candidate)
}

/// Resolves `--master auto` / `auto:<port>` into `(cluster_addr, optional_p2p_ticket)`, or passes
/// explicit `host[:port]` / `p2p` tickets through unchanged.
pub async fn resolve_master_target(
    addr: &str,
    secret: Option<&ClusterSecret>,
) -> GridResult<(String, Option<String>)> {
    let addr = addr.trim();
    if is_p2p_ticket(addr) {
        return Ok((addr.to_string(), None));
    }
    if !is_auto(addr) {
        return Ok((normalize_master_addr(addr), None));
    }

    let rendezvous_url = resolve_and_validate_rendezvous_url(None).map_err(GridError::Config)?;
    let disc_port = addr
        .split_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .unwrap_or(rusty_grid_core::DEFAULT_DISCOVERY_PORT);
    info!(
        port = disc_port,
        authenticated = secret.is_some(),
        "Master address set to 'auto'; performing LAN UDP discovery probe..."
    );
    match rusty_grid_core::discovery::discover_master_with_secret_and_rendezvous(
        DISCOVERY_TIMEOUT,
        disc_port,
        secret,
        rendezvous_url.as_deref(),
    )
    .await
    {
        Some(beacon) => {
            info!(
                master = %beacon.cluster_addr,
                hostname = %beacon.hostname,
                "Discovered active Master via discovery"
            );
            Ok((beacon.cluster_addr, beacon.p2p_ticket))
        }
        None => Err(GridError::ConnectionFailed(format!(
            "Auto-discovery found no Master on UDP port {disc_port}{}; start a Master or pass --master HOST:{DEFAULT_MASTER_PORT}",
            if secret.is_some() {
                " (only Masters holding the same cluster secret are accepted)"
            } else {
                ""
            }
        ))),
    }
}

pub async fn resolve_master_addr(addr: &str, secret: Option<&ClusterSecret>) -> GridResult<String> {
    resolve_master_target(addr, secret).await.map(|(a, _)| a)
}

/// Resolves `RUSTY_GRID_WIRE_CODEC` for a client connection.
pub fn resolve_client_wire_codec() -> GridResult<rusty_grid_core::protocol::WireCodec> {
    match std::env::var("RUSTY_GRID_WIRE_CODEC")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => raw
            .parse::<rusty_grid_core::protocol::WireCodec>()
            .map_err(|e| GridError::Config(format!("RUSTY_GRID_WIRE_CODEC: {e}"))),
        None => Ok(rusty_grid_core::protocol::WireCodec::default()),
    }
}

/// Options controlling a single [`connect_master_with_options`] call.
#[derive(Default)]
pub struct ConnectOptions<'a> {
    pub relay_url: Option<&'a str>,
    pub p2p_minimal_default: bool,
    pub on_handover: Option<&'a (dyn Fn(&ClientHandoverEvent) + Send + Sync)>,
}

async fn connect_p2p_ticket_stream(
    ticket: &str,
    minimal: bool,
    relay_url: Option<&str>,
) -> GridResult<(String, GridStream, bool)> {
    let endpoint_addr = rusty_grid_core::transport::parse_p2p_ticket(ticket)?;
    let label = format!("iroh://{}", endpoint_addr.id);
    let stream = rusty_grid_core::transport::connect_p2p_client_stream_with_relay(
        endpoint_addr,
        CONNECT_TIMEOUT,
        minimal,
        relay_url,
    )
    .await
    .map_err(|e| match e {
        GridError::Timeout { duration_secs, .. } => GridError::ConnectionFailed(format!(
            "Failed to connect to Master at {label}: timed out after {duration_secs}s"
        )),
        GridError::ConnectionFailed(detail) => {
            GridError::ConnectionFailed(format!("Failed to connect to Master at {label}: {detail}"))
        }
        other => other,
    })?;
    Ok((label, stream, true))
}

/// Opens an unauthenticated raw TCP or P2P `STREAM_CLIENT` stream to `addr`.
pub async fn open_raw_master_stream_with_options(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
    p2p_minimal_default: bool,
) -> GridResult<(String, GridStream, bool)> {
    let minimal = if relay_url.is_some() {
        client_p2p_minimal_requested()
    } else {
        p2p_minimal_default || client_p2p_minimal_requested()
    };
    rusty_grid_core::transport::resolve_p2p_relay_mode(minimal, relay_url)?;

    let trimmed = addr.trim();
    if is_p2p_ticket(trimmed) {
        connect_p2p_ticket_stream(trimmed, minimal, relay_url).await
    } else {
        let (addr, discovered_ticket) = resolve_master_target(trimmed, secret).await?;
        let stream = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => {
                if let Some(ticket) = discovered_ticket.as_deref().filter(|t| !t.is_empty()) {
                    info!(
                        tcp_addr = %addr,
                        error = %e,
                        "TCP connect to discovered Master failed; falling back to discovered P2P ticket"
                    );
                    return connect_p2p_ticket_stream(ticket, minimal, relay_url).await;
                }
                return Err(GridError::ConnectionFailed(format!(
                    "Failed to connect to Master at {addr}: {e}"
                )));
            }
            Err(_) => {
                if let Some(ticket) = discovered_ticket.as_deref().filter(|t| !t.is_empty()) {
                    info!(
                        tcp_addr = %addr,
                        timeout_secs = CONNECT_TIMEOUT.as_secs(),
                        "TCP connect to discovered Master timed out; falling back to discovered P2P ticket"
                    );
                    return connect_p2p_ticket_stream(ticket, minimal, relay_url).await;
                }
                return Err(GridError::ConnectionFailed(format!(
                    "Failed to connect to Master at {addr}: timed out after {}s",
                    CONNECT_TIMEOUT.as_secs()
                )));
            }
        };
        let _ = configure_tcp_stream(&stream);
        Ok((addr, GridStream::Tcp(stream), false))
    }
}

/// Opens an unauthenticated raw TCP or P2P `STREAM_CLIENT` stream to `addr`.
pub async fn open_raw_master_stream(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
) -> GridResult<(String, GridStream, bool)> {
    open_raw_master_stream_with_options(addr, secret, relay_url, cfg!(test)).await
}

const CLIENT_MOVING_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const CLIENT_MOVING_MAX_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone)]
enum PinnedClientCredential {
    V3 {
        node_key: NodeKeypair,
        master_pub: PublicKey,
    },
    V2(ClusterSecret),
}

#[derive(Clone)]
struct ClientAuthIdentity {
    key_id: String,
    credential: PinnedClientCredential,
}

enum ConnectAttemptError {
    Handover {
        notice: HandoverNotice,
        auth_identity: ClientAuthIdentity,
        resolved_addr: String,
        raw_message: String,
    },
    Fatal(GridError),
}

fn upgrade_hint(addr: &str, detail: &str) -> GridError {
    GridError::ConnectionFailed(format!(
        "Failed to connect to Master at {addr}: the reply to the protocol version check could not be read ({detail}). If the Master is running an older or newer build, upgrade both Master and CLI to protocol version {}",
        rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
    ))
}

fn map_p2p_handshake_err(addr: &str, via_p2p: bool, err: GridError) -> GridError {
    match err {
        GridError::HandshakeFailed(detail) if via_p2p => upgrade_hint(addr, &detail),
        GridError::ConnectionClosed if via_p2p => upgrade_hint(addr, "connection closed by peer"),
        GridError::Io(io_err) if via_p2p => upgrade_hint(addr, &io_err.to_string()),
        other => other,
    }
}

async fn authenticate_pinned_client_transport(
    transport: &mut MessageTransport<GridStream>,
    addr: &str,
    via_p2p: bool,
    expected: &ClientAuthIdentity,
) -> Result<ClientAuthIdentity, ConnectAttemptError> {
    let actual_key_id = match &expected.credential {
        PinnedClientCredential::V3 {
            node_key,
            master_pub,
        } => {
            let hs_res = tokio::time::timeout(
                AUTH_TIMEOUT,
                v3_client_handshake(transport, node_key, master_pub, HandshakePurpose::Member),
            )
            .await
            .map_err(|_| {
                ConnectAttemptError::Fatal(GridError::Timeout {
                    operation: "cluster_authentication".into(),
                    duration_secs: AUTH_TIMEOUT.as_secs(),
                })
            })?;
            let session_key = hs_res
                .map_err(|e| ConnectAttemptError::Fatal(map_p2p_handshake_err(addr, via_p2p, e)))?;
            transport.enable_encryption(&session_key, EndpointRole::Client);
            auth_identity_key(Some(master_pub), None)
        }
        PinnedClientCredential::V2(secret) => {
            let hs_res = tokio::time::timeout(AUTH_TIMEOUT, client_handshake(transport, secret))
                .await
                .map_err(|_| {
                    ConnectAttemptError::Fatal(GridError::Timeout {
                        operation: "cluster_authentication".into(),
                        duration_secs: AUTH_TIMEOUT.as_secs(),
                    })
                })?;
            let session_key = hs_res
                .map_err(|e| ConnectAttemptError::Fatal(map_p2p_handshake_err(addr, via_p2p, e)))?;
            transport.enable_encryption(&session_key, EndpointRole::Client);
            auth_identity_key(None, Some(secret))
        }
    };
    if actual_key_id.as_deref() != Some(expected.key_id.as_str()) {
        return Err(ConnectAttemptError::Fatal(GridError::AuthFailed(format!(
            "Handover target at {addr} did not prove expected cluster identity"
        ))));
    }
    Ok(expected.clone())
}

async fn authenticate_v3_transport(
    transport: &mut MessageTransport<GridStream>,
    addr: &str,
    via_p2p: bool,
    node_key: NodeKeypair,
    master_pub: PublicKey,
) -> Result<Option<ClientAuthIdentity>, ConnectAttemptError> {
    let hs_res = tokio::time::timeout(
        AUTH_TIMEOUT,
        v3_client_handshake(transport, &node_key, &master_pub, HandshakePurpose::Member),
    )
    .await
    .map_err(|_| {
        ConnectAttemptError::Fatal(GridError::Timeout {
            operation: "cluster_authentication".into(),
            duration_secs: AUTH_TIMEOUT.as_secs(),
        })
    })?;
    let session_key =
        hs_res.map_err(|e| ConnectAttemptError::Fatal(map_p2p_handshake_err(addr, via_p2p, e)))?;
    transport.enable_encryption(&session_key, EndpointRole::Client);
    Ok(
        auth_identity_key(Some(&master_pub), None).map(|key_id| ClientAuthIdentity {
            key_id,
            credential: PinnedClientCredential::V3 {
                node_key,
                master_pub,
            },
        }),
    )
}

async fn authenticate_v2_or_local_v3(
    transport: &mut MessageTransport<GridStream>,
    addr: &str,
    via_p2p: bool,
    codec: rusty_grid_core::protocol::WireCodec,
    secret: &ClusterSecret,
    allow_local_v3_fallback: bool,
) -> Result<Option<ClientAuthIdentity>, ConnectAttemptError> {
    let hs_res = tokio::time::timeout(AUTH_TIMEOUT, client_handshake(transport, secret))
        .await
        .map_err(|_| {
            ConnectAttemptError::Fatal(GridError::Timeout {
                operation: "cluster_authentication".into(),
                duration_secs: AUTH_TIMEOUT.as_secs(),
            })
        })?;
    match hs_res {
        Ok(session_key) => {
            transport.enable_encryption(&session_key, EndpointRole::Client);
            Ok(
                auth_identity_key(None, Some(secret)).map(|key_id| ClientAuthIdentity {
                    key_id,
                    credential: PinnedClientCredential::V2(secret.clone()),
                }),
            )
        }
        Err(v2_err) => {
            if allow_local_v3_fallback
                && !via_p2p
                && !master_requires_secret(addr, false)
                && matches!(v2_err, GridError::AuthFailed(_))
            {
                if let Some((node_key, master_pub)) = active_client_local_v3_fallback() {
                    if let Ok(Ok(stream2)) =
                        tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await
                    {
                        let _ = configure_tcp_stream(&stream2);
                        let mut transport2 =
                            MessageTransport::with_codec(GridStream::Tcp(stream2), codec);
                        if let Ok(Ok(v3_key)) = tokio::time::timeout(
                            AUTH_TIMEOUT,
                            v3_client_handshake(
                                &mut transport2,
                                &node_key,
                                &master_pub,
                                HandshakePurpose::Member,
                            ),
                        )
                        .await
                        {
                            transport2.enable_encryption(&v3_key, EndpointRole::Client);
                            *transport = transport2;
                            return Ok(auth_identity_key(Some(&master_pub), None).map(|key_id| {
                                ClientAuthIdentity {
                                    key_id,
                                    credential: PinnedClientCredential::V3 {
                                        node_key,
                                        master_pub,
                                    },
                                }
                            }));
                        }
                    }
                }
            }
            Err(ConnectAttemptError::Fatal(map_p2p_handshake_err(
                addr, via_p2p, v2_err,
            )))
        }
    }
}

async fn authenticate_prefer_local_v3(
    transport: &mut MessageTransport<GridStream>,
    addr: &str,
    codec: rusty_grid_core::protocol::WireCodec,
    node_key: NodeKeypair,
    master_pub: PublicKey,
    fallback_secret: Option<&ClusterSecret>,
) -> Result<Option<ClientAuthIdentity>, ConnectAttemptError> {
    let hs_res = tokio::time::timeout(
        AUTH_TIMEOUT,
        v3_client_handshake(transport, &node_key, &master_pub, HandshakePurpose::Member),
    )
    .await
    .map_err(|_| {
        ConnectAttemptError::Fatal(GridError::Timeout {
            operation: "cluster_authentication".into(),
            duration_secs: AUTH_TIMEOUT.as_secs(),
        })
    })?;
    match hs_res {
        Ok(session_key) => {
            transport.enable_encryption(&session_key, EndpointRole::Client);
            Ok(
                auth_identity_key(Some(&master_pub), None).map(|key_id| ClientAuthIdentity {
                    key_id,
                    credential: PinnedClientCredential::V3 {
                        node_key,
                        master_pub,
                    },
                }),
            )
        }
        Err(v3_err) => {
            let reconnect = || async {
                let s = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
                    .await
                    .map_err(|_| {
                        GridError::ConnectionFailed(format!(
                            "Failed to connect to Master at {addr}: timed out after {}s",
                            CONNECT_TIMEOUT.as_secs()
                        ))
                    })?
                    .map_err(|e| {
                        GridError::ConnectionFailed(format!(
                            "Failed to connect to Master at {addr}: {e}"
                        ))
                    })?;
                let _ = configure_tcp_stream(&s);
                Ok::<_, GridError>(MessageTransport::with_codec(GridStream::Tcp(s), codec))
            };
            if let Some(secret) = fallback_secret {
                if let Ok(mut transport2) = reconnect().await {
                    if let Ok(Ok(v2_key)) = tokio::time::timeout(
                        AUTH_TIMEOUT,
                        client_handshake(&mut transport2, secret),
                    )
                    .await
                    {
                        transport2.enable_encryption(&v2_key, EndpointRole::Client);
                        *transport = transport2;
                        return Ok(auth_identity_key(None, Some(secret)).map(|key_id| {
                            ClientAuthIdentity {
                                key_id,
                                credential: PinnedClientCredential::V2(secret.clone()),
                            }
                        }));
                    }
                }
            } else if matches!(
                &v3_err,
                GridError::AuthFailed(detail) if detail.contains("no cluster secret configured")
            ) {
                *transport = reconnect().await.map_err(ConnectAttemptError::Fatal)?;
                return Ok(None);
            }
            Err(ConnectAttemptError::Fatal(v3_err))
        }
    }
}

async fn authenticate_local_v3_fallback(
    transport: &mut MessageTransport<GridStream>,
    addr: &str,
    codec: rusty_grid_core::protocol::WireCodec,
) -> Result<Option<ClientAuthIdentity>, ConnectAttemptError> {
    let Some((node_key, master_pub)) = active_client_local_v3_fallback() else {
        return Ok(None);
    };
    let hs_res = tokio::time::timeout(
        AUTH_TIMEOUT,
        v3_client_handshake(transport, &node_key, &master_pub, HandshakePurpose::Member),
    )
    .await
    .map_err(|_| {
        ConnectAttemptError::Fatal(GridError::Timeout {
            operation: "cluster_authentication".into(),
            duration_secs: AUTH_TIMEOUT.as_secs(),
        })
    })?;
    match hs_res {
        Ok(session_key) => {
            transport.enable_encryption(&session_key, EndpointRole::Client);
            Ok(
                auth_identity_key(Some(&master_pub), None).map(|key_id| ClientAuthIdentity {
                    key_id,
                    credential: PinnedClientCredential::V3 {
                        node_key,
                        master_pub,
                    },
                }),
            )
        }
        Err(GridError::AuthFailed(ref detail))
            if detail.contains("no cluster secret configured") =>
        {
            let stream2 =
                match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => {
                        return Err(ConnectAttemptError::Fatal(GridError::ConnectionFailed(
                            format!("Failed to connect to Master at {addr}: {e}"),
                        )));
                    }
                    Err(_) => {
                        return Err(ConnectAttemptError::Fatal(GridError::ConnectionFailed(
                            format!(
                                "Failed to connect to Master at {addr}: timed out after {}s",
                                CONNECT_TIMEOUT.as_secs()
                            ),
                        )));
                    }
                };
            let _ = configure_tcp_stream(&stream2);
            *transport = MessageTransport::with_codec(GridStream::Tcp(stream2), codec);
            Ok(None)
        }
        Err(other) => Err(ConnectAttemptError::Fatal(other)),
    }
}

async fn authenticate_client_transport(
    transport: &mut MessageTransport<GridStream>,
    addr: &str,
    via_p2p: bool,
    codec: rusty_grid_core::protocol::WireCodec,
    secret: Option<&ClusterSecret>,
    allow_local_v3_fallback: bool,
    pinned_auth: Option<&ClientAuthIdentity>,
) -> Result<Option<ClientAuthIdentity>, ConnectAttemptError> {
    if let Some(expected) = pinned_auth {
        return Box::pin(authenticate_pinned_client_transport(
            transport, addr, via_p2p, expected,
        ))
        .await
        .map(Some);
    }
    if let Some((node_key, master_pub)) =
        active_client_v3_auth().map_err(ConnectAttemptError::Fatal)?
    {
        return Box::pin(authenticate_v3_transport(
            transport, addr, via_p2p, node_key, master_pub,
        ))
        .await;
    }
    if allow_local_v3_fallback
        && client_prefers_local_v3()
        && !via_p2p
        && !master_requires_secret(addr, false)
    {
        if let Some((node_key, master_pub)) = active_client_local_v3_fallback() {
            return Box::pin(authenticate_prefer_local_v3(
                transport, addr, codec, node_key, master_pub, secret,
            ))
            .await;
        }
    }
    if let Some(secret) = secret {
        return Box::pin(authenticate_v2_or_local_v3(
            transport,
            addr,
            via_p2p,
            codec,
            secret,
            allow_local_v3_fallback,
        ))
        .await;
    }
    if allow_local_v3_fallback && !via_p2p && !master_requires_secret(addr, false) {
        return Box::pin(authenticate_local_v3_fallback(transport, addr, codec)).await;
    }
    Ok(None)
}

async fn connect_master_once(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
    p2p_minimal_default: bool,
    allow_local_v3_fallback: bool,
    pinned_auth: Option<&ClientAuthIdentity>,
) -> Result<(MessageTransport<GridStream>, String, bool), ConnectAttemptError> {
    let codec = resolve_client_wire_codec().map_err(ConnectAttemptError::Fatal)?;
    let (addr, stream, via_p2p) =
        open_raw_master_stream_with_options(addr, secret, relay_url, p2p_minimal_default)
            .await
            .map_err(ConnectAttemptError::Fatal)?;

    let mut transport = MessageTransport::with_codec(stream, codec);
    let auth_identity = Box::pin(authenticate_client_transport(
        &mut transport,
        &addr,
        via_p2p,
        codec,
        secret,
        allow_local_v3_fallback,
        pinned_auth,
    ))
    .await?;

    // Defense in depth: on a handover hop, verify the target proved the exact expected cluster
    // identity BEFORE sending `Hello` or any other message.
    if let Some(expected) = pinned_auth {
        let matched = auth_identity
            .as_ref()
            .is_some_and(|got| got.key_id == expected.key_id);
        if !matched {
            return Err(ConnectAttemptError::Fatal(GridError::AuthFailed(format!(
                "Handover target at {addr} did not prove expected cluster identity"
            ))));
        }
    }

    let probe_future = async {
        transport
            .send_msg(&rusty_grid_core::protocol::ClientMessage::Hello)
            .await?;
        transport
            .recv_msg::<rusty_grid_core::protocol::ClientResponse>()
            .await
    };
    let probe_reply = tokio::time::timeout(AUTH_TIMEOUT, probe_future)
        .await
        .map_err(|_| {
            ConnectAttemptError::Fatal(GridError::Timeout {
                operation: "protocol_version_check".into(),
                duration_secs: AUTH_TIMEOUT.as_secs(),
            })
        })?
        .map_err(|e| {
            ConnectAttemptError::Fatal(match GridError::from(e) {
                GridError::Framing(detail) => upgrade_hint(&addr, &detail),
                GridError::ConnectionClosed if via_p2p => {
                    upgrade_hint(&addr, "connection closed by peer")
                }
                GridError::Io(io_err) if via_p2p => upgrade_hint(&addr, &io_err.to_string()),
                other => other,
            })
        })?;
    match probe_reply {
        Some(rusty_grid_core::protocol::ClientResponse::Hello { .. }) => {
            Ok((transport, addr, via_p2p))
        }
        Some(rusty_grid_core::protocol::ClientResponse::Error { message }) => {
            if message.contains("Incompatible protocol version") {
                Err(ConnectAttemptError::Fatal(GridError::IncompatibleVersion(
                    message,
                )))
            } else if let Some(identity) = auth_identity {
                if let Some(notice) = rusty_grid_core::handover::parse_handover_notice(&message) {
                    return Err(ConnectAttemptError::Handover {
                        notice,
                        auth_identity: identity,
                        resolved_addr: addr,
                        raw_message: message,
                    });
                }
                Err(ConnectAttemptError::Fatal(GridError::ConnectionFailed(
                    message,
                )))
            } else {
                Err(ConnectAttemptError::Fatal(GridError::ConnectionFailed(
                    message,
                )))
            }
        }
        Some(other) => Err(ConnectAttemptError::Fatal(GridError::UnexpectedMessage {
            expected: "Hello".into(),
            actual: format!("{other:?}"),
        })),
        None if via_p2p => Err(ConnectAttemptError::Fatal(upgrade_hint(
            &addr,
            "connection closed by peer",
        ))),
        None => Err(ConnectAttemptError::Fatal(GridError::ConnectionClosed)),
    }
}

/// Connects to a master, authenticates, checks protocol compatibility with `Hello`, and follows
/// authenticated master handover redirects per design 0127 D6.
///
/// Returns the ready transport alongside the final connected address and whether P2P was used.
pub async fn connect_master_with_options(
    addr: &str,
    secret: Option<&ClusterSecret>,
    opts: ConnectOptions<'_>,
) -> GridResult<(MessageTransport<GridStream>, String, bool)> {
    let mut current_addr = addr.to_string();
    let mut allow_local_v3 = true;
    let mut pinned_auth: Option<ClientAuthIdentity> = None;
    let mut moving_deadline: Option<tokio::time::Instant> = None;
    let mut visited = std::collections::HashSet::new();
    let mut pending_candidates: Vec<String> = Vec::new();
    let mut pending_next_idx: usize = 0;
    let mut pending_epoch: u64 = 0;
    let mut pending_key_id: Option<String> = None;
    let mut origin_addr: Option<String> = None;
    let mut last_hop_epoch: u64 = 0;

    loop {
        match Box::pin(connect_master_once(
            &current_addr,
            secret,
            opts.relay_url,
            opts.p2p_minimal_default,
            allow_local_v3,
            pinned_auth.as_ref(),
        ))
        .await
        {
            Ok((transport, connected_addr, via_p2p)) => {
                if let Some(key_id) = pending_key_id.take() {
                    let old_master_addr = origin_addr.unwrap_or_else(|| addr.to_string());
                    client_record_epoch(&key_id, pending_epoch);
                    let ev = ClientHandoverEvent {
                        old_master_addr,
                        new_master_addr: connected_addr.clone(),
                        epoch: pending_epoch,
                        all_addrs: pending_candidates,
                    };
                    if let Some(observer) = opts.on_handover {
                        observer(&ev);
                    }
                    notify_client_handover(&ev);
                }
                return Ok((transport, connected_addr, via_p2p));
            }
            Err(ConnectAttemptError::Handover {
                notice: HandoverNotice::Moving,
                auth_identity,
                raw_message,
                ..
            }) => {
                if pinned_auth.is_none() {
                    pinned_auth = Some(auth_identity);
                }
                let deadline = *moving_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + CLIENT_MOVING_MAX_WAIT);
                if tokio::time::Instant::now() >= deadline {
                    return Err(GridError::ConnectionFailed(raw_message));
                }
                tokio::time::sleep(CLIENT_MOVING_RETRY_INTERVAL).await;
            }
            Err(ConnectAttemptError::Handover {
                notice: HandoverNotice::Moved(moved),
                auth_identity,
                resolved_addr,
                raw_message,
            }) => {
                visited.insert(resolved_addr.clone());
                if moved.epoch <= last_hop_epoch
                    || !client_check_and_reserve_move(&auth_identity.key_id, moved.epoch)
                {
                    tracing::warn!(
                        addr = %resolved_addr,
                        offered_epoch = moved.epoch,
                        last_hop_epoch,
                        "Refusing client handover redirect (non-increasing epoch or >3 moves/min)"
                    );
                    return Err(GridError::ConnectionFailed(raw_message));
                }
                let candidates: Vec<String> = moved
                    .to
                    .into_iter()
                    .filter(|c| !visited.contains(c))
                    .collect();
                if candidates.is_empty() {
                    tracing::warn!(
                        addr = %resolved_addr,
                        epoch = moved.epoch,
                        "Refusing client handover redirect loop back to visited address"
                    );
                    return Err(GridError::ConnectionFailed(raw_message));
                }
                if origin_addr.is_none() {
                    origin_addr = Some(resolved_addr);
                }
                last_hop_epoch = moved.epoch;
                pending_epoch = moved.epoch;
                pending_key_id = Some(auth_identity.key_id.clone());
                pinned_auth = Some(auth_identity);
                current_addr = candidates[0].clone();
                pending_candidates = candidates;
                pending_next_idx = 1;
                allow_local_v3 = false;
                moving_deadline = None;
            }
            Err(ConnectAttemptError::Fatal(err)) => {
                if pending_next_idx < pending_candidates.len() {
                    current_addr = pending_candidates[pending_next_idx].clone();
                    pending_next_idx += 1;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

/// Connects to the Master at `addr` with an explicit optional `relay_url` (`https://...`),
/// following authenticated master handover redirects per design 0127 D6.
pub async fn connect_master_with_relay(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
) -> GridResult<MessageTransport<GridStream>> {
    connect_master_with_options(
        addr,
        secret,
        ConnectOptions {
            relay_url,
            p2p_minimal_default: cfg!(test),
            on_handover: None,
        },
    )
    .await
    .map(|(transport, _, _)| transport)
}

/// Connects to the Master at `addr`, using the active task-local / env relay URL and credentials.
pub async fn connect_master(
    addr: &str,
    secret: Option<&ClusterSecret>,
) -> GridResult<MessageTransport<GridStream>> {
    let relay_url = active_client_relay_url();
    connect_master_with_relay(addr, secret, relay_url.as_deref()).await
}

/// Head start given to the LAN route before racing the P2P ticket concurrently (design 0130 CT2).
pub const DEFAULT_LAN_HEAD_START: Duration = Duration::from_secs(1);

async fn connect_single_control_addr(
    addr: String,
    relay: Option<String>,
    node_key: NodeKeypair,
    master_key: PublicKey,
) -> GridResult<(MessageTransport<GridStream>, ControlCallMeta)> {
    let captured: Arc<Mutex<Option<HandoverUpdate>>> = Arc::new(Mutex::new(None));
    let captured_cb = Arc::clone(&captured);
    let observer = move |ev: &ClientHandoverEvent| {
        if let Ok(mut guard) = captured_cb.lock() {
            *guard = Some(HandoverUpdate::from(ev));
        }
    };
    let res = with_client_v3_auth(
        Some((node_key, master_key)),
        with_client_local_v3_fallback(
            None,
            with_client_relay_url(relay.clone(), async {
                connect_master_with_options(
                    &addr,
                    None,
                    ConnectOptions {
                        relay_url: relay.as_deref(),
                        p2p_minimal_default: false,
                        on_handover: Some(&observer),
                    },
                )
                .await
            }),
        ),
    )
    .await;
    res.map(|(transport, connected_addr, via_p2p)| {
        let handover = captured.lock().ok().and_then(|g| g.clone());
        let meta = ControlCallMeta {
            via: if via_p2p {
                ConnectionKind::P2p
            } else {
                ConnectionKind::Lan
            },
            connected_addr,
            handover,
        };
        (transport, meta)
    })
}

fn combine_route_errors(
    first_label: &str,
    first_err: GridError,
    second_label: &str,
    second_err: GridError,
) -> GridError {
    // Only surface a pre-authentication version refusal once EVERY configured route has failed,
    // so a stranger on the home LAN address can never block the pinned P2P route (design 0130 CT2).
    if matches!(first_err, GridError::IncompatibleVersion(_)) {
        return first_err;
    }
    if matches!(second_err, GridError::IncompatibleVersion(_)) {
        return second_err;
    }
    match second_err {
        GridError::ConnectionFailed(detail) => GridError::ConnectionFailed(format!(
            "{first_label} failed ({first_err}); {second_label} also failed ({detail})"
        )),
        other => other,
    }
}

/// Connects a pinned OXS-AUTH v3 control client using LAN-first with a concurrent P2P race after
/// [`DEFAULT_LAN_HEAD_START`] (design 0130 D4 / CT2).
pub async fn connect_control_target(
    target: &ControlTarget,
    node_key: &NodeKeypair,
) -> GridResult<(MessageTransport<GridStream>, ControlCallMeta)> {
    connect_control_target_with_preference(target, node_key, None, DEFAULT_LAN_HEAD_START).await
}

/// Connects a pinned OXS-AUTH v3 control client, honoring an optional remembered winning route
/// (`preferred_route`) and racing P2P concurrently beside LAN after `lan_head_start`.
///
/// - Always authenticates with `node_key` + `target.master_key` (never cluster secret, never local
///   fallback) and follows authenticated master handovers (design 0127 D6).
/// - When `preferred_route == Some(ConnectionKind::P2p)` and a P2P ticket is configured, tries P2P
///   directly without touching LAN first, falling back to LAN only if P2P fails.
/// - Otherwise starts LAN with a `lan_head_start` head start; if LAN has not finished by then,
///   starts P2P concurrently and returns whichever route authenticates first (dropping the loser).
pub async fn connect_control_target_with_preference(
    target: &ControlTarget,
    node_key: &NodeKeypair,
    preferred_route: Option<ConnectionKind>,
    lan_head_start: Duration,
) -> GridResult<(MessageTransport<GridStream>, ControlCallMeta)> {
    let lan = target
        .lan_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ticket = target
        .p2p_ticket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if lan.is_none() && ticket.is_none() {
        return Err(GridError::Config(
            "ControlTarget must specify at least a LAN address or a P2P ticket".into(),
        ));
    }

    let relay = target.relay_url.clone();
    let master_key = target.master_key;

    match (lan, ticket) {
        (Some(lan_addr), None) => {
            connect_single_control_addr(lan_addr, relay, node_key.clone(), master_key).await
        }
        (None, Some(p2p_ticket)) => {
            connect_single_control_addr(p2p_ticket, relay, node_key.clone(), master_key).await
        }
        (Some(lan_addr), Some(p2p_ticket)) if preferred_route == Some(ConnectionKind::P2p) => {
            match connect_single_control_addr(
                p2p_ticket,
                relay.clone(),
                node_key.clone(),
                master_key,
            )
            .await
            {
                Ok(ok) => Ok(ok),
                Err(p2p_err) => {
                    info!(
                        lan_addr = %lan_addr,
                        error = %p2p_err,
                        "Remembered P2P control route failed; falling back to LAN"
                    );
                    connect_single_control_addr(
                        lan_addr.clone(),
                        relay,
                        node_key.clone(),
                        master_key,
                    )
                    .await
                    .map_err(|lan_err| {
                        combine_route_errors("P2P", p2p_err, &format!("LAN ({lan_addr})"), lan_err)
                    })
                }
            }
        }
        (Some(lan_addr), Some(p2p_ticket)) => {
            let mut lan_fut = Box::pin(connect_single_control_addr(
                lan_addr.clone(),
                relay.clone(),
                node_key.clone(),
                master_key,
            ));

            // Give LAN a short head start before spending P2P setup work.
            let head_start = tokio::time::sleep(lan_head_start);
            tokio::pin!(head_start);
            let lan_early_err = tokio::select! {
                res = &mut lan_fut => match res {
                    Ok(ok) => return Ok(ok),
                    Err(err) => Some(err),
                },
                () = &mut head_start => None,
            };

            if let Some(lan_err) = lan_early_err {
                info!(
                    lan_addr = %lan_addr,
                    error = %lan_err,
                    "Control LAN connect failed; falling back to pinned P2P ticket"
                );
                return connect_single_control_addr(
                    p2p_ticket,
                    relay,
                    node_key.clone(),
                    master_key,
                )
                .await
                .map_err(|p2p_err| {
                    combine_route_errors(&format!("LAN ({lan_addr})"), lan_err, "P2P", p2p_err)
                });
            }

            // LAN did not finish within the head start: race P2P concurrently beside LAN and
            // take the first route that completes authentication and `Hello`.
            info!(
                lan_addr = %lan_addr,
                head_start_ms = lan_head_start.as_millis() as u64,
                "Control LAN connect still pending after head start; racing pinned P2P ticket"
            );
            let mut p2p_fut = Box::pin(connect_single_control_addr(
                p2p_ticket,
                relay,
                node_key.clone(),
                master_key,
            ));
            tokio::select! {
                lan_res = &mut lan_fut => match lan_res {
                    Ok(ok) => Ok(ok),
                    Err(lan_err) => p2p_fut.await.map_err(|p2p_err| {
                        combine_route_errors(&format!("LAN ({lan_addr})"), lan_err, "P2P", p2p_err)
                    }),
                },
                p2p_res = &mut p2p_fut => match p2p_res {
                    Ok(ok) => Ok(ok),
                    Err(p2p_err) => lan_fut.await.map_err(|lan_err| {
                        combine_route_errors("P2P", p2p_err, &format!("LAN ({lan_addr})"), lan_err)
                    }),
                },
            }
        }
        (None, None) => unreachable!("checked non-empty above"),
    }
}
