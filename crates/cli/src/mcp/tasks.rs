//! MCP `2026-07-28` tasks extension (`io.modelcontextprotocol/tasks`), `task_logs` tool,
//! and `Q55` live-tail helpers (`AX-3e`, design 0109 D5).

use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use rusty_grid_core::protocol::{ClientMessage, ClientResponse, OutputStream};
use rusty_grid_core::task::{TaskId, TaskStatus};

use crate::cli_app::logs::{
    collect_task_output_snapshot, fetch_live_tail_excerpt, slice_tail_bytes, slice_tail_lines,
    OutputChunkItem, StreamingUtf8Decoder,
};

use super::submit::{format_completed_task_result_with_start, truncate_stream_for_llm};
use super::{
    JsonRpcResponse, McpState, ToolCallContext, ToolCallResult, INVALID_PARAMS, MCP_SERVER_NAME,
    MCP_SERVER_VERSION,
};

/// Legacy MCP protocol version retained for `2024-11-05` clients (`tests/mcp_server_e2e.rs`).
pub const LEGACY_MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// MCP protocol version supporting `io.modelcontextprotocol/tasks` (`AX-3e`).
pub const MCP_TASKS_PROTOCOL_VERSION: &str = "2026-07-28";
/// Supported MCP protocol versions in preference order.
pub const SUPPORTED_MCP_VERSIONS: &[&str] =
    &[MCP_TASKS_PROTOCOL_VERSION, LEGACY_MCP_PROTOCOL_VERSION];

/// Default bounded wait slice for `Q55` long-running MCP tool calls (`30_000` ms).
pub const DEFAULT_Q55_WAIT_MS: u64 = 30_000;
/// Maximum allowed `wait_ms` slice for `Q55` MCP tool calls (`120_000` ms).
pub const MAX_Q55_WAIT_MS: u64 = 120_000;
/// Maximum bytes in a `Q55` running-task live output tail excerpt (`4 KiB`).
pub const DEFAULT_Q55_TAIL_BYTES: usize = 4 * 1024;
/// Maximum lines in a `Q55` running-task live output tail excerpt (`80` lines).
pub const DEFAULT_Q55_TAIL_LINES: usize = 80;

/// Negotiates the MCP `initialize` result for `"2026-07-28"` (`io.modelcontextprotocol/tasks`)
/// while preserving `"2024-11-05"` and non-tasks clients unchanged.
pub fn negotiate_initialize_result(params: Option<&Value>) -> Value {
    let requested_version = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let client_declares_tasks = params
        .and_then(|p| p.get("capabilities"))
        .and_then(|c| c.get("tasks"))
        .is_some_and(|v| !v.is_null());

    if requested_version == Some(MCP_TASKS_PROTOCOL_VERSION) && client_declares_tasks {
        json!({
            "protocolVersion": MCP_TASKS_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {},
                "tasks": {
                    "list": {},
                    "cancel": {},
                    "requests": {
                        "tools": {
                            "call": {}
                        }
                    }
                }
            },
            "serverInfo": {
                "name": MCP_SERVER_NAME,
                "version": MCP_SERVER_VERSION,
            }
        })
    } else {
        json!({
            "protocolVersion": LEGACY_MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": MCP_SERVER_NAME,
                "version": MCP_SERVER_VERSION,
            }
        })
    }
}

/// Maps an OxideSwarm [`TaskStatus`] to an MCP `io.modelcontextprotocol/tasks` status string.
pub(crate) fn mcp_task_status_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Queued | TaskStatus::Assigned | TaskStatus::Running | TaskStatus::Retried => {
            "working"
        }
        TaskStatus::Completed => "completed",
        TaskStatus::Failed | TaskStatus::TimedOut => "failed",
        TaskStatus::Cancelled => "cancelled",
    }
}

/// Fetches a bounded (`4 KiB` / `80`-line) lossy UTF-8 live output tail excerpt for `task_id`.
pub(crate) async fn fetch_q55_tail_for_task(state: &McpState, task_id: TaskId) -> String {
    let Ok(target_addr) = state.resolve_target_addr().await else {
        return String::new();
    };
    fetch_live_tail_excerpt(
        &target_addr,
        state.secret.as_ref(),
        task_id,
        DEFAULT_Q55_TAIL_BYTES,
        DEFAULT_Q55_TAIL_LINES,
    )
    .await
    .unwrap_or_default()
}

