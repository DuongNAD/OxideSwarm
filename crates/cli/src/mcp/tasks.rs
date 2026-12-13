//! MCP `2026-07-28` tasks extension (`io.modelcontextprotocol/tasks`), `initialize` protocol
//! negotiation, and `Q55` bounded `wait_ms` helpers (`AX-3a`, design 0109 Part A, zero wire change).

use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::{TaskId, TaskStatus};

use super::submit::{format_completed_task_result_with_start, prepare_mcp_output_dir_in_dir};
use super::{
    JsonRpcResponse, McpState, ToolCallContext, ToolCallResult, INTERNAL_ERROR, INVALID_PARAMS,
    MCP_SERVER_NAME, MCP_SERVER_VERSION,
};

/// Legacy MCP protocol version retained for `2024-11-05` clients (`tests/mcp_server_e2e.rs`).
pub const LEGACY_MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// MCP protocol version supporting `io.modelcontextprotocol/tasks` (`AX-3a`).
pub const MCP_TASKS_PROTOCOL_VERSION: &str = "2026-07-28";
/// Supported MCP protocol versions in preference order.
pub const SUPPORTED_MCP_VERSIONS: &[&str] =
    &[MCP_TASKS_PROTOCOL_VERSION, LEGACY_MCP_PROTOCOL_VERSION];

/// Default bounded wait slice for `Q55` long-running MCP tool calls (`30_000` ms).
pub const DEFAULT_Q55_WAIT_MS: u64 = 30_000;
/// Maximum allowed `wait_ms` slice for `Q55` MCP tool calls (`120_000` ms).
pub const MAX_Q55_WAIT_MS: u64 = 120_000;
/// Poll interval hint (in milliseconds) advertised on MCP task records.
pub const DEFAULT_TASK_POLL_INTERVAL_MS: u64 = 500;

/// Validates that a caller-supplied `wait_ms` value lies within the `Q55` range `1..=120_000`.
pub(crate) fn validate_wait_ms(ms: u64) -> Result<u64, String> {
    if (1..=MAX_Q55_WAIT_MS).contains(&ms) {
        Ok(ms)
    } else {
        Err(format!(
            "Property 'wait_ms' must be between 1 and {MAX_Q55_WAIT_MS}"
        ))
    }
}

