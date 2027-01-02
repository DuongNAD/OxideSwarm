//! MCP `verify` tool implementation (design 0111, D4 / TEAM-3).

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::plan::lease::{CIRCUIT_BREAKER_THRESHOLD, DEFAULT_REMOTE};
use crate::verify_gate::{
    resolve_hub_dir, resolve_max_verifies_per_hour, run_verify_gate_with_options_cancellable,
    VerifyGateOptions, DEFAULT_VERIFY_TIMEOUT_SECS,
};

use super::plan::confine_mcp_path;
use super::{
    check_opt_str, check_opt_u64, McpState, ToolCallContext, ToolCallResult, VERIFY_MAX_PROFILES,
    VERIFY_MAX_PROFILE_NAME, VERIFY_MAX_TIMEOUT_SECS, VERIFY_MAX_WAIT_SECS,
};

pub(super) async fn tool_verify(
    state: &McpState,
    args: &Value,
    ctx: &mut ToolCallContext,
) -> ToolCallResult {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            return ToolCallResult::error(format!("cannot determine working directory: {e}"));
        }
    };
    tool_verify_in_dir(state, &cwd, args, ctx).await
}

pub(crate) async fn tool_verify_in_dir(
    state: &McpState,
    cwd: &Path,
    args: &Value,
    ctx: &mut ToolCallContext,
) -> ToolCallResult {
    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Verify cancelled by client");
    }

    let Some(obj) = args.as_object() else {
        return ToolCallResult::error("Tool 'arguments' must be a JSON object");
    };

    let task_id = match check_opt_str(obj, "task") {
        Ok(Some(raw)) if !raw.trim().is_empty() => raw.trim(),
        Ok(_) => {
            return ToolCallResult::error("Property 'task' must be a non-empty task id string");
        }
        Err(e) => return ToolCallResult::error(e),
    };
    if let Err(e) = crate::plan::validate_task_id(task_id) {
        return ToolCallResult::error(format!("Property 'task' is not a valid task id: {e}"));
    }

    let repo_dir = match check_opt_str(obj, "repo_dir") {
        Ok(Some(raw)) => match confine_mcp_path(cwd, raw, "repo_dir", true) {
            Ok(p) => p,
            Err(e) => return ToolCallResult::error(e),
        },
        Ok(None) => cwd.to_path_buf(),
        Err(e) => return ToolCallResult::error(e),
    };
    let plan_path = match check_opt_str(obj, "plan_path") {
        Ok(Some(raw)) => match confine_mcp_path(&repo_dir, raw, "plan_path", false) {
            Ok(p) => Some(p),
            Err(e) => return ToolCallResult::error(e),
        },
        Ok(None) => None,
        Err(e) => return ToolCallResult::error(e),
    };

    let profiles: Vec<String> = match obj.get("profiles") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            if arr.len() > VERIFY_MAX_PROFILES {
                return ToolCallResult::error(format!(
                    "Property 'profiles' has {} items; at most {VERIFY_MAX_PROFILES} are allowed",
                    arr.len()
                ));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) => {
                        if s.trim().is_empty() || s.len() > VERIFY_MAX_PROFILE_NAME {
                            return ToolCallResult::error(format!(
                                "Property 'profiles' item '{s}' must be 1 to {VERIFY_MAX_PROFILE_NAME} characters"
                            ));
                        }
                        out.push(s.to_string());
                    }
                    None => {
                        return ToolCallResult::error(
                            "Property 'profiles' must be an array of strings",
                        )
                    }
                }
            }
            out
        }
        Some(_) => return ToolCallResult::error("Property 'profiles' must be an array of strings"),
    };
    let base_override = match check_opt_str(obj, "base") {
        Ok(Some(base)) => {
            if base.trim().is_empty()
                || base.starts_with('-')
                || base.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return ToolCallResult::error(format!(
                    "Property 'base' ('{base}') must be a non-empty git ref without whitespace that does not start with '-'"
                ));
            }
            Some(base)
        }
        Ok(None) => None,
        Err(e) => return ToolCallResult::error(e),
    };
    let timeout_secs = match check_opt_u64(obj, "timeout_secs") {
        Ok(Some(0)) => {
            return ToolCallResult::error("Property 'timeout_secs' must be at least 1");
        }
        Ok(Some(t)) if t > VERIFY_MAX_TIMEOUT_SECS => {
            return ToolCallResult::error(format!(
                "Property 'timeout_secs' must be between 1 and {VERIFY_MAX_TIMEOUT_SECS}"
            ));
        }
        Ok(Some(t)) => t,
        Ok(None) => DEFAULT_VERIFY_TIMEOUT_SECS,
        Err(e) => return ToolCallResult::error(e),
    };

    let wait_secs = match check_opt_u64(obj, "wait_secs") {
        Ok(Some(0)) => {
            return ToolCallResult::error("Property 'wait_secs' must be at least 1");
        }
        Ok(Some(w)) if w > VERIFY_MAX_WAIT_SECS => {
            return ToolCallResult::error(format!(
                "Property 'wait_secs' must be between 1 and {VERIFY_MAX_WAIT_SECS}"
            ));
        }
        Ok(w) => w,
        Err(e) => return ToolCallResult::error(e),
    };

    let remote = match check_opt_str(obj, "remote") {
        Ok(opt) => opt
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_REMOTE)
            .to_string(),
        Err(e) => return ToolCallResult::error(e),
    };
    if let Err(e) = crate::plan::lease::validate_remote_name(&remote) {
        return ToolCallResult::error(format!("Invalid property 'remote': {e}"));
    }
    let agent_id = match check_opt_str(obj, "agent") {
        Ok(opt) => opt
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        Err(e) => return ToolCallResult::error(e),
    };
    if let Some(ref holder) = agent_id {
        if let Err(e) = crate::plan::lease::validate_holder(holder) {
            return ToolCallResult::error(format!("Invalid property 'agent': {e}"));
        }
    }

    let target_addr = match state.resolve_target_addr().await {
        Ok(addr) => addr,
        Err(e) => return ToolCallResult::error(e),
    };

    let workspace_limits = state.workspace_limits;
    // Hourly cap and hub_dir come strictly from server env (an agent cannot raise its own cap
    // or redirect mailbox writes via MCP tool arguments).
    let max_verifies_per_hour = match resolve_max_verifies_per_hour(None) {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let options = VerifyGateOptions {
        remote,
        agent_id,
        max_verifies_per_hour,
        hub_dir: resolve_hub_dir(None),
        breaker_threshold: CIRCUIT_BREAKER_THRESHOLD,
        wait_secs,
    };

    let result = Box::pin(run_verify_gate_with_options_cancellable(
        &repo_dir,
        plan_path.as_deref(),
        task_id,
        &profiles,
        base_override,
        &target_addr,
        state.secret.clone(),
        Duration::from_secs(timeout_secs),
        workspace_limits,
        options,
        Some(ctx.cancel_rx.clone()),
    ))
    .await;
    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Verify cancelled by client");
    }
    match result {
        Ok((_report, compact_json)) => ToolCallResult::ok(compact_json),
        Err(e) => ToolCallResult::error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{call_tool, validate_tool_arguments, McpState, ToolContent};
    use serde_json::json;

    #[test]
    fn verify_tool_arguments_validate_paths_and_types() {
        assert!(validate_tool_arguments("verify", &json!({"task": "T-1"})).is_ok());
        assert!(validate_tool_arguments("verify", &json!({})).is_err());
        assert!(
            validate_tool_arguments("verify", &json!({"task": "T-1", "repo_dir": "../bad"}))
                .is_err()
        );
        assert!(
            validate_tool_arguments("verify", &json!({"task": "T-1", "timeout_secs": 0})).is_err()
        );
    }

    #[tokio::test]
    async fn tool_verify_refuses_symlinks_and_parent_traversal() {
        let outer = tempfile::tempdir().unwrap();
        let cwd = outer.path().join("repo");
        std::fs::create_dir_all(cwd.join(".oxideswarm")).unwrap();
        let outside = outer.path().join("outside.toml");
        std::fs::write(&outside, "[project]\nbase = \"master\"\n").unwrap();

        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();
        let trav = tool_verify_in_dir(
            &state,
            &cwd,
            &json!({"task": "T-1", "repo_dir": "../escape"}),
            &mut ctx,
        )
        .await;
        assert!(trav.is_error);
        let ToolContent::Text { text: trav_text } = &trav.content[0];
        assert!(
            trav_text.contains("..") || trav_text.contains("parent"),
            "{trav_text}"
        );

        #[cfg(unix)]
        {
            let link = cwd.join("link.toml");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let res = tool_verify_in_dir(
                &state,
                &cwd,
                &json!({"task": "T-1", "plan_path": "link.toml"}),
                &mut ctx,
            )
            .await;
            assert!(res.is_error);
            let ToolContent::Text { text } = &res.content[0];
            assert!(text.contains("symbolic link"), "{text}");
        }
        let res = call_tool(&state, "verify", &json!({"task": 123})).await;
        assert!(res.is_error);
    }

    #[test]
    fn verify_tool_schema_bounds_and_strict_arguments() {
        let ok = |v: serde_json::Value| validate_tool_arguments("verify", &v);
        // base: no option-like or whitespace refs.
        assert!(ok(json!({"task": "T-1", "base": "--output=/x"})).is_err());
        assert!(ok(json!({"task": "T-1", "base": "-h"})).is_err());
        assert!(ok(json!({"task": "T-1", "base": "origin/master"})).is_ok());
        // task: TEAM-1 id rule.
        assert!(ok(json!({"task": "a..b"})).is_err());
        assert!(ok(json!({"task": "-x"})).is_err());
        assert!(ok(json!({"task": "x".repeat(65)})).is_err());
        // profiles: strings only, bounded count and length.
        assert!(ok(json!({"task": "T-1", "profiles": ["unit", 3]})).is_err());
        assert!(ok(json!({"task": "T-1", "profiles": "unit"})).is_err());
        assert!(ok(json!({"task": "T-1", "profiles": [""]})).is_err());
        assert!(ok(json!({"task": "T-1", "profiles": ["p".repeat(65)]})).is_err());
        let many: Vec<String> = (0..33).map(|i| format!("p{i}")).collect();
        assert!(ok(json!({"task": "T-1", "profiles": many})).is_err());
        assert!(ok(json!({"task": "T-1", "profiles": ["unit", "lint"]})).is_ok());
        // timeout bounds.
        assert!(ok(json!({"task": "T-1", "timeout_secs": 86_400})).is_ok());
        assert!(ok(json!({"task": "T-1", "timeout_secs": 86_401})).is_err());
        let schema = crate::mcp::available_tools()
            .into_iter()
            .find(|d| d.name == "verify")
            .unwrap()
            .input_schema;
        assert_eq!(schema["properties"]["timeout_secs"]["maximum"], 86_400);
        assert_eq!(schema["properties"]["profiles"]["maxItems"], 32);
        assert_eq!(schema["properties"]["profiles"]["items"]["maxLength"], 64);
        assert_eq!(schema["properties"]["task"]["maxLength"], 64);
    }

    #[tokio::test]
    async fn tool_verify_rejects_non_string_profiles_instead_of_running_all() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();
        let cwd = tempfile::tempdir().unwrap();
        let res = tool_verify_in_dir(
            &state,
            cwd.path(),
            &json!({"task": "T-1", "profiles": ["unit", 3]}),
            &mut ctx,
        )
        .await;
        assert!(res.is_error);
        let ToolContent::Text { text } = &res.content[0];
        assert!(text.contains("array of strings"), "{text}");
    }

    #[tokio::test]
    async fn tool_verify_in_dir_enforces_timeout_nonzero_and_trims_empty_remote_and_agent() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();
        let cwd = tempfile::tempdir().unwrap();

        // 1. timeout_secs == 0 must be rejected before invoking the verify gate.
        let zero = tool_verify_in_dir(
            &state,
            cwd.path(),
            &json!({"task": "T-1", "timeout_secs": 0}),
            &mut ctx,
        )
        .await;
        assert!(zero.is_error);
        let ToolContent::Text { text: zero_text } = &zero.content[0];
        assert!(
            zero_text.contains("Property 'timeout_secs' must be at least 1"),
            "{zero_text}"
        );

        // 2. Non-zero timeout with whitespace-only remote/agent falls back to DEFAULT_REMOTE and None
        //    rather than passing empty strings to validate_remote_name / validate_holder.
        let ws = tool_verify_in_dir(
            &state,
            cwd.path(),
            &json!({"task": "T-1", "timeout_secs": 1, "remote": "   ", "agent": "   "}),
            &mut ctx,
        )
        .await;
        assert!(ws.is_error);
        let ToolContent::Text { text: ws_text } = &ws.content[0];
        assert!(
            !ws_text.contains("timeout_secs")
                && !ws_text.to_ascii_lowercase().contains("remote")
                && !ws_text.to_ascii_lowercase().contains("holder"),
            "whitespace remote/agent must default cleanly instead of failing validation: {ws_text}"
        );

        // 3. Non-empty invalid remote and agent are preserved and rejected by validators.
        let bad_remote = tool_verify_in_dir(
            &state,
            cwd.path(),
            &json!({"task": "T-1", "timeout_secs": 1, "remote": "bad remote!"}),
            &mut ctx,
        )
        .await;
        assert!(bad_remote.is_error);
        let ToolContent::Text { text: br_text } = &bad_remote.content[0];
        assert!(
            br_text.to_ascii_lowercase().contains("remote"),
            "expected remote validation error, got: {br_text}"
        );

        let bad_agent = tool_verify_in_dir(
            &state,
            cwd.path(),
            &json!({"task": "T-1", "timeout_secs": 1, "agent": "bad holder"}),
            &mut ctx,
        )
        .await;
        assert!(bad_agent.is_error);
        let ToolContent::Text { text: ba_text } = &bad_agent.content[0];
        assert!(
            ba_text.to_ascii_lowercase().contains("holder"),
            "expected holder validation error, got: {ba_text}"
        );
    }

    #[tokio::test]
    async fn bug146_tool_verify_in_dir_enforces_types_and_bounds_upfront() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();
        let cwd = tempfile::tempdir().unwrap();

        let non_obj = tool_verify_in_dir(&state, cwd.path(), &json!([]), &mut ctx).await;
        assert!(non_obj.is_error);
        let ToolContent::Text { text } = &non_obj.content[0];
        assert!(
            text.contains("object"),
            "expected object error, got: {text}"
        );

        for (field, args) in [
            ("repo_dir", json!({"task": "T-1", "repo_dir": 123})),
            ("plan_path", json!({"task": "T-1", "plan_path": true})),
            ("base", json!({"task": "T-1", "base": 42})),
            ("base", json!({"task": "T-1", "base": "--output=/x"})),
            ("remote", json!({"task": "T-1", "remote": 42})),
            ("agent", json!({"task": "T-1", "agent": false})),
            ("timeout_secs", json!({"task": "T-1", "timeout_secs": "10"})),
            (
                "timeout_secs",
                json!({"task": "T-1", "timeout_secs": 86_401}),
            ),
            ("wait_secs", json!({"task": "T-1", "wait_secs": "10"})),
            ("wait_secs", json!({"task": "T-1", "wait_secs": 0})),
            ("wait_secs", json!({"task": "T-1", "wait_secs": 86_401})),
            ("task", json!({"task": "-bad"})),
            ("profiles", json!({"task": "T-1", "profiles": [""]})),
            (
                "profiles",
                json!({"task": "T-1", "profiles": (0..33).map(|i| format!("p{i}")).collect::<Vec<_>>()}),
            ),
        ] {
            let res = tool_verify_in_dir(&state, cwd.path(), &args, &mut ctx).await;
            assert!(res.is_error, "malformed {field} must error");
            let ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains(field),
                "expected upfront '{field}' validation error (not git/plan error), got: {text}"
            );
        }
    }

    #[test]
    fn verify_tool_wait_secs_schema_and_validation() {
        let ok = |v: serde_json::Value| validate_tool_arguments("verify", &v);
        assert!(ok(json!({"task": "T-1", "wait_secs": 0})).is_err());
        assert!(ok(json!({"task": "T-1", "wait_secs": 1})).is_ok());
        assert!(ok(json!({"task": "T-1", "wait_secs": 86_400})).is_ok());
        assert!(ok(json!({"task": "T-1", "wait_secs": 86_401})).is_err());
        assert!(ok(json!({"task": "T-1", "wait_secs": "5"})).is_err());
        let schema = crate::mcp::available_tools()
            .into_iter()
            .find(|d| d.name == "verify")
            .unwrap()
            .input_schema;
        assert_eq!(schema["properties"]["wait_secs"]["minimum"], 1);
        assert_eq!(schema["properties"]["wait_secs"]["maximum"], 86_400);
    }
}
