//! OxideSwarm Cross-Platform Coding Agent Wire Protocol
//!
//! Provides the canonical envelope schemas, message discriminators,
//! cryptographic integrity verification (SHA-256), and serialization helpers.

use ring::digest::{digest, SHA256};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub type NodeId = String;
pub type CorrelationId = String;

/// `DeliveryNack` error codes the hub emits for access-control decisions. Clients match on these
/// (e.g. to stop retrying a registration that can never succeed), so keep them stable.
pub const ERR_UNAUTHORIZED: &str = "ERR_UNAUTHORIZED";
pub const ERR_NOT_REGISTERED: &str = "ERR_NOT_REGISTERED";
pub const ERR_DUPLICATE_NODE_ID: &str = "ERR_DUPLICATE_NODE_ID";
pub const ERR_INVALID_NODE_ID: &str = "ERR_INVALID_NODE_ID";
pub const ERR_SENDER_MISMATCH: &str = "ERR_SENDER_MISMATCH";
pub const ERR_NODE_UNAVAILABLE: &str = "ERR_NODE_UNAVAILABLE";
pub const ERR_NODE_NOT_FOUND: &str = "ERR_NODE_NOT_FOUND";
pub const ERR_PAYLOAD_CORRUPT: &str = "ERR_PAYLOAD_CORRUPT";
pub const ERR_PERSIST_FAILED: &str = "ERR_PERSIST_FAILED";
/// A consumer refused a `DataPayload` because its `--inbox-dir` quota (bytes or files) is used up.
pub const ERR_INBOX_FULL: &str = "ERR_INBOX_FULL";

/// `DeliveryAck` status a consumer sends for each verified chunk of a multi-chunk transfer that is
/// not complete yet. It is flow control for the sender (design 0107 D3), never a delivery receipt.
pub const ACK_STATUS_CHUNK_RECEIVED: &str = "chunk_received";
/// `DeliveryAck` status a consumer sends once the whole payload (every chunk) matched its SHA-256
/// and, with `--inbox-dir`, was persisted. Only this status completes a data transfer.
pub const ACK_STATUS_DATA_VERIFIED: &str = "data_received_verified";
/// `DeliveryAck` status the hub sends when it queued a command for its target.
pub const ACK_STATUS_TARGET_FORWARDED: &str = "target_forwarded";

/// Most chunks of one transfer a sender keeps unacknowledged (design 0107 D3). Together with
/// `max_chunk_json_bytes` it bounds what one transfer can put into the hub's queue for the consumer.
pub const DATA_CHUNK_WINDOW: usize = 2;

/// Upper bound of the JSON text of one `DataPayload` carrying `chunk_bytes` raw bytes: each byte is
/// one Latin-1 character, which JSON writes in at most 6 bytes (`\u00XX` for control characters),
/// plus a fixed allowance for the envelope fields.
pub const fn max_chunk_json_bytes(chunk_bytes: usize) -> usize {
    chunk_bytes.saturating_mul(6).saturating_add(4096)
}

/// Default chunk size threshold (1 MiB) above which `DataPayload` transfers split into multiple
/// ordered chunks. Kept above 256 KiB so single-chunk transfers up to 256 KiB and Python
/// `OxideAgentNode` interop stay single-frame.
pub const DEFAULT_DATA_CHUNK_BYTES: usize = 1024 * 1024;

/// Node ids the hub reserves for itself and for routing targets; no peer may register them.
pub const RESERVED_NODE_IDS: [&str; 4] = ["hub", "grid", "grid-master", "all"];

/// Longest node id (in bytes) the hub accepts.
pub const MAX_NODE_ID_LEN: usize = 128;

/// Checks that `id` is something a peer may register: 1..=128 bytes, no control characters and
/// not one of the ids the hub reserves for routing (`hub`, `grid`, `grid-master`, `all`).
pub fn validate_node_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("node id must not be empty".to_string());
    }
    if id.len() > MAX_NODE_ID_LEN {
        return Err(format!("node id is longer than {MAX_NODE_ID_LEN} bytes"));
    }
    if id.chars().any(|c| c.is_control()) {
        return Err("node id must not contain control characters".to_string());
    }
    if RESERVED_NODE_IDS.iter().any(|r| r.eq_ignore_ascii_case(id)) {
        return Err("node id is reserved by the hub".to_string());
    }
    Ok(())
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn default_version() -> String {
    "1.0".to_string()
}

fn default_correlation_id() -> String {
    Uuid::new_v4().to_string()
}

fn default_hub_target() -> String {
    "hub".to_string()
}

fn default_unknown() -> String {
    "unknown".to_string()
}

fn default_status_online() -> String {
    "online".to_string()
}

fn default_true() -> bool {
    true
}

