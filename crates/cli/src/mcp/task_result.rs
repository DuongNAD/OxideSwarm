//! MCP `task_result` tool implementation, split out of `mcp.rs` (design 0080, MAINT-2).

use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::TaskId;

use super::submit::{format_completed_task_result_with_start, prepare_mcp_output_dir_in_dir};
use super::{
    check_opt_bool, check_opt_str, check_opt_u64, McpState, ToolCallContext, ToolCallResult,
};

const TRANSPORT_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

struct LastKnownStatus {
    task_id: TaskId,
    status: rusty_grid_core::task::TaskStatus,
    state_name: String,
    assigned_worker: Option<Uuid>,
    error: Option<String>,
}

fn timeout_status_result(task_id: TaskId, last: Option<&LastKnownStatus>) -> ToolCallResult {
    match last {
        Some(known) => ToolCallResult::ok_json(&json!({
            "task_id": known.task_id.to_string(),
            "status": if known.status.is_terminal() {
                format!("{:?}", known.status)
            } else {
                "running".to_string()
            },
            "state": known.state_name,
            "assigned_worker": known.assigned_worker,
            "error": known.error,
            "timed_out": true,
        })),
        None => ToolCallResult::ok_json(&json!({
            "task_id": task_id.to_string(),
            "status": "Unknown",
            "state": "unknown",
            "timed_out": true,
        })),
    }
}

