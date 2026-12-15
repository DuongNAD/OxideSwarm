//! OxideSwarm Cross-Platform Coding Agent CLI (`agent-mesh`)
//!
//! Provides CLI subcommands to start the WebSocket Relay Hub, run a node client,
//! query active node inventory, and route commands/payloads across nodes.

#![forbid(unsafe_code)]

use agent_mesh::{
    AgentGridBridge, AgentMeshClient, AgentMeshEnvelope, AgentMeshHub, GridBackend, HubConfig,
    RemoteMasterBackend, RemoteMasterConfig, DEFAULT_RPC_TIMEOUT,
};
use clap::builder::{OsStringValueParser, TypedValueParser};
use clap::{Parser, Subcommand};
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::GridError;
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::noise_auth::{default_node_key_path, NodeKeypair, PublicKey};
use rusty_grid_master::server::{MasterServer, ServerConfig};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, Level};
use tracing_subscriber::FmtSubscriber;

#[derive(Parser, Debug)]
#[command(
    name = "agent-mesh",
    about = "OxideSwarm Cross-Platform Coding Agent Communication Framework",
    version
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Start the OxideRelay WebSocket Hub server
    Hub {
        /// Address and port to bind the hub server to. A non-loopback address (e.g. 0.0.0.0:8088)
        /// needs --token, or --insecure to accept unauthenticated peers.
        #[arg(short, long, default_value = "127.0.0.1:8088")]
        listen: String,

        /// Shared token every node must present to register (visible in `ps`; prefer the
        /// OXIDE_MESH_TOKEN environment variable)
        #[arg(long, env = "OXIDE_MESH_TOKEN", hide_env_values = true)]
        token: Option<String>,

        /// Allow a non-loopback --listen address without a token, and a non-loopback --grid-master
        /// without a cluster secret. Anyone who can reach those ports can then run commands on
        /// every node and tasks on every worker.
        #[arg(long)]
        insecure: bool,

        /// Address on which to run an embedded Master Grid runtime (e.g. 127.0.0.1:8089 or 0.0.0.0:8089).
        /// When set, the hub starts its own MasterServer there (it does not connect to a running
        /// master), attaches AgentGridBridge, and routes grid_* envelopes end-to-end. A non-loopback
        /// address needs a cluster secret (--secret, else the default secret file) or --insecure.
        #[arg(long, env = "OXIDE_GRID_MASTER", num_args = 0..=1, default_missing_value = "127.0.0.1:0")]
        grid_master: Option<String>,

        /// Connect the hub's AgentGridBridge to an already-running OxideSwarm Master
        /// (e.g. 127.0.0.1:8088, auto, or a P2P ticket). Conflicts with --grid-master.
        #[arg(
            long,
            env = "OXIDE_GRID_CONNECT",
            conflicts_with = "grid_master",
            value_name = "HOST:PORT"
        )]
        grid_connect: Option<String>,

        /// Shared cluster secret for Master Grid authentication (hex string or path to secret file)
        #[arg(long, env = "OXIDESWARM_SECRET", hide_env_values = true)]
        secret: Option<String>,

        /// Path to file holding the shared cluster secret (hex); falls back to
        /// OXIDESWARM_SECRET_FILE and ~/.oxideswarm/cluster.secret.
        #[arg(
            long,
            env = "OXIDESWARM_SECRET_FILE",
            value_name = "PATH",
            value_parser = OsStringValueParser::new().map(PathBuf::from)
        )]
        secret_file: Option<PathBuf>,

        /// Pinned Master OXS-AUTH v3 X25519 public key (64 hex chars).
        #[arg(long, env = "RUSTY_GRID_MASTER_KEY", value_name = "HEX")]
        master_key: Option<String>,

        /// Custom iroh relay URL (https://...) for P2P --grid-connect targets.
        #[arg(long, env = "RUSTY_GRID_RELAY_URL", value_name = "URL")]
        relay_url: Option<String>,

        /// Maximum megabytes of active (non-terminal) task payloads held in the embedded Master
        /// Grid queue (`--grid-master`; default 256).
        #[arg(long, env = "RUSTY_GRID_MAX_ACTIVE_MB")]
        max_active_mb: Option<u64>,
    },

    /// Run an agent node client connected to the Hub
    #[command(alias = "agent")]
    Node {
        /// WebSocket URL of the OxideRelay Hub
        #[arg(long, default_value = "ws://127.0.0.1:8088/ws")]
        hub: String,

        /// Unique node identifier (defaults to node-<os>-<hostname>)
        #[arg(long)]
        id: Option<String>,

        /// Platform tag (e.g., windows, macos, ubuntu, android)
        #[arg(long)]
        platform: Option<String>,

        /// Hub token (visible in `ps`; prefer the OXIDE_MESH_TOKEN environment variable)
        #[arg(long, env = "OXIDE_MESH_TOKEN", hide_env_values = true)]
        token: Option<String>,

        /// Path to an additional trusted CA certificate (PEM or DER) for `wss://` hubs behind a
        /// private TLS-terminating proxy
        #[arg(
            long,
            env = "OXIDE_MESH_TLS_CA",
            value_parser = OsStringValueParser::new().map(PathBuf::from)
        )]
        tls_ca: Option<PathBuf>,

        /// Disable shell command execution (refuse shell_exec)
        #[arg(long)]
        no_shell: bool,

        /// Directory where verified incoming DataPayload bytes are persisted atomically
        #[arg(
            long,
            value_parser = OsStringValueParser::new().map(PathBuf::from)
        )]
        inbox_dir: Option<PathBuf>,

        /// Most MiB the files in --inbox-dir may hold; a payload that does not fit is refused
        /// with DeliveryNack(ERR_INBOX_FULL)
        #[arg(
            long,
            default_value_t = agent_mesh::DEFAULT_INBOX_MAX_BYTES / (1024 * 1024),
            value_parser = clap::value_parser!(u64).range(1..=(u64::MAX / (1024 * 1024)))
        )]
        inbox_max_mb: u64,

        /// Most files --inbox-dir may hold; past it payloads are refused with
        /// DeliveryNack(ERR_INBOX_FULL)
        #[arg(
            long,
            default_value_t = agent_mesh::DEFAULT_INBOX_MAX_FILES as u64,
            value_parser = clap::value_parser!(u64).range(1..=(u32::MAX as u64))
        )]
        inbox_max_files: u64,
    },

    /// Send a structured command to a specific node
    Send {
        /// WebSocket URL of the OxideRelay Hub
        #[arg(long, default_value = "ws://127.0.0.1:8088/ws")]
        hub: String,

        /// Sender node identifier
        #[arg(long, default_value = "cli-sender")]
        from: String,

        /// Target node identifier
        #[arg(long)]
        to: String,

        /// Command name (e.g., echo, shell_exec, ping, system_info)
        #[arg(short, long, default_value = "echo")]
        command: String,

        /// JSON arguments string for the command
        #[arg(short, long, default_value = "{}")]
        args: String,

        /// Execution timeout in milliseconds
        #[arg(long, default_value = "15000")]
        timeout_ms: u64,

        /// Hub token (visible in `ps`; prefer the OXIDE_MESH_TOKEN environment variable)
        #[arg(long, env = "OXIDE_MESH_TOKEN", hide_env_values = true)]
        token: Option<String>,

        /// Path to an additional trusted CA certificate (PEM or DER) for `wss://` hubs behind a
        /// private TLS-terminating proxy
        #[arg(
            long,
            env = "OXIDE_MESH_TLS_CA",
            value_parser = OsStringValueParser::new().map(PathBuf::from)
        )]
        tls_ca: Option<PathBuf>,
    },

    /// Query the catalog of active nodes connected to the Hub
    List {
        /// WebSocket URL of the OxideRelay Hub
        #[arg(long, default_value = "ws://127.0.0.1:8088/ws")]
        hub: String,

        /// Sender node identifier
        #[arg(long, default_value = "cli-inspector")]
        from: String,

        /// Hub token (visible in `ps`; prefer the OXIDE_MESH_TOKEN environment variable)
        #[arg(long, env = "OXIDE_MESH_TOKEN", hide_env_values = true)]
        token: Option<String>,

        /// Path to an additional trusted CA certificate (PEM or DER) for `wss://` hubs behind a
        /// private TLS-terminating proxy
        #[arg(
            long,
            env = "OXIDE_MESH_TLS_CA",
            value_parser = OsStringValueParser::new().map(PathBuf::from)
        )]
        tls_ca: Option<PathBuf>,
    },

    /// Send a data payload to a target node with SHA-256 validation
    Data {
        /// WebSocket URL of the OxideRelay Hub
        #[arg(long, default_value = "ws://127.0.0.1:8088/ws")]
        hub: String,

        /// Sender node identifier
        #[arg(long, default_value = "cli-sender")]
        from: String,

        /// Target node identifier
        #[arg(long)]
        to: String,

        /// Raw data string to transmit
        #[arg(
            long,
            required_unless_present = "payload_file",
            conflicts_with = "payload_file"
        )]
        payload: Option<String>,

        /// Path to a file containing raw payload bytes to transmit (use '-' to read from stdin)
        #[arg(
            long,
            conflicts_with = "payload",
            value_parser = OsStringValueParser::new().map(PathBuf::from)
        )]
        payload_file: Option<PathBuf>,

        /// Longest wait in milliseconds for the target's next acknowledgement (of a chunk, or of
        /// the whole payload); a large transfer may take longer in total
        #[arg(long, default_value = "10000")]
        timeout_ms: u64,

        /// Hub token (visible in `ps`; prefer the OXIDE_MESH_TOKEN environment variable)
        #[arg(long, env = "OXIDE_MESH_TOKEN", hide_env_values = true)]
        token: Option<String>,

        /// Path to an additional trusted CA certificate (PEM or DER) for `wss://` hubs behind a
        /// private TLS-terminating proxy
        #[arg(
            long,
            env = "OXIDE_MESH_TLS_CA",
            value_parser = OsStringValueParser::new().map(PathBuf::from)
        )]
        tls_ca: Option<PathBuf>,
    },
}

