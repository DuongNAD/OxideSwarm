//! MCP `workers` tool implementation, split out of `mcp.rs` (design 0080, MAINT-2).

use serde_json::{json, Value};

use rusty_grid_core::placement::{
    listed_usable_vram_mb, listed_worker_id, normalize_arch, normalize_os, tag_value,
    ARCH_TAG_PREFIX, OS_TAG_PREFIX, STATE_TAG_PREFIX,
};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};

use super::{check_opt_bool, check_opt_str, McpState, ToolCallResult};

pub(super) async fn tool_workers(state: &McpState, args: &Value) -> ToolCallResult {
    let Some(obj) = args.as_object() else {
        return ToolCallResult::error("Tool 'arguments' must be a JSON object");
    };
    if let Err(e) = check_opt_bool(obj, "connected_only") {
        return ToolCallResult::error(e);
    }
    if let Err(e) = check_opt_bool(obj, "gpu_only") {
        return ToolCallResult::error(e);
    }
    let os_filter = match check_opt_str(obj, "os") {
        Ok(opt) => opt.map(|s| normalize_os(s.trim())),
        Err(e) => return ToolCallResult::error(e),
    };
    let arch_filter = match check_opt_str(obj, "arch") {
        Ok(opt) => opt.map(|s| normalize_arch(s.trim())),
        Err(e) => return ToolCallResult::error(e),
    };
    let connected_only = obj
        .get("connected_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let gpu_only = obj
        .get("gpu_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    match state.request(&ClientMessage::ListWorkers).await {
        Ok(ClientResponse::WorkerList { workers }) => {
            let filtered: Vec<Value> = workers
                .into_iter()
                .filter(|w| {
                    let is_connected = tag_value(&w.tags, STATE_TAG_PREFIX) != Some("disconnected");
                    if connected_only && !is_connected {
                        return false;
                    }
                    if gpu_only && !w.can_execute_gpu() {
                        return false;
                    }
                    if let Some(target_os) = &os_filter {
                        let w_os = tag_value(&w.tags, OS_TAG_PREFIX).map(normalize_os);
                        if w_os.as_deref() != Some(target_os.as_str()) {
                            return false;
                        }
                    }
                    if let Some(target_arch) = &arch_filter {
                        let w_arch = tag_value(&w.tags, ARCH_TAG_PREFIX).map(normalize_arch);
                        if w_arch.as_deref() != Some(target_arch.as_str()) {
                            return false;
                        }
                    }
                    true
                })
                .map(|w| {
                    let is_connected = tag_value(&w.tags, STATE_TAG_PREFIX) != Some("disconnected");
                    json!({
                        "name": w.name,
                        "id": listed_worker_id(&w),
                        "cpu_cores": w.cpu_cores,
                        "ram_mb": w.ram_mb,
                        "vram_mb": w.vram_mb,
                        "usable_vram_mb": listed_usable_vram_mb(&w.tags),
                        "has_gpu": w.has_gpu,
                        "is_simulated_gpu": w.is_simulated_gpu,
                        "gpu_device_name": w.gpu_device_name,
                        "tags": w.tags,
                        "connected": is_connected,
                    })
                })
                .collect();

            ToolCallResult::ok_json(&Value::Array(filtered))
        }
        Ok(ClientResponse::Error { message }) => ToolCallResult::error(message),
        Ok(other) => ToolCallResult::error(format!("Unexpected Master response: {other:?}")),
        Err(e) => ToolCallResult::error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::capabilities::WorkerCapabilities;
    use rusty_grid_core::protocol::{MessageTransport, PROTOCOL_VERSION_CURRENT};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[tokio::test]
    async fn bug144_tool_workers_rejects_non_object_and_wrong_arg_types() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);

        let non_obj = tool_workers(&state, &json!([])).await;
        assert!(non_obj.is_error, "non-object args must error");
        let crate::mcp::ToolContent::Text { text } = &non_obj.content[0];
        assert!(
            text.contains("object"),
            "expected object error, got: {text}"
        );

        for (field, args) in [
            ("connected_only", json!({"connected_only": "false"})),
            ("gpu_only", json!({"gpu_only": "yes"})),
            ("os", json!({"os": 123})),
            ("arch", json!({"arch": true})),
        ] {
            let res = tool_workers(&state, &args).await;
            assert!(res.is_error, "malformed {field} must error");
            let crate::mcp::ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains(field),
                "expected '{field}' validation error upfront, got: {text}"
            );
        }
    }

    #[tokio::test]
    async fn bug144_tool_workers_normalizes_os_arch_and_counts_simulated_gpu() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let workers = vec![
            WorkerCapabilities {
                name: "mac-sim".to_string(),
                cpu_cores: 8,
                ram_mb: 16_384,
                has_gpu: false,
                is_simulated_gpu: true,
                gpu_device_name: Some("Simulated GPU".to_string()),
                tags: vec![
                    format!("id:{}", Uuid::new_v4()),
                    "state:idle".to_string(),
                    "os:darwin".to_string(),
                    "arch:arm64".to_string(),
                ],
                ..WorkerCapabilities::default()
            },
            WorkerCapabilities {
                name: "win-real".to_string(),
                cpu_cores: 16,
                ram_mb: 32_768,
                has_gpu: true,
                is_simulated_gpu: false,
                gpu_device_name: Some("RTX".to_string()),
                tags: vec![
                    format!("id:{}", Uuid::new_v4()),
                    "state:idle".to_string(),
                    "os:windows".to_string(),
                    "arch:x86_64".to_string(),
                ],
                ..WorkerCapabilities::default()
            },
            WorkerCapabilities {
                name: "offline-win".to_string(),
                cpu_cores: 4,
                ram_mb: 8_192,
                has_gpu: false,
                is_simulated_gpu: false,
                tags: vec![
                    format!("id:{}", Uuid::new_v4()),
                    "state:disconnected".to_string(),
                    "os:windows".to_string(),
                    "arch:x86_64".to_string(),
                ],
                ..WorkerCapabilities::default()
            },
        ];

        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ws = workers.clone();
                tokio::spawn(async move {
                    let mut transport = MessageTransport::new(stream);
                    while let Ok(Some(msg)) = transport.recv_msg::<ClientMessage>().await {
                        match msg {
                            ClientMessage::Hello => {
                                let _ = transport
                                    .send_msg(&ClientResponse::Hello {
                                        min_compatible_version: PROTOCOL_VERSION_CURRENT,
                                    })
                                    .await;
                            }
                            ClientMessage::ListWorkers => {
                                let _ = transport
                                    .send_msg(&ClientResponse::WorkerList {
                                        workers: ws.clone(),
                                    })
                                    .await;
                            }
                            _ => break,
                        }
                    }
                });
            }
        });

        let state = McpState::new(addr.to_string(), None);

        // 1. macos/aarch64 alias + gpu_only must match simulated GPU worker tagged darwin/arm64.
        let r1 = tool_workers(
            &state,
            &json!({"os": "macos", "arch": "aarch64", "gpu_only": true}),
        )
        .await;
        assert!(!r1.is_error, "expected success, got: {:?}", r1.content);
        let crate::mcp::ToolContent::Text { text } = &r1.content[0];
        let v1: Vec<Value> = serde_json::from_str(text).expect("json array");
        assert_eq!(v1.len(), 1, "expected mac-sim to match, got: {text}");
        assert_eq!(v1[0]["name"], "mac-sim");

        // 2. WIN/AMD64 aliases must match windows/x86_64 worker.
        let r2 = tool_workers(&state, &json!({"os": "WIN", "arch": "AMD64"})).await;
        assert!(!r2.is_error, "expected success, got: {:?}", r2.content);
        let crate::mcp::ToolContent::Text { text } = &r2.content[0];
        let v2: Vec<Value> = serde_json::from_str(text).expect("json array");
        assert_eq!(v2.len(), 1, "expected win-real to match, got: {text}");
        assert_eq!(v2[0]["name"], "win-real");

        // 3. connected_only: false with win64 alias returns both connected and disconnected windows workers.
        let r3 = tool_workers(&state, &json!({"os": "win64", "connected_only": false})).await;
        assert!(!r3.is_error, "expected success, got: {:?}", r3.content);
        let crate::mcp::ToolContent::Text { text } = &r3.content[0];
        let v3: Vec<Value> = serde_json::from_str(text).expect("json array");
        assert_eq!(v3.len(), 2, "expected both windows workers, got: {text}");

        srv.abort();
    }
}
