//! MCP stdio JSON-RPC 2.0 server loop, notification dispatch, and graceful shutdown.

use std::collections::{HashMap, VecDeque};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinSet;

use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::TaskId;

use super::{
    available_tools, call_tool_with_context, parse_request_line, parse_tool_call, tasks,
    JsonRpcRequest, JsonRpcResponse, McpState, ToolCallContext, INTERNAL_ERROR, INVALID_PARAMS,
    INVALID_REQUEST, MCP_PROTOCOL_VERSION, MCP_SERVER_VERSION, METHOD_NOT_FOUND,
};

struct InFlightCall {
    cancel_tx: watch::Sender<bool>,
    client_cancelled: Arc<std::sync::atomic::AtomicBool>,
    submitted_task_id: Arc<Mutex<Option<TaskId>>>,
}

struct StdioDispatcher {
    state: Arc<McpState>,
    out_tx: mpsc::UnboundedSender<String>,
    in_flight: Arc<Mutex<HashMap<String, InFlightCall>>>,
    completed_submits: Arc<Mutex<VecDeque<(String, TaskId)>>>,
    active_cancels: Arc<Mutex<HashMap<u64, watch::Sender<bool>>>>,
    next_call_seq: u64,
    call_tasks: JoinSet<()>,
}

fn request_id_key(id: &Value) -> Option<String> {
    if id.is_null() {
        None
    } else {
        serde_json::to_string(id).ok()
    }
}

fn extract_progress_token(params: &Value, arguments: &Value) -> Option<Value> {
    params
        .get("_meta")
        .and_then(|m| m.get("progressToken"))
        .or_else(|| params.get("progressToken"))
        .or_else(|| arguments.get("_meta").and_then(|m| m.get("progressToken")))
        .or_else(|| arguments.get("progressToken"))
        .filter(|v| !v.is_null())
        .cloned()
}

fn send_response_line(out_tx: &mpsc::UnboundedSender<String>, response: &JsonRpcResponse) {
    if let Ok(serialized) = serde_json::to_string(response) {
        let _ = out_tx.send(serialized);
    }
}

pub(super) async fn run_stdio_server(state: Arc<McpState>) -> ExitCode {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin).lines();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

    let writer_handle = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            let _ = stdout.write_all(line.as_bytes()).await;
            let _ = stdout.write_all(b"\n").await;
            let _ = stdout.flush().await;
        }
    });

    let mut dispatcher = StdioDispatcher {
        state,
        out_tx,
        in_flight: Arc::new(Mutex::new(HashMap::new())),
        completed_submits: Arc::new(Mutex::new(VecDeque::new())),
        active_cancels: Arc::new(Mutex::new(HashMap::new())),
        next_call_seq: 1u64,
        call_tasks: JoinSet::new(),
    };

    eprintln!(
        "[mcp] OxideSwarm MCP Server v{} initialized (protocol: {}). Waiting for client frames on stdio...",
        MCP_SERVER_VERSION, MCP_PROTOCOL_VERSION
    );

    loop {
        while dispatcher.call_tasks.try_join_next().is_some() {}

        let line = tokio::select! {
            line_res = reader.next_line() => {
                match line_res {
                    Ok(Some(line)) => line,
                    _ => break,
                }
            }
            Some(_) = dispatcher.call_tasks.join_next(), if !dispatcher.call_tasks.is_empty() => {
                continue;
            }
        };

        let JsonRpcRequest {
            id, method, params, ..
        } = match parse_request_line(&line) {
            Ok(Some(request)) => request,
            Ok(None) => continue,
            Err(err_resp) => {
                send_response_line(&dispatcher.out_tx, &err_resp);
                continue;
            }
        };

        if id.is_none() {
            dispatcher.handle_notification(&method, params).await;
            // Drop messages without an id silently (JSON-RPC 2.0 notifications).
            continue;
        }

        if method != "notifications/cancelled" {
            if let Some(key) = id.as_ref().and_then(request_id_key) {
                dispatcher
                    .completed_submits
                    .lock()
                    .await
                    .retain(|(k, _)| k != &key);
            }
        }

        dispatcher.handle_request(id, &method, params).await;
    }

    shutdown_stdio(dispatcher, writer_handle).await
}