impl fmt::Debug for Commands {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hub {
                listen,
                token,
                insecure,
                grid_master,
                grid_connect,
                secret,
                secret_file,
                master_key,
                relay_url,
                max_active_mb,
            } => f
                .debug_struct("Hub")
                .field("listen", listen)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .field("insecure", insecure)
                .field("grid_master", grid_master)
                .field("grid_connect", grid_connect)
                .field("secret", &secret.as_ref().map(|_| "<redacted>"))
                .field("secret_file", secret_file)
                .field("master_key", master_key)
                .field("relay_url", relay_url)
                .field("max_active_mb", max_active_mb)
                .finish(),
            Self::Node {
                hub,
                id,
                platform,
                token,
                tls_ca,
                no_shell,
                inbox_dir,
                inbox_max_mb,
                inbox_max_files,
            } => f
                .debug_struct("Node")
                .field("hub", hub)
                .field("id", id)
                .field("platform", platform)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .field("tls_ca", tls_ca)
                .field("no_shell", no_shell)
                .field("inbox_dir", inbox_dir)
                .field("inbox_max_mb", inbox_max_mb)
                .field("inbox_max_files", inbox_max_files)
                .finish(),
            Self::Send {
                hub,
                from,
                to,
                command,
                args,
                timeout_ms,
                token,
                tls_ca,
            } => f
                .debug_struct("Send")
                .field("hub", hub)
                .field("from", from)
                .field("to", to)
                .field("command", command)
                .field("args", args)
                .field("timeout_ms", timeout_ms)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .field("tls_ca", tls_ca)
                .finish(),
            Self::List {
                hub,
                from,
                token,
                tls_ca,
            } => f
                .debug_struct("List")
                .field("hub", hub)
                .field("from", from)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .field("tls_ca", tls_ca)
                .finish(),
            Self::Data {
                hub,
                from,
                to,
                payload,
                payload_file,
                timeout_ms,
                token,
                tls_ca,
            } => f
                .debug_struct("Data")
                .field("hub", hub)
                .field("from", from)
                .field("to", to)
                .field("payload", payload)
                .field("payload_file", payload_file)
                .field("timeout_ms", timeout_ms)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .field("tls_ca", tls_ca)
                .finish(),
        }
    }
}

fn has_trailing_sep_or_dot(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return true;
    }
    let is_sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    if is_sep(bytes[bytes.len() - 1]) {
        return true;
    }
    if bytes == b"." || bytes == b".." {
        return true;
    }
    if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'.' && is_sep(bytes[bytes.len() - 2]) {
        return true;
    }
    bytes.len() >= 3
        && bytes[bytes.len() - 1] == b'.'
        && bytes[bytes.len() - 2] == b'.'
        && is_sep(bytes[bytes.len() - 3])
}

/// Checks whether an explicit secret file path is a plain regular file without following links.
fn is_plain_regular_file_nofollow(path: &Path) -> bool {
    if has_trailing_sep_or_dot(path) {
        return false;
    }
    std::fs::symlink_metadata(path).is_ok_and(|m| !is_link_or_reparse(&m) && m.is_file())
}

/// Inspects a default secret file path without following symlinks or Windows reparse points.
/// Returns `Ok(true)` for a plain regular file, `Ok(false)` when missing or a plain directory,
/// and `Err` when the path is a symlink or reparse point (failing closed).
fn inspect_default_secret_path(path: &Path) -> Result<bool, String> {
    if has_trailing_sep_or_dot(path) {
        return Err(format!(
            "default cluster secret path '{}' must not end with a trailing separator or '.'/'..' component",
            path.display()
        ));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) {
                return Err(format!(
                    "refusing symlink or reparse point at default cluster secret path '{}'",
                    path.display()
                ));
            }
            Ok(meta.is_file())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!(
            "failed to inspect default cluster secret path '{}': {e}",
            path.display()
        )),
    }
}

/// An unset or empty token means "no token" for a client (an empty OXIDE_MESH_TOKEN is how a shell
/// unsets a variable it cannot remove).
fn client_token(token: Option<String>) -> Option<String> {
    token.filter(|t| !t.is_empty())
}

/// An unset or empty `--tls-ca` / `OXIDE_MESH_TLS_CA` means "no custom CA file".
fn client_tls_ca(tls_ca: Option<PathBuf>) -> Option<PathBuf> {
    tls_ca.filter(|p| !p.as_os_str().is_empty())
}

