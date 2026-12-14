#![no_main]
//! E4 / MA4 target: Agent Mesh WebSocket envelopes, normalization, node-ID and Origin checks,
//! SHA-256 verification, chunk encoding, and `AgentGridBridge` command-argument parsers
//! (`crates/agent_mesh/src/{protocol,hub,remote_backend,bridge}.rs`).
//!
//! Input: first byte selects a parser mode (`data[0] % 5`); the remaining bytes are untrusted
//! network input (WebSocket JSON text frames, HTTP `Origin` headers, node IDs, remote master
//! addresses/tickets, or grid command arguments). No real sockets, processes, or filesystem paths
//! are touched.
//!
//! Checks, besides no panic:
//! - Mode 0 (`AgentMeshEnvelope::from_json_str`): any accepted envelope has a non-empty
//!   `msg_type()`, serializes with `to_json_string()`, and re-parses cleanly;
//! - Mode 1 (`normalize_json_value` + `AgentGridBridge::handle_command`): arbitrary JSON values
//!   normalize without panicking and any parsed envelope dispatches through `AgentGridBridge`
//!   against an in-memory stub backend producing a serializable `AgentMeshEnvelope` reply;
//! - Mode 2 (`AgentGridBridge::execute_command`): targets all 8 grid command parsers
//!   (`grid_compute`, `grid_compile`, `grid_submit`, `grid_status`, `grid_result`, `grid_cancel`,
//!   `grid_3d_generate`, `grid_auto_rig`) plus arbitrary command names directly with fuzzed JSON
//!   `args`;
//! - Mode 3 (`validate_node_id`, `origin_is_loopback`, `is_p2p_ticket`, `master_requires_secret`,
//!   `normalize_master_addr`): accepted node IDs are non-empty, `<= MAX_NODE_ID_LEN` bytes, and
//!   never reserved; accepted loopback origins always contain `"://"` and have no `/`, `?`, `#`,
//!   or `@` in the authority;
//! - Mode 4 (`verify_sha256`, `compute_sha256`, `new_data_payload_chunks`): genuine digests always
//!   verify, a flipped hex char never verifies, and chunked envelopes round-trip through JSON.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use agent_mesh::protocol::{MAX_NODE_ID_LEN, RESERVED_NODE_IDS};
use agent_mesh::{
    compute_sha256, is_p2p_ticket, master_requires_secret, normalize_master_addr,
    origin_is_loopback, validate_node_id, verify_sha256, AgentGridBridge, AgentMeshEnvelope,
    BoxGridFuture, GridBackend, GridClusterStatus, GridTaskResult, GridTaskStatus,
};
use libfuzzer_sys::fuzz_target;
use rusty_grid_core::task::{Task, TaskId, TaskResult, TaskStatus};
use serde_json::{json, Value};
use uuid::Uuid;

/// Deterministic zero-I/O backend so `AgentGridBridge` command parsers can be fuzzed end-to-end
/// without starting a master, opening sockets, or touching the filesystem.
struct FuzzGridBackend;

impl GridBackend for FuzzGridBackend {
    fn submit_task(&self, task: Task, _priority: u32) -> BoxGridFuture<'_, TaskId> {
        let id = task.id;
        Box::pin(async move { Ok(id) })
    }

    fn submit_and_wait(
        &self,
        task: Task,
        _priority: u32,
        _timeout: Duration,
    ) -> BoxGridFuture<'_, TaskResult> {
        let id = task.id;
        Box::pin(async move { Ok(TaskResult::success(Uuid::nil(), id, "ok", 1, false)) })
    }

    fn get_task_status(&self, task_id: TaskId) -> BoxGridFuture<'_, GridTaskStatus> {
        Box::pin(async move {
            Ok(GridTaskStatus {
                task_id,
                status: TaskStatus::Running,
                state_name: "Running".to_string(),
                assigned_worker: None,
                error: None,
                task_info: None,
                checkpoint: None,
            })
        })
    }

    fn get_task_result(&self, task_id: TaskId) -> BoxGridFuture<'_, GridTaskResult> {
        Box::pin(async move {
            Ok(GridTaskResult::Completed(TaskResult::success(
                Uuid::nil(),
                task_id,
                "ok",
                1,
                false,
            )))
        })
    }

    fn wait_task(&self, task_id: TaskId, _timeout: Duration) -> BoxGridFuture<'_, TaskResult> {
        Box::pin(async move { Ok(TaskResult::success(Uuid::nil(), task_id, "ok", 1, false)) })
    }

    fn cancel_task(&self, _task_id: TaskId) -> BoxGridFuture<'_, bool> {
        Box::pin(async move { Ok(true) })
    }

    fn cluster_status(&self) -> BoxGridFuture<'_, GridClusterStatus> {
        Box::pin(async move {
            Ok(GridClusterStatus {
                active_workers: 0,
                total_workers: 0,
                queued_tasks: 0,
                running_tasks: 0,
                completed_tasks: 0,
                failed_tasks: 0,
                cancelled_tasks: 0,
                queue_json: json!({}),
                workers_json: json!([]),
            })
        })
    }

    fn list_workers(&self) -> BoxGridFuture<'_, Value> {
        Box::pin(async move { Ok(json!([])) })
    }

    fn health_check(&self) -> BoxGridFuture<'_, ()> {
        Box::pin(async move { Ok(()) })
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("fuzz tokio runtime")
    })
}