impl StdioDispatcher {
    async fn handle_notification(&self, method: &str, params: Option<Value>) {
        match method {
            "notifications/initialized" => {
                eprintln!("[mcp] Client handshake completed: notifications/initialized received");
            }
            "notifications/cancelled" => {
                let params = params.unwrap_or(Value::Null);
                if let Some(req_id) = params.get("requestId").or_else(|| params.get("id")) {
                    if let Some(key) = request_id_key(req_id) {
                        let maybe_tid = {
                            let guard = self.in_flight.lock().await;
                            if let Some(call) = guard.get(&key) {
                                call.client_cancelled
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                let _ = call.cancel_tx.send(true);
                                Some(Arc::clone(&call.submitted_task_id))
                            } else {
                                None
                            }
                        };
                        let (task_to_cancel, was_in_flight) = if let Some(tid_mutex) = maybe_tid {
                            (*tid_mutex.lock().await, true)
                        } else {
                            let mut guard = self.completed_submits.lock().await;
                            let tid = guard
                                .iter()
                                .rposition(|(k, _)| k == &key)
                                .and_then(|pos| guard.remove(pos))
                                .map(|(_, tid)| tid);
                            (tid, false)
                        };
                        if let Some(task_id) = task_to_cancel {
                            let state_clone = Arc::clone(&self.state);
                            tokio::spawn(async move {
                                crate::connect::with_client_relay_url(
                                    state_clone.relay_url.clone(),
                                    async move {
                                        if !was_in_flight {
                                            // Post-reply cancel (design 0030): only cancel if the task is
                                            // still non-terminal on the master.
                                            let is_active = matches!(
                                                state_clone
                                                    .request(&ClientMessage::GetTaskStatus {
                                                        task_id
                                                    })
                                                    .await,
                                                Ok(ClientResponse::TaskStatusInfo {
                                                    status,
                                                    ..
                                                }) if !status.is_terminal()
                                            );
                                            if !is_active {
                                                return;
                                            }
                                        }
                                        let _ = state_clone
                                            .request(&ClientMessage::CancelTask { task_id })
                                            .await;
                                    },
                                )
                                .await;
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    async fn handle_request(&mut self, id: Option<Value>, method: &str, params: Option<Value>) {
        match method {
            "initialize" => {
                let resp = JsonRpcResponse::success(
                    id,
                    tasks::negotiate_initialize_result(params.as_ref()),
                );
                send_response_line(&self.out_tx, &resp);
            }
            "ping" => {
                let resp = JsonRpcResponse::success(id, json!({}));
                send_response_line(&self.out_tx, &resp);
            }
            "tools/list" => {
                let tools = available_tools();
                let resp = JsonRpcResponse::success(id, json!({ "tools": tools }));
                send_response_line(&self.out_tx, &resp);
            }
            "tasks/get" => {
                let state_clone = Arc::clone(&self.state);
                let out_tx_clone = self.out_tx.clone();
                self.call_tasks.spawn(async move {
                    let resp = crate::connect::with_client_relay_url(
                        state_clone.relay_url.clone(),
                        tasks::handle_tasks_get(&state_clone, id, params.as_ref()),
                    )
                    .await;
                    send_response_line(&out_tx_clone, &resp);
                });
            }
            "tasks/result" => self.spawn_tasks_result(id, params).await,
            "tasks/cancel" => {
                let state_clone = Arc::clone(&self.state);
                let out_tx_clone = self.out_tx.clone();
                self.call_tasks.spawn(async move {
                    let resp = crate::connect::with_client_relay_url(
                        state_clone.relay_url.clone(),
                        tasks::handle_tasks_cancel(&state_clone, id, params.as_ref()),
                    )
                    .await;
                    send_response_line(&out_tx_clone, &resp);
                });
            }
            "tasks/list" => {
                let state_clone = Arc::clone(&self.state);
                let out_tx_clone = self.out_tx.clone();
                self.call_tasks.spawn(async move {
                    let resp = crate::connect::with_client_relay_url(
                        state_clone.relay_url.clone(),
                        tasks::handle_tasks_list(&state_clone, id, params.as_ref()),
                    )
                    .await;
                    send_response_line(&out_tx_clone, &resp);
                });
            }
            "tools/call" => self.spawn_tools_call(id, params).await,
            other => {
                // Unknown method
                let resp = JsonRpcResponse::error(
                    id,
                    METHOD_NOT_FOUND,
                    format!("Method not found: '{other}'"),
                    None,
                );
                send_response_line(&self.out_tx, &resp);
            }
        }
    }

    async fn spawn_tasks_result(&mut self, id: Option<Value>, params: Option<Value>) {
        let id_key = id.as_ref().and_then(request_id_key);
        if let Some(ref key) = id_key {
            let guard = self.in_flight.lock().await;
            if guard.contains_key(key) {
                drop(guard);
                let resp = JsonRpcResponse::error(
                    id,
                    INVALID_REQUEST,
                    format!("Duplicate in-flight request id: {key}"),
                    None,
                );
                send_response_line(&self.out_tx, &resp);
                return;
            }
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let submitted_task_id = Arc::new(Mutex::new(None));
        let call_seq = self.next_call_seq;
        self.next_call_seq = self.next_call_seq.wrapping_add(1);
        self.active_cancels
            .lock()
            .await
            .insert(call_seq, cancel_tx.clone());
        if let Some(ref key) = id_key {
            self.in_flight.lock().await.insert(
                key.clone(),
                InFlightCall {
                    cancel_tx: cancel_tx.clone(),
                    client_cancelled: Arc::clone(&client_cancelled),
                    submitted_task_id: Arc::clone(&submitted_task_id),
                },
            );
        }
        let mut ctx = ToolCallContext {
            cancel_tx,
            cancel_rx,
            client_cancelled,
            aborted_by_cancel: false,
            submitted_task_id,
            progress_token: None,
            out_tx: Some(self.out_tx.clone()),
        };
        let state_clone = Arc::clone(&self.state);
        let in_flight_clone = Arc::clone(&self.in_flight);
        let active_cancels_clone = Arc::clone(&self.active_cancels);
        let out_tx_clone = self.out_tx.clone();
        self.call_tasks.spawn(async move {
            let resp = crate::connect::with_client_relay_url(
                state_clone.relay_url.clone(),
                tasks::handle_tasks_result(&state_clone, id, params.as_ref(), &mut ctx),
            )
            .await;
            active_cancels_clone.lock().await.remove(&call_seq);
            if let Some(ref key) = id_key {
                in_flight_clone.lock().await.remove(key);
            }
            if ctx.is_client_cancelled() || ctx.aborted_by_cancel {
                return;
            }
            send_response_line(&out_tx_clone, &resp);
        });
    }

    async fn spawn_tools_call(&mut self, id: Option<Value>, params: Option<Value>) {
        let params = params.unwrap_or(Value::Null);
        let task_augmented = match params.get("task") {
            None | Some(Value::Null) => false,
            Some(Value::Object(_)) => true,
            Some(_) => {
                let resp = JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    "tools/call 'task' parameter must be a JSON object",
                    None,
                );
                send_response_line(&self.out_tx, &resp);
                return;
            }
        };
        let (name, mut arguments) = match parse_tool_call(&id, &params) {
            Ok(call) => call,
            Err(resp) => {
                send_response_line(&self.out_tx, &resp);
                return;
            }
        };
        if task_augmented {
            if name != "submit" {
                let resp = JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    format!(
                        "Task-augmented tools/call is only supported for 'submit', not '{name}'"
                    ),
                    None,
                );
                send_response_line(&self.out_tx, &resp);
                return;
            }
            let has_multi = arguments.get("matrix").is_some_and(|v| !v.is_null())
                || arguments.get("verify").is_some_and(|v| !v.is_null());
            if has_multi {
                let resp = JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    "Task-augmented tools/call for 'submit' does not support 'matrix' or 'verify'",
                    None,
                );
                send_response_line(&self.out_tx, &resp);
                return;
            }
            if let Some(obj) = arguments.as_object_mut() {
                obj.insert("wait".to_string(), Value::Bool(false));
                obj.remove("wait_ms");
            }
        }

        let id_key = id.as_ref().and_then(request_id_key);
        if let Some(ref key) = id_key {
            let guard = self.in_flight.lock().await;
            if guard.contains_key(key) {
                drop(guard);
                let resp = JsonRpcResponse::error(
                    id,
                    INVALID_REQUEST,
                    format!("Duplicate in-flight request id: {key}"),
                    None,
                );
                send_response_line(&self.out_tx, &resp);
                return;
            }
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let submitted_task_id = Arc::new(Mutex::new(None));
        let call_seq = self.next_call_seq;
        self.next_call_seq = self.next_call_seq.wrapping_add(1);
        self.active_cancels
            .lock()
            .await
            .insert(call_seq, cancel_tx.clone());

        if let Some(ref key) = id_key {
            self.in_flight.lock().await.insert(
                key.clone(),
                InFlightCall {
                    cancel_tx: cancel_tx.clone(),
                    client_cancelled: Arc::clone(&client_cancelled),
                    submitted_task_id: Arc::clone(&submitted_task_id),
                },
            );
        }

        let progress_token = extract_progress_token(&params, &arguments);
        let mut ctx = ToolCallContext {
            cancel_tx,
            cancel_rx,
            client_cancelled,
            aborted_by_cancel: false,
            submitted_task_id,
            progress_token,
            out_tx: Some(self.out_tx.clone()),
        };
        let state_clone = Arc::clone(&self.state);
        let in_flight_clone = Arc::clone(&self.in_flight);
        let completed_submits_clone = Arc::clone(&self.completed_submits);
        let active_cancels_clone = Arc::clone(&self.active_cancels);
        let out_tx_clone = self.out_tx.clone();

        self.call_tasks.spawn(async move {
            let tool_result = crate::connect::with_client_relay_url(
                state_clone.relay_url.clone(),
                call_tool_with_context(&state_clone, &name, &arguments, &mut ctx),
            )
            .await;
            active_cancels_clone.lock().await.remove(&call_seq);
            if let Some(ref key) = id_key {
                if !ctx.is_client_cancelled() && !ctx.aborted_by_cancel {
                    if let Some(tid) = *ctx.submitted_task_id.lock().await {
                        let mut guard = completed_submits_clone.lock().await;
                        guard.retain(|(k, _)| k != key);
                        if guard.len() >= 256 {
                            guard.pop_front();
                        }
                        guard.push_back((key.clone(), tid));
                    }
                }
                in_flight_clone.lock().await.remove(key);
            }
            if ctx.is_client_cancelled() || ctx.aborted_by_cancel {
                return;
            }
            let resp = if task_augmented && name == "submit" && !tool_result.is_error {
                if let Some(tid) = *ctx.submitted_task_id.lock().await {
                    JsonRpcResponse::success(id, tasks::create_task_result(tid))
                } else {
                    match serde_json::to_value(&tool_result) {
                        Ok(val) => JsonRpcResponse::success(id, val),
                        Err(e) => JsonRpcResponse::error(
                            id,
                            INTERNAL_ERROR,
                            format!("Serialization error: {e}"),
                            None,
                        ),
                    }
                }
            } else {
                match serde_json::to_value(&tool_result) {
                    Ok(val) => JsonRpcResponse::success(id, val),
                    Err(e) => JsonRpcResponse::error(
                        id,
                        INTERNAL_ERROR,
                        format!("Serialization error: {e}"),
                        None,
                    ),
                }
            };
            send_response_line(&out_tx_clone, &resp);
        });
    }
}

async fn shutdown_stdio(
    mut dispatcher: StdioDispatcher,
    writer_handle: tokio::task::JoinHandle<()>,
) -> ExitCode {
    // Give in-flight calls (such as piped one-shot `doctor` or short `submit {wait: true}` calls)
    // a 4s grace window to finish naturally and emit their JSON-RPC replies, then cancel any
    // remaining long-running waits and bound cleanup to 500ms before aborting.
    let grace_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while !dispatcher.call_tasks.is_empty() {
        match tokio::time::timeout_at(grace_deadline, dispatcher.call_tasks.join_next()).await {
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    if !dispatcher.call_tasks.is_empty() {
        {
            let cancels = dispatcher.active_cancels.lock().await;
            for tx in cancels.values() {
                let _ = tx.send(true);
            }
        }
        let abort_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while !dispatcher.call_tasks.is_empty() {
            match tokio::time::timeout_at(abort_deadline, dispatcher.call_tasks.join_next()).await {
                Ok(Some(_)) => continue,
                _ => {
                    dispatcher.call_tasks.abort_all();
                    while dispatcher.call_tasks.join_next().await.is_some() {}
                    break;
                }
            }
        }
    }
    drop(dispatcher.out_tx);
    let _ = writer_handle.await;
    dispatcher.state.close().await;

    eprintln!("[mcp] Stdio stream closed, exiting cleanly");
    ExitCode::SUCCESS
}
