//! Shared client plumbing for talking to a Master: address defaults and normalisation, LAN
//! auto-discovery, and the one authenticated connection helper, [`connect_master`], that every
//! client command (`submit`, `status`, `workers`, `mapreduce`, and later the MCP server) goes
//! through.
//!
//! Ports: the Master's grid port is **8088** (workers and clients connect there); the dashboard /
//! REST / WebSocket port is 8080 and is never a valid `--master` target.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::net::TcpStream;
use tracing::info;

use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::noise_auth::{
    default_node_key_path, v3_client_handshake, HandshakePurpose, NodeKeypair, PublicKey,
};
use rusty_grid_core::protocol::{EndpointRole, MessageTransport};
use rusty_grid_core::task::{
    validate_relative_sandbox_path, OutputArtifact, StagedFile, MAX_AGGREGATE_STAGED_BYTES,
    MAX_STAGED_FILE_BYTES,
};
use rusty_grid_core::transport::{configure_tcp_stream, GridStream};

static CLIENT_P2P_MINIMAL_FOR_TESTING: AtomicBool = AtomicBool::new(false);
static DEFAULT_CLIENT_V3_AUTH: std::sync::Mutex<Option<(NodeKeypair, PublicKey)>> =
    std::sync::Mutex::new(None);
static DEFAULT_CLIENT_LOCAL_V3_FALLBACK: std::sync::Mutex<Option<(NodeKeypair, PublicKey)>> =
    std::sync::Mutex::new(None);
static CLI_MASTER_KEY_FLAG: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Environment variable naming the Master's pinned static X25519 public key (64 hex chars).
pub const MASTER_KEY_ENV: &str = "RUSTY_GRID_MASTER_KEY";

tokio::task_local! {
    static CLIENT_RELAY_URL: Option<String>;
    static CLIENT_V3_AUTH: Option<(NodeKeypair, PublicKey)>;
    static CLIENT_LOCAL_V3_FALLBACK: Option<(NodeKeypair, PublicKey)>;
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

/// Forces client P2P connections in [`connect_master`] to use `iroh::endpoint::presets::Minimal`
/// during in-process integration tests.
pub fn set_client_p2p_minimal_preset_for_testing(enabled: bool) {
    CLIENT_P2P_MINIMAL_FOR_TESTING.store(enabled, Ordering::Relaxed);
}

pub(crate) fn client_p2p_minimal_requested() -> bool {
    CLIENT_P2P_MINIMAL_FOR_TESTING.load(Ordering::Relaxed) || crate::cli_app::resolve_p2p_minimal()
}

fn client_p2p_minimal_preset() -> bool {
    cfg!(test) || client_p2p_minimal_requested()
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
///
/// True for everything except a master on this very machine: `auto` (UDP discovery picks whoever
/// answers first), any P2P ticket (`via_p2p_ticket`: a ticket only addresses a node, it proves
/// nothing about who runs it), an empty address (the worker treats it as `auto`), and any host
/// that is not a loopback IP or `localhost` / `*.localhost`. Host names are judged by name only,
/// never resolved: a name that merely happens to point at 127.0.0.1 still needs a credential.
///
/// Without a credential the peer cannot tell the genuine master from a rogue one: a worker would
/// obey whatever commands the rogue sends, and a client would hand it the command, environment and
/// stdin of every submitted task. The CLI therefore refuses to continue without a secret or pinned
/// master key in these cases unless `--insecure` is given (see `crate::secret_cmd::decide_peer_secret`).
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
        // `host:port`, or something unparsable that the connect call will report as such.
        return addr.to_string();
    }
    format!("{addr}:{DEFAULT_MASTER_PORT}")
}

/// Turns a `--master` value into a connectable `host:port`: runs LAN discovery for `auto` /
/// `auto:<udp port>` (authenticated when a `secret` is given, so only masters holding it are
/// accepted) and appends [`DEFAULT_MASTER_PORT`] to bare hosts.
///
/// Discovery that finds nothing is an error. There is deliberately no silent fallback to a
/// guessed address: it would hide that no (authentic) master answered.
/// Resolves and validates an optional rendezvous registry URL (`cli_flag` >
/// `OXIDESWARM_RENDEZVOUS` > `RUSTY_GRID_RENDEZVOUS`) using [`parse_rendezvous_url`].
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