/// Loads raw bytes for `agent-mesh data` from either `--payload` or `--payload-file` (`-` for stdin),
/// enforcing `agent_mesh::DEFAULT_MAX_RECEIVED_BYTES` and rejecting non-regular files without
/// blocking on Unix FIFOs.
fn read_data_payload_bytes(
    payload: Option<String>,
    payload_file: Option<&Path>,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    read_data_payload_bytes_capped(
        payload,
        payload_file,
        agent_mesh::DEFAULT_MAX_RECEIVED_BYTES,
    )
}

fn read_data_payload_bytes_capped(
    payload: Option<String>,
    payload_file: Option<&Path>,
    max_bytes: usize,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    use std::io::Read;
    let read_limit = (max_bytes as u64).saturating_add(1);
    match (payload, payload_file) {
        (Some(text), None) => {
            if text.len() > max_bytes {
                return Err(format!(
                    "data payload ({} bytes) exceeds the maximum transfer size ({max_bytes} bytes)",
                    text.len()
                )
                .into());
            }
            Ok(text.into_bytes())
        }
        (None, Some(path)) => {
            if path == Path::new("-") {
                let mut buf = Vec::new();
                std::io::stdin()
                    .take(read_limit)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("failed to read data payload from stdin: {e}"))?;
                if buf.len() > max_bytes {
                    return Err(format!(
                        "data payload from stdin exceeds the maximum transfer size ({max_bytes} bytes)"
                    )
                    .into());
                }
                Ok(buf)
            } else {
                if has_trailing_sep_or_dot(path) {
                    return Err(format!(
                        "data payload file '{}' must not end with a trailing separator or '.'/'..' component",
                        path.display()
                    )
                    .into());
                }
                let pre_meta = std::fs::symlink_metadata(path).map_err(|e| {
                    format!(
                        "failed to inspect data payload file '{}': {e}",
                        path.display()
                    )
                })?;
                if is_link_or_reparse(&pre_meta) {
                    return Err(format!(
                        "data payload file '{}' is a symlink or reparse point, which is refused",
                        path.display()
                    )
                    .into());
                }
                if !pre_meta.is_file() {
                    return Err(format!(
                        "data payload file '{}' is not a regular file",
                        path.display()
                    )
                    .into());
                }
                let mut opts = std::fs::OpenOptions::new();
                opts.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                }
                let file = opts.open(path).map_err(|e| {
                    format!("failed to read data payload file '{}': {e}", path.display())
                })?;
                let meta = file.metadata().map_err(|e| {
                    format!(
                        "failed to inspect data payload file '{}': {e}",
                        path.display()
                    )
                })?;
                if is_link_or_reparse(&meta) {
                    return Err(format!(
                        "data payload file '{}' is a symlink or reparse point, which is refused",
                        path.display()
                    )
                    .into());
                }
                if !meta.is_file() {
                    return Err(format!(
                        "data payload file '{}' is not a regular file",
                        path.display()
                    )
                    .into());
                }
                if meta.len() > max_bytes as u64 {
                    return Err(format!(
                        "data payload file '{}' ({} bytes) exceeds the maximum transfer size ({max_bytes} bytes)",
                        path.display(),
                        meta.len()
                    )
                    .into());
                }
                let mut buf =
                    Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
                file.take(read_limit).read_to_end(&mut buf).map_err(|e| {
                    format!("failed to read data payload file '{}': {e}", path.display())
                })?;
                if buf.len() > max_bytes {
                    return Err(format!(
                        "data payload file '{}' exceeds the maximum transfer size ({max_bytes} bytes)",
                        path.display()
                    )
                    .into());
                }
                Ok(buf)
            }
        }
        (Some(_), Some(_)) => Err("cannot pass both --payload and --payload-file".into()),
        (None, None) => Err("either --payload or --payload-file must be provided".into()),
    }
}

/// Validates an optional `--token` / `OXIDE_MESH_TOKEN` value for `agent-mesh hub`, failing
/// closed when explicitly set to an empty or whitespace-only string.
fn validate_hub_token(token: Option<&str>) -> Result<(), &'static str> {
    if token.is_some_and(|t| t.trim().is_empty()) {
        return Err(
            "--token / OXIDE_MESH_TOKEN is set but empty; an empty token would not protect the hub",
        );
    }
    Ok(())
}

/// Builds a client for `hub_url`, presenting `token` and `tls_ca` if provided.
fn build_client(
    hub_url: &str,
    node_id: &str,
    platform: &str,
    token: Option<String>,
    tls_ca: Option<PathBuf>,
) -> AgentMeshClient {
    let mut client = AgentMeshClient::new(hub_url, node_id, platform);
    if let Some(t) = client_token(token) {
        client = client.with_token(t);
    }
    if let Some(ca) = client_tls_ca(tls_ca) {
        client = client.with_tls_ca_file(ca);
    }
    client
}

/// The cluster secret for the master that `hub --grid-master` embeds.
///
/// `--secret` / OXIDESWARM_SECRET (hex, or the path of a secret file) wins. A master reachable
/// beyond loopback otherwise uses the default secret file, the one a CLI master creates, and with
/// neither it is refused unless `insecure`: whoever can reach it could run tasks on its workers. A
/// loopback-only master needs no secret.
fn grid_master_secret(
    secret: Option<&str>,
    bind_addr: SocketAddr,
    insecure: bool,
    default_secret_file: Option<&Path>,
) -> Result<Option<ClusterSecret>, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(raw) = secret {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(
                "--secret / OXIDESWARM_SECRET is set but empty; give a valid cluster secret or remove it"
                    .into(),
            );
        }
        if let Ok(cs) = ClusterSecret::from_hex(trimmed) {
            return Ok(Some(cs));
        }
        // Not hex: treat as a path only if it is a plain regular file (no links), never echoing the raw value.
        let path = Path::new(trimmed);
        if !is_plain_regular_file_nofollow(path) {
            return Err(
                "--secret / OXIDESWARM_SECRET is neither a valid hex cluster secret nor a readable regular file"
                    .into(),
            );
        }
        return Ok(Some(ClusterSecret::load_file(path)?));
    }
    if bind_addr.ip().is_loopback() {
        return Ok(None);
    }
    if let Some(path) = default_secret_file {
        if inspect_default_secret_path(path)? {
            println!(
                "[HUB] Embedded Master Grid uses the cluster secret in {}",
                path.display()
            );
            return Ok(Some(ClusterSecret::load_file(path)?));
        }
    }
    if insecure {
        return Ok(None);
    }
    Err(format!(
        "--grid-master {bind_addr} is reachable beyond loopback, but no cluster secret is set: pass \
         --secret / OXIDESWARM_SECRET (hex or a secret file), create the default secret file with \
         `oxideswarm secret generate`, or add --insecure to run it without authentication"
    )
    .into())
}

