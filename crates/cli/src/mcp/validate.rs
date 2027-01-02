//! MCP tool argument validation before execution.

use serde_json::{Map, Value};
use uuid::Uuid;

use rusty_grid_core::placement::{IsolationLevel, Placement, REQUIRE_PREFIX};

use super::submit_support::VerifyArgs;
use super::{
    check_opt_bool, check_opt_str, check_opt_str_array, check_opt_u32, check_opt_u64, lease, tasks,
    VERIFY_MAX_PROFILES, VERIFY_MAX_PROFILE_NAME, VERIFY_MAX_TIMEOUT_SECS, VERIFY_MAX_WAIT_SECS,
};

pub(super) fn validate_tool_arguments(name: &str, args: &Value) -> Result<(), String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "Tool 'arguments' must be a JSON object".to_string())?;

    match name {
        "status" => validate_status_args(obj),
        "workers" => validate_workers_args(obj),
        "submit" => validate_submit_args(obj),
        "shard" => validate_shard_args(obj),
        "task_result" => validate_task_result_args(obj),
        "task_logs" => validate_task_logs_args(obj),
        "cancel" => validate_cancel_args(obj),
        "doctor" => validate_doctor_args(obj),
        "workspaces" => Ok(()),
        "plan_snapshot" => validate_plan_snapshot_args(obj),
        "task_claim" => lease::validate_task_claim_args(obj),
        "task_renew" => lease::validate_task_renew_args(obj),
        "task_release" => lease::validate_task_release_args(obj),
        "verify" => validate_verify_args(obj),
        other => Err(format!("Unknown tool: '{other}'")),
    }
}

fn validate_status_args(obj: &Map<String, Value>) -> Result<(), String> {
    if let Some(tid) = check_opt_str(obj, "task_id")? {
        Uuid::parse_str(tid).map_err(|e| format!("Invalid task_id UUID '{tid}': {e}"))?;
    }
    check_opt_bool(obj, "workers")?;
    Ok(())
}

fn validate_workers_args(obj: &Map<String, Value>) -> Result<(), String> {
    check_opt_bool(obj, "connected_only")?;
    check_opt_str(obj, "os")?;
    check_opt_str(obj, "arch")?;
    check_opt_bool(obj, "gpu_only")?;
    Ok(())
}

