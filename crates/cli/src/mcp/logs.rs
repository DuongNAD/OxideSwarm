//! MCP `task_logs` tool and live output tail excerpt helpers (`AX-3b`, design 0109 Part B,
//! protocol `12`).

use serde_json::{json, Value};
use uuid::Uuid;

use rusty_grid_core::protocol::{ClientMessage, ClientResponse, OutputStream};
use rusty_grid_core::task::{TaskId, TaskStatus};

use crate::cli_app::logs::{
    collect_task_output_snapshot, fetch_live_tail_excerpt, slice_tail_bytes, slice_tail_lines,
    OutputChunkItem, StreamingUtf8Decoder,
};

use super::submit::truncate_stream_for_llm;
use super::{McpState, ToolCallResult};

/// Maximum bytes in a running-task live output tail excerpt (`4 KiB`).
pub const DEFAULT_LIVE_TAIL_BYTES: usize = 4 * 1024;
/// Maximum lines in a running-task live output tail excerpt (`80` lines).
pub const DEFAULT_LIVE_TAIL_LINES: usize = 80;

/// Fetches a bounded (`4 KiB` / `80`-line) lossy UTF-8 live output tail excerpt for `task_id`.
pub(crate) async fn fetch_live_tail_for_task(state: &McpState, task_id: TaskId) -> String {
    let Ok(target_addr) = state.resolve_target_addr().await else {
        return String::new();
    };
    fetch_live_tail_excerpt(
        &target_addr,
        state.secret.as_ref(),
        task_id,
        DEFAULT_LIVE_TAIL_BYTES,
        DEFAULT_LIVE_TAIL_LINES,
    )
    .await
    .unwrap_or_default()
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
        .unwrap_or(DEFAULT_LIVE_TAIL_LINES);
    let tail_bytes = args
        .get("tail_bytes")
        .and_then(Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .unwrap_or(DEFAULT_LIVE_TAIL_BYTES);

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
    use tokio::net::{TcpListener, TcpStream};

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
    async fn tool_task_logs_surfaces_unreachable_master_and_rbac_errors() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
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
    async fn tool_task_logs_falls_back_to_result_when_live_streaming_requires_protocol_12() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
            let (s1, _) = listener.accept().await.unwrap();
            let mut t1 = MessageTransport::new(s1);
            accept_hello(&mut t1).await;
            let req1: ClientMessage = t1.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req1, ClientMessage::SubscribeTaskOutput { .. }));
            t1.send_msg(&ClientResponse::Error {
                message:
                    "SubscribeTaskOutput requires protocol version 12 or newer (peer sent v11)"
                        .to_string(),
            })
            .await
            .unwrap();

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
        assert!(!res.is_error, "v11 fallback should succeed, got {res:?}");
        let super::super::ToolContent::Text { text } = &res.content[0];
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["source"], "result");
        assert_eq!(body["stdout"], "fallback-stdout\n");
        assert_eq!(body["stderr"], "fallback-stderr\n");
        assert_eq!(body["terminal_status"], "Completed");
    }
}