async fn wait_for_cancel(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

pub(super) async fn tool_task_result(
    state: &McpState,
    args: &Value,
    ctx: &mut ToolCallContext,
) -> ToolCallResult {
    let Some(obj) = args.as_object() else {
        return ToolCallResult::error("Tool 'arguments' must be a JSON object");
    };

    let task_id_str = match check_opt_str(obj, "task_id") {
        Ok(Some(s)) => s,
        Ok(None) => return ToolCallResult::error("Missing required property 'task_id'"),
        Err(e) => return ToolCallResult::error(e),
    };

    let task_uuid = match Uuid::parse_str(task_id_str) {
        Ok(u) => u,
        Err(e) => {
            return ToolCallResult::error(format!("Invalid task_id UUID '{task_id_str}': {e}"))
        }
    };
    let task_id = TaskId(task_uuid);

    let output_dir_opt = match check_opt_str(obj, "output_dir") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    if let Err(e) = check_opt_u64(obj, "max_output_bytes") {
        return ToolCallResult::error(e);
    }
    if let Err(e) = check_opt_bool(obj, "wait") {
        return ToolCallResult::error(e);
    }
    let explicit_wait_ms = match check_opt_u64(obj, "wait_ms") {
        Ok(Some(ms)) => match super::tasks::validate_wait_ms(ms) {
            Ok(valid) => Some(valid),
            Err(err) => return ToolCallResult::error(err),
        },
        Ok(None) => None,
        Err(e) => return ToolCallResult::error(e),
    };
    let wait_secs_opt = match check_opt_u64(obj, "wait_secs") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let timeout_secs_opt = match check_opt_u64(obj, "timeout_secs") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error(format!("Wait for task {task_id} cancelled"));
    }

    if let Some(out_dir_str) = output_dir_opt {
        let cwd = match std::env::current_dir() {
            Ok(dir) => dir,
            Err(e) => {
                return ToolCallResult::error(format!(
                    "Output directory error: cannot determine working directory: {e}"
                ))
            }
        };
        let out_dir_owned = out_dir_str.to_string();
        match tokio::task::spawn_blocking(move || {
            prepare_mcp_output_dir_in_dir(&cwd, &out_dir_owned)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return ToolCallResult::error(format!("Output directory error: {e}")),
            Err(e) => {
                return ToolCallResult::error(format!("Output directory preparation failed: {e}"))
            }
        }
    }

    let wait =
        explicit_wait_ms.is_some() || obj.get("wait").and_then(Value::as_bool).unwrap_or(false);
    let wait_duration = if let Some(ms) = explicit_wait_ms {
        Duration::from_millis(ms)
    } else if let Some(secs) = wait_secs_opt.or(timeout_secs_opt) {
        Duration::from_secs(secs)
    } else {
        Duration::from_millis(super::tasks::DEFAULT_Q55_WAIT_MS)
    };

    if wait && !wait_duration.is_zero() {
        let mut cancel_rx = ctx.cancel_rx.clone();
        let resolve_res = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => {
                ctx.aborted_by_cancel = true;
                return ToolCallResult::error(format!("Wait for task {task_id} cancelled"));
            }
            res = state.resolve_target_addr() => res,
        };
        if let Err(e) = resolve_res {
            return ToolCallResult::error(e);
        }
        let deadline = crate::matrix::safe_deadline(wait_duration);
        let mut transport = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => {
                ctx.aborted_by_cancel = true;
                return ToolCallResult::error(format!("Wait for task {task_id} cancelled"));
            }
            res = state.connect_dedicated_until(deadline) => match res {
                Ok(t) => t,
                Err(e) => return ToolCallResult::error(e),
            },
        };
        let mut cancel_closed = false;
        let mut step = 0u64;
        let mut last_status: Option<LastKnownStatus> = None;

        let out = loop {
            if *cancel_rx.borrow() {
                ctx.aborted_by_cancel = true;
                break ToolCallResult::error(format!("Wait for task {task_id} cancelled"));
            }

            let msg = ClientMessage::GetTaskResult { task_id };
            let send_res = {
                let mut send_fut =
                    std::pin::pin!(tokio::time::timeout_at(deadline, transport.send_msg(&msg)));
                loop {
                    tokio::select! {
                        biased;
                        res = cancel_rx.changed(), if !cancel_closed => {
                            if res.is_err() {
                                cancel_closed = true;
                                continue;
                            }
                            if *cancel_rx.borrow() {
                                ctx.aborted_by_cancel = true;
                                break Err(None);
                            }
                        }
                        res = &mut send_fut => {
                            break match res {
                                Ok(inner) => Ok(inner),
                                Err(_) => Err(Some(())),
                            };
                        }
                    }
                }
            };
            match send_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    break ToolCallResult::error(format!("Failed to query task result: {e}"))
                }
                Err(None) => {
                    break ToolCallResult::error(format!("Wait for task {task_id} cancelled"))
                }
                Err(Some(())) => break timeout_status_result(task_id, last_status.as_ref()),
            }

            let recv_res = {
                let mut recv_fut = std::pin::pin!(tokio::time::timeout_at(
                    deadline,
                    transport.recv_msg::<ClientResponse>()
                ));
                loop {
                    tokio::select! {
                        biased;
                        res = cancel_rx.changed(), if !cancel_closed => {
                            if res.is_err() {
                                cancel_closed = true;
                                continue;
                            }
                            if *cancel_rx.borrow() {
                                ctx.aborted_by_cancel = true;
                                break Err(None);
                            }
                        }
                        res = &mut recv_fut => {
                            break match res {
                                Ok(inner) => Ok(inner),
                                Err(_) => Err(Some(())),
                            };
                        }
                    }
                }
            };

            let resp = match recv_res {
                Ok(r) => r,
                Err(None) => {
                    break ToolCallResult::error(format!("Wait for task {task_id} cancelled"))
                }
                Err(Some(())) => break timeout_status_result(task_id, last_status.as_ref()),
            };

            match resp {
                Ok(Some(ClientResponse::TaskCompleted { result, .. })) => {
                    ctx.send_progress(
                        step + 1,
                        Some(step + 1),
                        format!("Task {task_id} completed"),
                    );
                    let started_at = state.submitted_at(task_id).await;
                    break format_completed_task_result_with_start(
                        state, &result, args, None, started_at,
                    )
                    .await;
                }
                Ok(Some(ClientResponse::TaskStatusInfo {
                    task_id: tid,
                    status,
                    state_name,
                    assigned_worker,
                    error,
                })) => {
                    if status.is_terminal() {
                        break ToolCallResult::ok_json(&json!({
                            "task_id": tid.to_string(),
                            "status": format!("{:?}", status),
                            "state": state_name,
                            "assigned_worker": assigned_worker,
                            "error": error,
                            "timed_out": status == rusty_grid_core::task::TaskStatus::TimedOut,
                        }));
                    }
                    let state_for_progress = state_name.clone();
                    last_status = Some(LastKnownStatus {
                        task_id: tid,
                        status,
                        state_name,
                        assigned_worker,
                        error,
                    });
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        break timeout_status_result(task_id, last_status.as_ref());
                    }
                    step = step.saturating_add(1);
                    ctx.send_progress(
                        step,
                        None,
                        format!("Task {task_id} state: {state_for_progress}"),
                    );
                    let sleep_until = (now + Duration::from_millis(150)).min(deadline);
                    tokio::select! {
                        biased;
                        res = cancel_rx.changed(), if !cancel_closed => {
                            if res.is_err() {
                                cancel_closed = true;
                            } else if *cancel_rx.borrow() {
                                ctx.aborted_by_cancel = true;
                                break ToolCallResult::error(format!("Wait for task {task_id} cancelled"));
                            }
                        }
                        _ = tokio::time::sleep_until(sleep_until) => {
                            if tokio::time::Instant::now() >= deadline {
                                break timeout_status_result(task_id, last_status.as_ref());
                            }
                        }
                    }
                }
                Ok(Some(ClientResponse::Error { message })) => {
                    break ToolCallResult::error(message)
                }
                Ok(Some(other)) => {
                    break ToolCallResult::error(format!("Unexpected Master response: {other:?}"))
                }
                Ok(None) => {
                    break ToolCallResult::error(
                        "Master closed connection while polling task result",
                    )
                }
                Err(e) => break ToolCallResult::error(format!("Communication error: {e}")),
            }
        };
        let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, transport.close()).await;
        out
    } else {
        match state
            .request(&ClientMessage::GetTaskResult { task_id })
            .await
        {
            Ok(ClientResponse::TaskCompleted { result, .. }) => {
                let started_at = state.submitted_at(task_id).await;
                format_completed_task_result_with_start(state, &result, args, None, started_at)
                    .await
            }
            Ok(ClientResponse::TaskStatusInfo {
                task_id,
                status,
                state_name,
                assigned_worker,
                error,
            }) => ToolCallResult::ok_json(&json!({
                "task_id": task_id.to_string(),
                "status": format!("{:?}", status),
                "state": state_name,
                "assigned_worker": assigned_worker,
                "error": error,
            })),
            Ok(ClientResponse::Error { message }) => ToolCallResult::error(message),
            Ok(other) => ToolCallResult::error(format!("Unexpected Master response: {other:?}")),
            Err(e) => ToolCallResult::error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::cluster_auth::{server_handshake, ClusterSecret};
    use rusty_grid_core::protocol::{
        EndpointRole, MessageTransport, PROTOCOL_VERSION_MIN_COMPATIBLE,
    };
    use rusty_grid_core::task::TaskStatus;

    #[tokio::test]
    async fn tool_task_result_wait_returns_immediately_on_terminal_status_info() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let secret = ClusterSecret::generate().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_tid = TaskId::new();
        let srv_secret = secret.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(stream);
            let session_key = server_handshake(&mut transport, &srv_secret).await.unwrap();
            transport.enable_encryption(&session_key, EndpointRole::Server);

            loop {
                match transport.recv_msg::<ClientMessage>().await.unwrap() {
                    Some(ClientMessage::Hello) => {
                        transport
                            .send_msg(&ClientResponse::Hello {
                                min_compatible_version: PROTOCOL_VERSION_MIN_COMPATIBLE,
                            })
                            .await
                            .unwrap();
                    }
                    Some(ClientMessage::GetTaskResult { task_id }) => {
                        transport
                            .send_msg(&ClientResponse::TaskStatusInfo {
                                task_id,
                                status: TaskStatus::Cancelled,
                                state_name: "cancelled".to_string(),
                                assigned_worker: None,
                                error: Some("cancelled by user".to_string()),
                            })
                            .await
                            .unwrap();
                    }
                    _ => break,
                }
            }
        });

        let state = McpState::new(addr.to_string(), Some(secret));
        let mut ctx = ToolCallContext::default();
        let args = json!({
            "task_id": expected_tid.to_string(),
            "wait": true,
            "wait_secs": 30,
        });

        let res = tokio::time::timeout(
            Duration::from_secs(3),
            tool_task_result(&state, &args, &mut ctx),
        )
        .await
        .expect("tool_task_result(wait=true) must return promptly on terminal TaskStatusInfo instead of polling until wait_secs");
        server.abort();

        assert!(!res.is_error, "unexpected error result: {res:?}");
        let crate::mcp::ToolContent::Text { text } = &res.content[0];
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["status"], "Cancelled");
        assert_eq!(body["state"], "cancelled");
        assert_eq!(body["timed_out"], false);
        assert_eq!(body["error"], "cancelled by user");
    }

    #[tokio::test]
    async fn test110_lock_read_async_excludes_concurrent_wire_codec_mutation() {
        // Reproduces the CI race between a writer setting `RUSTY_GRID_WIRE_CODEC=xml` under
        // `test_env_lock::lock_async()` and an MCP/client test resolving the wire codec under
        // `test_env_lock::lock_read_async()` (`TEST-110`).
        for _ in 0..20 {
            let writer = tokio::spawn(async {
                let _write = crate::test_env_lock::lock_async().await;
                let _xml = crate::test_env_lock::ScopedEnvVar::set("RUSTY_GRID_WIRE_CODEC", "xml");
                tokio::task::yield_now().await;
            });
            let reader_a = tokio::spawn(async {
                let _read = crate::test_env_lock::lock_read_async().await;
                let codec = crate::connect::resolve_client_wire_codec();
                assert!(
                    codec.is_ok(),
                    "read-locked caller must never observe transient invalid RUSTY_GRID_WIRE_CODEC=xml: {codec:?}"
                );
            });
            let reader_b = tokio::spawn(async {
                let _read = crate::test_env_lock::lock_read_async().await;
                let codec = crate::connect::resolve_client_wire_codec();
                assert!(
                    codec.is_ok(),
                    "concurrent read-locked caller must never observe invalid RUSTY_GRID_WIRE_CODEC=xml: {codec:?}"
                );
            });
            let (w, a, b) = tokio::join!(writer, reader_a, reader_b);
            w.unwrap();
            a.unwrap();
            b.unwrap();
        }
    }

    #[tokio::test]
    async fn bug164_tool_task_result_rejects_non_object_and_wrong_arg_types_upfront() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();
        let valid_tid = Uuid::new_v4().to_string();

        for bad_root in [json!(123), json!([]), json!("abc")] {
            let res = tool_task_result(&state, &bad_root, &mut ctx).await;
            assert!(res.is_error, "non-object args must error");
            let crate::mcp::ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains("object"),
                "expected object error, got: {text}"
            );
        }

        for (field, args) in [
            ("task_id", json!({"task_id": 42})),
            ("output_dir", json!({"task_id": valid_tid, "output_dir": 7})),
            ("wait_ms", json!({"task_id": valid_tid, "wait_ms": "500"})),
            ("wait_ms", json!({"task_id": valid_tid, "wait_ms": -1})),
            ("wait", json!({"task_id": valid_tid, "wait": "true"})),
            (
                "wait_secs",
                json!({"task_id": valid_tid, "wait_secs": "10"}),
            ),
            (
                "timeout_secs",
                json!({"task_id": valid_tid, "timeout_secs": -5}),
            ),
            (
                "max_output_bytes",
                json!({"task_id": valid_tid, "max_output_bytes": "1024"}),
            ),
        ] {
            let res = tool_task_result(&state, &args, &mut ctx).await;
            assert!(res.is_error, "malformed {field} must error");
            let crate::mcp::ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains(field),
                "expected '{field}' error upfront, got: {text}"
            );
        }
    }

    #[tokio::test]
    async fn bug164_tool_task_result_wait_aborts_promptly_when_cancelled_during_connect() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Accept TCP connection and stall silently during protocol Hello handshake.
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let state = McpState::new(addr.to_string(), None);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut ctx = ToolCallContext {
            cancel_rx,
            ..ToolCallContext::default()
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = cancel_tx.send(true);
        });

        let args = json!({
            "task_id": TaskId::new().to_string(),
            "wait": true,
            "wait_secs": 30,
        });
        let res = tokio::time::timeout(
            Duration::from_secs(3),
            tool_task_result(&state, &args, &mut ctx),
        )
        .await
        .expect(
            "cancelled connect_dedicated_until must abort promptly instead of waiting wait_secs",
        );
        server.abort();

        assert!(res.is_error && ctx.aborted_by_cancel);
        let crate::mcp::ToolContent::Text { text } = &res.content[0];
        assert!(
            text.to_ascii_lowercase().contains("cancelled"),
            "expected cancellation error, got: {text}"
        );
    }

    #[tokio::test]
    async fn bug164_tool_task_result_wait_preserves_last_known_status_on_later_poll_timeout() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let worker_id = Uuid::new_v4();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(stream);
            let mut polls = 0u32;
            while let Ok(Some(msg)) = transport.recv_msg::<ClientMessage>().await {
                match msg {
                    ClientMessage::Hello => {
                        let _ = transport
                            .send_msg(&ClientResponse::Hello {
                                min_compatible_version: PROTOCOL_VERSION_MIN_COMPATIBLE,
                            })
                            .await;
                    }
                    ClientMessage::GetTaskResult { task_id } => {
                        polls += 1;
                        if polls == 1 {
                            let _ = transport
                                .send_msg(&ClientResponse::TaskStatusInfo {
                                    task_id,
                                    status: TaskStatus::Running,
                                    state_name: "running".to_string(),
                                    assigned_worker: Some(worker_id),
                                    error: None,
                                })
                                .await;
                        } else {
                            // Stall silently on the second poll so recv_msg hits deadline.
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });

        let state = McpState::new(addr.to_string(), None);
        let mut ctx = ToolCallContext::default();
        let args = json!({
            "task_id": TaskId::new().to_string(),
            "wait_ms": 350,
        });
        let res = tokio::time::timeout(
            Duration::from_secs(3),
            tool_task_result(&state, &args, &mut ctx),
        )
        .await
        .expect("poll timeout must return promptly at wait_ms");
        server.abort();

        assert!(
            !res.is_error,
            "timeout response must be structured JSON, got: {res:?}"
        );
        let crate::mcp::ToolContent::Text { text } = &res.content[0];
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["timed_out"], true);
        assert_eq!(body["status"], "running");
        assert_eq!(body["state"], "running");
        assert_eq!(body["assigned_worker"], worker_id.to_string());
    }
}
