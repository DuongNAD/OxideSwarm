//! MCP `doctor` tool implementation, split out of `mcp.rs` (design 0080, MAINT-2).

use std::time::Duration;

use serde_json::Value;

use crate::doctor::{run_doctor, DoctorOptions};

use super::{check_opt_bool, check_opt_u64, McpState, ToolCallResult, ToolContent};

const MAX_MCP_DOCTOR_EXPECT_WORKERS: u64 = 1024;
const MAX_MCP_DOCTOR_TIMEOUT_SECS: u64 = 3600;
const MAX_MCP_DOCTOR_GPU_DIM: u32 = 8192;
const MAX_MCP_DOCTOR_SPREAD_TASKS: u64 = 1024;

pub(super) async fn tool_doctor(state: &McpState, args: &Value) -> ToolCallResult {
    let Some(obj) = args.as_object() else {
        return ToolCallResult::error("Tool 'arguments' must be a JSON object");
    };
    let mut options = DoctorOptions::default();

    match check_opt_u64(obj, "expect_workers") {
        Ok(Some(exp)) => {
            if exp > MAX_MCP_DOCTOR_EXPECT_WORKERS {
                return ToolCallResult::error(format!(
                    "Property 'expect_workers' must be between 0 and {MAX_MCP_DOCTOR_EXPECT_WORKERS}"
                ));
            }
            options.expect_workers = exp as usize;
        }
        Ok(None) => {}
        Err(e) => return ToolCallResult::error(e),
    }
    match check_opt_u64(obj, "timeout_secs") {
        Ok(Some(to)) => {
            if !(1..=MAX_MCP_DOCTOR_TIMEOUT_SECS).contains(&to) {
                return ToolCallResult::error(format!(
                    "Property 'timeout_secs' must be between 1 and {MAX_MCP_DOCTOR_TIMEOUT_SECS}"
                ));
            }
            options.probe_timeout = Duration::from_secs(to);
        }
        Ok(None) => {}
        Err(e) => return ToolCallResult::error(e),
    }
    if let Some(dim) = match super::parse_optional_u32(args, "gpu_dim") {
        Ok(v) => v,
        Err(err) => return err,
    } {
        if !(1..=MAX_MCP_DOCTOR_GPU_DIM).contains(&dim) {
            return ToolCallResult::error(format!(
                "Property 'gpu_dim' must be between 1 and {MAX_MCP_DOCTOR_GPU_DIM}"
            ));
        }
        options.gpu_dim = dim;
    }
    match check_opt_u64(obj, "spread_tasks") {
        Ok(Some(spread)) => {
            if !(1..=MAX_MCP_DOCTOR_SPREAD_TASKS).contains(&spread) {
                return ToolCallResult::error(format!(
                    "Property 'spread_tasks' must be between 1 and {MAX_MCP_DOCTOR_SPREAD_TASKS}"
                ));
            }
            options.spread_tasks = Some(spread as usize);
        }
        Ok(None) => {}
        Err(e) => return ToolCallResult::error(e),
    }
    for flag in ["skip_gpu", "skip_spread", "skip_throughput"] {
        if let Err(e) = check_opt_bool(obj, flag) {
            return ToolCallResult::error(e);
        }
    }
    if let Some(skip_gpu) = obj.get("skip_gpu").and_then(Value::as_bool) {
        options.skip_gpu = skip_gpu;
    }
    if let Some(skip_spread) = obj.get("skip_spread").and_then(Value::as_bool) {
        options.skip_spread = skip_spread;
    }
    if let Some(skip_throughput) = obj.get("skip_throughput").and_then(Value::as_bool) {
        options.skip_throughput = skip_throughput;
    }

    let target_addr = match state.resolve_target_addr().await {
        Ok(addr) => addr,
        Err(e) => return ToolCallResult::error(e),
    };
    let report = run_doctor(&target_addr, state.secret.as_ref(), &options).await;
    let is_error = report.failed() || report.auth_failed;
    match serde_json::to_value(&report) {
        Ok(val) => {
            let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            ToolCallResult {
                content: vec![ToolContent::Text { text }],
                is_error,
            }
        }
        Err(e) => ToolCallResult::error(format!("Failed to serialize doctor report: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn tool_doctor_rejects_non_object_and_wrong_arg_types() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);

        let non_obj = tool_doctor(&state, &json!("bad")).await;
        assert!(non_obj.is_error);
        let ToolContent::Text { text } = &non_obj.content[0];
        assert!(
            text.contains("object"),
            "expected object error, got: {text}"
        );

        let bad_skip = tool_doctor(&state, &json!({"skip_gpu": "yes"})).await;
        assert!(bad_skip.is_error);
        let ToolContent::Text { text } = &bad_skip.content[0];
        assert!(
            text.contains("skip_gpu") && text.contains("boolean"),
            "expected skip_gpu bool error, got: {text}"
        );

        let bad_timeout = tool_doctor(&state, &json!({"timeout_secs": "10"})).await;
        assert!(bad_timeout.is_error);
        let ToolContent::Text { text } = &bad_timeout.content[0];
        assert!(
            text.contains("timeout_secs"),
            "expected timeout_secs integer error, got: {text}"
        );
    }

    #[tokio::test]
    async fn bug142_tool_doctor_enforces_numeric_bounds_before_connecting() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);

        for (field, args) in [
            ("timeout_secs", json!({"timeout_secs": 0})),
            ("timeout_secs", json!({"timeout_secs": 86_401})),
            ("gpu_dim", json!({"gpu_dim": 0})),
            ("gpu_dim", json!({"gpu_dim": 16_384})),
            ("spread_tasks", json!({"spread_tasks": 0})),
            ("spread_tasks", json!({"spread_tasks": 10_000})),
            ("expect_workers", json!({"expect_workers": 10_000})),
        ] {
            let res = tool_doctor(&state, &args).await;
            assert!(res.is_error, "out-of-bounds {field} must error");
            let ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains(field),
                "expected upfront '{field}' bounds error (not DoctorReport), got: {text}"
            );
        }
    }

    #[tokio::test]
    async fn bug142_tool_doctor_propagates_target_resolution_error() {
        let _env_guard = crate::test_env_lock::lock_async().await;
        let _restore = crate::test_env_lock::ScopedEnvVar::set(
            rusty_grid_core::discovery::RENDEZVOUS_ENV,
            "ftp://invalid-rendezvous.example",
        );
        let state = McpState::new("auto".to_string(), None);
        let res = tool_doctor(&state, &json!({})).await;
        assert!(res.is_error, "invalid auto discovery config must error");
        let ToolContent::Text { text } = &res.content[0];
        assert!(
            !text.trim_start().starts_with('{') && text.contains("Failed to connect to Master"),
            "expected direct target resolution error instead of swallowed fallback DoctorReport, got: {text}"
        );
    }

    #[tokio::test]
    async fn bug142_tool_doctor_accepts_valid_boundary_values() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let res = tool_doctor(
            &state,
            &json!({
                "expect_workers": 0,
                "timeout_secs": 1,
                "gpu_dim": 8192,
                "spread_tasks": 1024,
                "skip_gpu": true,
                "skip_spread": true,
                "skip_throughput": true,
            }),
        )
        .await;
        // Direct address 127.0.0.1:0 passes validation and yields a structured DoctorReport JSON.
        assert!(res.is_error);
        let ToolContent::Text { text } = &res.content[0];
        let parsed: Value = serde_json::from_str(text)
            .expect("valid boundary args should reach run_doctor and emit JSON DoctorReport");
        assert_eq!(parsed["master"], "127.0.0.1:0");
    }
}