fn validate_submit_args(obj: &Map<String, Value>) -> Result<(), String> {
    let raw_type = check_opt_str(obj, "type")?.unwrap_or("command");
    let task_type = raw_type.to_lowercase();
    if !matches!(task_type.as_str(), "command" | "shell" | "gpu" | "compile") {
        return Err(format!(
            "Invalid task 'type': '{raw_type}' (expected 'command', 'shell', 'gpu', or 'compile')"
        ));
    }

    let cmd_opt = check_opt_str(obj, "command")?;
    let script_opt = check_opt_str(obj, "script")?;
    let files_opt = check_opt_str_array(obj, "files")?;
    let mut has_source_files = false;
    if let Some(sf_val) = obj.get("source_files") {
        if !sf_val.is_null() {
            let sf_obj = sf_val.as_object().ok_or_else(|| {
                "Property 'source_files' must be an object mapping relative paths to strings"
                    .to_string()
            })?;
            for (k, v) in sf_obj {
                if k.trim().is_empty() {
                    return Err("Source file path in 'source_files' must not be empty".to_string());
                }
                if !v.is_string() {
                    return Err(format!("Source file '{k}' content must be a string"));
                }
            }
            has_source_files = !sf_obj.is_empty();
        }
    }
    match task_type.as_str() {
        "command" => {
            if cmd_opt.is_none_or(|c| c.trim().is_empty()) {
                return Err("Command task requires a non-empty 'command' property".to_string());
            }
        }
        "shell" => {
            let has_script = script_opt.is_some_and(|s| !s.trim().is_empty());
            let has_cmd = cmd_opt.is_some_and(|c| !c.trim().is_empty());
            if !has_script && !has_cmd {
                return Err(
                    "Shell task requires a non-empty 'script' or 'command' property".to_string(),
                );
            }
        }
        "gpu" => {}
        "compile" => {
            let has_files = files_opt.as_ref().is_some_and(|f| !f.is_empty());
            if !has_source_files && !has_files {
                return Err(
                    "Compile task requires a non-empty 'source_files' object or 'files' array"
                        .to_string(),
                );
            }
        }
        _ => unreachable!(),
    }

    check_opt_str_array(obj, "args")?;
    check_opt_str(obj, "interpreter")?;
    check_opt_str(obj, "stdin")?;
    if let Some(env_val) = obj.get("env") {
        if !env_val.is_null() {
            let env_obj = env_val.as_object().ok_or_else(|| {
                "Property 'env' must be an object mapping strings to strings".to_string()
            })?;
            for (k, v) in env_obj {
                if !v.is_string() {
                    return Err(format!("Environment variable '{k}' must be a string"));
                }
            }
        }
    }
    check_opt_u64(obj, "cores")?;
    check_opt_u64(obj, "ram_mb")?;
    check_opt_u64(obj, "vram_mb")?;
    check_opt_bool(obj, "gpu")?;
    let os_opt = check_opt_str(obj, "os")?;
    let arch_opt = check_opt_str(obj, "arch")?;
    let worker_opt = check_opt_str(obj, "worker")?;
    let req_tags = check_opt_str_array(obj, "require_tags")?;
    let tools_opt = check_opt_str_array(obj, "tools")?;
    let isolation_opt = check_opt_str(obj, "isolation")?;

    let mut placement_tags = Vec::new();
    if let Some(level) = isolation_opt {
        let level = IsolationLevel::parse_required(level)
            .map_err(|e| format!("Invalid placement constraints: {e}"))?;
        placement_tags.push(format!("{REQUIRE_PREFIX}iso={level}"));
    }
    if let Some(os) = os_opt {
        placement_tags.push(format!("{REQUIRE_PREFIX}os={os}"));
    }
    if let Some(arch) = arch_opt {
        placement_tags.push(format!("{REQUIRE_PREFIX}arch={arch}"));
    }
    if let Some(worker) = worker_opt {
        placement_tags.push(format!("{REQUIRE_PREFIX}worker={worker}"));
    }
    if let Some(tags) = req_tags {
        for t in tags {
            placement_tags.push(format!("{REQUIRE_PREFIX}tag={t}"));
        }
    }
    if let Some(tools) = tools_opt {
        for t in tools {
            placement_tags.push(format!("{REQUIRE_PREFIX}tool={t}"));
        }
    }
    let base_placement = Placement::from_task_tags(&placement_tags)
        .map_err(|e| format!("Invalid placement constraints: {e}"))?;

    check_opt_u64(obj, "timeout_secs")?;
    check_opt_u64(obj, "wait_secs")?;
    let wait_ms = check_opt_u64(obj, "wait_ms")?;
    if let Some(ms) = wait_ms {
        tasks::validate_wait_ms(ms)?;
        if obj.get("wait").and_then(Value::as_bool) == Some(false) {
            return Err("Property 'wait_ms' cannot be used with 'wait: false'".to_string());
        }
    }
    check_opt_u32(obj, "max_retries")?;
    check_opt_bool(obj, "wait")?;
    check_opt_bool(obj, "live_output")?;
    check_opt_bool(obj, "repeatable")?;
    check_opt_u32(obj, "matrix_dim")?;
    check_opt_u32(obj, "work_group_size")?;
    validate_submit_matrix(obj, &task_type, &base_placement, wait_ms)?;
    validate_submit_workspace(obj, &task_type)?;
    if let Some(outputs) = check_opt_str_array(obj, "outputs")? {
        if !outputs.is_empty() {
            rusty_grid_core::blob::validate_output_patterns(&outputs)
                .map_err(|e| format!("Expected outputs error: {e}"))?;
        }
    }
    check_opt_str(obj, "output_dir")?;
    check_opt_u64(obj, "max_output_bytes")?;
    check_opt_bool(obj, "cache")?;
    VerifyArgs::check(obj)?;
    if obj.get("cache").and_then(Value::as_bool) == Some(true)
        && obj.get("verify").is_some_and(|v| !v.is_null())
    {
        return Err("Property 'cache' cannot be combined with 'verify'".to_string());
    }
    Ok(())
}