/// Resolves the cluster secret for `hub --grid-connect` following `oxideswarm` precedence:
/// `--secret` / `OXIDESWARM_SECRET` (hex or path) > `--secret-file` / `OXIDESWARM_SECRET_FILE` >
/// default secret file (`~/.oxideswarm/cluster.secret`) if it exists.
///
/// An explicit empty secret or secret-file path fails closed rather than silently disabling auth.
fn resolve_remote_master_secret(
    secret: Option<&str>,
    secret_file: Option<&Path>,
    default_secret_file: Option<&Path>,
) -> Result<Option<ClusterSecret>, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(raw) = secret {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(
                "--secret / OXIDESWARM_SECRET is set but empty; give a valid cluster secret or remove it"
                    .into(),
            );
        }
        if let Ok(cs) = ClusterSecret::from_hex(trimmed) {
            return Ok(Some(cs));
        }
        // Not hex: treat it as a path only if it is a plain regular file (no links), never echoing the value.
        let path = Path::new(trimmed);
        if !is_plain_regular_file_nofollow(path) {
            return Err(
                "--secret / OXIDESWARM_SECRET is neither a valid hex cluster secret nor a readable regular file"
                    .into(),
            );
        }
        return Ok(Some(ClusterSecret::load_file(path)?));
    }
    if let Some(path) = secret_file {
        if path.as_os_str().is_empty() {
            return Err(
                "--secret-file / OXIDESWARM_SECRET_FILE is set but empty; give a valid path or remove it"
                    .into(),
            );
        }
        return Ok(Some(ClusterSecret::load_file(path)?));
    }
    if let Some(path) = default_secret_file {
        if inspect_default_secret_path(path)? {
            return Ok(Some(ClusterSecret::load_file(path)?));
        }
    }
    Ok(None)
}

/// Resolves OXS-AUTH v3 client credentials when `--master-key` / `RUSTY_GRID_MASTER_KEY` is set.
fn resolve_remote_v3_auth(
    master_key: Option<&str>,
) -> Result<Option<(NodeKeypair, PublicKey)>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(hex) = master_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let master_pub = PublicKey::from_hex(hex)?;
    let node_path = default_node_key_path().ok_or(
        "Could not determine home directory for ~/.oxideswarm/node.key (needed with --master-key)",
    )?;
    let (node_key, _) = NodeKeypair::load_or_generate_file(&node_path)?;
    Ok(Some((node_key, master_pub)))
}

/// Resolves the active task byte budget (`--max-active-mb` / `RUSTY_GRID_MAX_ACTIVE_MB`) for the
/// embedded master of `hub --grid-master`. Refuses `0`, because a zero byte cap would reject every
/// task.
fn grid_master_max_active_bytes(
    max_active_mb: Option<u64>,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let default_mb = (rusty_grid_master::DEFAULT_MAX_ACTIVE_BYTES / (1024 * 1024)) as u64;
    let mb = max_active_mb.unwrap_or(default_mb);
    if mb == 0 {
        return Err(
            "--max-active-mb / RUSTY_GRID_MAX_ACTIVE_MB must be at least 1 MiB (got 0)".into(),
        );
    }
    Ok(usize::try_from(mb.saturating_mul(1024 * 1024)).unwrap_or(usize::MAX))
}

/// Builds the embedded `ServerConfig` for `hub --grid-master` with `max_active_bytes` applied.
fn build_grid_master_server_config(bind_addr: SocketAddr, max_active_bytes: usize) -> ServerConfig {
    ServerConfig::new(bind_addr).with_max_active_bytes(max_active_bytes)
}