/// Negotiates the MCP `initialize` result for `"2026-07-28"` (`io.modelcontextprotocol/tasks`)
/// while preserving `"2024-11-05"` and non-tasks clients unchanged.
pub fn negotiate_initialize_result(params: Option<&Value>) -> Value {
    let requested_version = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let client_declares_tasks = params
        .and_then(|p| p.get("capabilities"))
        .and_then(|c| c.get("tasks"))
        .is_some_and(|v| v.is_object() || v.as_bool() == Some(true));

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

/// Builds the MCP `CreateTaskResult` payload returned for a task-augmented `submit` call.
pub(crate) fn create_task_result(task_id: TaskId) -> Value {
    json!({
        "task": {
            "taskId": task_id.to_string(),
            "status": "working",
            "statusMessage": "Task submitted to OxideSwarm",
            "pollInterval": DEFAULT_TASK_POLL_INTERVAL_MS,
        }
    })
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

async fn wait_for_cancel_true(cancel_rx: &mut watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn require_params_object(
    params: Option<&Value>,
) -> Result<&serde_json::Map<String, Value>, String> {
    params
        .and_then(Value::as_object)
        .ok_or_else(|| "Request 'params' must be a JSON object".to_string())
}

fn parse_task_id_from_obj(obj: &serde_json::Map<String, Value>) -> Result<TaskId, String> {
    let raw = obj
        .get("taskId")
        .or_else(|| obj.get("task_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter 'taskId'".to_string())?;
    let uuid = Uuid::parse_str(raw).map_err(|e| format!("Invalid taskId UUID '{raw}': {e}"))?;
    Ok(TaskId(uuid))
}

fn parse_task_id_param(params: Option<&Value>) -> Result<TaskId, String> {
    let obj = require_params_object(params)?;
    parse_task_id_from_obj(obj)
}

fn attach_related_task_meta(tool_res: &ToolCallResult, task_id: TaskId) -> Value {
    let mut val = serde_json::to_value(tool_res).unwrap_or_else(|_| json!({}));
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
    val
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
            let mcp_status = mcp_task_status_str(status);
            let status_message = error
                .clone()
                .unwrap_or_else(|| format!("Task state: {state_name}"));
            let body = json!({
                "taskId": task_id.to_string(),
                "status": mcp_status,
                "statusMessage": status_message,
                "state": state_name,
                "pollInterval": DEFAULT_TASK_POLL_INTERVAL_MS,
            });
            JsonRpcResponse::success(id, body)
        }
        Ok(ClientResponse::Error { message }) => {
            JsonRpcResponse::error(id, INVALID_PARAMS, message, None)
        }
        Ok(other) => JsonRpcResponse::error(
            id,
            INTERNAL_ERROR,
            format!("Unexpected Master response: {other:?}"),
            None,
        ),
        Err(e) => JsonRpcResponse::error(id, INTERNAL_ERROR, e, None),
    }
}

/// Handles MCP `2026-07-28` `tasks/result`.
///
/// Waits up to `params.wait_ms` (validated in `1..=120_000`, defaulting to `30_000` ms) until the
/// task finishes, then returns the formatted `ToolCallResult` (honoring `output_dir` confinement
/// and `max_output_bytes` from either the call or the original task-augmented `submit`) annotated
/// with `io.modelcontextprotocol/related-task`.
pub(crate) async fn handle_tasks_result(
    state: &McpState,
    id: Option<Value>,
    params: Option<&Value>,
    ctx: &mut ToolCallContext,
) -> JsonRpcResponse {
    let obj = match require_params_object(params) {
        Ok(o) => o,
        Err(msg) => return JsonRpcResponse::error(id, INVALID_PARAMS, msg, None),
    };
    let task_id = match parse_task_id_from_obj(obj) {
        Ok(tid) => tid,
        Err(msg) => return JsonRpcResponse::error(id, INVALID_PARAMS, msg, None),
    };

    let wait_ms = match obj.get("wait_ms") {
        None | Some(Value::Null) => DEFAULT_Q55_WAIT_MS,
        Some(v) => match v.as_u64() {
            Some(ms) => match validate_wait_ms(ms) {
                Ok(valid) => valid,
                Err(msg) => return JsonRpcResponse::error(id, INVALID_PARAMS, msg, None),
            },
            None => {
                return JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    "Property 'wait_ms' must be a non-negative integer",
                    None,
                )
            }
        },
    };

    let explicit_output_dir = match obj.get("output_dir") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) => Some(s.to_string()),
            None => {
                return JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    "Property 'output_dir' must be a string",
                    None,
                )
            }
        },
    };
    let explicit_max_output_bytes = match obj.get("max_output_bytes") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(n) => Some(n),
            None => {
                return JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    "Property 'max_output_bytes' must be a non-negative integer",
                    None,
                )
            }
        },
    };

    if let Some(ref out_dir_str) = explicit_output_dir {
        let cwd = match std::env::current_dir() {
            Ok(dir) => dir,
            Err(e) => {
                return JsonRpcResponse::error(
                    id,
                    INTERNAL_ERROR,
                    format!("Output directory error: cannot determine working directory: {e}"),
                    None,
                )
            }
        };
        let out_dir_owned = out_dir_str.clone();
        match tokio::task::spawn_blocking(move || {
            prepare_mcp_output_dir_in_dir(&cwd, &out_dir_owned)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                return JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    format!("Output directory error: {e}"),
                    None,
                )
            }
            Err(e) => {
                return JsonRpcResponse::error(
                    id,
                    INTERNAL_ERROR,
                    format!("Output directory preparation task failed: {e}"),
                    None,
                )
            }
        }
    }

    let saved_meta = state.submitted_meta(task_id).await;
    let started_at = saved_meta.as_ref().map(|m| m.submitted_at);
    let effective_output_dir =
        explicit_output_dir.or_else(|| saved_meta.as_ref().and_then(|m| m.output_dir.clone()));
    let effective_max_output_bytes =
        explicit_max_output_bytes.or_else(|| saved_meta.as_ref().and_then(|m| m.max_output_bytes));

    let mut format_args = serde_json::Map::new();
    if let Some(out_dir) = effective_output_dir {
        format_args.insert("output_dir".to_string(), Value::String(out_dir));
    }
    if let Some(max_bytes) = effective_max_output_bytes {
        format_args.insert("max_output_bytes".to_string(), json!(max_bytes));
    }
    let format_args_val = Value::Object(format_args);

    let deadline = crate::matrix::safe_deadline(Duration::from_millis(wait_ms));
    let mut cancel_rx = ctx.cancel_rx.clone();

    loop {
        if *cancel_rx.borrow() {
            ctx.aborted_by_cancel = true;
            return JsonRpcResponse::error(
                id,
                INTERNAL_ERROR,
                format!("Wait for task {task_id} cancelled"),
                None,
            );
        }
        match state
            .request(&ClientMessage::GetTaskResult { task_id })
            .await
        {
            Ok(ClientResponse::TaskCompleted { result, .. }) => {
                let tool_res = format_completed_task_result_with_start(
                    state,
                    &result,
                    &format_args_val,
                    None,
                    started_at,
                )
                .await;
                return JsonRpcResponse::success(id, attach_related_task_meta(&tool_res, task_id));
            }
            Ok(ClientResponse::TaskStatusInfo {
                status,
                state_name,
                assigned_worker,
                error,
                ..
            }) => {
                let now = tokio::time::Instant::now();
                if status.is_terminal() || now >= deadline {
                    let timed_out = if status.is_terminal() {
                        status == TaskStatus::TimedOut
                    } else {
                        true
                    };
                    let mut body = json!({
                        "task_id": task_id.to_string(),
                        "status": mcp_task_status_str(status),
                        "state": state_name,
                        "assigned_worker": assigned_worker,
                        "timed_out": timed_out,
                    });
                    if let Some(err_msg) = error {
                        body["error"] = Value::String(err_msg);
                    }
                    let tool_res = ToolCallResult::ok_json(&body);
                    return JsonRpcResponse::success(
                        id,
                        attach_related_task_meta(&tool_res, task_id),
                    );
                }
                let sleep_until = (now + Duration::from_millis(100)).min(deadline);
                tokio::select! {
                    biased;
                    _ = wait_for_cancel_true(&mut cancel_rx) => {
                        ctx.aborted_by_cancel = true;
                        return JsonRpcResponse::error(
                            id,
                            INTERNAL_ERROR,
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
                    INTERNAL_ERROR,
                    format!("Unexpected Master response: {other:?}"),
                    None,
                );
            }
            Err(e) => return JsonRpcResponse::error(id, INTERNAL_ERROR, e, None),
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
        Ok(ClientResponse::TaskCancelled {
            task_id,
            success: true,
        }) => JsonRpcResponse::success(
            id,
            json!({
                "taskId": task_id.to_string(),
                "status": "cancelled",
                "statusMessage": format!("Task {task_id} cancelled"),
            }),
        ),
        Ok(ClientResponse::TaskCancelled {
            task_id,
            success: false,
        }) => match state
            .request(&ClientMessage::GetTaskStatus { task_id })
            .await
        {
            Ok(ClientResponse::TaskStatusInfo {
                task_id,
                status,
                state_name,
                error,
                ..
            }) => JsonRpcResponse::success(
                id,
                json!({
                    "taskId": task_id.to_string(),
                    "status": mcp_task_status_str(status),
                    "statusMessage": error.unwrap_or_else(|| {
                        format!("Task {task_id} could not be cancelled (state: {state_name})")
                    }),
                    "state": state_name,
                }),
            ),
            Ok(ClientResponse::Error { message }) => {
                JsonRpcResponse::error(id, INVALID_PARAMS, message, None)
            }
            _ => JsonRpcResponse::success(
                id,
                json!({
                    "taskId": task_id.to_string(),
                    "status": "completed",
                    "statusMessage": format!(
                        "Task {task_id} could not be cancelled (already terminal or not found)"
                    ),
                }),
            ),
        },
        Ok(ClientResponse::Error { message }) => {
            JsonRpcResponse::error(id, INVALID_PARAMS, message, None)
        }
        Ok(other) => JsonRpcResponse::error(
            id,
            INTERNAL_ERROR,
            format!("Unexpected Master response: {other:?}"),
            None,
        ),
        Err(e) => JsonRpcResponse::error(id, INTERNAL_ERROR, e, None),
    }
}

/// Handles MCP `2026-07-28` `tasks/list`.
///
/// Lists task IDs tracked in `McpState` for the current MCP session (bounded by `McpState`'s
/// eviction cap; never scans unbounded global master history).
pub(crate) async fn handle_tasks_list(
    state: &McpState,
    id: Option<Value>,
    params: Option<&Value>,
) -> JsonRpcResponse {
    if let Some(p) = params {
        if !p.is_null() && !p.is_object() {
            return JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                "Request 'params' must be a JSON object",
                None,
            );
        }
    }
    let ids = state.list_submitted_task_ids().await;
    let mut tasks_out = Vec::with_capacity(ids.len());
    for task_id in ids {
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
                tasks_out.push(json!({
                    "taskId": task_id.to_string(),
                    "status": mcp_task_status_str(status),
                    "statusMessage": error.unwrap_or_else(|| format!("Task state: {state_name}")),
                    "state": state_name,
                }));
            }
            Ok(ClientResponse::Error { .. }) => {
                // Task aged out of master retention; omit from active listing.
            }
            Ok(other) => {
                return JsonRpcResponse::error(
                    id,
                    INTERNAL_ERROR,
                    format!("Unexpected Master response: {other:?}"),
                    None,
                );
            }
            Err(e) => return JsonRpcResponse::error(id, INTERNAL_ERROR, e, None),
        }
    }
    JsonRpcResponse::success(id, json!({ "tasks": tasks_out }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::protocol::{MessageTransport, PROTOCOL_VERSION_MIN_COMPATIBLE};
    use rusty_grid_core::task::TaskResult;
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Mutex;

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

    #[test]
    fn negotiate_initialize_result_handles_versions_and_tasks_capability() {
        let v26 = negotiate_initialize_result(Some(&json!({
            "protocolVersion": "2026-07-28",
            "capabilities": { "tasks": {} }
        })));
        assert_eq!(v26["protocolVersion"], "2026-07-28");
        assert!(v26["capabilities"].get("tasks").is_some());
        assert_eq!(
            v26["capabilities"]["tasks"]["requests"]["tools"]["call"],
            json!({})
        );

        for fallback_params in [
            None,
            Some(json!({"protocolVersion": "2024-11-05", "capabilities": { "tasks": {} }})),
            Some(json!({"protocolVersion": "2026-07-28", "capabilities": { "tools": {} }})),
            Some(json!({"protocolVersion": "2026-07-28", "capabilities": { "tasks": null }})),
            Some(json!({"protocolVersion": "2026-07-28", "capabilities": { "tasks": false }})),
            Some(json!({"protocolVersion": "2099-01-01", "capabilities": { "tasks": {} }})),
        ] {
            let res = negotiate_initialize_result(fallback_params.as_ref());
            assert_eq!(res["protocolVersion"], "2024-11-05", "{fallback_params:?}");
            assert_eq!(res["capabilities"], json!({ "tools": {} }));
        }
    }

    #[test]
    fn mcp_task_status_str_maps_all_task_statuses() {
        assert_eq!(mcp_task_status_str(TaskStatus::Queued), "working");
        assert_eq!(mcp_task_status_str(TaskStatus::Assigned), "working");
        assert_eq!(mcp_task_status_str(TaskStatus::Running), "working");
        assert_eq!(mcp_task_status_str(TaskStatus::Retried), "working");
        assert_eq!(mcp_task_status_str(TaskStatus::Completed), "completed");
        assert_eq!(mcp_task_status_str(TaskStatus::Failed), "failed");
        assert_eq!(mcp_task_status_str(TaskStatus::TimedOut), "failed");
        assert_eq!(mcp_task_status_str(TaskStatus::Cancelled), "cancelled");
    }

    #[test]
    fn validate_wait_ms_enforces_q55_bounds() {
        assert!(validate_wait_ms(0).is_err());
        assert_eq!(validate_wait_ms(1).unwrap(), 1);
        assert_eq!(validate_wait_ms(DEFAULT_Q55_WAIT_MS).unwrap(), 30_000);
        assert_eq!(validate_wait_ms(MAX_Q55_WAIT_MS).unwrap(), 120_000);
        assert!(validate_wait_ms(MAX_Q55_WAIT_MS + 1).is_err());
    }

    #[tokio::test]
    async fn handle_tasks_result_returns_promptly_on_terminal_cancelled_with_closed_cancel_rx() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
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
        assert!(parsed.get("tail").is_none());
    }

    #[tokio::test]
    async fn handle_tasks_result_applies_saved_max_output_bytes_from_submit() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req, ClientMessage::GetTaskResult { .. }));
            let result = TaskResult::success(Uuid::new_v4(), task_id, "A".repeat(2048), 10, false);
            transport
                .send_msg(&ClientResponse::TaskCompleted { task_id, result })
                .await
                .unwrap();
        });

        let state = McpState::new(addr, None);
        state
            .record_submitted_with_options(task_id, std::time::Instant::now(), None, Some(128))
            .await;
        let mut ctx = ToolCallContext::default();
        let params = json!({ "taskId": task_id.to_string(), "wait_ms": 5000 });
        let resp = handle_tasks_result(&state, Some(json!(8)), Some(&params), &mut ctx).await;
        server.await.unwrap();

        let result = resp.result.expect("expected success response");
        let text = result["content"][0]["text"].as_str().unwrap();
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["stdout_truncated"], true);
        assert!(body["stdout"].as_str().unwrap().len() <= 160);
    }

    #[tokio::test]
    async fn handle_tasks_cancel_reports_true_terminal_status_and_rejects_unknown_task() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let failed_tid = TaskId(Uuid::new_v4());
        let missing_tid = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            for _ in 0..4 {
                match transport.recv_msg::<ClientMessage>().await.unwrap() {
                    Some(ClientMessage::CancelTask { task_id }) => {
                        transport
                            .send_msg(&ClientResponse::TaskCancelled {
                                task_id,
                                success: false,
                            })
                            .await
                            .unwrap();
                    }
                    Some(ClientMessage::GetTaskStatus { task_id }) if task_id == failed_tid => {
                        transport
                            .send_msg(&ClientResponse::TaskStatusInfo {
                                task_id,
                                status: TaskStatus::Failed,
                                state_name: "failed".to_string(),
                                assigned_worker: None,
                                error: Some("exit 1".to_string()),
                            })
                            .await
                            .unwrap();
                    }
                    Some(ClientMessage::GetTaskStatus { task_id }) if task_id == missing_tid => {
                        transport
                            .send_msg(&ClientResponse::Error {
                                message: format!("Task {task_id} not found"),
                            })
                            .await
                            .unwrap();
                    }
                    other => panic!("unexpected client message: {other:?}"),
                }
            }
        });

        let state = McpState::new(addr, None);
        let failed_resp = handle_tasks_cancel(
            &state,
            Some(json!(1)),
            Some(&json!({ "taskId": failed_tid.to_string() })),
        )
        .await;
        assert_eq!(failed_resp.result.unwrap()["status"], "failed");

        let missing_resp = handle_tasks_cancel(
            &state,
            Some(json!(2)),
            Some(&json!({ "taskId": missing_tid.to_string() })),
        )
        .await;
        assert_eq!(missing_resp.error.unwrap().code, INVALID_PARAMS);
        server.await.unwrap();
    }
}
