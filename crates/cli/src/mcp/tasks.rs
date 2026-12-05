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
                status,
                state_name,
                error,
                ..
            }) => {
                let now = tokio::time::Instant::now();
                if status.is_terminal() || now >= deadline {
                    let tail = fetch_q55_tail_for_task(state, task_id).await;
                    let timed_out = if status.is_terminal() {
                        status == TaskStatus::TimedOut
                    } else {
                        true
                    };
                    let mut body = json!({
                        "task_id": task_id.to_string(),
                        "status": mcp_task_status_str(status),
                        "state": state_name,
                        "timed_out": timed_out,
                        "tail": tail,
                    });
                    if let Some(err_msg) = error {
                        body["error"] = Value::String(err_msg);
                    }
                    let tool_res = ToolCallResult::ok_json(&body);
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
                    _ = crate::cli_app::logs::wait_for_signal_true(&mut cancel_rx) => {
                        ctx.aborted_by_cancel = true;
                        return JsonRpcResponse::error(
                            id,
                            super::INTERNAL_ERROR,
                            format!("Wait for task {task_id} cancelled"),
                            None,
                        );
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

fn is_live_output_unsupported_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("requires protocol") || lower.contains("live output streaming is disabled")
}

/// Implements the `task_logs` MCP tool: returns buffered live output chunks (with transparent
/// fallback to `GetTaskResult` when no live chunks are buffered or the master does not support
/// live streaming) decoded with chunk-boundary-safe lossy UTF-8 and bounded by `tail_bytes` /
/// `tail_lines`.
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
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .unwrap_or(DEFAULT_Q55_TAIL_LINES);
    let tail_bytes = args
        .get("tail_bytes")
        .and_then(Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .unwrap_or(DEFAULT_Q55_TAIL_BYTES);

    let target_addr = match state.resolve_target_addr().await {
        Ok(addr) => addr,
        Err(e) => return ToolCallResult::error(e),
    };

    let live_res =
        collect_task_output_snapshot(&target_addr, state.secret.as_ref(), task_id, after_seq).await;

    let mut source = "live";
    let (mut chunks, last_seq, dropped_bytes, mut terminal_status, live_err, unsupported_live) =
        match live_res {
            Ok((chunks, outcome)) => {
                if let Some(msg) = outcome.server_error {
                    if after_seq.is_none() && is_live_output_unsupported_error(&msg) {
                        (Vec::new(), 0, 0, None, Some(msg), true)
                    } else {
                        return ToolCallResult::error(msg);
                    }
                } else if outcome.timed_out {
                    return ToolCallResult::error(format!(
                        "Timed out waiting for live output snapshot for task {task_id}"
                    ));
                } else {
                    (
                        chunks,
                        outcome.last_seq,
                        outcome.dropped_bytes,
                        outcome.terminal_status,
                        None,
                        false,
                    )
                }
            }
            Err(e) => {
                let err_msg = format!("Failed to fetch live task logs: {e}");
                if after_seq.is_some() {
                    return ToolCallResult::error(err_msg);
                }
                (Vec::new(), 0, 0, None, Some(err_msg), false)
            }
        };

    if chunks.is_empty() && after_seq.is_none() {
        match state
            .request(&ClientMessage::GetTaskResult { task_id })
            .await
        {
            Ok(ClientResponse::TaskCompleted { result, .. }) => {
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
                if terminal_status.is_none() {
                    terminal_status = Some(if result.is_success() {
                        TaskStatus::Completed
                    } else if result.exit_code == 130 {
                        TaskStatus::Cancelled
                    } else {
                        TaskStatus::Failed
                    });
                }
            }
            Ok(ClientResponse::TaskStatusInfo { status, .. }) => {
                if let Some(err_msg) = live_err {
                    if !unsupported_live {
                        return ToolCallResult::error(err_msg);
                    }
                }
                if terminal_status.is_none() && status.is_terminal() {
                    terminal_status = Some(status);
                }
            }
            Ok(ClientResponse::Error { message }) => {
                return ToolCallResult::error(message);
            }
            Ok(other) => {
                return ToolCallResult::error(format!("Unexpected Master response: {other:?}"));
            }
            Err(e) => {
                let msg = match live_err {
                    Some(prev) => format!("{prev}; fallback GetTaskResult failed: {e}"),
                    None => e,
                };
                return ToolCallResult::error(msg);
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::protocol::{MessageTransport, PROTOCOL_VERSION_MIN_COMPATIBLE};
    use rusty_grid_core::task::TaskResult;
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{watch, Mutex};

    async fn accept_hello(transport: &mut MessageTransport<TcpStream>) {
        let hello: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
        assert!(matches!(hello, ClientMessage::Hello));
        transport
            .send_msg(&ClientResponse::Hello {
                min_compatible_version: PROTOCOL_VERSION_MIN_COMPATIBLE,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn handle_tasks_result_returns_promptly_on_terminal_cancelled_with_closed_cancel_rx() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
            // Connection 1: GetTaskResult -> terminal Cancelled TaskStatusInfo.
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req, ClientMessage::GetTaskResult { .. }));
            transport
                .send_msg(&ClientResponse::TaskStatusInfo {
                    task_id,
                    status: TaskStatus::Cancelled,
                    state_name: "cancelled".to_string(),
                    assigned_worker: None,
                    error: Some("cancelled by client".to_string()),
                })
                .await
                .unwrap();

            // Connection 2: Q55 tail snapshot -> empty TaskOutputEnd.
            if let Ok(Ok((s2, _))) =
                tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
            {
                let mut t2 = MessageTransport::new(s2);
                accept_hello(&mut t2).await;
                if let Ok(Some(ClientMessage::SubscribeTaskOutput { .. })) = t2.recv_msg().await {
                    let _ = t2
                        .send_msg(&ClientResponse::TaskOutputEnd {
                            task_id,
                            dropped_bytes: 0,
                            terminal_status: Some(TaskStatus::Cancelled),
                        })
                        .await;
                }
            }
        });

        let state = McpState::new(addr, None);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (dummy_tx, _dummy_rx) = watch::channel(false);
        drop(cancel_tx);
        let mut ctx = ToolCallContext {
            cancel_tx: dummy_tx,
            cancel_rx,
            client_cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            aborted_by_cancel: false,
            submitted_task_id: Arc::new(Mutex::new(None)),
            progress_token: None,
            out_tx: None,
        };
        let params = json!({ "taskId": task_id.to_string(), "wait_ms": 30_000 });
        let resp = tokio::time::timeout(
            Duration::from_secs(3),
            handle_tasks_result(&state, Some(json!(7)), Some(&params), &mut ctx),
        )
        .await
        .expect("terminal Cancelled task must return promptly without waiting wait_ms");
        server.await.unwrap();

        let result = resp.result.expect("expected success response");
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/related-task"]["taskId"],
            task_id.to_string()
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["status"], "cancelled");
        assert_eq!(parsed["timed_out"], false);
        assert_eq!(parsed["error"], "cancelled by client");
    }

    #[tokio::test]
    async fn tool_task_logs_surfaces_unreachable_master_and_rbac_errors() {
        // Reserve an unused local port and drop listener so connections fail deterministically.
        let unused_addr = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().to_string()
        };
        let state = McpState::new(unused_addr, None);
        let tid = Uuid::new_v4().to_string();

        let res_no_seq = tool_task_logs(&state, &json!({ "task_id": tid })).await;
        assert!(
            res_no_seq.is_error,
            "unreachable master must return is_error=true, got {res_no_seq:?}"
        );
        let res_with_seq = tool_task_logs(&state, &json!({ "task_id": tid, "after_seq": 1 })).await;
        assert!(
            res_with_seq.is_error,
            "unreachable master with after_seq must return is_error=true, got {res_with_seq:?}"
        );

        // RBAC denial on SubscribeTaskOutput must surface as is_error=true rather than empty logs.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let _req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            transport
                .send_msg(&ClientResponse::Error {
                    message: "Authentication failed: member does not have the client role"
                        .to_string(),
                })
                .await
                .unwrap();
        });

        let rbac_state = McpState::new(addr, None);
        let rbac_res = tool_task_logs(&rbac_state, &json!({ "task_id": tid })).await;
        server.await.unwrap();
        assert!(
            rbac_res.is_error,
            "RBAC refusal must return is_error=true, got {rbac_res:?}"
        );
        let super::super::ToolContent::Text { text } = &rbac_res.content[0];
        assert!(
            text.contains("member does not have the client role"),
            "RBAC error text should be preserved, got {text:?}"
        );
    }

    #[tokio::test]
    async fn tool_task_logs_falls_back_to_result_when_live_streaming_requires_protocol_11() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
            // Connection 1: SubscribeTaskOutput -> protocol 11 required error.
            let (s1, _) = listener.accept().await.unwrap();
            let mut t1 = MessageTransport::new(s1);
            accept_hello(&mut t1).await;
            let req1: ClientMessage = t1.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req1, ClientMessage::SubscribeTaskOutput { .. }));
            t1.send_msg(&ClientResponse::Error {
                message:
                    "SubscribeTaskOutput requires protocol version 11 or newer (peer sent v10)"
                        .to_string(),
            })
            .await
            .unwrap();

            // Connection 2: GetTaskResult fallback -> TaskCompleted.
            let (s2, _) = listener.accept().await.unwrap();
            let mut t2 = MessageTransport::new(s2);
            accept_hello(&mut t2).await;
            let req2: ClientMessage = t2.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req2, ClientMessage::GetTaskResult { .. }));
            let mut result = TaskResult::success(
                Uuid::new_v4(),
                task_id,
                "fallback-stdout\n".to_string(),
                12,
                false,
            );
            result.stderr = "fallback-stderr\n".to_string().into();
            t2.send_msg(&ClientResponse::TaskCompleted { task_id, result })
                .await
                .unwrap();
        });

        let state = McpState::new(addr, None);
        let res = tool_task_logs(&state, &json!({ "task_id": task_id.to_string() })).await;
        server.await.unwrap();
        assert!(!res.is_error, "v10 fallback should succeed, got {res:?}");
        let super::super::ToolContent::Text { text } = &res.content[0];
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["source"], "result");
        assert_eq!(body["stdout"], "fallback-stdout\n");
        assert_eq!(body["stderr"], "fallback-stderr\n");
        assert_eq!(body["terminal_status"], "Completed");
    }
}