fn validate_submit_matrix(
    obj: &Map<String, Value>,
    task_type: &str,
    base_placement: &Placement,
    wait_ms: Option<u64>,
) -> Result<(), String> {
    let max_matrix_cells = check_opt_u64(obj, "max_matrix_cells")?;
    let matrix_val = obj.get("matrix").filter(|v| !v.is_null());
    if max_matrix_cells.is_some() && matrix_val.is_none() {
        return Err("Property 'max_matrix_cells' requires 'matrix'".to_string());
    }
    if let Some(mval) = matrix_val {
        if wait_ms.is_some() {
            return Err("Property 'wait_ms' cannot be used together with 'matrix'".to_string());
        }
        if obj.get("verify").is_some_and(|v| !v.is_null()) {
            return Err("Property 'matrix' cannot be used together with 'verify'".to_string());
        }
        if obj.get("wait").and_then(Value::as_bool) == Some(false) {
            return Err("Property 'matrix' requires 'wait' to be true (or omitted)".to_string());
        }
        let max_cells_u64 =
            max_matrix_cells.unwrap_or(crate::matrix::DEFAULT_MAX_MATRIX_CELLS as u64);
        let max_cells = usize::try_from(max_cells_u64).map_err(|_| {
            format!(
                "Property 'max_matrix_cells' exceeds limit of {}",
                crate::matrix::HARD_MAX_MATRIX_CELLS
            )
        })?;
        let spec = crate::matrix::MatrixSpec::parse_mcp_value(mval, max_cells)?;
        let allow_env = matches!(task_type, "command" | "shell");
        crate::matrix::expand_cells(&spec, base_placement, allow_env)?;
    }
    Ok(())
}

fn validate_submit_workspace(obj: &Map<String, Value>, task_type: &str) -> Result<(), String> {
    let files_opt = check_opt_str_array(obj, "files")?;
    if let Some(ws_val) = obj.get("workspace") {
        if !ws_val.is_null() {
            let ws_obj = ws_val
                .as_object()
                .ok_or_else(|| "Property 'workspace' must be an object".to_string())?;
            if files_opt.is_some() {
                return Err("Property 'workspace' cannot be used together with 'files'".to_string());
            }
            if task_type == "gpu" {
                return Err(
                    "Property 'workspace' is only supported for 'command' or 'shell' tasks"
                        .to_string(),
                );
            }
            for key in ws_obj.keys() {
                if !matches!(key.as_str(), "name" | "sync_dir" | "cwd") {
                    return Err(format!("Unknown property 'workspace.{key}'"));
                }
            }
            let ws_name = check_opt_str(ws_obj, "name")?
                .ok_or_else(|| "Missing required property 'workspace.name'".to_string())?;
            rusty_grid_core::task::validate_workspace_name(ws_name)?;
            if let Some(sync_dir) = check_opt_str(ws_obj, "sync_dir")? {
                if sync_dir.trim().is_empty() {
                    return Err("Property 'workspace.sync_dir' cannot be empty".to_string());
                }
                if std::path::Path::new(sync_dir)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(format!(
                        "Property 'workspace.sync_dir' ('{sync_dir}') must not contain '..'"
                    ));
                }
            }
            if let Some(cwd_rel) = check_opt_str(ws_obj, "cwd")? {
                if task_type != "command" {
                    return Err("Property 'workspace.cwd' requires task type 'command'".to_string());
                }
                crate::cli_app::normalize_workspace_cwd(cwd_rel)?;
            }
        }
    }
    Ok(())
}