/// Connects to the Master at `addr` and, when a `secret` is given, authenticates with it.
///
/// This is the single entry point for client commands: it dials P2P tickets directly over iroh
/// (`STREAM_CLIENT`) or resolves `auto` and bare hosts ([`resolve_master_addr`]), connects with a
/// timeout, applies the grid's TCP options (`configure_tcp_stream`: nodelay + keepalive), runs the
/// cluster handshake (`rusty_grid_core::cluster_auth::client_handshake`) and returns the
/// transport, ready for `ClientMessage`s.
///
/// Errors: `ConnectionFailed("Failed to connect to Master at ...")` when the socket cannot be
/// opened, `AuthFailed` / `AuthRequired` when the Master rejects the secret or the Master does not
/// prove it holds the same one, `Timeout` when the handshake stalls. Print them with
/// [`report_master_failure`].
///
/// Without a secret the Master is told apart from an open one on the pre-flight `Hello`
/// probe: a Master that requires the secret answers that first request with an authentication
/// rejection, which `connect_master` reports as `GridError::AuthRequired`.
/// Resolves `RUSTY_GRID_WIRE_CODEC` for a client connection, returning a `GridError::Config`
/// if the environment variable is set to an unknown codec name.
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

pub async fn connect_master(
    addr: &str,
    secret: Option<&ClusterSecret>,
) -> GridResult<MessageTransport<GridStream>> {
    let relay_url = active_client_relay_url();
    connect_master_with_relay(addr, secret, relay_url.as_deref()).await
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
pub async fn open_raw_master_stream(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
) -> GridResult<(String, GridStream, bool)> {
    let minimal = if relay_url.is_some() {
        client_p2p_minimal_requested()
    } else {
        client_p2p_minimal_preset()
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
                    tracing::info!(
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
                    tracing::info!(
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
        // Best effort: a failure here only costs latency / dead-peer detection.
        let _ = configure_tcp_stream(&stream);
        Ok((addr, GridStream::Tcp(stream), false))
    }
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
        notice: rusty_grid_core::handover::HandoverNotice,
        auth_identity: ClientAuthIdentity,
        resolved_addr: String,
        raw_message: String,
    },
    Fatal(GridError),
}

async fn authenticate_pinned_client_transport(
    transport: &mut MessageTransport<GridStream>,
    addr: &str,
    via_p2p: bool,
    expected: &ClientAuthIdentity,
) -> Result<ClientAuthIdentity, ConnectAttemptError> {
    let upgrade_hint = |detail: &str| {
        GridError::ConnectionFailed(format!(
            "Failed to connect to Master at {addr}: the reply to the protocol version check could not be read ({detail}). If the Master is running an older or newer build, upgrade both Master and CLI to protocol version {}",
            rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
        ))
    };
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
            let session_key = hs_res.map_err(|e| {
                ConnectAttemptError::Fatal(match e {
                    GridError::HandshakeFailed(detail) if via_p2p => upgrade_hint(&detail),
                    GridError::ConnectionClosed if via_p2p => {
                        upgrade_hint("connection closed by peer")
                    }
                    GridError::Io(io_err) if via_p2p => upgrade_hint(&io_err.to_string()),
                    other => other,
                })
            })?;
            transport.enable_encryption(&session_key, EndpointRole::Client);
            crate::handover_follow::auth_identity_key(Some(master_pub), None)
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
            let session_key = hs_res.map_err(|e| {
                ConnectAttemptError::Fatal(match e {
                    GridError::HandshakeFailed(detail) if via_p2p => upgrade_hint(&detail),
                    GridError::ConnectionClosed if via_p2p => {
                        upgrade_hint("connection closed by peer")
                    }
                    GridError::Io(io_err) if via_p2p => upgrade_hint(&io_err.to_string()),
                    other => other,
                })
            })?;
            transport.enable_encryption(&session_key, EndpointRole::Client);
            crate::handover_follow::auth_identity_key(None, Some(secret))
        }
    };
    if actual_key_id.as_deref() != Some(expected.key_id.as_str()) {
        return Err(ConnectAttemptError::Fatal(GridError::AuthFailed(format!(
            "Handover target at {addr} did not prove expected cluster identity"
        ))));
    }
    Ok(expected.clone())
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

    let upgrade_hint = |detail: &str| {
        GridError::ConnectionFailed(format!(
            "Failed to connect to Master at {addr}: the reply to the protocol version check could not be read ({detail}). If the Master is running an older or newer build, upgrade both Master and CLI to protocol version {}",
            rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
        ))
    };

    if let Some((node_key, master_pub)) =
        active_client_v3_auth().map_err(ConnectAttemptError::Fatal)?
    {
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
        let session_key = match hs_res {
            Ok(key) => key,
            Err(GridError::HandshakeFailed(detail)) if via_p2p => {
                return Err(ConnectAttemptError::Fatal(upgrade_hint(&detail)));
            }
            Err(GridError::ConnectionClosed) if via_p2p => {
                return Err(ConnectAttemptError::Fatal(upgrade_hint(
                    "connection closed by peer",
                )));
            }
            Err(GridError::Io(e)) if via_p2p => {
                return Err(ConnectAttemptError::Fatal(upgrade_hint(&e.to_string())));
            }
            Err(other) => return Err(ConnectAttemptError::Fatal(other)),
        };
        transport.enable_encryption(&session_key, EndpointRole::Client);
        return Ok(
            crate::handover_follow::auth_identity_key(Some(&master_pub), None).map(|key_id| {
                ClientAuthIdentity {
                    key_id,
                    credential: PinnedClientCredential::V3 {
                        node_key,
                        master_pub,
                    },
                }
            }),
        );
    }

    if let Some(secret) = secret {
        let hs_res = tokio::time::timeout(AUTH_TIMEOUT, client_handshake(transport, secret))
            .await
            .map_err(|_| {
                ConnectAttemptError::Fatal(GridError::Timeout {
                    operation: "cluster_authentication".into(),
                    duration_secs: AUTH_TIMEOUT.as_secs(),
                })
            })?;
        return match hs_res {
            Ok(session_key) => {
                transport.enable_encryption(&session_key, EndpointRole::Client);
                Ok(
                    crate::handover_follow::auth_identity_key(None, Some(secret)).map(|key_id| {
                        ClientAuthIdentity {
                            key_id,
                            credential: PinnedClientCredential::V2(secret.clone()),
                        }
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
                                return Ok(crate::handover_follow::auth_identity_key(
                                    Some(&master_pub),
                                    None,
                                )
                                .map(|key_id| ClientAuthIdentity {
                                    key_id,
                                    credential: PinnedClientCredential::V3 {
                                        node_key,
                                        master_pub,
                                    },
                                }));
                            }
                        }
                    }
                }
                Err(ConnectAttemptError::Fatal(match v2_err {
                    GridError::HandshakeFailed(detail) if via_p2p => upgrade_hint(&detail),
                    GridError::ConnectionClosed if via_p2p => {
                        upgrade_hint("connection closed by peer")
                    }
                    GridError::Io(e) if via_p2p => upgrade_hint(&e.to_string()),
                    other => other,
                }))
            }
        };
    }

    if allow_local_v3_fallback && !via_p2p && !master_requires_secret(addr, false) {
        return Box::pin(authenticate_local_v3_fallback(transport, addr, codec)).await;
    }

    Ok(None)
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
                crate::handover_follow::auth_identity_key(Some(&master_pub), None).map(|key_id| {
                    ClientAuthIdentity {
                        key_id,
                        credential: PinnedClientCredential::V3 {
                            node_key,
                            master_pub,
                        },
                    }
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

async fn connect_master_once(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
    allow_local_v3_fallback: bool,
    pinned_auth: Option<&ClientAuthIdentity>,
) -> Result<(MessageTransport<GridStream>, String), ConnectAttemptError> {
    let codec = resolve_client_wire_codec().map_err(ConnectAttemptError::Fatal)?;
    let (addr, stream, via_p2p) = open_raw_master_stream(addr, secret, relay_url)
        .await
        .map_err(ConnectAttemptError::Fatal)?;

    let upgrade_hint = |detail: &str| {
        GridError::ConnectionFailed(format!(
            "Failed to connect to Master at {addr}: the reply to the protocol version check could not be read ({detail}). If the Master is running an older or newer build, upgrade both Master and CLI to protocol version {}",
            rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
        ))
    };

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

    // Verify protocol version compatibility with a side-effect-free Hello request before any
    // caller sends a state-changing message (such as SubmitTask or CancelTask).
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
                GridError::Framing(detail) => upgrade_hint(&detail),
                GridError::ConnectionClosed if via_p2p => upgrade_hint("connection closed by peer"),
                GridError::Io(io_err) if via_p2p => upgrade_hint(&io_err.to_string()),
                other => other,
            })
        })?;
    match probe_reply {
        Some(rusty_grid_core::protocol::ClientResponse::Hello { .. }) => Ok((transport, addr)),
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
            "connection closed by peer",
        ))),
        None => Err(ConnectAttemptError::Fatal(GridError::ConnectionClosed)),
    }
}