pub fn compute_sha256(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    d.as_ref().iter().map(|b| format!("{:02x}", b)).collect()
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    let raw = hex.as_bytes();
    if raw.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(raw.chunks_exact(2)) {
        let hi = decode_hex_nibble(pair[0])?;
        let lo = decode_hex_nibble(pair[1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let Some(expected) = decode_sha256_hex(expected_hex) else {
        return false;
    };
    let actual = digest(&SHA256, bytes);
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"oxs1-sha256-compare");
    let expected_tag = hmac::sign(&key, &expected);
    hmac::verify(&key, actual.as_ref(), expected_tag.as_ref()).is_ok()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeDescriptor {
    pub node_id: String,
    #[serde(default = "default_unknown")]
    pub platform: String,
    #[serde(default = "default_unknown")]
    pub hostname: String,
    #[serde(default = "default_status_online")]
    pub status: String,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default)]
    pub connected_at: u64,
}

/// Canonical wire envelope for all communication in the OxideSwarm Agent Mesh.
///
/// Implements [`fmt::Debug`] manually so `NodeRegistration::token` is redacted as `"<redacted>"`
/// and never written to debug logs or panic messages.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AgentMeshEnvelope {
    #[serde(alias = "node_registration", alias = "register")]
    NodeRegistration {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        #[serde(alias = "node_id")]
        from: NodeId,
        #[serde(default = "default_hub_target")]
        to: NodeId,
        #[serde(default = "default_unknown")]
        platform: String,
        #[serde(default = "default_unknown")]
        hostname: String,
        #[serde(default)]
        capabilities: Value,
        /// Shared hub token (`--token` / `OXIDE_MESH_TOKEN`). Absent from older clients, so it
        /// defaults to `None`; a hub started without a token ignores it. Never log this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "node_registration_ack", alias = "register_ack")]
    NodeRegistrationAck {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        #[serde(default = "default_hub_target")]
        from: NodeId,
        to: NodeId,
        status: String,
        assigned_node_id: NodeId,
        #[serde(default)]
        heartbeat_interval_ms: u64,
        #[serde(default)]
        cluster_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "node_list", alias = "query_nodes")]
    NodeList {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        #[serde(default = "default_hub_target")]
        to: NodeId,
        #[serde(skip_serializing_if = "Option::is_none")]
        filter_platform: Option<String>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "node_list_response", alias = "node_catalog")]
    NodeListResponse {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        #[serde(default = "default_hub_target")]
        from: NodeId,
        to: NodeId,
        nodes: Vec<NodeDescriptor>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "heartbeat")]
    Heartbeat {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        #[serde(default = "default_hub_target")]
        to: NodeId,
        #[serde(skip_serializing_if = "Option::is_none")]
        cpu_usage_pct: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        memory_free_mb: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        active_commands: Option<usize>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "heartbeat_ack")]
    HeartbeatAck {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        #[serde(default = "default_hub_target")]
        from: NodeId,
        to: NodeId,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "command_request", alias = "route_command")]
    CommandRequest {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        to: NodeId,
        command: String,
        #[serde(default)]
        args: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(default = "default_true")]
        require_ack: bool,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "command_response", alias = "command_result")]
    CommandResponse {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        to: NodeId,
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        status: String,
        exit_code: i32,
        #[serde(default)]
        stdout: String,
        #[serde(default)]
        stderr: String,
        #[serde(default)]
        execution_duration_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "data_payload")]
    DataPayload {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        to: NodeId,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload_type: Option<String>,
        #[serde(default)]
        sequence_number: u32,
        #[serde(default)]
        total_chunks: u32,
        #[serde(default)]
        chunk_size_bytes: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        checksum_sha256: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<HashMap<String, String>>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "delivery_ack", alias = "message_ack")]
    DeliveryAck {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        to: NodeId,
        status: String,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "delivery_nack", alias = "route_error")]
    DeliveryNack {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        to: NodeId,
        error_code: String,
        reason: String,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },

    #[serde(alias = "broadcast")]
    Broadcast {
        #[serde(default = "default_version")]
        version: String,
        #[serde(default = "default_correlation_id", alias = "id")]
        correlation_id: CorrelationId,
        from: NodeId,
        #[serde(default)]
        to: NodeId,
        #[serde(skip_serializing_if = "Option::is_none")]
        topic: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        event: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        #[serde(default = "current_time_ms")]
        timestamp: u64,
    },
}