fn parse_task_id_param(params: Option<&Value>) -> Result<TaskId, String> {
    let raw = params
        .and_then(|p| p.get("taskId").or_else(|| p.get("task_id")))
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter 'taskId'".to_string())?;
    let uuid = Uuid::parse_str(raw).map_err(|e| format!("Invalid taskId UUID '{raw}': {e}"))?;
    Ok(TaskId(uuid))
}

/// Handles MCP `2026-07-28` `tasks/get`.
pub(crate) async fn handle_tasks_get(
    state: &McpState,
    id: Option<Value>,
    params: Option<&Value>,
) -> JsonRpcResponse {
    let task_id = match parse_task_id_param(params) {
        Ok(tid) => tid,
        Err(msg) => return JsonRpcResponse::error(id, INVALID_PARAMS, msg, None),
    };
    match state
        .request(&ClientMessage::GetTaskStatus { task_id })
        .await
    {
        Ok(ClientResponse::TaskStatusInfo {
            task_id,
            status,
            state_name,
            error,
            ..
        }) => {
            let tail = fetch_q55_tail_for_task(state, task_id).await;
            let mcp_status = mcp_task_status_str(status);
            let status_message = error
                .clone()
                .unwrap_or_else(|| format!("Task state: {state_name}"));
            let mut body = json!({
                "taskId": task_id.to_string(),
                "status": mcp_status,
                "statusMessage": status_message,
                "state": state_name,
                "pollInterval": 500,
            });
            if !tail.is_empty() {
                body["tail"] = Value::String(tail);
            }
            JsonRpcResponse::success(id, body)
        }
        Ok(ClientResponse::Error { message }) => {
            JsonRpcResponse::error(id, INVALID_PARAMS, message, None)
        }
        Ok(other) => JsonRpcResponse::error(
            id,
            super::INTERNAL_ERROR,
            format!("Unexpected Master response: {other:?}"),
            None,
        ),
        Err(e) => JsonRpcResponse::error(id, super::INTERNAL_ERROR, e, None),
    }
}

/// Handles MCP `2026-07-28` `tasks/result`.
///
/// Waits up to `MAX_Q55_WAIT_MS` (or optional `params.wait_ms`) until the task finishes, then
/// returns the `ToolCallResult` annotated with `io.modelcontextprotocol/related-task`.
pub(crate) async fn handle_tasks_result(
    state: &McpState,
    id: Option<Value>,
    params: Option<&Value>,
    ctx: &mut ToolCallContext,
) -> JsonRpcResponse {
    let task_id = match parse_task_id_param(params) {
        Ok(tid) => tid,
        Err(msg) => return JsonRpcResponse::error(id, INVALID_PARAMS, msg, None),
    };
    let wait_ms = params
        .and_then(|p| p.get("wait_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_Q55_WAIT_MS)
        .min(MAX_Q55_WAIT_MS);
    let deadline = crate::matrix::safe_deadline(Duration::from_millis(wait_ms));
    let mut cancel_rx = ctx.cancel_rx.clone();
    let empty_args = json!({});

    loop {
        if *cancel_rx.borrow() {
            ctx.aborted_by_cancel = true;
            return JsonRpcResponse::error(
                id,
                super::INTERNAL_ERROR,
                format!("Wait for task {task_id} cancelled"),
                None,
            );
        }
        match state
            .request(&ClientMessage::GetTaskResult { task_id })
            .await
        {
            Ok(ClientResponse::TaskCompleted { result, .. }) => {
                let started_at = state.submitted_at(task_id).await;
                let tool_res = format_completed_task_result_with_start(
                    state,
                    &result,
                    &empty_args,
                    None,
                    started_at,
                )
                .await;
                let mut val = serde_json::to_value(&tool_res).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "_meta".to_string(),
                        json!({
                            "io.modelcontextprotocol/related-task": {
                                "taskId": task_id.to_string()
                            }
                        }),
                    );
                }
                return JsonRpcResponse::success(id, val);
            }
            Ok(ClientResponse::TaskStatusInfo {
                status, state_name, ..
            }) => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    let tail = fetch_q55_tail_for_task(state, task_id).await;
                    let running_body = json!({
                        "task_id": task_id.to_string(),
                        "status": mcp_task_status_str(status),
                        "state": state_name,
                        "timed_out": true,
                        "tail": tail,
                    });
                    let tool_res = ToolCallResult::ok_json(&running_body);
                    let mut val = serde_json::to_value(&tool_res).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert(
                            "_meta".to_string(),
                            json!({
                                "io.modelcontextprotocol/related-task": {
                                    "taskId": task_id.to_string()
                                }
                            }),
                        );
                    }
                    return JsonRpcResponse::success(id, val);
                }
                let sleep_until = (now + Duration::from_millis(100)).min(deadline);
                tokio::select! {
                    biased;
                    res = cancel_rx.changed() => {
                        if res.is_ok() && *cancel_rx.borrow() {
                            ctx.aborted_by_cancel = true;
                            return JsonRpcResponse::error(
                                id,
                                super::INTERNAL_ERROR,
                                format!("Wait for task {task_id} cancelled"),
                                None,
                            );
                        }
                    }
                    _ = tokio::time::sleep_until(sleep_until) => {}
                }
            }
            Ok(ClientResponse::Error { message }) => {
                return JsonRpcResponse::error(id, INVALID_PARAMS, message, None);
            }
            Ok(other) => {
                return JsonRpcResponse::error(
                    id,
                    super::INTERNAL_ERROR,
                    format!("Unexpected Master response: {other:?}"),
                    None,
                );
            }
            Err(e) => return JsonRpcResponse::error(id, super::INTERNAL_ERROR, e, None),
        }
    }
}