/// Like [`connect_master`], but with an explicit optional `relay_url` (`https://...`) for P2P
/// client connections. Validates `relay_url` and checks for conflicts with P2P minimal mode before
/// any network activity. Follows authenticated master handover redirects per design 0127 D6.
pub async fn connect_master_with_relay(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
) -> GridResult<MessageTransport<GridStream>> {
    use rusty_grid_core::handover::HandoverNotice;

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
            relay_url,
            allow_local_v3,
            pinned_auth.as_ref(),
        ))
        .await
        {
            Ok((transport, connected_addr)) => {
                if let Some(key_id) = pending_key_id.take() {
                    let old_master_addr = origin_addr.unwrap_or_else(|| addr.to_string());
                    crate::handover_follow::client_record_epoch(&key_id, pending_epoch);
                    let source = crate::handover_follow::active_client_master_addr_source();
                    crate::handover_follow::persist_or_announce_moved_master(
                        &source,
                        &old_master_addr,
                        &connected_addr,
                        pending_epoch,
                    );
                    let ev = crate::handover_follow::ClientHandoverEvent {
                        old_master_addr,
                        new_master_addr: connected_addr,
                        epoch: pending_epoch,
                        all_addrs: pending_candidates,
                    };
                    crate::handover_follow::notify_client_handover(&ev);
                }
                return Ok(transport);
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
                    || !crate::handover_follow::client_check_and_reserve_move(
                        &auth_identity.key_id,
                        moved.epoch,
                    )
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
                // Pin the exact credential (including local v3 fallback) that authenticated this
                // signpost so every hop proves the same cluster identity before `Hello` is sent.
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

/// One-line, actionable text for an authentication error from `master_addr`, or `None` for any
/// other error.
pub fn describe_auth_error(master_addr: &str, err: &GridError) -> Option<String> {
    match err {
        GridError::AuthRequired(detail) => Some(format!(
            "Authentication required: {detail} (Master: {master_addr}; you can also pass --secret-file PATH)"
        )),
        GridError::AuthFailed(detail) => Some(format!(
            "Authentication failed: {detail} (Master: {master_addr}). Master and client must use the same cluster secret: --secret-file PATH, OXIDESWARM_SECRET, or ~/.oxideswarm/cluster.secret"
        )),
        _ => None,
    }
}

/// Prints `err` for the user and returns the process exit code: [`AUTH_EXIT_CODE`] for
/// authentication errors (with the actionable text of [`describe_auth_error`]), 1 otherwise.
///
/// `what` is the prefix for errors that carry no message of their own ("Failed to send task to
/// Master"). When the client had no secret and the connection simply dies, the Master may well be
/// rejecting an unauthenticated peer, so a hint is added.
pub fn report_master_failure(
    master_addr: &str,
    had_secret: bool,
    what: &str,
    err: &GridError,
) -> ExitCode {
    if let Some(text) = describe_auth_error(master_addr, err) {
        eprintln!("{text}");
        return ExitCode::from(AUTH_EXIT_CODE);
    }
    match err {
        GridError::ConnectionFailed(message) => eprintln!("{message}"),
        GridError::ConnectionClosed | GridError::Io(_) if !had_secret => {
            eprintln!(
                "{what}: {err}\nHint: if the Master at {master_addr} requires a cluster secret, pass --secret-file PATH or set OXIDESWARM_SECRET (or copy ~/.oxideswarm/cluster.secret from the Master machine); if the Master is running an older or newer build, upgrade both Master and CLI to protocol version {}",
                rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
            );
        }
        GridError::ConnectionClosed | GridError::Io(_) => {
            eprintln!(
                "{what}: {err}\nHint: if the Master at {master_addr} is running an older or newer build, upgrade both Master and CLI to protocol version {}",
                rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
            );
        }
        other => eprintln!("{what}: {other}"),
    }
    ExitCode::FAILURE
}

/// Parses a `--file <LOCAL[:SANDBOX]>` specification, handling Windows drive letters (e.g., `C:\...`).
pub fn parse_file_spec(spec: &str) -> Result<(PathBuf, String), String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("Staged file specification cannot be empty".to_string());
    }

    // Determine split point, respecting Windows drive letter at index 1 (e.g. "C:\...")
    let split_pos = if let Some(first_colon) = spec.find(':') {
        let is_drive = first_colon == 1 && spec.as_bytes()[0].is_ascii_alphabetic();
        if is_drive {
            // Search for separator colon after drive prefix
            spec[2..].find(':').map(|idx| idx + 2)
        } else {
            Some(first_colon)
        }
    } else {
        None
    };

    let (local_str, sandbox_str) = match split_pos {
        Some(pos) => {
            let local = spec[..pos].trim();
            let sandbox = spec[pos + 1..].trim();
            if local.is_empty() {
                return Err(format!("--file '{spec}': local path cannot be empty"));
            }
            if sandbox.is_empty() {
                return Err(format!(
                    "--file '{spec}': sandbox destination path cannot be empty"
                ));
            }
            (local, Some(sandbox))
        }
        None => (spec, None),
    };

    let local_path = PathBuf::from(local_str);
    let sandbox_path = match sandbox_str {
        Some(s) => validate_relative_sandbox_path(s)?,
        None => {
            // Default sandbox path: if local path is already a safe relative path, preserve it;
            // otherwise (absolute path or starts with ..), default to filename.
            let path_str = local_path
                .to_str()
                .ok_or_else(|| format!("--file '{spec}': path contains non-UTF8 characters"))?;
            match validate_relative_sandbox_path(path_str) {
                Ok(norm) => norm,
                Err(_) => {
                    let file_name =
                        local_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .ok_or_else(|| {
                                format!(
                                    "--file '{spec}': cannot determine file name for sandbox path"
                                )
                            })?;
                    validate_relative_sandbox_path(file_name)?
                }
            }
        }
    };

    Ok((local_path, sandbox_path))
}