impl fmt::Debug for AgentMeshEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NodeRegistration {
                version,
                correlation_id,
                from,
                to,
                platform,
                hostname,
                capabilities,
                token,
                timestamp,
            } => f
                .debug_struct("NodeRegistration")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("platform", platform)
                .field("hostname", hostname)
                .field("capabilities", capabilities)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .field("timestamp", timestamp)
                .finish(),
            Self::NodeRegistrationAck {
                version,
                correlation_id,
                from,
                to,
                status,
                assigned_node_id,
                heartbeat_interval_ms,
                cluster_id,
                message,
                timestamp,
            } => f
                .debug_struct("NodeRegistrationAck")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("status", status)
                .field("assigned_node_id", assigned_node_id)
                .field("heartbeat_interval_ms", heartbeat_interval_ms)
                .field("cluster_id", cluster_id)
                .field("message", message)
                .field("timestamp", timestamp)
                .finish(),
            Self::NodeList {
                version,
                correlation_id,
                from,
                to,
                filter_platform,
                timestamp,
            } => f
                .debug_struct("NodeList")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("filter_platform", filter_platform)
                .field("timestamp", timestamp)
                .finish(),
            Self::NodeListResponse {
                version,
                correlation_id,
                from,
                to,
                nodes,
                timestamp,
            } => f
                .debug_struct("NodeListResponse")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("nodes", nodes)
                .field("timestamp", timestamp)
                .finish(),
            Self::Heartbeat {
                version,
                correlation_id,
                from,
                to,
                cpu_usage_pct,
                memory_free_mb,
                active_commands,
                timestamp,
            } => f
                .debug_struct("Heartbeat")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("cpu_usage_pct", cpu_usage_pct)
                .field("memory_free_mb", memory_free_mb)
                .field("active_commands", active_commands)
                .field("timestamp", timestamp)
                .finish(),
            Self::HeartbeatAck {
                version,
                correlation_id,
                from,
                to,
                timestamp,
            } => f
                .debug_struct("HeartbeatAck")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("timestamp", timestamp)
                .finish(),
            Self::CommandRequest {
                version,
                correlation_id,
                from,
                to,
                command,
                args,
                payload,
                timeout_ms,
                require_ack,
                timestamp,
            } => f
                .debug_struct("CommandRequest")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("command", command)
                .field("args", args)
                .field("payload", payload)
                .field("timeout_ms", timeout_ms)
                .field("require_ack", require_ack)
                .field("timestamp", timestamp)
                .finish(),
            Self::CommandResponse {
                version,
                correlation_id,
                from,
                to,
                command,
                status,
                exit_code,
                stdout,
                stderr,
                execution_duration_ms,
                payload,
                error,
                timestamp,
            } => f
                .debug_struct("CommandResponse")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("command", command)
                .field("status", status)
                .field("exit_code", exit_code)
                .field("stdout", stdout)
                .field("stderr", stderr)
                .field("execution_duration_ms", execution_duration_ms)
                .field("payload", payload)
                .field("error", error)
                .field("timestamp", timestamp)
                .finish(),
            Self::DataPayload {
                version,
                correlation_id,
                from,
                to,
                payload_type,
                sequence_number,
                total_chunks,
                chunk_size_bytes,
                data,
                checksum_sha256,
                payload,
                metadata,
                timestamp,
            } => f
                .debug_struct("DataPayload")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("payload_type", payload_type)
                .field("sequence_number", sequence_number)
                .field("total_chunks", total_chunks)
                .field("chunk_size_bytes", chunk_size_bytes)
                .field("data", data)
                .field("checksum_sha256", checksum_sha256)
                .field("payload", payload)
                .field("metadata", metadata)
                .field("timestamp", timestamp)
                .finish(),
            Self::DeliveryAck {
                version,
                correlation_id,
                from,
                to,
                status,
                timestamp,
            } => f
                .debug_struct("DeliveryAck")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("status", status)
                .field("timestamp", timestamp)
                .finish(),
            Self::DeliveryNack {
                version,
                correlation_id,
                from,
                to,
                error_code,
                reason,
                timestamp,
            } => f
                .debug_struct("DeliveryNack")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("error_code", error_code)
                .field("reason", reason)
                .field("timestamp", timestamp)
                .finish(),
            Self::Broadcast {
                version,
                correlation_id,
                from,
                to,
                topic,
                event,
                data,
                timestamp,
            } => f
                .debug_struct("Broadcast")
                .field("version", version)
                .field("correlation_id", correlation_id)
                .field("from", from)
                .field("to", to)
                .field("topic", topic)
                .field("event", event)
                .field("data", data)
                .field("timestamp", timestamp)
                .finish(),
        }
    }
}

impl AgentMeshEnvelope {
    pub fn correlation_id(&self) -> &str {
        match self {
            Self::NodeRegistration { correlation_id, .. } => correlation_id,
            Self::NodeRegistrationAck { correlation_id, .. } => correlation_id,
            Self::NodeList { correlation_id, .. } => correlation_id,
            Self::NodeListResponse { correlation_id, .. } => correlation_id,
            Self::Heartbeat { correlation_id, .. } => correlation_id,
            Self::HeartbeatAck { correlation_id, .. } => correlation_id,
            Self::CommandRequest { correlation_id, .. } => correlation_id,
            Self::CommandResponse { correlation_id, .. } => correlation_id,
            Self::DataPayload { correlation_id, .. } => correlation_id,
            Self::DeliveryAck { correlation_id, .. } => correlation_id,
            Self::DeliveryNack { correlation_id, .. } => correlation_id,
            Self::Broadcast { correlation_id, .. } => correlation_id,
        }
    }