/// Handles MCP `2026-07-28` `tasks/cancel`.
pub(crate) async fn handle_tasks_cancel(
    state: &McpState,
    id: Option<Value>,
    params: Option<&Value>,
) -> JsonRpcResponse {
    let task_id = match parse_task_id_param(params) {
        Ok(tid) => tid,
        Err(msg) => return JsonRpcResponse::error(id, INVALID_PARAMS, msg, None),
    };
    match state.request(&ClientMessage::CancelTask { task_id }).await {
        Ok(ClientResponse::TaskCancelled { task_id, success }) => JsonRpcResponse::success(
            id,
            json!({
                "taskId": task_id.to_string(),
                "status": if success { "cancelled" } else { "completed" },
                "statusMessage": if success {
                    format!("Task {task_id} cancelled")
                } else {
                    format!("Task {task_id} could not be cancelled (already terminal or not found)")
                },
            }),
        ),
        Ok(ClientResponse::Error { message }) => {
            JsonRpcResponse::error(id, INVALID_PARAMS, message, None)
        }
        Ok(other) => JsonRpcResponse::error(
            id,
            super::INTERNAL_ERROR,
            format!("Unexpected Master response: {other:?}"),
            None,
        ),
        Err(e) => JsonRpcResponse::error(id, super::INTERNAL_ERROR, e, None),
    }
}

/// Handles MCP `2026-07-28` `tasks/list`.
pub(crate) async fn handle_tasks_list(state: &McpState, id: Option<Value>) -> JsonRpcResponse {
    let ids = state.list_submitted_task_ids().await;
    let mut tasks_out = Vec::with_capacity(ids.len());
    for task_id in ids {
        if let Ok(ClientResponse::TaskStatusInfo {
            task_id,
            status,
            state_name,
            error,
            ..
        }) = state
            .request(&ClientMessage::GetTaskStatus { task_id })
            .await
        {
            tasks_out.push(json!({
                "taskId": task_id.to_string(),
                "status": mcp_task_status_str(status),
                "statusMessage": error.unwrap_or_else(|| format!("Task state: {state_name}")),
                "state": state_name,
            }));
        }
    }
    JsonRpcResponse::success(id, json!({ "tasks": tasks_out }))
}