/// Pre-flight validation and reading of staged files on the client side before submission.
pub fn prepare_staged_files(specs: &[String]) -> Result<Vec<StagedFile>, String> {
    let mut staged_files = Vec::with_capacity(specs.len());
    let mut seen_paths = std::collections::HashSet::new();
    let mut total_bytes: u64 = 0;

    for spec in specs {
        let (local_path, sandbox_rel_path) = parse_file_spec(spec)?;
        if !seen_paths.insert(sandbox_rel_path.clone()) {
            return Err(format!(
                "Duplicate sandbox path detected: '{sandbox_rel_path}' is mapped multiple times"
            ));
        }

        let meta = std::fs::metadata(&local_path)
            .map_err(|e| format!("--file {}: cannot read metadata: {e}", local_path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "--file {}: target is not a regular file",
                local_path.display()
            ));
        }
        let size = meta.len();
        if size > MAX_STAGED_FILE_BYTES as u64 {
            return Err(format!(
                "--file {}: file size ({size} bytes) exceeds maximum limit of {} MiB",
                local_path.display(),
                MAX_STAGED_FILE_BYTES / (1024 * 1024)
            ));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_AGGREGATE_STAGED_BYTES as u64 {
            return Err(format!(
                "Aggregate staged files size ({total_bytes} bytes) exceeds maximum limit of {} MiB",
                MAX_AGGREGATE_STAGED_BYTES / (1024 * 1024)
            ));
        }

        let content = std::fs::read(&local_path)
            .map_err(|e| format!("--file {}: failed to read file: {e}", local_path.display()))?;

        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;

        let staged = StagedFile::new(sandbox_rel_path, content, executable);
        staged_files.push(staged);
    }

    Ok(staged_files)
}