fn validate_shard_args(obj: &Map<String, Value>) -> Result<(), String> {
    let count_u64 = check_opt_u64(obj, "count")?
        .ok_or_else(|| "Missing required property 'count'".to_string())?;
    let count = usize::try_from(count_u64).map_err(|_| {
        format!(
            "Property 'count' must be between 1 and {}",
            crate::shard::HARD_MAX_SHARDS
        )
    })?;
    crate::shard::validate_shard_count(count)?;

    let build_once = obj
        .get("build_once")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    check_opt_bool(obj, "build_once")?;
    check_opt_bool(obj, "fail_fast")?;
    let build_once_mode = check_opt_str(obj, "build_once_mode")?;
    let build_source = check_opt_str(obj, "build_source")?;
    let raw_type = check_opt_str(obj, "type")?.unwrap_or("command");
    let task_type = raw_type.to_ascii_lowercase();
    if !matches!(task_type.as_str(), "command" | "shell") {
        return Err(format!(
            "Invalid shard 'type': '{raw_type}' (expected 'command' or 'shell')"
        ));
    }
    let cmd_opt = check_opt_str(obj, "command")?;
    let script_opt = check_opt_str(obj, "script")?;
    let interp_opt = check_opt_str(obj, "interpreter")?;
    let stdin_opt = check_opt_str(obj, "stdin")?;

    if build_once {
        if task_type != "command" {
            return Err("Property 'build_once' cannot be combined with type 'shell'".to_string());
        }
        if cmd_opt.is_some() || script_opt.is_some() || interp_opt.is_some() || stdin_opt.is_some()
        {
            return Err(
                        "Property 'build_once' cannot be combined with 'command', 'script', 'interpreter', or 'stdin'"
                            .to_string(),
                    );
        }
        if let Some(mode) = build_once_mode {
            crate::cargo_build_once::BuildOnceBackend::parse(mode)
                .map_err(|e| format!("Property 'build_once_mode': {e}"))?;
        }
        if let Some(src) = build_source {
            if src.trim().is_empty()
                || std::path::Path::new(src)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "Property 'build_source' ('{src}') must be non-empty and must not contain '..'"
                ));
            }
        }
    } else {
        if build_source.is_some() {
            return Err("Property 'build_source' requires 'build_once: true'".to_string());
        }
        if build_once_mode.is_some() {
            return Err("Property 'build_once_mode' requires 'build_once: true'".to_string());
        }
        match task_type.as_str() {
            "command" => {
                if cmd_opt.is_none_or(|c| c.trim().is_empty()) {
                    return Err("Command shard requires a non-empty 'command' property".to_string());
                }
            }
            "shell" => {
                let has_script = script_opt.is_some_and(|s| !s.trim().is_empty());
                let has_cmd = cmd_opt.is_some_and(|c| !c.trim().is_empty());
                if !has_script && !has_cmd {
                    return Err(
                        "Shell shard requires a non-empty 'script' or 'command' property"
                            .to_string(),
                    );
                }
            }
            _ => unreachable!(),
        }
    }
    check_opt_str_array(obj, "args")?;
    if let Some(env_val) = obj.get("env") {
        if !env_val.is_null() {
            let env_obj = env_val.as_object().ok_or_else(|| {
                "Property 'env' must be an object mapping strings to strings".to_string()
            })?;
            for (k, v) in env_obj {
                if !v.is_string() {
                    return Err(format!("Environment variable '{k}' must be a string"));
                }
            }
        }
    }
    check_opt_u64(obj, "cores")?;
    check_opt_u64(obj, "ram_mb")?;
    check_opt_u64(obj, "vram_mb")?;
    check_opt_bool(obj, "gpu")?;

    let os_opt = check_opt_str(obj, "os")?;
    let arch_opt = check_opt_str(obj, "arch")?;
    let worker_opt = check_opt_str(obj, "worker")?;
    let req_tags = check_opt_str_array(obj, "require_tags")?;
    let tools_opt = check_opt_str_array(obj, "tools")?;
    let isolation_opt = check_opt_str(obj, "isolation")?;
    let mut placement_tags = Vec::new();
    if let Some(level) = isolation_opt {
        let level = IsolationLevel::parse_required(level)
            .map_err(|e| format!("Invalid placement constraints: {e}"))?;
        placement_tags.push(format!("{REQUIRE_PREFIX}iso={level}"));
    }
    if let Some(os) = os_opt {
        placement_tags.push(format!("{REQUIRE_PREFIX}os={os}"));
    }
    if let Some(arch) = arch_opt {
        placement_tags.push(format!("{REQUIRE_PREFIX}arch={arch}"));
    }
    if let Some(worker) = worker_opt {
        placement_tags.push(format!("{REQUIRE_PREFIX}worker={worker}"));
    }
    if let Some(tags) = req_tags {
        for t in tags {
            placement_tags.push(format!("{REQUIRE_PREFIX}tag={t}"));
        }
    }
    if let Some(tools) = tools_opt {
        for t in tools {
            placement_tags.push(format!("{REQUIRE_PREFIX}tool={t}"));
        }
    }
    Placement::from_task_tags(&placement_tags)
        .map_err(|e| format!("Invalid placement constraints: {e}"))?;

    check_opt_u64(obj, "timeout_secs")?;
    check_opt_u64(obj, "wait_secs")?;
    check_opt_u32(obj, "max_retries")?;
    check_opt_bool(obj, "repeatable")?;
    validate_shard_workspace(obj, &task_type, build_once)?;
    if let Some(outputs) = check_opt_str_array(obj, "outputs")? {
        if !outputs.is_empty() {
            rusty_grid_core::blob::validate_output_patterns(&outputs)
                .map_err(|e| format!("Expected outputs error: {e}"))?;
        }
    }
    let junit_out = check_opt_str(obj, "junit_out")?;
    if let Some(jout) = junit_out {
        if jout.trim().is_empty()
            || std::path::Path::new(jout)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "Property 'junit_out' ('{jout}') must be non-empty and must not contain '..'"
            ));
        }
    }
    if let Some(jglob) = check_opt_str(obj, "junit_glob")? {
        if junit_out.is_none() {
            return Err("Property 'junit_glob' requires 'junit_out'".to_string());
        }
        rusty_grid_core::blob::OutputPattern::parse(jglob)
            .map_err(|e| format!("Invalid 'junit_glob': {e}"))?;
    }
    check_opt_str(obj, "output_dir")?;
    check_opt_u64(obj, "max_output_bytes")?;
    Ok(())
}