/// Implements the `task_logs` MCP tool: returns buffered live output chunks (with transparent
/// fallback to `GetTaskResult` when no live chunks are buffered) decoded with chunk-boundary-safe
/// lossy UTF-8 and bounded by `tail_bytes` / `tail_lines`.
pub(super) async fn tool_task_logs(state: &McpState, args: &Value) -> ToolCallResult {
    let task_id_str = match args.get("task_id").and_then(Value::as_str) {
        Some(s) => s,
        None => return ToolCallResult::error("Missing required property 'task_id'"),
    };
    let task_uuid = match Uuid::parse_str(task_id_str) {
        Ok(u) => u,
        Err(e) => {
            return ToolCallResult::error(format!("Invalid task_id UUID '{task_id_str}': {e}"))
        }
    };
    let task_id = TaskId(task_uuid);
    let after_seq = args.get("after_seq").and_then(Value::as_u64);
    let tail_lines = args
        .get("tail_lines")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_Q55_TAIL_LINES);
    let tail_bytes = args
        .get("tail_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_Q55_TAIL_BYTES);

    let target_addr = match state.resolve_target_addr().await {
        Ok(addr) => addr,
        Err(e) => return ToolCallResult::error(e),
    };

    let live_res =
        collect_task_output_snapshot(&target_addr, state.secret.as_ref(), task_id, after_seq).await;

    let (mut chunks, mut source, last_seq, dropped_bytes, terminal_status) = match live_res {
        Ok((chunks, outcome)) => {
            if let Some(ref msg) = outcome.server_error {
                if msg.contains("not found") {
                    return ToolCallResult::error(msg.clone());
                }
            }
            (
                chunks,
                "live",
                outcome.last_seq,
                outcome.dropped_bytes,
                outcome.terminal_status,
            )
        }
        Err(_) => (Vec::new(), "live", 0, 0, None),
    };

    if chunks.is_empty() && after_seq.is_none() {
        if let Ok(ClientResponse::TaskCompleted { result, .. }) = state
            .request(&ClientMessage::GetTaskResult { task_id })
            .await
        {
            source = "result";
            if !result.stdout.is_empty() {
                chunks.push(OutputChunkItem {
                    stream: OutputStream::Stdout,
                    seq: 1,
                    attempt: 1,
                    dropped_bytes: 0,
                    bytes: result.stdout.as_bytes().to_vec(),
                });
            }
            if !result.stderr.is_empty() {
                chunks.push(OutputChunkItem {
                    stream: OutputStream::Stderr,
                    seq: 2,
                    attempt: 1,
                    dropped_bytes: 0,
                    bytes: result.stderr.as_bytes().to_vec(),
                });
            }
        }
    }

    let bounded = slice_tail_bytes(&slice_tail_lines(&chunks, tail_lines), tail_bytes);
    let mut out_dec = StreamingUtf8Decoder::new();
    let mut err_dec = StreamingUtf8Decoder::new();
    let mut all_dec = StreamingUtf8Decoder::new();
    let mut stdout_str = String::new();
    let mut stderr_str = String::new();
    let mut combined = String::new();

    for chunk in &bounded {
        combined.push_str(&all_dec.push(&chunk.bytes));
        match chunk.stream {
            OutputStream::Stdout => stdout_str.push_str(&out_dec.push(&chunk.bytes)),
            OutputStream::Stderr => stderr_str.push_str(&err_dec.push(&chunk.bytes)),
        }
    }
    stdout_str.push_str(&out_dec.finish());
    stderr_str.push_str(&err_dec.finish());
    combined.push_str(&all_dec.finish());

    let (stdout_safe, stdout_truncated, _) =
        truncate_stream_for_llm(stdout_str.as_bytes(), tail_bytes.max(1));
    let (stderr_safe, stderr_truncated, _) =
        truncate_stream_for_llm(stderr_str.as_bytes(), tail_bytes.max(1));
    let (tail_safe, tail_truncated, _) =
        truncate_stream_for_llm(combined.as_bytes(), tail_bytes.max(1));

    ToolCallResult::ok_json(&json!({
        "task_id": task_id.to_string(),
        "source": source,
        "last_seq": last_seq,
        "dropped_bytes": dropped_bytes,
        "terminal_status": terminal_status.map(|s| format!("{s:?}")),
        "stdout": stdout_safe,
        "stderr": stderr_safe,
        "tail": tail_safe,
        "truncated": stdout_truncated || stderr_truncated || tail_truncated || dropped_bytes > 0,
    }))
}
