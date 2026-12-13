//! MCP `doctor` tool implementation, split out of `mcp.rs` (design 0080, MAINT-2).

use std::time::Duration;

use serde_json::Value;

use crate::doctor::{run_doctor, DoctorOptions};

use super::{check_opt_bool, check_opt_u64, McpState, ToolCallResult, ToolContent};

pub(super) async fn tool_doctor(state: &McpState, args: &Value) -> ToolCallResult {
    let Some(obj) = args.as_object() else {
        return ToolCallResult::error("Tool 'arguments' must be a JSON object");
    };
    let mut options = DoctorOptions::default();

    match check_opt_u64(obj, "expect_workers") {
        Ok(Some(exp)) => options.expect_workers = usize::try_from(exp).unwrap_or(usize::MAX),
        Ok(None) => {}
        Err(e) => return ToolCallResult::error(e),
    }
    match check_opt_u64(obj, "timeout_secs") {
        Ok(Some(to)) => options.probe_timeout = Duration::from_secs(to),
        Ok(None) => {}
        Err(e) => return ToolCallResult::error(e),
    }
    if let Some(dim) = match super::parse_optional_u32(args, "gpu_dim") {
        Ok(v) => v,
        Err(err) => return err,
    } {
        options.gpu_dim = dim;
    }
    match check_opt_u64(obj, "spread_tasks") {
        Ok(Some(spread)) => {
            options.spread_tasks = Some(usize::try_from(spread).unwrap_or(usize::MAX))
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

    let target_addr = state
        .resolve_target_addr()
        .await
        .unwrap_or_else(|_| state.master_addr.clone());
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
}