fn validate_shard_workspace(
    obj: &Map<String, Value>,
    task_type: &str,
    build_once: bool,
) -> Result<(), String> {
    let files_opt = check_opt_str_array(obj, "files")?;
    if let Some(ws_val) = obj.get("workspace") {
        if !ws_val.is_null() {
            if build_once {
                return Err(
                    "Property 'workspace' cannot be used together with 'build_once'".to_string(),
                );
            }
            if files_opt.is_some() {
                return Err("Property 'workspace' cannot be used together with 'files'".to_string());
            }
            let ws_obj = ws_val
                .as_object()
                .ok_or_else(|| "Property 'workspace' must be an object".to_string())?;
            for key in ws_obj.keys() {
                if !matches!(key.as_str(), "name" | "sync_dir" | "cwd") {
                    return Err(format!("Unknown property 'workspace.{key}'"));
                }
            }
            let ws_name = check_opt_str(ws_obj, "name")?
                .ok_or_else(|| "Missing required property 'workspace.name'".to_string())?;
            rusty_grid_core::task::validate_workspace_name(ws_name)?;
            if let Some(sync_dir) = check_opt_str(ws_obj, "sync_dir")? {
                if sync_dir.trim().is_empty()
                    || std::path::Path::new(sync_dir)
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(format!(
                                "Property 'workspace.sync_dir' ('{sync_dir}') must be non-empty and must not contain '..'"
                            ));
                }
            }
            if let Some(cwd_rel) = check_opt_str(ws_obj, "cwd")? {
                if task_type != "command" {
                    return Err("Property 'workspace.cwd' requires task type 'command'".to_string());
                }
                crate::cli_app::normalize_workspace_cwd(cwd_rel)?;
            }
        }
    }
    Ok(())
}

fn validate_task_result_args(obj: &Map<String, Value>) -> Result<(), String> {
    let tid = check_opt_str(obj, "task_id")?
        .ok_or_else(|| "Missing required property 'task_id'".to_string())?;
    Uuid::parse_str(tid).map_err(|e| format!("Invalid task_id UUID '{tid}': {e}"))?;
    check_opt_bool(obj, "wait")?;
    check_opt_u64(obj, "timeout_secs")?;
    check_opt_u64(obj, "wait_secs")?;
    if let Some(ms) = check_opt_u64(obj, "wait_ms")? {
        tasks::validate_wait_ms(ms)?;
        if obj.get("wait").and_then(Value::as_bool) == Some(false) {
            return Err("Property 'wait_ms' cannot be used with 'wait: false'".to_string());
        }
    }
    check_opt_str(obj, "output_dir")?;
    check_opt_u64(obj, "max_output_bytes")?;
    Ok(())
}

fn validate_task_logs_args(obj: &Map<String, Value>) -> Result<(), String> {
    let tid = check_opt_str(obj, "task_id")?
        .ok_or_else(|| "Missing required property 'task_id'".to_string())?;
    Uuid::parse_str(tid).map_err(|e| format!("Invalid task_id UUID '{tid}': {e}"))?;
    check_opt_u64(obj, "after_seq")?;
    check_opt_u64(obj, "tail_lines")?;
    check_opt_u64(obj, "tail_bytes")?;
    Ok(())
}