fn bridge() -> &'static AgentGridBridge {
    static BRIDGE: OnceLock<AgentGridBridge> = OnceLock::new();
    BRIDGE.get_or_init(|| AgentGridBridge::with_backend(Arc::new(FuzzGridBackend)))
}

const KNOWN_COMMANDS: [&str; 8] = [
    "grid_compute",
    "grid_compile",
    "grid_submit",
    "grid_status",
    "grid_result",
    "grid_cancel",
    "grid_3d_generate",
    "grid_auto_rig",
];

fn has_float(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.is_f64(),
        Value::Array(items) => items.iter().any(has_float),
        Value::Object(map) => map.values().any(has_float),
        _ => false,
    }
}

fn fuzz_envelope_str(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    if let Ok(env) = AgentMeshEnvelope::from_json_str(&text) {
        assert!(!env.msg_type().is_empty());
        let _ = env.correlation_id();
        let _ = env.from_node();
        let _ = env.to_node();
        let serialized = env
            .to_json_string()
            .expect("accepted AgentMeshEnvelope must serialize");
        let parsed_val = serde_json::from_str::<Value>(&text).ok();
        if parsed_val.as_ref().is_none_or(|v| !has_float(v)) {
            let reparsed = AgentMeshEnvelope::from_json_str(&serialized)
                .expect("serialized AgentMeshEnvelope must re-parse");
            assert_eq!(reparsed.msg_type(), env.msg_type());
        }
    }
}

fn fuzz_normalize_and_bridge(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    if let Ok(mut val) = serde_json::from_str::<Value>(&text) {
        AgentMeshEnvelope::normalize_json_value(&mut val);
        if let Ok(env) = serde_json::from_value::<AgentMeshEnvelope>(val) {
            let reply = runtime().block_on(bridge().handle_command(&env));
            let wire = reply
                .to_json_string()
                .expect("bridge reply must serialize to JSON");
            assert!(!wire.is_empty());
        }
    }
}

fn fuzz_bridge_commands(rest: &[u8]) {
    let Some((&cmd_sel, payload)) = rest.split_first() else {
        return;
    };
    let text = String::from_utf8_lossy(payload);
    let args = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| Value::String(text.into()));
    let idx = (cmd_sel as usize) % (KNOWN_COMMANDS.len() + 1);
    let cmd = if idx < KNOWN_COMMANDS.len() {
        KNOWN_COMMANDS[idx]
    } else {
        "unknown_cmd"
    };
    let reply = runtime().block_on(bridge().execute_command(cmd, &args, "fuzz-node", "corr-1"));
    let wire = reply
        .to_json_string()
        .expect("bridge command reply must serialize");
    assert!(!wire.is_empty());
}

fn fuzz_identifiers_and_origins(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    if validate_node_id(&text).is_ok() {
        assert!(!text.is_empty());
        assert!(text.len() <= MAX_NODE_ID_LEN);
        let lower = text.to_ascii_lowercase();
        assert!(!RESERVED_NODE_IDS.contains(&lower.as_str()));
    }

    if origin_is_loopback(&text) {
        let trimmed = text.trim();
        let (_, authority) = trimmed
            .split_once("://")
            .expect("loopback origin must contain scheme separator");
        assert!(!authority.is_empty());
        assert!(!authority.contains(['/', '?', '#', '@']));
    }

    let _ = is_p2p_ticket(&text);
    let _ = master_requires_secret(&text, false);
    let _ = master_requires_secret(&text, true);
    let _ = normalize_master_addr(&text);
}

fn fuzz_sha256_and_chunks(rest: &[u8]) {
    let Some((&split_sel, body)) = rest.split_first() else {
        return;
    };
    let split_at = if body.is_empty() {
        0
    } else {
        (split_sel as usize) % (body.len() + 1)
    };
    let (payload, hex_bytes) = body.split_at(split_at);
    let hex_str = String::from_utf8_lossy(hex_bytes);
    let _ = verify_sha256(payload, &hex_str);

    let genuine = compute_sha256(payload);
    assert!(verify_sha256(payload, &genuine));
    let mut flipped = genuine.into_bytes();
    flipped[0] = if flipped[0] == b'0' { b'1' } else { b'0' };
    let flipped_str = std::str::from_utf8(&flipped).expect("ascii hex");
    assert!(!verify_sha256(payload, flipped_str));

    // Bound chunk count so a 4 KiB fuzz input never creates excessive envelopes.
    let bounded = &payload[..payload.len().min(1024)];
    let chunk_size = ((split_sel as usize) % 256).max(16);
    let (chunks, _corr, total_sha) =
        AgentMeshEnvelope::new_data_payload_chunks("fuzz-from", "fuzz-to", bounded, chunk_size);
    assert!(verify_sha256(bounded, &total_sha));
    assert!(!chunks.is_empty());
    for chunk in chunks {
        let wire = chunk.to_json_string().expect("chunk must serialize");
        let parsed = AgentMeshEnvelope::from_json_str(&wire).expect("chunk must re-parse");
        assert_eq!(parsed.msg_type(), "DataPayload");
    }
}

fuzz_target!(|data: &[u8]| {
    // Cap input size so JSON + base64 expansion stays fast inside 4 KiB fuzz runs.
    let data = &data[..data.len().min(8192)];
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 5 {
        0 => fuzz_envelope_str(rest),
        1 => fuzz_normalize_and_bridge(rest),
        2 => fuzz_bridge_commands(rest),
        3 => fuzz_identifiers_and_origins(rest),
        _ => fuzz_sha256_and_chunks(rest),
    }
});