    pub fn from_node(&self) -> &str {
        match self {
            Self::NodeRegistration { from, .. } => from,
            Self::NodeRegistrationAck { from, .. } => from,
            Self::NodeList { from, .. } => from,
            Self::NodeListResponse { from, .. } => from,
            Self::Heartbeat { from, .. } => from,
            Self::HeartbeatAck { from, .. } => from,
            Self::CommandRequest { from, .. } => from,
            Self::CommandResponse { from, .. } => from,
            Self::DataPayload { from, .. } => from,
            Self::DeliveryAck { from, .. } => from,
            Self::DeliveryNack { from, .. } => from,
            Self::Broadcast { from, .. } => from,
        }
    }

    pub fn to_node(&self) -> &str {
        match self {
            Self::NodeRegistration { to, .. } => to,
            Self::NodeRegistrationAck { to, .. } => to,
            Self::NodeList { to, .. } => to,
            Self::NodeListResponse { to, .. } => to,
            Self::Heartbeat { to, .. } => to,
            Self::HeartbeatAck { to, .. } => to,
            Self::CommandRequest { to, .. } => to,
            Self::CommandResponse { to, .. } => to,
            Self::DataPayload { to, .. } => to,
            Self::DeliveryAck { to, .. } => to,
            Self::DeliveryNack { to, .. } => to,
            Self::Broadcast { to, .. } => to,
        }
    }