fn validate_cancel_args(obj: &Map<String, Value>) -> Result<(), String> {
    let tid = check_opt_str(obj, "task_id")?
        .ok_or_else(|| "Missing required property 'task_id'".to_string())?;
    Uuid::parse_str(tid).map_err(|e| format!("Invalid task_id UUID '{tid}': {e}"))?;
    Ok(())
}

fn validate_doctor_args(obj: &Map<String, Value>) -> Result<(), String> {
    check_opt_u64(obj, "expect_workers")?;
    check_opt_u64(obj, "timeout_secs")?;
    check_opt_u32(obj, "gpu_dim")?;
    check_opt_u64(obj, "spread_tasks")?;
    check_opt_bool(obj, "skip_gpu")?;
    check_opt_bool(obj, "skip_spread")?;
    check_opt_bool(obj, "skip_throughput")?;
    Ok(())
}

fn validate_plan_snapshot_args(obj: &Map<String, Value>) -> Result<(), String> {
    for field in ["plan_path", "repo_dir"] {
        if let Some(p) = check_opt_str(obj, field)? {
            if p.trim().is_empty()
                || std::path::Path::new(p)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "Property '{field}' ('{p}') must be non-empty and must not contain '..'"
                ));
            }
        }
    }
    if let Some(base) = check_opt_str(obj, "base")? {
        if base.trim().is_empty() || base.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!(
                "Property 'base' ('{base}') must be a non-empty git ref without whitespace"
            ));
        }
    }
    Ok(())
}

fn validate_verify_args(obj: &Map<String, Value>) -> Result<(), String> {
    let task = check_opt_str(obj, "task")?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing or invalid required property 'task' (string)".to_string())?;
    crate::plan::validate_task_id(task)
        .map_err(|e| format!("Property 'task' is not a valid task id: {e}"))?;
    for field in ["plan_path", "repo_dir"] {
        if let Some(p) = check_opt_str(obj, field)? {
            if p.trim().is_empty()
                || std::path::Path::new(p)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "Property '{field}' ('{p}') must be non-empty and must not contain '..'"
                ));
            }
        }
    }
    if let Some(base) = check_opt_str(obj, "base")? {
        if base.trim().is_empty()
            || base.starts_with('-')
            || base.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!(
                        "Property 'base' ('{base}') must be a non-empty git ref without whitespace that does not start with '-'"
                    ));
        }
    }
    if let Some(remote) = check_opt_str(obj, "remote")? {
        crate::plan::lease::validate_remote_name(remote)
            .map_err(|e| format!("Invalid property 'remote': {e}"))?;
    }
    if let Some(agent) = check_opt_str(obj, "agent")? {
        crate::plan::lease::validate_holder(agent)
            .map_err(|e| format!("Invalid property 'agent': {e}"))?;
    }
    if let Some(profiles) = check_opt_str_array(obj, "profiles")? {
        if profiles.len() > VERIFY_MAX_PROFILES {
            return Err(format!(
                "Property 'profiles' has {} items; at most {VERIFY_MAX_PROFILES} are allowed",
                profiles.len()
            ));
        }
        if let Some(bad) = profiles
            .iter()
            .find(|p| p.trim().is_empty() || p.len() > VERIFY_MAX_PROFILE_NAME)
        {
            return Err(format!(
                        "Property 'profiles' item '{bad}' must be 1 to {VERIFY_MAX_PROFILE_NAME} characters"
                    ));
        }
    }
    if let Some(t) = check_opt_u64(obj, "timeout_secs")? {
        if t == 0 || t > VERIFY_MAX_TIMEOUT_SECS {
            return Err(format!(
                "Property 'timeout_secs' must be between 1 and {VERIFY_MAX_TIMEOUT_SECS}"
            ));
        }
    }
    if let Some(w) = check_opt_u64(obj, "wait_secs")? {
        if w == 0 || w > VERIFY_MAX_WAIT_SECS {
            return Err(format!(
                "Property 'wait_secs' must be between 1 and {VERIFY_MAX_WAIT_SECS}"
            ));
        }
    }
    Ok(())
}