/// Validates declared expected output paths against path traversal and DOS device attacks.
pub fn validate_output_paths(paths: &[String]) -> Result<Vec<String>, String> {
    let mut validated = Vec::with_capacity(paths.len());
    for p in paths {
        let clean = validate_relative_sandbox_path(p)
            .map_err(|e| format!("--output '{p}': illegal output path: {e}"))?;
        validated.push(clean);
    }
    Ok(validated)
}

/// Writes harvested output artifacts to the specified client-side destination directory,
/// verifying SHA-256 checksums and preventing directory traversal escapes. Every path and every
/// checksum of the batch is checked before the first write.
pub fn save_output_artifacts(
    artifacts: &[OutputArtifact],
    output_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut clean_rels = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let clean_rel = validate_relative_sandbox_path(&artifact.path)
            .map_err(|e| format!("Invalid artifact path '{}': {e}", artifact.path))?;
        if !artifact.verify_checksum() {
            return Err(format!(
                "Artifact checksum verification failed for '{}'",
                artifact.path
            ));
        }
        clean_rels.push(clean_rel);
    }

    if let Ok(meta) = std::fs::metadata(output_dir) {
        if !meta.is_dir() {
            return Err(format!(
                "Failed to create output directory {}: exists and is not a directory",
                output_dir.display()
            ));
        }
    }
    std::fs::create_dir_all(output_dir).map_err(|e| {
        format!(
            "Failed to create output directory {}: {e}",
            output_dir.display()
        )
    })?;

    let mut written_paths = Vec::with_capacity(artifacts.len());

    for (artifact, clean_rel) in artifacts.iter().zip(&clean_rels) {
        let target_path = crate::blobs::prepare_destination(output_dir, clean_rel)?;

        let name = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact");
        let tmp = target_path.with_file_name(format!(".{name}.{}.part", uuid::Uuid::new_v4()));
        if let Err(e) = std::fs::write(&tmp, artifact.data.as_bytes()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "Failed to write artifact {}: {e}",
                target_path.display()
            ));
        }
        if let Err(e) = std::fs::rename(&tmp, &target_path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "Failed to finalize artifact {}: {e}",
                target_path.display()
            ));
        }

        written_paths.push(target_path);
    }

    Ok(written_paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::cluster_auth::server_handshake;
    use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
    use tokio::net::TcpListener;

    fn secret(seed: u8) -> ClusterSecret {
        ClusterSecret::from_bytes(&[seed; 32]).unwrap()
    }

    #[test]
    fn test_defaults_use_the_grid_port_not_the_dashboard_port() {
        assert_eq!(DEFAULT_MASTER_ADDR, "127.0.0.1:8088");
        assert_eq!(DEFAULT_MASTER_PORT, 8088);
        assert_ne!(DEFAULT_MASTER_PORT, DEFAULT_DASHBOARD_PORT);
        assert!(DEFAULT_MASTER_ADDR.ends_with(&DEFAULT_MASTER_PORT.to_string()));
    }

    #[test]
    fn test_normalize_master_addr_appends_the_default_port_to_bare_hosts() {
        for (input, expected) in [
            ("192.168.1.5", "192.168.1.5:8088"),
            ("  192.168.1.5  ", "192.168.1.5:8088"),
            ("mac-studio.local", "mac-studio.local:8088"),
            ("localhost", "localhost:8088"),
            ("::1", "[::1]:8088"),
            ("[::1]", "[::1]:8088"),
            // Already complete: untouched.
            ("192.168.1.5:9000", "192.168.1.5:9000"),
            ("mac-studio.local:9000", "mac-studio.local:9000"),
            ("[::1]:9000", "[::1]:9000"),
            // Discovery keywords and empty stay as they are.
            ("auto", "auto"),
            ("AUTO", "AUTO"),
            ("auto:8090", "auto:8090"),
            ("", ""),
        ] {
            assert_eq!(normalize_master_addr(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn test_only_a_master_on_this_machine_may_be_reached_without_a_secret() {
        // This machine: loopback IPs and localhost names, with or without a port.
        for local in [
            "127.0.0.1",
            "127.0.0.1:8088",
            "127.5.5.5:9000",
            "[::1]:8088",
            "::1",
            "localhost",
            "LOCALHOST:8088",
            "localhost.:8088",
            "dev.localhost:8088",
        ] {
            assert!(!master_requires_secret(local, false), "{local:?}");
        }
        // Everything else needs one: LAN/WAN hosts, names, discovery, unspecified, empty.
        for remote in [
            "192.168.1.5",
            "192.168.1.5:8088",
            "10.0.0.7:1",
            "[fd00::5]:8088",
            "mac-studio.local:8088",
            "example.com",
            "localhost.example.com:8088", // not a localhost name
            "notlocalhost:8088",
            "0.0.0.0:8088", // not a loopback address
            "auto",
            "AUTO",
            "auto:8090",
            "",
            "  ",
        ] {
            assert!(master_requires_secret(remote, false), "{remote:?}");
        }
        // A P2P ticket always needs one, even next to a loopback --master.
        assert!(master_requires_secret("127.0.0.1:8088", true));
        assert!(master_requires_secret(DEFAULT_MASTER_ADDR, true));
    }

    #[tokio::test]
    async fn test_resolve_master_addr_passes_plain_addresses_through_without_discovery() {
        assert_eq!(
            resolve_master_addr("10.0.0.7", None).await.unwrap(),
            "10.0.0.7:8088"
        );
        assert_eq!(
            resolve_master_addr("10.0.0.7:1234", Some(&secret(1)))
                .await
                .unwrap(),
            "10.0.0.7:1234"
        );
    }

    #[test]
    fn test_describe_auth_error_is_actionable_and_only_for_auth_errors() {
        let required =
            GridError::AuthRequired(rusty_grid_core::cluster_auth::AUTH_REQUIRED_HINT.to_string());
        let text = describe_auth_error("10.0.0.7:8088", &required).unwrap();
        assert!(text.starts_with("Authentication required"), "{text}");
        assert!(text.contains("OXIDESWARM_SECRET"), "{text}");
        assert!(text.contains("--secret-file"), "{text}");
        assert!(text.contains("10.0.0.7:8088"), "{text}");

        let failed = GridError::AuthFailed("the master rejected the cluster secret".into());
        let text = describe_auth_error("10.0.0.7:8088", &failed).unwrap();
        assert!(text.starts_with("Authentication failed"), "{text}");
        assert!(text.contains("same cluster secret"), "{text}");

        assert!(describe_auth_error("x", &GridError::ConnectionClosed).is_none());
    }

    #[tokio::test]
    async fn test_connect_master_reports_unreachable_master() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        // Port 1 is never listening.
        let err = connect_master("127.0.0.1:1", None)
            .await
            .err()
            .expect("nothing listens on port 1");
        match err {
            GridError::ConnectionFailed(msg) => {
                assert!(
                    msg.starts_with("Failed to connect to Master at 127.0.0.1:1"),
                    "{msg}"
                );
            }
            other => panic!("expected ConnectionFailed, got {other:?}"),
        }
    }

    /// A master that authenticates with `secret`, then answers `Hello` and `ClusterStatus` requests.
    async fn serve_one_client(secret: ClusterSecret) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let secret = secret.clone();
                tokio::spawn(async move {
                    let mut t = MessageTransport::new(stream);
                    let session_key = match server_handshake(&mut t, &secret).await {
                        Ok(k) => k,
                        Err(_) => return,
                    };
                    t.enable_encryption(&session_key, EndpointRole::Server);
                    while let Ok(Some(msg)) = t.recv_msg::<ClientMessage>().await {
                        let reply = match msg {
                            ClientMessage::Hello => ClientResponse::Hello {
                                min_compatible_version:
                                    rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE,
                            },
                            ClientMessage::ClusterStatus => ClientResponse::ClusterStatus {
                                total_tasks: 0,
                                pending_tasks: 0,
                                running_tasks: 0,
                                completed_tasks: 0,
                                failed_tasks: 0,
                                cancelled_tasks: 0,
                                active_bytes: 0,
                                max_active_bytes: 0,
                                store_error: None,
                                workers: vec![],
                            },
                            _ => break,
                        };
                        let _ = t.send_msg(&reply).await;
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn test_connect_master_authenticates_with_the_shared_secret() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let addr = serve_one_client(secret(2)).await;
        let mut transport = connect_master(&addr.to_string(), Some(&secret(2)))
            .await
            .expect("matching secret must connect");
        transport
            .send_msg(&ClientMessage::ClusterStatus)
            .await
            .unwrap();
        let reply = transport.recv_msg::<ClientResponse>().await.unwrap();
        assert!(matches!(reply, Some(ClientResponse::ClusterStatus { .. })));
    }

    #[tokio::test]
    async fn test_connect_master_rejects_a_master_with_another_secret() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let addr = serve_one_client(secret(3)).await;
        let err = connect_master(&addr.to_string(), Some(&secret(4)))
            .await
            .err()
            .expect("a master holding another secret must be refused");
        assert!(matches!(err, GridError::AuthFailed(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn test_connect_master_without_secret_learns_about_auth_on_first_reply() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let addr = serve_one_client(secret(5)).await;
        let err = connect_master(&addr.to_string(), None)
            .await
            .err()
            .expect("an unauthenticated probe must be rejected by a secret-requiring master");
        assert!(matches!(err, GridError::AuthRequired(_)), "got {err:?}");
    }

    #[test]
    fn test_is_p2p_ticket_and_config_target_master() {
        let json_ticket = r#"{"id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","addrs":[{"Ip":"127.0.0.1:11223"}]}"#;
        let bech32_ticket = "node1qpzry9x8gf2tvdw0s3jn54khce6mua7lqpzry9x8gf2tvdw0s3jn54khce6mua7l";
        assert!(is_p2p_ticket(json_ticket));
        assert!(is_p2p_ticket(bech32_ticket));
        assert!(!is_p2p_ticket("127.0.0.1:8088"));
        assert!(!is_p2p_ticket("node1:8088"));
        assert!(!is_p2p_ticket("node1.local"));
        assert!(!is_p2p_ticket("auto"));

        // Even when a P2P ticket lists only 127.0.0.1, `master_requires_secret` must treat it as a
        // ticket (`via_p2p_ticket`) and require a cluster secret.
        assert!(master_requires_secret(json_ticket, false));
        assert!(master_requires_secret(bech32_ticket, false));
        assert_eq!(normalize_master_addr(json_ticket), json_ticket);
        assert_eq!(normalize_master_addr(bech32_ticket), bech32_ticket);

        let submit_with_ticket = crate::config::SubmitFileConfig {
            master: None,
            p2p_ticket: Some(json_ticket.to_string()),
            relay_url: None,
            timeout_secs: None,
            secret_file: None,
            secret: None,
            master_key: None,
            insecure: None,
        };
        assert_eq!(
            submit_with_ticket.target_master().as_deref(),
            Some(json_ticket)
        );
        let submit_with_both = crate::config::SubmitFileConfig {
            master: Some("10.0.0.1:8088".to_string()),
            ..submit_with_ticket.clone()
        };
        assert_eq!(
            submit_with_both.target_master().as_deref(),
            Some(json_ticket)
        );
        let submit_with_master_only = crate::config::SubmitFileConfig {
            master: Some("10.0.0.1:8088".to_string()),
            p2p_ticket: None,
            ..submit_with_ticket
        };
        assert_eq!(
            submit_with_master_only.target_master().as_deref(),
            Some("10.0.0.1:8088")
        );
    }

    #[tokio::test]
    async fn test_connect_master_refuses_invalid_relay_url_and_minimal_conflict_before_network() {
        let _env_guard = crate::test_env_lock::lock_async().await;
        for bad_url in [
            "http://relay.example.com",
            "https://alice:secret@relay.example.com",
            "not-a-valid-url",
        ] {
            let err = connect_master_with_relay("127.0.0.1:1", None, Some(bad_url))
                .await
                .err()
                .expect("invalid relay URL must fail")
                .to_string();
            assert!(
                err.contains("Invalid relay URL"),
                "expected invalid relay URL error for '{bad_url}', got: {err}"
            );
            assert!(!err.contains("secret"), "must not echo password: {err}");
        }

        // Scoped task-local relay URL is also validated before any network activity.
        let scoped_err = with_client_relay_url(
            Some("http://relay.example.com".to_string()),
            connect_master("127.0.0.1:1", None),
        )
        .await
        .err()
        .expect("scoped http relay URL must fail")
        .to_string();
        assert!(scoped_err.contains("https"), "got: {scoped_err}");

        // Combining minimal preset with a custom relay URL is refused before network activity.
        set_client_p2p_minimal_preset_for_testing(true);
        let conflict_res =
            connect_master_with_relay("127.0.0.1:1", None, Some("https://relay.example.com")).await;
        set_client_p2p_minimal_preset_for_testing(false);
        let conflict_err = conflict_res
            .err()
            .expect("minimal + custom relay URL must fail")
            .to_string();
        assert!(
            conflict_err.contains("minimal") && conflict_err.contains("relay"),
            "got: {conflict_err}"
        );
    }

    #[test]
    fn a_bad_later_artifact_leaves_nothing_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let good = OutputArtifact::new("good.txt", b"valid".to_vec());
        let mut tampered = OutputArtifact::new("bad.txt", b"tampered".to_vec());
        tampered.sha256[0] ^= 0xff;
        let escaping = OutputArtifact::new("../escape.txt", b"x".to_vec());

        let err = save_output_artifacts(&[good.clone(), tampered], &out).unwrap_err();
        assert!(err.contains("checksum"), "{err}");
        assert!(!out.exists());

        let err = save_output_artifacts(&[good, escaping], &out).unwrap_err();
        assert!(err.contains("Invalid artifact path"), "{err}");
        assert!(!out.exists());
    }
}