/// Resolves when `agent-mesh hub` receives a shutdown signal (`SIGINT`/Ctrl-C, or `SIGTERM` on
/// Unix) so `hub.stop()` and `bridge.close()` run and the process exits `0`.
async fn wait_for_hub_shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate()).ok();
        tokio::select! {
            res = tokio::signal::ctrl_c() => res,
            _ = async {
                match terminate.as_mut() {
                    Some(sigterm) => {
                        sigterm.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => Ok(()),
        }
    }

    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);

    let cli = Cli::parse();

    match cli.command {
        Commands::Hub {
            listen,
            token,
            insecure,
            grid_master,
            grid_connect,
            secret,
            secret_file,
            master_key,
            relay_url,
            max_active_mb,
        } => {
            validate_hub_token(token.as_deref())?;
            if token.as_deref().is_some_and(|t| t.len() < 16) {
                eprintln!("[HUB] WARNING: the hub token is shorter than 16 characters; use a long random one (e.g. `openssl rand -hex 24`).");
            }
            let max_active_bytes = grid_master_max_active_bytes(max_active_mb)?;
            let authenticated = token.is_some();

            info!("Starting OxideRelay Hub on {}", listen);
            let mut config = HubConfig::default().with_insecure_bind(insecure);
            if let Some(t) = token {
                config = config.with_auth_token(t);
            }
            let hub = AgentMeshHub::with_config(config);

            let mut bridge_opt: Option<Arc<AgentGridBridge>> = None;
            let master_handle_opt = if let Some(ref master_spec) = grid_master {
                let spec = master_spec.trim();
                let bind_addr: SocketAddr =
                    if spec.is_empty() || spec == "auto" || spec == "default" {
                        "127.0.0.1:0".parse().unwrap()
                    } else if spec.contains(':') {
                        spec.parse().map_err(|e| {
                            format!("Invalid grid master bind address '{spec}': {e}")
                        })?
                    } else {
                        format!("127.0.0.1:{spec}")
                            .parse()
                            .map_err(|e| format!("Invalid grid master port '{spec}': {e}"))?
                    };

                let mut server_config =
                    build_grid_master_server_config(bind_addr, max_active_bytes);
                // `secret` already holds OXIDESWARM_SECRET when the flag is absent (clap `env`).
                let default_secret_file = ClusterSecret::default_path();
                if let Some(ref path) = secret_file {
                    if secret.is_none() {
                        if path.as_os_str().is_empty() {
                            return Err(
                                "--secret-file / OXIDESWARM_SECRET_FILE is set but empty".into()
                            );
                        }
                        server_config =
                            server_config.with_cluster_secret(ClusterSecret::load_file(path)?);
                    }
                }
                if server_config.cluster_secret.is_none() {
                    match grid_master_secret(
                        secret.as_deref(),
                        bind_addr,
                        insecure,
                        default_secret_file.as_deref(),
                    )? {
                        Some(cs) => server_config = server_config.with_cluster_secret(cs),
                        None if !bind_addr.ip().is_loopback() => eprintln!(
                            "[HUB] WARNING: the embedded Master Grid on {bind_addr} runs WITHOUT a cluster secret (--insecure). Anyone who can reach it can run tasks on its workers."
                        ),
                        None => {}
                    }
                }

                let master_handle = MasterServer::spawn(server_config).await?;
                let master_actual_addr = master_handle.server_addr();
                let bridge = Arc::new(AgentGridBridge::new(master_handle.clone()));
                hub.attach_bridge(Arc::clone(&bridge)).await;
                bridge_opt = Some(bridge);
                println!(
                    "[HUB] Embedded Master Grid runtime active on {}",
                    master_actual_addr
                );
                Some(master_handle)
            } else if let Some(ref connect_spec) = grid_connect {
                let default_secret_file = ClusterSecret::default_path();
                let remote_secret = resolve_remote_master_secret(
                    secret.as_deref(),
                    secret_file.as_deref(),
                    default_secret_file.as_deref(),
                )?;
                let v3_auth = resolve_remote_v3_auth(master_key.as_deref())?;
                let clean_relay_url = relay_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);

                let mut remote_cfg = RemoteMasterConfig::new(connect_spec.trim());
                remote_cfg.secret = remote_secret;
                remote_cfg.v3_auth = v3_auth;
                remote_cfg.relay_url = clean_relay_url;
                remote_cfg.insecure = insecure;
                remote_cfg.rpc_timeout = DEFAULT_RPC_TIMEOUT;

                let backend = Arc::new(RemoteMasterBackend::new(remote_cfg)?);
                match backend.health_check().await {
                    Ok(()) => {
                        println!(
                            "[HUB] Remote Master Grid bridge connected to {}",
                            backend.master_addr()
                        );
                    }
                    Err(
                        ref e @ (GridError::AuthFailed(_)
                        | GridError::AuthRequired(_)
                        | GridError::IncompatibleVersion(_)
                        | GridError::Config(_)),
                    ) => {
                        return Err(format!(
                            "Failed to connect Remote Master Grid bridge to {}: {e}",
                            backend.master_addr()
                        )
                        .into());
                    }
                    Err(e) => {
                        eprintln!(
                            "[HUB] WARNING: Remote Master at {} is not yet reachable ({e}); \
                             bridge attached and will report offline in /api/nodes until reachable",
                            backend.master_addr()
                        );
                    }
                }

                let bridge = Arc::new(AgentGridBridge::with_backend(backend));
                hub.attach_bridge(Arc::clone(&bridge)).await;
                bridge_opt = Some(bridge);
                None
            } else {
                None
            };

            // Refuses a non-loopback address without a token unless --insecure was given.
            let port = hub.start(&listen).await?;
            let host = listen.rsplit_once(':').map_or(listen.as_str(), |(h, _)| h);
            println!("[HUB] OxideRelay Hub running at ws://{}:{}/ws", host, port);
            println!("[HUB] REST Status API: http://{}:{}/api/status", host, port);
            println!(
                "[HUB] REST Nodes Catalog: http://{}:{}/api/nodes",
                host, port
            );
            if authenticated {
                println!("[HUB] Token authentication: ENABLED (nodes need --token / OXIDE_MESH_TOKEN). The token is sent in clear text: use a TLS proxy (wss://) on untrusted networks.");
            } else if insecure {
                eprintln!("[HUB] WARNING: running WITHOUT authentication (--insecure). Anyone who can reach {} can run commands on every node.", listen);
            } else {
                println!("[HUB] Token authentication: disabled (loopback only)");
            }

            // Wait for shutdown signal (SIGINT / Ctrl+C, or SIGTERM on Unix)
            wait_for_hub_shutdown_signal().await?;
            println!("\n[HUB] Shutdown signal received. Stopping hub...");
            hub.stop().await;
            if let Some(bridge) = bridge_opt {
                bridge.close().await;
            }
            if let Some(handle) = master_handle_opt {
                let _ = handle.shutdown();
            }
        }

        Commands::Node {
            hub,
            id,
            platform,
            token,
            tls_ca,
            no_shell,
            inbox_dir,
            inbox_max_mb,
            inbox_max_files,
        } => {
            let host_os = std::env::consts::OS.to_string();
            let hostname = sysinfo::System::host_name().unwrap_or_else(|| "device".to_string());
            let node_id = id.unwrap_or_else(|| format!("node-{}-{}", host_os, hostname));
            let plat = platform.unwrap_or(host_os);

            let canonical_inbox = match inbox_dir {
                Some(ref dir) => Some(agent_mesh::validate_inbox_dir(dir)?),
                None => None,
            };

            println!("========================================================");
            println!("   OxideSwarm Cross-Platform Agent Node Client          ");
            println!("========================================================");
            println!("Node ID:  {}", node_id);
            println!("Hub URL:  {}", hub);
            println!("Platform: {}", plat);
            if no_shell {
                println!("Shell:    disabled (--no-shell active)");
            }
            if let Some(ref dir) = canonical_inbox {
                println!(
                    "Inbox:    {} (quota {} MiB, {} files)",
                    dir.display(),
                    inbox_max_mb,
                    inbox_max_files
                );
            }
            println!();

            let mut client = build_client(&hub, &node_id, &plat, token, tls_ca);
            if no_shell {
                client = client.with_no_shell(true);
            }
            if let Some(dir) = canonical_inbox {
                client = client.with_inbox_dir(dir).with_inbox_quota(
                    inbox_max_mb.saturating_mul(1024 * 1024),
                    usize::try_from(inbox_max_files).unwrap_or(usize::MAX),
                );
            }
            client.validate_tls_config()?;
            client.run_daemon().await;
        }

        Commands::Send {
            hub,
            from,
            to,
            command,
            args,
            timeout_ms,
            token,
            tls_ca,
        } => {
            let parsed_args: serde_json::Value = match serde_json::from_str(&args) {
                Ok(v) => v,
                Err(_) => serde_json::json!({ "cmd": args }),
            };

            let client = build_client(&hub, &from, std::env::consts::OS, token, tls_ca);
            client.connect().await?;
            tokio::time::sleep(Duration::from_millis(100)).await;

            println!("[SEND] Routing command '{}' to '{}'...", command, to);
            match client
                .send_command(&to, &command, parsed_args, Some(timeout_ms))
                .await
            {
                Ok(resp) => match resp {
                    AgentMeshEnvelope::CommandResponse {
                        status,
                        exit_code,
                        stdout,
                        stderr,
                        execution_duration_ms,
                        ..
                    } => {
                        println!("Status:   {}", status);
                        println!("Exit Code: {}", exit_code);
                        println!("Duration: {} ms", execution_duration_ms);
                        if !stdout.is_empty() {
                            println!("\n--- STDOUT ---\n{}", stdout);
                        }
                        if !stderr.is_empty() {
                            println!("\n--- STDERR ---\n{}", stderr);
                        }
                    }
                    AgentMeshEnvelope::DeliveryNack {
                        error_code, reason, ..
                    } => {
                        error!(
                            "[NACK] Command delivery failed: {} - {}",
                            error_code, reason
                        );
                        std::process::exit(1);
                    }
                    other => {
                        println!("[RESPONSE] Received envelope: {:?}", other);
                    }
                },
                Err(e) => {
                    error!("[ERROR] Failed to execute command: {}", e);
                    std::process::exit(1);
                }
            }
            client.close().await;
        }

        Commands::List {
            hub,
            from,
            token,
            tls_ca,
        } => {
            let client = build_client(&hub, &from, std::env::consts::OS, token, tls_ca);
            client.connect().await?;
            tokio::time::sleep(Duration::from_millis(100)).await;

            let nodes = client.query_node_list(Some(5000)).await?;
            println!("Connected Nodes ({}):", nodes.len());
            for n in nodes {
                println!(
                    " - {} | Platform: {} | Host: {} | Status: {}",
                    n.node_id, n.platform, n.hostname, n.status
                );
            }
            client.close().await;
        }

        Commands::Data {
            hub,
            from,
            to,
            payload,
            payload_file,
            timeout_ms,
            token,
            tls_ca,
        } => {
            let bytes = read_data_payload_bytes(payload, payload_file.as_deref())?;
            let client = build_client(&hub, &from, std::env::consts::OS, token, tls_ca);
            client.connect().await?;

            println!("[DATA] Transmitting {} bytes to '{}'...", bytes.len(), to);
            match client
                .send_data_payload_with_ack(&to, &bytes, Some(timeout_ms))
                .await
            {
                Ok(receipt) => {
                    println!(
                        "[DATA] Delivery verified! Correlation ID: {}",
                        receipt.correlation_id
                    );
                    println!("[DATA] SHA-256 Checksum: {}", receipt.sha256);
                    println!("[DATA] Chunks: {}", receipt.total_chunks);
                    println!(
                        "[DATA] Responder: {} ({})",
                        receipt.responder, receipt.status
                    );
                    client.close().await;
                }
                Err(e) => {
                    eprintln!("[ERROR] Data delivery to '{}' failed: {}", to, e);
                    client.close().await;
                    std::process::exit(1);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn grid_master_secret_is_required_beyond_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let default_path = dir.path().join("cluster.secret");
        let default_file = Some(default_path.as_path());
        let lan = addr("0.0.0.0:8089");

        // Loopback needs no secret.
        assert!(
            grid_master_secret(None, addr("127.0.0.1:8089"), false, default_file)
                .unwrap()
                .is_none()
        );

        // Beyond loopback with no secret anywhere: refused, unless --insecure.
        let refused = grid_master_secret(None, lan, false, default_file)
            .expect_err("a LAN master without a secret must be refused");
        assert!(
            refused.to_string().contains("no cluster secret"),
            "{refused}"
        );
        assert!(grid_master_secret(None, lan, true, default_file)
            .unwrap()
            .is_none());

        // The default secret file is used once it exists, --insecure or not.
        let saved = ClusterSecret::generate().unwrap();
        saved.save_file(&default_path, false).unwrap();
        for insecure in [false, true] {
            let used = grid_master_secret(None, lan, insecure, default_file)
                .unwrap()
                .expect("default secret file");
            assert_eq!(used.to_hex(), saved.to_hex());
        }

        // An explicit secret wins over the default file; one that is neither hex nor a file fails.
        let explicit = ClusterSecret::generate().unwrap();
        let used = grid_master_secret(Some(&explicit.to_hex()), lan, false, default_file)
            .unwrap()
            .expect("explicit secret");
        assert_eq!(used.to_hex(), explicit.to_hex());
        assert!(grid_master_secret(Some("neither-hex-nor-a-file"), lan, true, None).is_err());
    }

    #[test]
    fn grid_master_max_active_mb_flag_parses_scales_and_refuses_zero() {
        let cli = Cli::try_parse_from([
            "agent-mesh",
            "hub",
            "--grid-master",
            "127.0.0.1:0",
            "--max-active-mb",
            "512",
        ])
        .unwrap();
        match cli.command {
            Commands::Hub { max_active_mb, .. } => assert_eq!(max_active_mb, Some(512)),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            grid_master_max_active_bytes(None).unwrap(),
            rusty_grid_master::DEFAULT_MAX_ACTIVE_BYTES
        );
        let scaled = grid_master_max_active_bytes(Some(512)).unwrap();
        assert_eq!(scaled, 512 * 1024 * 1024);
        let server_cfg = build_grid_master_server_config(addr("127.0.0.1:0"), scaled);
        assert_eq!(server_cfg.max_active_bytes, 512 * 1024 * 1024);
        let err = grid_master_max_active_bytes(Some(0))
            .expect_err("0 MiB active cap must be refused at start");
        assert!(err.to_string().contains("at least 1 MiB"), "{err}");
    }

    #[test]
    fn client_commands_accept_tls_ca_flag_and_empty_env_value() {
        use clap::CommandFactory;

        let cli = Cli::try_parse_from([
            "agent-mesh",
            "node",
            "--hub",
            "wss://127.0.0.1:8443/ws",
            "--tls-ca",
            "proxy-ca.pem",
        ])
        .unwrap();
        match cli.command {
            Commands::Node { hub, tls_ca, .. } => {
                assert_eq!(hub, "wss://127.0.0.1:8443/ws");
                assert_eq!(
                    client_tls_ca(tls_ca).as_deref(),
                    Some(Path::new("proxy-ca.pem"))
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        // Empty value (as when OXIDE_MESH_TLS_CA="" is set in the environment) must parse cleanly and resolve to None.
        for sub in ["node", "list"] {
            let parsed = Cli::try_parse_from(["agent-mesh", sub, "--tls-ca", ""])
                .expect("empty --tls-ca / OXIDE_MESH_TLS_CA must not fail clap parsing");
            let raw_ca = match parsed.command {
                Commands::Node { tls_ca, .. } | Commands::List { tls_ca, .. } => tls_ca,
                other => panic!("unexpected {other:?}"),
            };
            assert!(
                client_tls_ca(raw_ca).is_none(),
                "empty --tls-ca / OXIDE_MESH_TLS_CA must resolve to None"
            );
        }

        // Every client subcommand (`node`, `send`, `list`, `data`) must bind `--tls-ca` to `OXIDE_MESH_TLS_CA`.
        let cmd = Cli::command();
        for sub_name in ["node", "send", "list", "data"] {
            let sub = cmd
                .find_subcommand(sub_name)
                .unwrap_or_else(|| panic!("missing subcommand {sub_name}"));
            let tls_ca_arg = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == "tls_ca")
                .unwrap_or_else(|| panic!("subcommand {sub_name} missing tls_ca arg"));
            assert_eq!(
                tls_ca_arg.get_env(),
                Some(std::ffi::OsStr::new("OXIDE_MESH_TLS_CA")),
                "subcommand {sub_name} must bind --tls-ca to OXIDE_MESH_TLS_CA"
            );
        }
    }

    #[test]
    fn build_client_forwards_tls_ca_and_rejects_missing_ca_file() {
        let missing = PathBuf::from("non_existent_mesh_test_ca_12345.pem");
        let client_wss = build_client(
            "wss://127.0.0.1:8443/ws",
            "node-test",
            "windows",
            None,
            Some(missing.clone()),
        );
        let err_wss = client_wss
            .validate_tls_config()
            .expect_err("build_client must forward tls_ca so missing file fails on wss://");
        assert!(
            err_wss
                .to_string()
                .contains("failed to read TLS CA certificate file"),
            "unexpected error: {err_wss}"
        );

        let client_ws = build_client(
            "ws://127.0.0.1:8088/ws",
            "node-test",
            "windows",
            None,
            Some(missing),
        );
        let err_ws = client_ws
            .validate_tls_config()
            .expect_err("build_client must forward tls_ca so missing file fails on ws:// too");
        assert!(
            err_ws
                .to_string()
                .contains("failed to read TLS CA certificate file"),
            "unexpected error: {err_ws}"
        );
    }

    #[test]
    fn node_inbox_dir_and_data_timeout_flags_parse() {
        let node_cli = Cli::try_parse_from([
            "agent-mesh",
            "node",
            "--id",
            "consumer-1",
            "--inbox-dir",
            "/tmp/mesh-inbox",
        ])
        .unwrap();
        match node_cli.command {
            Commands::Node {
                id,
                inbox_dir,
                inbox_max_mb,
                inbox_max_files,
                ..
            } => {
                assert_eq!(id.as_deref(), Some("consumer-1"));
                assert_eq!(inbox_dir.as_deref(), Some(Path::new("/tmp/mesh-inbox")));
                assert_eq!(inbox_max_mb, 1024);
                assert_eq!(inbox_max_files, 10_000);
            }
            other => panic!("unexpected {other:?}"),
        }

        let quota_cli = Cli::try_parse_from([
            "agent-mesh",
            "node",
            "--inbox-dir",
            "/tmp/mesh-inbox",
            "--inbox-max-mb",
            "5",
            "--inbox-max-files",
            "7",
        ])
        .unwrap();
        match quota_cli.command {
            Commands::Node {
                inbox_max_mb,
                inbox_max_files,
                ..
            } => {
                assert_eq!(inbox_max_mb, 5);
                assert_eq!(inbox_max_files, 7);
            }
            other => panic!("unexpected {other:?}"),
        }
        for zero in ["--inbox-max-mb", "--inbox-max-files"] {
            assert!(
                Cli::try_parse_from(["agent-mesh", "node", zero, "0"]).is_err(),
                "{zero} 0 must be refused"
            );
        }

        let data_cli = Cli::try_parse_from([
            "agent-mesh",
            "data",
            "--to",
            "consumer-1",
            "--payload",
            "abc",
            "--timeout-ms",
            "4321",
        ])
        .unwrap();
        match data_cli.command {
            Commands::Data {
                to,
                payload,
                payload_file,
                timeout_ms,
                ..
            } => {
                assert_eq!(to, "consumer-1");
                assert_eq!(payload.as_deref(), Some("abc"));
                assert!(payload_file.is_none());
                assert_eq!(timeout_ms, 4321);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn data_command_payload_file_and_mutual_exclusion_parse() {
        // 1. --payload-file <PATH> parses cleanly without --payload.
        let file_cli = Cli::try_parse_from([
            "agent-mesh",
            "data",
            "--to",
            "consumer-1",
            "--payload-file",
            "/tmp/payload.bin",
        ])
        .unwrap();
        match file_cli.command {
            Commands::Data {
                to,
                payload,
                payload_file,
                ..
            } => {
                assert_eq!(to, "consumer-1");
                assert!(payload.is_none());
                assert_eq!(payload_file.as_deref(), Some(Path::new("/tmp/payload.bin")));
            }
            other => panic!("unexpected {other:?}"),
        }

        // 2. --payload-file - (stdin) parses cleanly.
        let stdin_cli = Cli::try_parse_from([
            "agent-mesh",
            "data",
            "--to",
            "consumer-1",
            "--payload-file",
            "-",
        ])
        .unwrap();
        match stdin_cli.command {
            Commands::Data {
                payload,
                payload_file,
                ..
            } => {
                assert!(payload.is_none());
                assert_eq!(payload_file.as_deref(), Some(Path::new("-")));
            }
            other => panic!("unexpected {other:?}"),
        }

        // 3. Passing both --payload and --payload-file must be rejected.
        let conflict_err = Cli::try_parse_from([
            "agent-mesh",
            "data",
            "--to",
            "consumer-1",
            "--payload",
            "inline",
            "--payload-file",
            "/tmp/payload.bin",
        ])
        .expect_err("--payload and --payload-file must conflict");
        assert_eq!(
            conflict_err.kind(),
            clap::error::ErrorKind::ArgumentConflict
        );

        // 4. Passing neither --payload nor --payload-file must be rejected.
        let missing_err = Cli::try_parse_from(["agent-mesh", "data", "--to", "consumer-1"])
            .expect_err("data command must require either --payload or --payload-file");
        assert_eq!(
            missing_err.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );

        // 5. read_data_payload_bytes reads raw binary bytes from disk without UTF-8 conversion.
        let dir = tempfile::tempdir().unwrap();
        let bin_path = dir.path().join("raw.bin");
        let raw_bytes = vec![0x00, 0x80, 0xff, 0xfe, 0x41, 0x00];
        std::fs::write(&bin_path, &raw_bytes).unwrap();
        assert_eq!(
            read_data_payload_bytes(None, Some(&bin_path)).unwrap(),
            raw_bytes
        );
        assert_eq!(
            read_data_payload_bytes(Some("hello".to_string()), None).unwrap(),
            b"hello"
        );
        assert!(read_data_payload_bytes(None, Some(&dir.path().join("missing.bin"))).is_err());
    }

    #[test]
    fn hub_grid_connect_flags_parse_and_conflict_with_grid_master() {
        let cli = Cli::try_parse_from([
            "agent-mesh",
            "hub",
            "--listen",
            "127.0.0.1:0",
            "--grid-connect",
            "127.0.0.1:8088",
            "--secret-file",
            "/tmp/cluster.secret",
            "--master-key",
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
            "--relay-url",
            "https://relay.example.com/",
        ])
        .expect("parse hub --grid-connect flags");
        match cli.command {
            Commands::Hub {
                grid_master,
                grid_connect,
                secret_file,
                master_key,
                relay_url,
                ..
            } => {
                assert!(grid_master.is_none());
                assert_eq!(grid_connect.as_deref(), Some("127.0.0.1:8088"));
                assert_eq!(
                    secret_file.as_deref(),
                    Some(Path::new("/tmp/cluster.secret"))
                );
                assert_eq!(
                    master_key.as_deref(),
                    Some("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff")
                );
                assert_eq!(relay_url.as_deref(), Some("https://relay.example.com/"));
            }
            other => panic!("unexpected {other:?}"),
        }

        let conflict = Cli::try_parse_from([
            "agent-mesh",
            "hub",
            "--grid-master",
            "127.0.0.1:0",
            "--grid-connect",
            "127.0.0.1:8088",
        ])
        .expect_err("--grid-master and --grid-connect must conflict");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn resolve_remote_master_secret_precedence_and_empty_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let default_path = dir.path().join("default.secret");
        let explicit_path = dir.path().join("explicit.secret");
        let s_default = ClusterSecret::generate().unwrap();
        let s_explicit_file = ClusterSecret::generate().unwrap();
        let s_explicit_hex = ClusterSecret::generate().unwrap();
        s_default.save_file(&default_path, false).unwrap();
        s_explicit_file.save_file(&explicit_path, false).unwrap();

        // Explicit secret wins over secret-file and default.
        let chosen = resolve_remote_master_secret(
            Some(&s_explicit_hex.to_hex()),
            Some(&explicit_path),
            Some(&default_path),
        )
        .unwrap()
        .unwrap();
        assert_eq!(chosen.to_hex(), s_explicit_hex.to_hex());

        // Explicit secret-file wins over default.
        let chosen = resolve_remote_master_secret(None, Some(&explicit_path), Some(&default_path))
            .unwrap()
            .unwrap();
        assert_eq!(chosen.to_hex(), s_explicit_file.to_hex());

        // Default secret file is used when present.
        let chosen = resolve_remote_master_secret(None, None, Some(&default_path))
            .unwrap()
            .unwrap();
        assert_eq!(chosen.to_hex(), s_default.to_hex());

        // Empty explicit secret or secret-file fails closed.
        assert!(resolve_remote_master_secret(Some(""), None, Some(&default_path)).is_err());
        assert!(
            resolve_remote_master_secret(None, Some(Path::new("")), Some(&default_path)).is_err()
        );
    }

    #[test]
    fn bug94_grid_master_secret_redacts_mistyped_value_and_fails_closed_on_empty() {
        let mistyped = "deadbeef00112233445566778899aabbccddeeff-mistyped";
        let err = grid_master_secret(Some(mistyped), addr("0.0.0.0:8089"), true, None)
            .expect_err("mistyped secret must fail");
        assert!(
            !err.to_string().contains(mistyped),
            "mistyped secret value must never be echoed in error output: {err}"
        );

        let empty_err = grid_master_secret(Some(""), addr("127.0.0.1:8089"), false, None)
            .expect_err(
                "explicit empty --secret must fail closed instead of silently disabling auth",
            );
        assert!(empty_err.to_string().contains("empty"), "{empty_err}");

        let dir = tempfile::tempdir().unwrap();
        let dir_as_default = dir.path().join("not-a-file-dir");
        std::fs::create_dir(&dir_as_default).unwrap();
        assert!(
            grid_master_secret(None, addr("0.0.0.0:8089"), true, Some(&dir_as_default))
                .expect("directory at default secret path should not fail --insecure")
                .is_none()
        );

        assert!(validate_hub_token(Some("")).is_err());
        assert!(validate_hub_token(Some("   \t\n")).is_err());
        assert!(validate_hub_token(Some("valid-token-value")).is_ok());
        assert!(validate_hub_token(None).is_ok());
    }

    #[test]
    fn bug94_read_data_payload_bytes_enforces_size_limit_and_regular_files() {
        let oversized = "x".repeat(agent_mesh::DEFAULT_MAX_RECEIVED_BYTES + 1);
        let err = match read_data_payload_bytes(Some(oversized), None) {
            Ok(v) => panic!(
                "payload exceeding DEFAULT_MAX_RECEIVED_BYTES must be rejected (got {} bytes)",
                v.len()
            ),
            Err(e) => e,
        };
        assert!(err.to_string().contains("maximum"), "{err}");

        let dir = tempfile::tempdir().unwrap();
        let dir_err = match read_data_payload_bytes(None, Some(dir.path())) {
            Ok(v) => panic!(
                "directory payload path must be refused (got {} bytes)",
                v.len()
            ),
            Err(e) => e,
        };
        assert!(dir_err.to_string().contains("regular file"), "{dir_err}");

        let over_file = dir.path().join("over.bin");
        std::fs::write(&over_file, [0xABu8; 65]).unwrap();
        let over_err = match read_data_payload_bytes_capped(None, Some(&over_file), 64) {
            Ok(v) => panic!("oversized file must be rejected (got {} bytes)", v.len()),
            Err(e) => e,
        };
        assert!(over_err.to_string().contains("maximum"), "{over_err}");
        let exact = read_data_payload_bytes_capped(None, Some(&over_file), 65).unwrap();
        assert_eq!(exact.len(), 65);

        #[cfg(unix)]
        {
            let fifo = dir.path().join("pipe.bin");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success());
            let fifo_err = match read_data_payload_bytes_capped(None, Some(&fifo), 64) {
                Ok(v) => panic!(
                    "FIFO must be refused without blocking (got {} bytes)",
                    v.len()
                ),
                Err(e) => e,
            };
            assert!(fifo_err.to_string().contains("regular file"), "{fifo_err}");
        }
    }

    #[test]
    fn commands_debug_redacts_token_and_secret() {
        let secret_token = "mesh-cli-tok-do-not-leak-7744";
        let secret_cluster = "aa".repeat(32);

        let hub_cli = Cli::try_parse_from([
            "agent-mesh",
            "hub",
            "--token",
            secret_token,
            "--secret",
            &secret_cluster,
        ])
        .unwrap();
        let hub_dbg = format!("{hub_cli:?}");
        assert!(
            !hub_dbg.contains(secret_token),
            "Hub Debug must redact token: {hub_dbg}"
        );
        assert!(
            !hub_dbg.contains(&secret_cluster),
            "Hub Debug must redact secret: {hub_dbg}"
        );
        assert!(hub_dbg.contains("<redacted>"), "{hub_dbg}");

        for argv in [
            vec!["agent-mesh", "node", "--token", secret_token],
            vec!["agent-mesh", "send", "--to", "n1", "--token", secret_token],
            vec!["agent-mesh", "list", "--token", secret_token],
            vec![
                "agent-mesh",
                "data",
                "--to",
                "n1",
                "--payload",
                "hi",
                "--token",
                secret_token,
            ],
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap();
            let dbg = format!("{parsed:?}");
            assert!(
                !dbg.contains(secret_token),
                "Client command Debug must redact token: {dbg}"
            );
            assert!(dbg.contains("<redacted>"), "{dbg}");
        }
    }

    #[test]
    fn read_data_payload_and_secret_helpers_refuse_trailing_sep_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("payload.bin");
        std::fs::write(&payload, b"hello").unwrap();

        let trailing = PathBuf::from(format!(
            "{}{}",
            payload.display(),
            std::path::MAIN_SEPARATOR
        ));
        let trail_err = read_data_payload_bytes_capped(None, Some(&trailing), 64)
            .expect_err("trailing separator on payload file must be refused");
        assert!(
            trail_err.to_string().contains("trailing separator")
                || trail_err.to_string().contains("regular file"),
            "{trail_err}"
        );

        let saved = ClusterSecret::generate().unwrap();
        let secret_path = dir.path().join("cluster.secret");
        saved.save_file(&secret_path, false).unwrap();

        #[cfg(unix)]
        {
            let link_payload = dir.path().join("payload.link");
            std::os::unix::fs::symlink(&payload, &link_payload).unwrap();
            let err = read_data_payload_bytes_capped(None, Some(&link_payload), 64)
                .expect_err("symlink payload file must be refused");
            assert!(err.to_string().contains("symlink"), "{err}");

            let link_secret = dir.path().join("secret.link");
            std::os::unix::fs::symlink(&secret_path, &link_secret).unwrap();
            assert!(
                grid_master_secret(
                    Some(link_secret.to_str().unwrap()),
                    addr("0.0.0.0:8089"),
                    false,
                    None
                )
                .is_err(),
                "symlink explicit --secret path must be refused"
            );
            assert!(
                grid_master_secret(None, addr("0.0.0.0:8089"), true, Some(&link_secret)).is_err(),
                "symlink default secret path must fail closed"
            );
            assert!(
                resolve_remote_master_secret(None, None, Some(&link_secret)).is_err(),
                "symlink default remote secret path must fail closed"
            );
        }

        #[cfg(windows)]
        {
            let target_dir = dir.path().join("target_dir");
            std::fs::create_dir(&target_dir).unwrap();
            let junction = dir.path().join("reparse_junction");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&target_dir)
                .status()
                .expect("mklink /J");
            assert!(status.success(), "mklink /J failed");
            let err = read_data_payload_bytes_capped(None, Some(&junction), 64)
                .expect_err("Windows junction payload path must be refused");
            assert!(
                err.to_string().contains("reparse") || err.to_string().contains("symlink"),
                "{err}"
            );
            assert!(
                grid_master_secret(None, addr("0.0.0.0:8089"), true, Some(&junction)).is_err(),
                "Windows junction default secret path must fail closed"
            );
            assert!(
                resolve_remote_master_secret(None, None, Some(&junction)).is_err(),
                "Windows junction default remote secret path must fail closed"
            );
        }
    }
}