    pub fn msg_type(&self) -> &'static str {
        match self {
            Self::NodeRegistration { .. } => "NodeRegistration",
            Self::NodeRegistrationAck { .. } => "NodeRegistrationAck",
            Self::NodeList { .. } => "NodeList",
            Self::NodeListResponse { .. } => "NodeListResponse",
            Self::Heartbeat { .. } => "Heartbeat",
            Self::HeartbeatAck { .. } => "HeartbeatAck",
            Self::CommandRequest { .. } => "CommandRequest",
            Self::CommandResponse { .. } => "CommandResponse",
            Self::DataPayload { .. } => "DataPayload",
            Self::DeliveryAck { .. } => "DeliveryAck",
            Self::DeliveryNack { .. } => "DeliveryNack",
            Self::Broadcast { .. } => "Broadcast",
        }
    }

    /// Normalizes JSON values that may use alternate field names (`msg_type`, `id`, `node_id`)
    pub fn normalize_json_value(val: &mut Value) {
        if let Some(obj) = val.as_object_mut() {
            if !obj.contains_key("type") {
                if let Some(msg_type) = obj.remove("msg_type") {
                    obj.insert("type".to_string(), msg_type);
                }
            } else {
                obj.remove("msg_type");
            }
            if !obj.contains_key("correlation_id") {
                if let Some(id) = obj.remove("id") {
                    obj.insert("correlation_id".to_string(), id);
                }
            } else {
                obj.remove("id");
            }
            if !obj.contains_key("from") {
                if let Some(node_id) = obj.remove("node_id") {
                    obj.insert("from".to_string(), node_id);
                }
            } else {
                obj.remove("node_id");
            }
        }
    }

    pub fn from_json_str(s: &str) -> Result<Self, serde_json::Error> {
        let mut val: Value = serde_json::from_str(s)?;
        Self::normalize_json_value(&mut val);
        serde_json::from_value(val)
    }

    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    // Factory methods
    pub fn new_command_request(
        from: impl Into<String>,
        to: impl Into<String>,
        command: impl Into<String>,
        args: Value,
        timeout_ms: Option<u64>,
    ) -> Self {
        Self::CommandRequest {
            version: default_version(),
            correlation_id: default_correlation_id(),
            from: from.into(),
            to: to.into(),
            command: command.into(),
            args,
            payload: None,
            timeout_ms,
            require_ack: true,
            timestamp: current_time_ms(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_command_response(
        from: impl Into<String>,
        to: impl Into<String>,
        correlation_id: impl Into<String>,
        command: Option<String>,
        status: impl Into<String>,
        exit_code: i32,
        stdout: impl Into<String>,
        stderr: impl Into<String>,
        execution_duration_ms: u64,
    ) -> Self {
        Self::CommandResponse {
            version: default_version(),
            correlation_id: correlation_id.into(),
            from: from.into(),
            to: to.into(),
            command,
            status: status.into(),
            exit_code,
            stdout: stdout.into(),
            stderr: stderr.into(),
            execution_duration_ms,
            payload: None,
            error: None,
            timestamp: current_time_ms(),
        }
    }

    pub fn new_data_payload(
        from: impl Into<String>,
        to: impl Into<String>,
        data_bytes: &[u8],
    ) -> (Self, String) {
        let hash = compute_sha256(data_bytes);
        // Use latin1-safe encoding for arbitrary byte transmission over JSON strings
        let text: String = data_bytes.iter().map(|&b| b as char).collect();
        let envelope = Self::DataPayload {
            version: default_version(),
            correlation_id: default_correlation_id(),
            from: from.into(),
            to: to.into(),
            payload_type: Some("raw_bytes".to_string()),
            sequence_number: 0,
            total_chunks: 1,
            chunk_size_bytes: data_bytes.len(),
            data: Some(text),
            checksum_sha256: Some(hash.clone()),
            payload: None,
            metadata: None,
            timestamp: current_time_ms(),
        };
        (envelope, hash)
    }

    /// Splits `data_bytes` into one or more ordered `DataPayload` envelopes bounded by
    /// `max_chunk_bytes` (clamped to `>= 1`), returning `(envelopes, correlation_id, total_sha256)`.
    ///
    /// Empty `&[]` and slices with `len() <= max_chunk_bytes` emit a single envelope
    /// (`total_chunks: 1`, `sequence_number: 0`, `checksum_sha256: Some(total_sha256)`).
    /// Larger slices emit `N` chunks sharing `correlation_id`, each carrying its per-chunk
    /// `checksum_sha256` and `metadata["total_sha256"] = total_sha256`.
    pub fn new_data_payload_chunks(
        from: impl Into<String>,
        to: impl Into<String>,
        data_bytes: &[u8],
        max_chunk_bytes: usize,
    ) -> (Vec<Self>, String, String) {
        let from = from.into();
        let to = to.into();
        let chunk_limit = max_chunk_bytes.max(1);
        let total_sha256 = compute_sha256(data_bytes);
        let corr_id = default_correlation_id();
        let now = current_time_ms();

        if data_bytes.len() <= chunk_limit {
            let text: String = data_bytes.iter().map(|&b| b as char).collect();
            let envelope = Self::DataPayload {
                version: default_version(),
                correlation_id: corr_id.clone(),
                from,
                to,
                payload_type: Some("raw_bytes".to_string()),
                sequence_number: 0,
                total_chunks: 1,
                chunk_size_bytes: data_bytes.len(),
                data: Some(text),
                checksum_sha256: Some(total_sha256.clone()),
                payload: None,
                metadata: None,
                timestamp: now,
            };
            return (vec![envelope], corr_id, total_sha256);
        }

        let chunks: Vec<&[u8]> = data_bytes.chunks(chunk_limit).collect();
        let total_chunks = u32::try_from(chunks.len()).unwrap_or(u32::MAX);
        let mut envelopes = Vec::with_capacity(chunks.len());

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let chunk_sha = compute_sha256(chunk);
            let text: String = chunk.iter().map(|&b| b as char).collect();
            let mut metadata = HashMap::new();
            metadata.insert("total_sha256".to_string(), total_sha256.clone());
            metadata.insert("total_bytes".to_string(), data_bytes.len().to_string());
            envelopes.push(Self::DataPayload {
                version: default_version(),
                correlation_id: corr_id.clone(),
                from: from.clone(),
                to: to.clone(),
                payload_type: Some("raw_bytes".to_string()),
                sequence_number: u32::try_from(idx).unwrap_or(u32::MAX),
                total_chunks,
                chunk_size_bytes: chunk.len(),
                data: Some(text),
                checksum_sha256: Some(chunk_sha),
                payload: None,
                metadata: Some(metadata),
                timestamp: now,
            });
        }

        (envelopes, corr_id, total_sha256)
    }

    pub fn new_delivery_ack(
        from: impl Into<String>,
        to: impl Into<String>,
        correlation_id: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self::DeliveryAck {
            version: default_version(),
            correlation_id: correlation_id.into(),
            from: from.into(),
            to: to.into(),
            status: status.into(),
            timestamp: current_time_ms(),
        }
    }

    pub fn new_delivery_nack(
        from: impl Into<String>,
        to: impl Into<String>,
        correlation_id: impl Into<String>,
        error_code: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self::DeliveryNack {
            version: default_version(),
            correlation_id: correlation_id.into(),
            from: from.into(),
            to: to.into(),
            error_code: error_code.into(),
            reason: reason.into(),
            timestamp: current_time_ms(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha256_computation_and_verification() {
        let data = b"Hello OxideSwarm Agent Mesh!";
        let hash = compute_sha256(data);
        assert_eq!(hash.len(), 64);
        assert!(verify_sha256(data, &hash));
        assert!(!verify_sha256(b"Wrong data", &hash));
    }

    #[test]
    fn test_envelope_serialization_roundtrip() {
        let (env, hash) =
            AgentMeshEnvelope::new_data_payload("node-1", "node-2", b"test data payload");
        let json_str = env.to_json_string().unwrap();
        let decoded = AgentMeshEnvelope::from_json_str(&json_str).unwrap();

        if let AgentMeshEnvelope::DataPayload {
            checksum_sha256,
            from,
            to,
            ..
        } = decoded
        {
            assert_eq!(from, "node-1");
            assert_eq!(to, "node-2");
            assert_eq!(checksum_sha256.as_deref(), Some(hash.as_str()));
        } else {
            panic!("Expected DataPayload variant");
        }
    }

    #[test]
    fn test_registration_token_is_optional_on_the_wire() {
        // Pre-token clients send no `token` field; it must still parse (and stay unset).
        let legacy = r#"{"type":"NodeRegistration","from":"old-node","platform":"linux"}"#;
        match AgentMeshEnvelope::from_json_str(legacy).unwrap() {
            AgentMeshEnvelope::NodeRegistration { from, token, .. } => {
                assert_eq!(from, "old-node");
                assert_eq!(token, None);
            }
            other => panic!("expected NodeRegistration, got {other:?}"),
        }

        let with_token = r#"{"type":"NodeRegistration","from":"n","token":"s3cret"}"#;
        match AgentMeshEnvelope::from_json_str(with_token).unwrap() {
            AgentMeshEnvelope::NodeRegistration { token, .. } => {
                assert_eq!(token.as_deref(), Some("s3cret"));
            }
            other => panic!("expected NodeRegistration, got {other:?}"),
        }

        // A token-less registration must not serialise a `token: null` that old hubs choke on.
        let reg = AgentMeshEnvelope::NodeRegistration {
            version: "1.0".into(),
            correlation_id: "c".into(),
            from: "n".into(),
            to: "hub".into(),
            platform: "linux".into(),
            hostname: "h".into(),
            capabilities: Value::Null,
            token: None,
            timestamp: 0,
        };
        assert!(!reg.to_json_string().unwrap().contains("token"));
    }

    #[test]
    fn test_validate_node_id_rules() {
        assert!(validate_node_id("node-linux-box").is_ok());
        assert!(validate_node_id("nodé-🚀").is_ok());
        for bad in [
            "",
            "hub",
            "HUB",
            "grid",
            "grid-master",
            "all",
            "has\nnewline",
            "nul\0byte",
        ] {
            assert!(validate_node_id(bad).is_err(), "{bad:?} must be rejected");
        }
        assert!(validate_node_id(&"x".repeat(MAX_NODE_ID_LEN)).is_ok());
        assert!(validate_node_id(&"x".repeat(MAX_NODE_ID_LEN + 1)).is_err());
    }

    #[test]
    fn test_msg_type_field_normalization() {
        let raw_json = r#"{
            "msg_type": "CommandRequest",
            "id": "1234-abcd",
            "from": "node-win",
            "to": "node-android",
            "command": "shell_exec",
            "args": {"cmd": "uname -a"}
        }"#;

        let env = AgentMeshEnvelope::from_json_str(raw_json).unwrap();
        assert_eq!(env.correlation_id(), "1234-abcd");
        assert_eq!(env.from_node(), "node-win");
        assert_eq!(env.to_node(), "node-android");
        assert_eq!(env.msg_type(), "CommandRequest");
    }

    #[test]
    fn test_new_data_payload_chunks_single_and_multi() {
        // Empty payload -> 1 chunk
        let (empty_envs, empty_corr, empty_sha) =
            AgentMeshEnvelope::new_data_payload_chunks("a", "b", b"", 64);
        assert_eq!(empty_envs.len(), 1);
        assert_eq!(empty_sha, compute_sha256(b""));
        if let AgentMeshEnvelope::DataPayload {
            correlation_id,
            sequence_number,
            total_chunks,
            chunk_size_bytes,
            checksum_sha256,
            ..
        } = &empty_envs[0]
        {
            assert_eq!(correlation_id, &empty_corr);
            assert_eq!(*sequence_number, 0);
            assert_eq!(*total_chunks, 1);
            assert_eq!(*chunk_size_bytes, 0);
            assert_eq!(checksum_sha256.as_deref(), Some(empty_sha.as_str()));
        } else {
            panic!("Expected DataPayload");
        }

        // Exact boundary -> 1 chunk
        let exact = vec![0xABu8; 64];
        let (exact_envs, _, exact_sha) =
            AgentMeshEnvelope::new_data_payload_chunks("a", "b", &exact, 64);
        assert_eq!(exact_envs.len(), 1);
        if let AgentMeshEnvelope::DataPayload {
            total_chunks,
            chunk_size_bytes,
            checksum_sha256,
            ..
        } = &exact_envs[0]
        {
            assert_eq!(*total_chunks, 1);
            assert_eq!(*chunk_size_bytes, 64);
            assert_eq!(checksum_sha256.as_deref(), Some(exact_sha.as_str()));
        } else {
            panic!("Expected DataPayload");
        }

        // Multi-chunk -> 3 chunks (64 + 64 + 17 = 145 bytes)
        let large: Vec<u8> = (0..145).map(|i| (i % 251) as u8).collect();
        let (envs, corr, total_sha) =
            AgentMeshEnvelope::new_data_payload_chunks("src", "dst", &large, 64);
        assert_eq!(envs.len(), 3);
        assert_eq!(total_sha, compute_sha256(&large));

        let mut reassembled = Vec::new();
        for (i, env) in envs.iter().enumerate() {
            if let AgentMeshEnvelope::DataPayload {
                correlation_id,
                sequence_number,
                total_chunks,
                chunk_size_bytes,
                data,
                checksum_sha256,
                metadata,
                ..
            } = env
            {
                assert_eq!(correlation_id, &corr);
                assert_eq!(*sequence_number, i as u32);
                assert_eq!(*total_chunks, 3);
                let chunk_bytes: Vec<u8> = data
                    .as_ref()
                    .unwrap()
                    .chars()
                    .map(|c| u8::try_from(u32::from(c)).unwrap())
                    .collect();
                assert_eq!(*chunk_size_bytes, chunk_bytes.len());
                assert!(verify_sha256(
                    &chunk_bytes,
                    checksum_sha256.as_deref().unwrap()
                ));
                assert_eq!(
                    metadata
                        .as_ref()
                        .and_then(|m| m.get("total_sha256"))
                        .map(String::as_str),
                    Some(total_sha.as_str())
                );
                reassembled.extend_from_slice(&chunk_bytes);
            } else {
                panic!("Expected DataPayload");
            }
        }
        assert_eq!(reassembled, large);
    }

    #[test]
    fn test_chunk_bounds_serde_defaults_timestamps_and_node_id_normalization() {
        // Chunk framing constants and upper-bound formula.
        assert_eq!(DEFAULT_DATA_CHUNK_BYTES, 1_048_576);
        assert_eq!(max_chunk_json_bytes(0), 4096);
        assert_eq!(max_chunk_json_bytes(10), 4156);
        assert_eq!(max_chunk_json_bytes(usize::MAX), usize::MAX);

        // Wall-clock millisecond timestamp helper must exceed year-2001 epoch ms.
        assert!(current_time_ms() > 1_000_000_000_000);

        // NodeDescriptor serde defaults (`default_unknown`, `default_status_online`).
        let desc: NodeDescriptor =
            serde_json::from_str(r#"{"node_id":"worker-1"}"#).expect("parse minimal descriptor");
        assert_eq!(desc.platform, "unknown");
        assert_eq!(desc.hostname, "unknown");
        assert_eq!(desc.status, "online");

        // Heartbeat with omitted version/to and legacy `node_id` sender exercises
        // `default_version`, `default_hub_target`, and `normalize_json_value` (`from` absent).
        let hb = AgentMeshEnvelope::from_json_str(r#"{"type":"Heartbeat","node_id":"worker-1"}"#)
            .expect("parse heartbeat with legacy node_id");
        match hb {
            AgentMeshEnvelope::Heartbeat {
                version, from, to, ..
            } => {
                assert_eq!(version, "1.0");
                assert_eq!(from, "worker-1");
                assert_eq!(to, "hub");
            }
            other => panic!("expected Heartbeat, got {other:?}"),
        }

        // When both `from` and `node_id` are present, `from` wins and `node_id` is removed.
        let mut both: Value = serde_json::json!({
            "type": "Heartbeat",
            "from": "canonical-sender",
            "node_id": "stale-alias"
        });
        AgentMeshEnvelope::normalize_json_value(&mut both);
        assert_eq!(both["from"], "canonical-sender");
        assert!(both.get("node_id").is_none());

        // CommandRequest without `require_ack` defaults to `true` (`default_true`).
        let req = AgentMeshEnvelope::from_json_str(
            r#"{"type":"CommandRequest","from":"a","to":"b","command":"ping"}"#,
        )
        .expect("parse minimal command request");
        match req {
            AgentMeshEnvelope::CommandRequest {
                version,
                require_ack,
                ..
            } => {
                assert_eq!(version, "1.0");
                assert!(require_ack);
            }
            other => panic!("expected CommandRequest, got {other:?}"),
        }
    }

    #[test]
    fn ma3_from_json_str_rejects_malformed_envelopes_and_normalizes_aliases() {
        // Malformed JSON, non-object JSON values, missing/unknown type tags, missing required
        // fields, and wrong field types must all return Err without panicking.
        for bad in [
            "",
            "{",
            "null",
            "123",
            r#""Heartbeat""#,
            "[]",
            "{}",
            r#"{"type":"NoSuchVariant","from":"a"}"#,
            r#"{"msg_type":"NoSuchVariant","from":"a"}"#,
            r#"{"type":123,"from":"a"}"#,
            r#"{"type":"CommandRequest","from":"a","to":"b"}"#,
            r#"{"type":"CommandRequest","from":"a","command":"ls"}"#,
            r#"{"type":"Register","from":"a"}"#,
            r#"{"type":"DataPayload","from":"a","to":"b","sequence_number":-1,"total_chunks":1}"#,
            r#"{"type":"Heartbeat","from":"a","timestamp":"not-a-u64"}"#,
            r#"{"type":"Broadcast","from":"a","topic":42,"payload":{}}"#,
        ] {
            assert!(
                AgentMeshEnvelope::from_json_str(bad).is_err(),
                "expected error for malformed envelope JSON: {bad}"
            );
        }

        // Deeply nested JSON exceeding serde_json's recursion limit must return Err cleanly.
        let deep = format!("{}{}{}", "[".repeat(200), "0", "]".repeat(200));
        assert!(AgentMeshEnvelope::from_json_str(&deep).is_err());

        // When both canonical and legacy alias keys appear, canonical keys win and legacy keys
        // are stripped (`type` over `msg_type`, `correlation_id` over `id`, `from` over `node_id`).
        let mut val: Value = serde_json::json!({
            "type": "Heartbeat",
            "msg_type": "UnknownAlias",
            "correlation_id": "canon-corr",
            "id": "legacy-id",
            "from": "canon-from",
            "node_id": "legacy-node"
        });
        AgentMeshEnvelope::normalize_json_value(&mut val);
        assert_eq!(val["type"], "Heartbeat");
        assert_eq!(val["correlation_id"], "canon-corr");
        assert_eq!(val["from"], "canon-from");
        assert!(val.get("msg_type").is_none());
        assert!(val.get("id").is_none());
        assert!(val.get("node_id").is_none());

        // Non-object JSON values passed to normalize_json_value are left untouched without panic.
        let mut arr: Value = serde_json::json!([1, 2, 3]);
        AgentMeshEnvelope::normalize_json_value(&mut arr);
        assert_eq!(arr, serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn ma3_verify_sha256_and_validate_node_id_reject_edge_inputs() {
        let digest_lower = compute_sha256(b"ma3-payload");
        assert!(verify_sha256(b"ma3-payload", &digest_lower));
        assert!(verify_sha256(
            b"ma3-payload",
            &digest_lower.to_ascii_uppercase()
        ));
        for bad_hex in [
            "",
            &digest_lower[..63],
            &format!("{digest_lower}0"),
            &format!(" {digest_lower}"),
            &format!("{digest_lower}\n"),
            &"z".repeat(64),
        ] {
            assert!(
                !verify_sha256(b"ma3-payload", bad_hex),
                "bad sha256 {bad_hex:?} must not verify"
            );
        }

        // Control characters (CR, TAB, BEL, DEL) and case-insensitive reserved hub ids must fail.
        for bad_id in [
            "node\rcarriage",
            "node\ttab",
            "node\x07bell",
            "node\x7fdel",
            "Grid",
            "Grid-Master",
            "ALL",
            "Hub",
        ] {
            assert!(
                validate_node_id(bad_id).is_err(),
                "node_id {bad_id:?} must be rejected"
            );
        }
    }

    #[test]
    fn node_registration_debug_redacts_token_and_preserves_none() {
        let secret = "mesh-shared-secret-do-not-log-9f8e7d";
        let with_token = AgentMeshEnvelope::NodeRegistration {
            version: "1.0".into(),
            correlation_id: "corr-1".into(),
            from: "node-win".into(),
            to: "hub".into(),
            platform: "windows".into(),
            hostname: "workstation".into(),
            capabilities: serde_json::json!({"gpu": true}),
            token: Some(secret.into()),
            timestamp: 42,
        };
        let dbg_compact = format!("{with_token:?}");
        let dbg_pretty = format!("{with_token:#?}");
        assert!(
            !dbg_compact.contains(secret),
            "compact Debug must never leak registration token: {dbg_compact}"
        );
        assert!(
            !dbg_pretty.contains(secret),
            "pretty Debug must never leak registration token: {dbg_pretty}"
        );
        assert!(
            dbg_compact.contains("<redacted>"),
            "compact Debug must mark present token as <redacted>: {dbg_compact}"
        );
        assert!(dbg_compact.contains("node-win"));

        let without_token = AgentMeshEnvelope::NodeRegistration {
            version: "1.0".into(),
            correlation_id: "corr-2".into(),
            from: "node-mac".into(),
            to: "hub".into(),
            platform: "macos".into(),
            hostname: "mbp".into(),
            capabilities: Value::Null,
            token: None,
            timestamp: 43,
        };
        let dbg_none = format!("{without_token:?}");
        assert!(
            dbg_none.contains("token: None"),
            "Debug must preserve None when token is absent: {dbg_none}"
        );
        assert!(
            !dbg_none.contains("<redacted>"),
            "Debug must not report <redacted> when token is None: {dbg_none}"
        );
    }

    #[test]
    fn verify_sha256_accepts_mixed_case_and_rejects_malformed_hex() {
        let payload = b"constant-time-sha256-check";
        let hex_lower = compute_sha256(payload);
        let hex_mixed: String = hex_lower
            .chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 2 == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect();
        assert!(verify_sha256(payload, &hex_lower));
        assert!(verify_sha256(payload, &hex_mixed));

        // Flip every byte position to make sure constant-time compare checks all 32 bytes.
        let mut flipped = hex_lower.as_bytes().to_vec();
        flipped[63] = if flipped[63] == b'0' { b'1' } else { b'0' };
        assert!(!verify_sha256(
            payload,
            std::str::from_utf8(&flipped).unwrap()
        ));

        // Odd-length, non-ASCII, and embedded non-hex characters must all return false.
        assert!(!verify_sha256(payload, &format!("{}é", &hex_lower[..62])));
        assert!(!verify_sha256(payload, &format!("{}g", &hex_lower[..63])));
        assert!(!verify_sha256(payload, &format!("{}G", &hex_lower[..63])));
    }
}
