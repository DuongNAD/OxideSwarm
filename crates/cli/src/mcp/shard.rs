//! MCP `shard` tool implementation (`AX-2`, `docs/design/0103-ax2-sharded-runs.md`).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::mpsc;

use rusty_grid_core::blob::{BlobId, OutputPattern, TaskInput, SANDBOX_ROOT};
use rusty_grid_core::blob_transfer::download_blob;
use rusty_grid_core::placement::{IsolationLevel, Placement, OPT_REPEATABLE_TAG, REQUIRE_PREFIX};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::{StagedFile, Task, TaskRequirements, TaskSpec, WorkspaceRef};

use crate::blobs::{BlobConnection, PreparedInputs, UploadReport};
use crate::cargo_build_once::{BuildOnceBackend, MAX_CARGO_BUILD_ONCE_MANIFEST_BYTES};
use crate::connect::{connect_master, save_output_artifacts};
use crate::matrix::{
    ensure_non_symlink_cell_dir, resolve_run_wait_secs, safe_deadline, CellStatus,
};
use crate::shard::{
    blob_matches_junit, check_build_once_path_collision, execute_build_once_with_blobs,
    execute_shards, filter_eligible_workers_for_build_once, junit,
    normalize_build_once_workers_with_mode, plan_build_once_groups_with_mode, scan_build_source,
    spread_shards_swrr, upload_build_source, validate_shard_count, BuildOnceOutcome, JunitSummary,
    ShardProgressEvent, ShardReport, BUILD_ONCE_NEXTEST_JUNIT_REL, DEFAULT_BUILD_ONCE_TIMEOUT_SECS,
    DEFAULT_JUNIT_GLOB, DEFAULT_SHARD_TIMEOUT_SECS,
};

use super::submit::{
    prepare_mcp_output_dir_in_dir, scan_mcp_inputs_in_dir, scan_mcp_workspace_in_dir,
};
use super::{
    check_opt_bool, check_opt_str, check_opt_u64, McpState, ToolCallContext, ToolCallResult,
    DEFAULT_MASTER_RPC_TIMEOUT, DEFAULT_MCP_MAX_OUTPUT_BYTES,
};

const BLOB_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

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

async fn connect_blob_bounded(
    target_addr: &str,
    secret: Option<&rusty_grid_core::cluster_auth::ClusterSecret>,
    deadline: tokio::time::Instant,
    ctx: &mut ToolCallContext,
    label: &str,
) -> Result<BlobConnection, String> {
    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return Err("Shard submission cancelled by client".to_string());
    }
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return Err(format!(
            "Timed out connecting to Master at {target_addr} for {label}"
        ));
    }
    let connect_deadline = deadline.min(now + DEFAULT_MASTER_RPC_TIMEOUT);
    let mut cancel_rx = ctx.cancel_rx.clone();
    tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => {
            ctx.aborted_by_cancel = true;
            Err("Shard submission cancelled by client".to_string())
        }
        res = tokio::time::timeout_at(connect_deadline, BlobConnection::connect(target_addr, secret)) => {
            match res {
                Ok(Ok(conn)) => Ok(conn),
                Ok(Err(e)) => Err(format!("Failed to connect to Master for {label}: {e}")),
                Err(_) => Err(format!("Timed out connecting to Master at {target_addr} for {label}")),
            }
        }
    }
}

async fn run_blob_io_bounded<T, E, F>(
    deadline: tokio::time::Instant,
    ctx: &mut ToolCallContext,
    label: &str,
    fut: F,
) -> Result<T, String>
where
    E: std::fmt::Display,
    F: std::future::Future<Output = Result<T, E>>,
{
    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return Err("Shard submission cancelled by client".to_string());
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(format!("Timed out during {label}"));
    }
    let mut cancel_rx = ctx.cancel_rx.clone();
    tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => {
            ctx.aborted_by_cancel = true;
            Err("Shard submission cancelled by client".to_string())
        }
        res = tokio::time::timeout_at(deadline, fut) => {
            match res {
                Ok(Ok(val)) => Ok(val),
                Ok(Err(e)) => Err(format!("Failed during {label}: {e}")),
                Err(_) => Err(format!("Timed out during {label}")),
            }
        }
    }
}

async fn close_blob_bounded(conn: BlobConnection) {
    let _ = tokio::time::timeout(BLOB_CLOSE_TIMEOUT, conn.close()).await;
}

fn resolve_mcp_confined_dir(cwd: &Path, raw: &str, label: &str) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err(format!("{label} must not contain NUL bytes"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    let path = Path::new(trimmed);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "{label} '{trimmed}' must not contain '..' or leave the working directory"
        ));
    }
    let canon_cwd = std::fs::canonicalize(cwd)
        .map_err(|e| format!("cannot resolve working directory '{}': {e}", cwd.display()))?;
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let rel = candidate.strip_prefix(cwd).map_err(|_| {
        format!(
            "{label} '{trimmed}' is outside the working directory '{}'",
            cwd.display()
        )
    })?;
    let mut cur = cwd.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                cur.push(part);
                let meta = std::fs::symlink_metadata(&cur)
                    .map_err(|e| format!("{label} '{trimmed}': {e}"))?;
                if junit::is_symlink_or_reparse_point(&meta) {
                    return Err(format!(
                        "{label} '{trimmed}' is or traverses a symbolic link or reparse point, which is refused"
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "{label} '{trimmed}' is not a relative path inside the working directory"
                ));
            }
        }
    }
    let canon_target =
        std::fs::canonicalize(&cur).map_err(|e| format!("{label} '{trimmed}': {e}"))?;
    if !canon_target.starts_with(&canon_cwd) {
        return Err(format!(
            "{label} '{trimmed}' resolves outside the working directory '{}'",
            cwd.display()
        ));
    }
    if !canon_target.is_dir() {
        return Err(format!("{label} '{trimmed}' is not a directory"));
    }
    Ok(cur)
}

fn resolve_mcp_confined_junit_out(cwd: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err("junit_out must not contain NUL bytes".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("junit_out cannot be empty".to_string());
    }
    if trimmed.ends_with('/') || trimmed.ends_with('\\') {
        return Err(format!(
            "junit_out '{trimmed}' must name a file, not a directory"
        ));
    }
    let path = Path::new(trimmed);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "junit_out '{trimmed}' must not contain '..' or leave the working directory"
        ));
    }
    if path.is_absolute() && path.strip_prefix(cwd).is_err() {
        return Err(format!(
            "junit_out '{trimmed}' is outside the working directory '{}'",
            cwd.display()
        ));
    }
    let rel = if path.is_absolute() {
        path.strip_prefix(cwd).unwrap()
    } else {
        path
    };
    let file_name = rel
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty() && *s != ".")
        .ok_or_else(|| format!("junit_out '{trimmed}' must name a file"))?;
    let parent_dir = match rel.parent() {
        Some(p) if !p.as_os_str().is_empty() && p != Path::new(".") => {
            prepare_mcp_output_dir_in_dir(cwd, &p.to_string_lossy())?
        }
        _ => cwd.to_path_buf(),
    };
    let target = parent_dir.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if junit::is_symlink_or_reparse_point(&meta) {
            return Err(format!(
                "junit_out '{trimmed}' is a symbolic link or reparse point, which is refused"
            ));
        }
        if meta.is_dir() {
            return Err(format!("junit_out '{trimmed}' exists and is a directory"));
        }
    }
    Ok(target)
}

fn parse_optional_string_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        return Err(format!("Property '{key}[{idx}]' must be a string"));
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("Property '{key}' must be an array of strings")),
    }
}

fn parse_optional_string_map(args: &Value, key: &str) -> Result<HashMap<String, String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(HashMap::new()),
        Some(Value::Object(map)) => {
            let mut out = HashMap::with_capacity(map.len());
            for (k, v) in map {
                match v.as_str() {
                    Some(s) => {
                        out.insert(k.clone(), s.to_string());
                    }
                    None => {
                        return Err(format!("Property '{key}.{k}' must be a string"));
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!(
            "Property '{key}' must be an object of string values"
        )),
    }
}

fn parse_optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("Property '{key}' must be a string")),
    }
}

pub(super) async fn tool_shard(
    state: &McpState,
    args: &Value,
    ctx: &mut ToolCallContext,
) -> ToolCallResult {
    let submit_started = Instant::now();
    let Some(obj) = args.as_object() else {
        return ToolCallResult::error("Tool 'arguments' must be a JSON object");
    };

    for bool_key in ["build_once", "fail_fast", "gpu", "repeatable"] {
        if let Err(e) = check_opt_bool(obj, bool_key) {
            return ToolCallResult::error(e);
        }
    }

    let count = match check_opt_u64(obj, "count") {
        Ok(Some(n)) => match usize::try_from(n) {
            Ok(n) => match validate_shard_count(n) {
                Ok(valid) => valid,
                Err(e) => return ToolCallResult::error(e),
            },
            Err(_) => return ToolCallResult::error("Property 'count' must be a positive integer"),
        },
        Ok(None) | Err(_) => {
            return ToolCallResult::error("Property 'count' must be a positive integer")
        }
    };

    let build_once = obj
        .get("build_once")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let build_once_mode_raw = match check_opt_str(obj, "build_once_mode") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let build_once_mode = match build_once_mode_raw {
        Some(raw) => {
            if !build_once {
                return ToolCallResult::error(
                    "Property 'build_once_mode' requires 'build_once: true'",
                );
            }
            match BuildOnceBackend::parse(raw) {
                Ok(mode) => mode,
                Err(e) => return ToolCallResult::error(format!("Property 'build_once_mode': {e}")),
            }
        }
        None => BuildOnceBackend::Auto,
    };
    let fail_fast = obj
        .get("fail_fast")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let task_type_raw = match check_opt_str(obj, "type") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let task_type = match task_type_raw {
        None => "command".to_string(),
        Some(raw) => {
            let lower = raw.to_ascii_lowercase();
            if lower != "command" && lower != "shell" {
                return ToolCallResult::error(format!(
                    "Property 'type' must be 'command' or 'shell', got '{raw}'"
                ));
            }
            lower
        }
    };

    let env_map = match parse_optional_string_map(args, "env") {
        Ok(map) => map,
        Err(e) => return ToolCallResult::error(e),
    };

    let extra_args = match parse_optional_string_array(args, "args") {
        Ok(arr) => arr,
        Err(e) => return ToolCallResult::error(e),
    };

    let workspace_obj = match obj.get("workspace") {
        None | Some(Value::Null) => None,
        Some(Value::Object(ws_obj)) => {
            let ws_name = match check_opt_str(ws_obj, "name") {
                Ok(Some(s)) if !s.trim().is_empty() => s.to_string(),
                Ok(_) => {
                    return ToolCallResult::error(
                        "Property 'workspace.name' must be a non-empty string",
                    )
                }
                Err(e) => return ToolCallResult::error(format!("workspace: {e}")),
            };
            let ws_cwd = match check_opt_str(ws_obj, "cwd") {
                Ok(v) => v,
                Err(e) => return ToolCallResult::error(format!("workspace: {e}")),
            };
            let ws_sync_dir = match ws_obj.get("sync_dir") {
                None => Some("."),
                Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => {
                    return ToolCallResult::error("Property 'workspace.sync_dir' must be a string")
                }
            };
            Some((ws_name, ws_cwd, ws_sync_dir))
        }
        Some(_) => return ToolCallResult::error("Property 'workspace' must be a JSON object"),
    };

    let script_raw = match check_opt_str(obj, "script") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let command_raw = match check_opt_str(obj, "command") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let interpreter_raw = match check_opt_str(obj, "interpreter") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let stdin_raw = match check_opt_str(obj, "stdin") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };

    let spec = if build_once {
        TaskSpec::Command {
            program: "cargo".to_string(),
            args: Vec::new(),
            env: env_map.clone(),
            working_dir: None,
            stdin: None,
        }
    } else if task_type == "shell" {
        let script = match script_raw.filter(|s| !s.trim().is_empty()) {
            Some(s) => s.to_string(),
            None => match command_raw.filter(|c| !c.trim().is_empty()) {
                Some(c) => c.to_string(),
                None => {
                    return ToolCallResult::error(
                        "Shell shard task requires a non-empty 'script' or 'command' property",
                    )
                }
            },
        };
        let interpreter = interpreter_raw.map(str::to_string);
        TaskSpec::ShellScript {
            script,
            interpreter,
            env: env_map.clone(),
        }
    } else {
        let program = match command_raw.filter(|c| !c.trim().is_empty()) {
            Some(c) => c.to_string(),
            None => {
                return ToolCallResult::error(
                    "Command shard task requires a non-empty 'command' property",
                )
            }
        };
        let stdin = stdin_raw.map(|s| s.as_bytes().to_vec());
        let working_dir = match workspace_obj.as_ref().and_then(|(_, cwd, _)| *cwd) {
            Some(raw_cwd) => match crate::cli_app::normalize_workspace_cwd(raw_cwd) {
                Ok(dir) => dir,
                Err(e) => return ToolCallResult::error(e),
            },
            None => None,
        };
        TaskSpec::Command {
            program,
            args: extra_args.clone(),
            env: env_map.clone(),
            working_dir,
            stdin,
        }
    };

    let mut placement_tags = Vec::new();
    let isolation_raw = match check_opt_str(obj, "isolation") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    if let Some(level) = isolation_raw {
        match IsolationLevel::parse_required(level) {
            Ok(parsed) => placement_tags.push(format!("{REQUIRE_PREFIX}iso={parsed}")),
            Err(e) => return ToolCallResult::error(format!("Invalid isolation: {e}")),
        }
    }
    let os_raw = match check_opt_str(obj, "os") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    if let Some(os) = os_raw {
        placement_tags.push(format!("{REQUIRE_PREFIX}os={os}"));
    }
    let arch_raw = match check_opt_str(obj, "arch") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    if let Some(arch) = arch_raw {
        placement_tags.push(format!("{REQUIRE_PREFIX}arch={arch}"));
    }
    let worker_raw = match check_opt_str(obj, "worker") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    if let Some(worker) = worker_raw {
        placement_tags.push(format!("{REQUIRE_PREFIX}worker={worker}"));
    }
    let req_tags = match parse_optional_string_array(args, "require_tags") {
        Ok(arr) => arr,
        Err(e) => return ToolCallResult::error(e),
    };
    for t in req_tags {
        placement_tags.push(format!("{REQUIRE_PREFIX}tag={t}"));
    }
    let req_tools = match parse_optional_string_array(args, "tools") {
        Ok(arr) => arr,
        Err(e) => return ToolCallResult::error(e),
    };
    for t in req_tools {
        placement_tags.push(format!("{REQUIRE_PREFIX}tool={t}"));
    }
    let placement = match Placement::from_task_tags(&placement_tags) {
        Ok(p) => p,
        Err(e) => return ToolCallResult::error(format!("Invalid placement constraints: {e}")),
    };

    let cores = match check_opt_u64(obj, "cores") {
        Ok(v) => v.map_or(1, |n| usize::try_from(n).unwrap_or(usize::MAX)),
        Err(e) => return ToolCallResult::error(e),
    };
    let ram_mb = match check_opt_u64(obj, "ram_mb") {
        Ok(v) => v.unwrap_or(0),
        Err(e) => return ToolCallResult::error(e),
    };
    let vram_mb = match check_opt_u64(obj, "vram_mb") {
        Ok(v) => v.filter(|&n| n > 0),
        Err(e) => return ToolCallResult::error(e),
    };
    let gpu = obj.get("gpu").and_then(Value::as_bool).unwrap_or(false) || vram_mb.is_some();
    let default_timeout = if build_once || workspace_obj.is_some() {
        DEFAULT_BUILD_ONCE_TIMEOUT_SECS
    } else {
        DEFAULT_SHARD_TIMEOUT_SECS
    };
    let timeout_secs = match check_opt_u64(obj, "timeout_secs") {
        Ok(v) => v.unwrap_or(default_timeout).max(1),
        Err(e) => return ToolCallResult::error(e),
    };
    let explicit_wait_secs = match check_opt_u64(obj, "wait_secs") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let max_retries = match super::parse_optional_u32(args, "max_retries") {
        Ok(v) => v,
        Err(err) => return err,
    };
    let repeatable = obj
        .get("repeatable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_output_bytes = match check_opt_u64(obj, "max_output_bytes") {
        Ok(v) => v
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
            .unwrap_or(DEFAULT_MCP_MAX_OUTPUT_BYTES),
        Err(e) => return ToolCallResult::error(e),
    };

    let requirements = TaskRequirements {
        cpu_cores: cores.max(1),
        ram_mb,
        gpu_required: gpu,
        timeout_secs,
        max_retries,
        vram_mb,
        extensions: Vec::new(),
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => return ToolCallResult::error(format!("cannot determine working directory: {e}")),
    };

    let junit_out_raw = match parse_optional_str(args, "junit_out") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let junit_out_path = match junit_out_raw {
        Some(raw) => match resolve_mcp_confined_junit_out(&cwd, raw) {
            Ok(p) => Some(p),
            Err(e) => return ToolCallResult::error(e),
        },
        None => None,
    };

    let out_dir_raw = match parse_optional_str(args, "output_dir") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let base_out_dir = match out_dir_raw {
        Some(raw) => match prepare_mcp_output_dir_in_dir(&cwd, raw) {
            Ok(dir) => Some(dir),
            Err(e) => return ToolCallResult::error(format!("Output directory error: {e}")),
        },
        None => None,
    };

    let user_outputs = match parse_optional_string_array(args, "outputs") {
        Ok(arr) => arr,
        Err(e) => return ToolCallResult::error(e),
    };

    let junit_glob_raw = match parse_optional_str(args, "junit_glob") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let junit_patterns: Vec<OutputPattern> = if junit_out_path.is_some() {
        if let Some(pat) = junit_glob_raw {
            match OutputPattern::parse(pat) {
                Ok(p) => vec![p],
                Err(e) => return ToolCallResult::error(format!("Invalid junit_glob: {e}")),
            }
        } else if build_once {
            vec![
                OutputPattern::parse(&format!("**/{BUILD_ONCE_NEXTEST_JUNIT_REL}"))
                    .expect("static pattern is valid"),
                OutputPattern::parse(DEFAULT_JUNIT_GLOB).expect("static pattern is valid"),
            ]
        } else {
            vec![OutputPattern::parse(DEFAULT_JUNIT_GLOB).expect("static pattern is valid")]
        }
    } else {
        Vec::new()
    };

    let mut effective_output_globs = user_outputs.clone();
    for pat in &junit_patterns {
        let s = pat.as_str().to_string();
        if !effective_output_globs.contains(&s) {
            effective_output_globs.push(s);
        }
    }

    let build_source_raw = match parse_optional_str(args, "build_source") {
        Ok(v) => v,
        Err(e) => return ToolCallResult::error(e),
    };
    let build_source_dir = if build_once {
        let raw = build_source_raw.unwrap_or(".");
        match resolve_mcp_confined_dir(&cwd, raw, "build_source") {
            Ok(dir) => Some(dir),
            Err(e) => return ToolCallResult::error(e),
        }
    } else {
        None
    };

    let raw_file_specs = match parse_optional_string_array(args, "files") {
        Ok(arr) => arr,
        Err(e) => return ToolCallResult::error(e),
    };

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Shard submission cancelled by client");
    }

    let has_workspace = workspace_obj.is_some();
    let has_raw_files = !raw_file_specs.is_empty();
    if has_workspace && build_once {
        return ToolCallResult::error(
            "Property 'workspace' cannot be used together with 'build_once'",
        );
    }
    if has_workspace && has_raw_files {
        return ToolCallResult::error("Property 'workspace' cannot be used together with 'files'");
    }

    let target_addr = match state.resolve_target_addr().await {
        Ok(addr) => addr,
        Err(e) => return ToolCallResult::error(e),
    };

    let rpc_timeout =
        Duration::from_secs(timeout_secs.clamp(2, 10)).max(DEFAULT_MASTER_RPC_TIMEOUT);
    let workers = match state
        .request_with_timeout(&ClientMessage::ListWorkers, rpc_timeout)
        .await
    {
        Ok(ClientResponse::WorkerList { workers }) => workers,
        Ok(ClientResponse::Error { message }) => {
            return ToolCallResult::error(format!("Failed to list workers: {message}"))
        }
        Ok(other) => {
            return ToolCallResult::error(format!(
                "Unexpected Master response to ListWorkers: {other:?}"
            ))
        }
        Err(e) => return ToolCallResult::error(format!("Failed to list workers: {e}")),
    };

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Shard submission cancelled by client");
    }

    let eligible = match filter_eligible_workers_for_build_once(
        &workers,
        &placement,
        &requirements,
        has_workspace,
        if build_once {
            Some(build_once_mode)
        } else {
            None
        },
    ) {
        Ok(e) => e,
        Err(e) => return ToolCallResult::error(e),
    };

    if has_workspace && eligible.len() > 1 {
        return ToolCallResult::error(format!(
            "Property 'workspace' cannot shard across {} eligible workers because workspaces hold a single-worker lock; specify 'worker' or use 'files' / 'build_once'",
            eligible.len()
        ));
    }

    let (eligible_for_swrr, platform_tools) = if build_once {
        match normalize_build_once_workers_with_mode(eligible, build_once_mode) {
            Ok(pair) => pair,
            Err(e) => return ToolCallResult::error(e),
        }
    } else {
        (eligible, Default::default())
    };

    let assignments = match spread_shards_swrr(count, &eligible_for_swrr, &placement) {
        Ok(a) => a,
        Err(e) => return ToolCallResult::error(e),
    };

    let extra_inputs: PreparedInputs = if !raw_file_specs.is_empty() {
        match scan_mcp_inputs_in_dir(&cwd, &raw_file_specs) {
            Ok(p) => p,
            Err(e) => return ToolCallResult::error(e),
        }
    } else {
        PreparedInputs::default()
    };
    if has_workspace && !extra_inputs.inputs.is_empty() {
        return ToolCallResult::error("Property 'workspace' cannot be used together with 'files'");
    }

    let ws_limits = state.workspace_limits;

    let mut run_deadline = safe_deadline(Duration::from_secs(resolve_run_wait_secs(
        explicit_wait_secs,
        assignments.len(),
        timeout_secs,
    )));
    let mut total_upload: Option<UploadReport> = None;
    let mut build_source_scan = None;
    if let Some(ref src_dir) = build_source_dir {
        let scan = match scan_build_source(src_dir, ws_limits) {
            Ok(s) => s,
            Err(e) => return ToolCallResult::error(e),
        };
        for file in scan.manifest.files() {
            if extra_inputs.inputs.iter().any(|i| i.path == file.path) {
                return ToolCallResult::error(format!(
                    "files input '{}' collides with scanned build_source file '{}'",
                    file.path, file.path
                ));
            }
        }
        let conn = match connect_blob_bounded(
            &target_addr,
            state.secret.as_ref(),
            run_deadline,
            ctx,
            "build_source upload",
        )
        .await
        {
            Ok(c) => c,
            Err(e) => return ToolCallResult::error(e),
        };
        let up_res = run_blob_io_bounded(
            run_deadline,
            ctx,
            "build_source upload",
            upload_build_source(&conn, &scan),
        )
        .await;
        close_blob_bounded(conn).await;
        match up_res {
            Ok(report) => total_upload = Some(report),
            Err(e) => return ToolCallResult::error(e),
        }
        build_source_scan = Some(scan);
    }

    if !extra_inputs.inputs.is_empty() {
        let conn = match connect_blob_bounded(
            &target_addr,
            state.secret.as_ref(),
            run_deadline,
            ctx,
            "input blob upload",
        )
        .await
        {
            Ok(c) => c,
            Err(e) => return ToolCallResult::error(e),
        };
        let up_res = run_blob_io_bounded(
            run_deadline,
            ctx,
            "input blob upload",
            crate::blobs::upload_inputs(&conn, &extra_inputs),
        )
        .await;
        close_blob_bounded(conn).await;
        match up_res {
            Ok(report) => {
                total_upload = Some(match total_upload {
                    Some(prev) => UploadReport {
                        blobs: prev.blobs + report.blobs,
                        uploaded: prev.uploaded + report.uploaded,
                        bytes: prev.bytes + report.bytes,
                    },
                    None => report,
                });
            }
            Err(e) => return ToolCallResult::error(e),
        }
    }

    let workspace_ref = match workspace_obj {
        Some((ws_name, _, sync_dir_opt)) => {
            if let Some(sync_dir) = sync_dir_opt {
                let scan = match scan_mcp_workspace_in_dir(&cwd, sync_dir, ws_limits) {
                    Ok(s) => s,
                    Err(e) => return ToolCallResult::error(e),
                };
                let conn = match connect_blob_bounded(
                    &target_addr,
                    state.secret.as_ref(),
                    run_deadline,
                    ctx,
                    "workspace blob upload",
                )
                .await
                {
                    Ok(c) => c,
                    Err(e) => return ToolCallResult::error(e),
                };
                let up_res = run_blob_io_bounded(
                    run_deadline,
                    ctx,
                    "workspace blob upload",
                    crate::blobs::upload_inputs(&conn, &scan.prepared),
                )
                .await;
                close_blob_bounded(conn).await;
                match up_res {
                    Ok(report) => total_upload = Some(report),
                    Err(e) => return ToolCallResult::error(e),
                }
                Some(WorkspaceRef::new(ws_name).with_tree(scan.manifest_id, scan.manifest_len))
            } else {
                Some(WorkspaceRef::new(ws_name))
            }
        }
        None => None,
    };

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Shard submission cancelled by client");
    }

    let addr_arc = Arc::new(target_addr.clone());
    let secret_arc = Arc::new(state.secret.clone());
    let connect = Arc::new(move || {
        let addr = Arc::clone(&addr_arc);
        let sec = Arc::clone(&secret_arc);
        async move {
            connect_master(&addr, sec.as_ref().as_ref())
                .await
                .map_err(|e| format!("Failed to connect to Master at {addr}: {e}"))
        }
    });

    let mut template_inputs = extra_inputs.inputs.clone();
    let mut build_once_map = None;
    let mut build_once_list: Vec<BuildOnceOutcome> = Vec::new();
    let mut nextest_config_staged: Option<StagedFile> = None;

    if let Some(ref scan) = build_source_scan {
        let manifest_input = TaskInput::tree(SANDBOX_ROOT, scan.manifest_id, scan.manifest_len);
        let user_worker = worker_raw;
        let (groups, config_rel_opt) = match plan_build_once_groups_with_mode(
            &assignments,
            &platform_tools,
            user_worker,
            &scan.manifest,
            &extra_inputs.inputs,
            junit_out_path.is_some(),
            build_once_mode,
        ) {
            Ok(res) => res,
            Err(e) => return ToolCallResult::error(e),
        };
        if let Some(ref cfg_rel) = config_rel_opt {
            if let Err(e) =
                check_build_once_path_collision(cfg_rel, &scan.manifest, &extra_inputs.inputs)
            {
                return ToolCallResult::error(e);
            }
            let cfg_toml =
                format!("[profile.default.junit]\npath = \"{BUILD_ONCE_NEXTEST_JUNIT_REL}\"\n");
            nextest_config_staged = Some(StagedFile::new(cfg_rel, cfg_toml.into_bytes(), false));
        }

        ctx.send_progress(
            0,
            Some(count as u64),
            format!(
                "Building {} platform artifact set(s) for {count} shards",
                groups.len()
            ),
        );

        let mut env_for_build = HashMap::new();
        if let Some(env_val) = args.get("env").and_then(Value::as_object) {
            for (k, v) in env_val {
                if let Some(val_str) = v.as_str() {
                    env_for_build.insert(k.clone(), val_str.to_string());
                }
            }
        }

        if explicit_wait_secs.is_none() {
            let run_wait_secs =
                resolve_run_wait_secs(None, groups.len() + assignments.len(), timeout_secs);
            run_deadline = safe_deadline(Duration::from_secs(run_wait_secs));
        }
        let shared_deadline = run_deadline;
        let build_once_budget =
            shared_deadline.saturating_duration_since(tokio::time::Instant::now());

        let dl_addr = Arc::new(target_addr.clone());
        let dl_secret = Arc::new(state.secret.clone());
        let dl_cancel = ctx.cancel_rx.clone();
        let download_blob_bytes = Arc::new(move |blob_id: BlobId, expected_size: u64| {
            let addr = Arc::clone(&dl_addr);
            let sec = Arc::clone(&dl_secret);
            let mut cancel_rx = dl_cancel.clone();
            async move {
                if expected_size > MAX_CARGO_BUILD_ONCE_MANIFEST_BYTES {
                    return Err(format!(
                        "cargo build-once manifest size {expected_size} exceeds limit {MAX_CARGO_BUILD_ONCE_MANIFEST_BYTES}"
                    ));
                }
                if *cancel_rx.borrow() {
                    return Err("Shard submission cancelled by client".to_string());
                }
                let now = tokio::time::Instant::now();
                if now >= shared_deadline {
                    return Err(format!(
                        "Timed out connecting to Master at {addr} for build-once manifest download"
                    ));
                }
                let connect_deadline = shared_deadline.min(now + DEFAULT_MASTER_RPC_TIMEOUT);
                let conn = tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => {
                        return Err("Shard submission cancelled by client".to_string());
                    }
                    res = tokio::time::timeout_at(
                        connect_deadline,
                        BlobConnection::connect(&addr, sec.as_ref().as_ref()),
                    ) => {
                        res.map_err(|_| {
                            format!(
                                "Timed out connecting to Master at {addr} for build-once manifest download"
                            )
                        })?
                        .map_err(|e| {
                            format!("Failed to connect to Master for build-once manifest download: {e}")
                        })?
                    }
                };
                let mut buf = Vec::new();
                let res = tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => {
                        Err("Shard submission cancelled by client".to_string())
                    }
                    dl = tokio::time::timeout_at(
                        shared_deadline,
                        download_blob(&conn, blob_id, Some(expected_size), &mut buf),
                    ) => {
                        match dl {
                            Ok(Ok(_)) => Ok(()),
                            Ok(Err(e)) => Err(format!("Failed to download build-once manifest blob: {e}")),
                            Err(_) => Err("Timed out downloading build-once manifest blob".to_string()),
                        }
                    }
                };
                close_blob_bounded(conn).await;
                res?;
                Ok(buf)
            }
        });

        let outcomes = match execute_build_once_with_blobs(
            &groups,
            &manifest_input,
            &extra_inputs.inputs,
            &placement,
            &requirements,
            &env_for_build,
            &extra_args,
            repeatable,
            &workers,
            build_once_budget,
            Some(ctx.cancel_rx.clone()),
            Arc::clone(&connect),
            download_blob_bytes,
        )
        .await
        {
            Ok(map) => map,
            Err(e) => return ToolCallResult::error(e),
        };
        build_once_list = outcomes.values().cloned().collect();
        build_once_map = Some(outcomes);
        template_inputs.insert(0, manifest_input);
    }

    ctx.send_progress(0, Some(count as u64), format!("Starting {count} shard(s)"));

    let mut template = Task::new(spec, requirements.clone())
        .with_placement(&placement)
        .with_inputs(template_inputs)
        .with_output_globs(effective_output_globs);
    if repeatable {
        template.tags.push(OPT_REPEATABLE_TAG.to_string());
    }
    if let Some(ws) = workspace_ref {
        template = template.with_workspace(ws);
    }

    let shard_wait_budget = run_deadline.saturating_duration_since(tokio::time::Instant::now());
    let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<ShardProgressEvent>();
    let exec_fut = execute_shards(
        assignments,
        &workers,
        &template,
        build_once_map.as_ref(),
        nextest_config_staged.as_ref(),
        &extra_args,
        shard_wait_budget,
        fail_fast,
        Some(ctx.cancel_rx.clone()),
        Some(prog_tx),
        connect,
    );

    let progress_fut = async {
        let mut completed = 0u64;
        while let Some(ev) = prog_rx.recv().await {
            match ev {
                ShardProgressEvent::Submitted { task_id, .. } => {
                    state.record_submitted(task_id, submit_started).await;
                }
                ShardProgressEvent::Finished {
                    shard_index,
                    status,
                } => {
                    completed += 1;
                    ctx.send_progress(
                        completed,
                        Some(count as u64),
                        format!("Shard {shard_index}/{count} -> {}", status.as_str()),
                    );
                }
            }
        }
    };

    let (mut executions, ()) = tokio::join!(exec_fut, progress_fut);

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Shard submission cancelled by client");
    }

    let any_outputs = executions
        .iter()
        .any(|e| e.result.as_ref().is_some_and(|r| !r.outputs.is_empty()));
    let mut junit_inputs = Vec::with_capacity(executions.len());

    if any_outputs && (base_out_dir.is_some() || junit_out_path.is_some()) {
        let dl_deadline = run_deadline.max(
            tokio::time::Instant::now()
                + Duration::from_secs(timeout_secs).min(DEFAULT_MASTER_RPC_TIMEOUT),
        );
        match connect_blob_bounded(
            &target_addr,
            state.secret.as_ref(),
            dl_deadline,
            ctx,
            "output download",
        )
        .await
        {
            Ok(conn) => {
                let mut junit_downloaded_bytes = 0u64;
                let mut aborted = false;
                for exec in &mut executions {
                    if ctx.is_cancelled() {
                        ctx.aborted_by_cancel = true;
                        aborted = true;
                        break;
                    }
                    let Some(ref result) = exec.result else {
                        continue;
                    };
                    if let Some(ref out_dir) = base_out_dir {
                        if !result.outputs.is_empty() {
                            match ensure_non_symlink_cell_dir(out_dir, &exec.assignment.slug) {
                                Ok(shard_dir) => {
                                    match run_blob_io_bounded(
                                        dl_deadline,
                                        ctx,
                                        "output download",
                                        crate::blobs::download_outputs(
                                            &conn,
                                            &result.outputs,
                                            &shard_dir,
                                        ),
                                    )
                                    .await
                                    {
                                        Ok(paths) => exec.saved_outputs = Some(paths),
                                        Err(e) => {
                                            if ctx.aborted_by_cancel {
                                                aborted = true;
                                                break;
                                            }
                                            exec.download_error = Some(e);
                                        }
                                    }
                                }
                                Err(e) => {
                                    exec.download_error = Some(e);
                                }
                            }
                        }
                    }
                    if junit_out_path.is_some() {
                        let mut blobs = Vec::new();
                        let mut junit_dl_error: Option<String> = None;
                        for output in &result.outputs {
                            if blob_matches_junit(&output.path, &junit_patterns) {
                                if let Err(budget_err) = junit::check_junit_blob_budget(
                                    output.size,
                                    &mut junit_downloaded_bytes,
                                ) {
                                    let msg = format!(
                                        "Refused JUnit blob '{}': {budget_err}",
                                        output.path
                                    );
                                    junit_dl_error.get_or_insert_with(|| msg.clone());
                                    exec.download_error.get_or_insert(msg);
                                    continue;
                                }
                                let mut buf = Vec::new();
                                match run_blob_io_bounded(
                                    dl_deadline,
                                    ctx,
                                    &format!("JUnit blob '{}' download", output.path),
                                    download_blob(&conn, output.id, Some(output.size), &mut buf),
                                )
                                .await
                                {
                                    Ok(_) => blobs.push(junit::ShardJunitBlob {
                                        path: output.path.clone(),
                                        bytes: buf,
                                    }),
                                    Err(e) => {
                                        if ctx.aborted_by_cancel {
                                            aborted = true;
                                            break;
                                        }
                                        junit_dl_error.get_or_insert_with(|| e.clone());
                                        exec.download_error.get_or_insert(e);
                                    }
                                }
                            }
                        }
                        if aborted {
                            break;
                        }
                        let (junit_status, junit_error) = if junit_dl_error.is_some() {
                            (CellStatus::Error, exec.download_error.clone())
                        } else {
                            (exec.status, None)
                        };
                        junit_inputs.push(junit::ShardJunitInput {
                            shard_index: exec.assignment.index,
                            status: junit_status,
                            duration_ms: result.execution_time_ms,
                            stderr_excerpt: result.stderr_str().trim().to_string(),
                            error: junit_error,
                            blobs,
                        });
                    }
                }
                close_blob_bounded(conn).await;
                if aborted {
                    return ToolCallResult::error("Shard submission cancelled by client");
                }
            }
            Err(e) => return ToolCallResult::error(e),
        }
    }

    if junit_out_path.is_some() {
        for exec in &executions {
            if let Some(ref r) = exec.result {
                if !any_outputs {
                    junit_inputs.push(junit::ShardJunitInput {
                        shard_index: exec.assignment.index,
                        status: exec.status,
                        duration_ms: r.execution_time_ms,
                        stderr_excerpt: r.stderr_str().trim().to_string(),
                        error: exec.error.clone(),
                        blobs: Vec::new(),
                    });
                }
            } else {
                junit_inputs.push(junit::ShardJunitInput {
                    shard_index: exec.assignment.index,
                    status: exec.status,
                    duration_ms: 0,
                    stderr_excerpt: exec.error.clone().unwrap_or_default(),
                    error: exec.error.clone(),
                    blobs: Vec::new(),
                });
            }
        }
    }

    if let Some(ref out_dir) = base_out_dir {
        for exec in &mut executions {
            let Some(ref result) = exec.result else {
                continue;
            };
            if !result.artifacts.is_empty() {
                match ensure_non_symlink_cell_dir(out_dir, &exec.assignment.slug) {
                    Ok(shard_dir) => match save_output_artifacts(&result.artifacts, &shard_dir) {
                        Ok(paths) => exec.saved_artifacts = Some(paths),
                        Err(e) => {
                            exec.download_error
                                .get_or_insert_with(|| format!("Failed to save artifacts: {e}"));
                        }
                    },
                    Err(e) => {
                        exec.download_error.get_or_insert(e);
                    }
                }
            }
        }
    }

    let (junit_summary, junit_error) = if let Some(ref jpath) = junit_out_path {
        let glob_desc = junit_patterns
            .iter()
            .map(OutputPattern::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        match junit::merge_shard_junit_inputs(junit_inputs, &glob_desc) {
            Ok(merged) => match junit::write_junit_atomic(jpath, &merged.xml) {
                Ok(()) => (
                    Some(JunitSummary {
                        output_path: jpath.display().to_string(),
                        tests: merged.tests,
                        failures: merged.failures,
                        errors: merged.errors,
                        skipped: merged.skipped,
                        time_secs: merged.time_secs,
                        suites: merged.suites,
                        synthesized_shards: merged.synthesized_shards,
                        parse_errors: merged.parse_errors,
                    }),
                    None,
                ),
                Err(e) => (None, Some(e)),
            },
            Err(e) => (None, Some(e)),
        }
    } else {
        (None, None)
    };

    let executed_count = executions
        .iter()
        .filter(|e| e.result.is_some())
        .count()
        .max(1);
    let per_shard_max_bytes = if max_output_bytes == 0 {
        0
    } else {
        (max_output_bytes / executed_count)
            .max(512)
            .min(max_output_bytes)
    };

    let waited_ms = submit_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let report = ShardReport::from_executions(
        executions,
        waited_ms,
        per_shard_max_bytes,
        build_once_list,
        junit_summary,
        junit_error,
        total_upload,
    );

    let is_error = report.any_failed();
    let mut out = ToolCallResult::ok_json(&report.to_json());
    out.is_error = is_error;
    out
}

#[cfg(test)]
mod e5_shard_tests {
    use super::*;
    use crate::mcp::ToolContent;
    use serde_json::json;

    #[tokio::test]
    async fn e5_tool_shard_rejects_malformed_env_args_and_outputs_instead_of_dropping() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();
        for (field, args) in [
            (
                "env",
                json!({"count": 2, "command": "echo", "env": {"FOO": 123}}),
            ),
            (
                "env",
                json!({"count": 2, "command": "echo", "env": "FOO=1"}),
            ),
            (
                "args",
                json!({"count": 2, "command": "echo", "args": ["ok", 42]}),
            ),
            ("args", json!({"count": 2, "command": "echo", "args": "ok"})),
            (
                "outputs",
                json!({"count": 2, "command": "echo", "outputs": [123]}),
            ),
            (
                "files",
                json!({"count": 2, "command": "echo", "files": [123]}),
            ),
            (
                "require_tags",
                json!({"count": 2, "command": "echo", "require_tags": ["ok", 9]}),
            ),
            (
                "tools",
                json!({"count": 2, "command": "echo", "tools": "cargo"}),
            ),
            (
                "junit_out",
                json!({"count": 2, "command": "echo", "junit_out": 42}),
            ),
            (
                "output_dir",
                json!({"count": 2, "command": "echo", "output_dir": true}),
            ),
        ] {
            let res = tool_shard(&state, &args, &mut ctx).await;
            assert!(res.is_error, "malformed {field} must error");
            let ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains(field),
                "expected '{field}' error upfront (before ListWorkers), got: {text}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn e5_resolve_mcp_confined_dir_refuses_windows_junction() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let junction = cwd.join("junc");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J should succeed");

        let err = resolve_mcp_confined_dir(&cwd, "junc", "build_source").unwrap_err();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "junction must be refused, got: {err}"
        );
    }

    #[tokio::test]
    async fn bug162_tool_shard_rejects_non_object_and_wrong_scalar_types_upfront() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();

        for bad_root in [json!(123), json!([]), json!("echo")] {
            let res = tool_shard(&state, &bad_root, &mut ctx).await;
            assert!(res.is_error, "non-object args must error");
            let ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains("object"),
                "expected object error, got: {text}"
            );
        }

        for (field, args) in [
            (
                "build_once",
                json!({"count": 2, "command": "echo", "build_once": "true"}),
            ),
            (
                "build_once_mode",
                json!({"count": 2, "command": "echo", "build_once": true, "build_once_mode": 42}),
            ),
            (
                "fail_fast",
                json!({"count": 2, "command": "echo", "fail_fast": "yes"}),
            ),
            ("type", json!({"count": 2, "command": "echo", "type": 123})),
            (
                "type",
                json!({"count": 2, "command": "echo", "type": "bogus"}),
            ),
            (
                "interpreter",
                json!({"count": 2, "type": "shell", "script": "echo hi", "interpreter": 9}),
            ),
            ("stdin", json!({"count": 2, "command": "echo", "stdin": 42})),
            (
                "isolation",
                json!({"count": 2, "command": "echo", "isolation": 1}),
            ),
            ("os", json!({"count": 2, "command": "echo", "os": true})),
            ("arch", json!({"count": 2, "command": "echo", "arch": 64})),
            (
                "worker",
                json!({"count": 2, "command": "echo", "worker": 7}),
            ),
            (
                "cores",
                json!({"count": 2, "command": "echo", "cores": "4"}),
            ),
            (
                "ram_mb",
                json!({"count": 2, "command": "echo", "ram_mb": -1}),
            ),
            (
                "vram_mb",
                json!({"count": 2, "command": "echo", "vram_mb": "4096"}),
            ),
            ("gpu", json!({"count": 2, "command": "echo", "gpu": "yes"})),
            (
                "timeout_secs",
                json!({"count": 2, "command": "echo", "timeout_secs": -5}),
            ),
            (
                "wait_secs",
                json!({"count": 2, "command": "echo", "wait_secs": "10"}),
            ),
            (
                "repeatable",
                json!({"count": 2, "command": "echo", "repeatable": "yes"}),
            ),
            (
                "max_output_bytes",
                json!({"count": 2, "command": "echo", "max_output_bytes": "1024"}),
            ),
            (
                "workspace",
                json!({"count": 2, "command": "echo", "workspace": "ws1"}),
            ),
            (
                "workspace",
                json!({"count": 2, "command": "echo", "workspace": {"name": ""}}),
            ),
            (
                "sync_dir",
                json!({"count": 2, "command": "echo", "workspace": {"name": "ws1", "sync_dir": 123}}),
            ),
            (
                "cwd",
                json!({"count": 2, "command": "echo", "workspace": {"name": "ws1", "cwd": 42}}),
            ),
        ] {
            let res = tool_shard(&state, &args, &mut ctx).await;
            assert!(res.is_error, "malformed {field} must error");
            let ToolContent::Text { text } = &res.content[0];
            assert!(
                text.contains(field),
                "expected '{field}' error upfront (before ListWorkers), got: {text}"
            );
        }
    }

    #[test]
    fn bug162_resolve_mcp_confined_paths_reject_nul_and_trailing_separator() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        std::fs::create_dir_all(&cwd).unwrap();

        let err_dir_nul = resolve_mcp_confined_dir(&cwd, "sub\0dir", "build_source").unwrap_err();
        assert!(
            err_dir_nul.contains("NUL"),
            "NUL byte in dir must be rejected, got: {err_dir_nul}"
        );

        let err_junit_nul = resolve_mcp_confined_junit_out(&cwd, "out\0.xml").unwrap_err();
        assert!(
            err_junit_nul.contains("NUL"),
            "NUL byte in junit_out must be rejected, got: {err_junit_nul}"
        );

        for bad_trailing in ["reports/", "reports\\"] {
            let err = resolve_mcp_confined_junit_out(&cwd, bad_trailing).unwrap_err();
            assert!(
                err.contains("file") || err.contains("directory"),
                "trailing separator '{bad_trailing}' must be rejected as non-file, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn bug162_tool_shard_blob_upload_honours_deadline_and_cancellation() {
        use rusty_grid_core::capabilities::WorkerCapabilities;
        use rusty_grid_core::protocol::{MessageTransport, PROTOCOL_VERSION_CURRENT};
        use uuid::Uuid;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = WorkerCapabilities {
            cpu_cores: 4,
            ram_mb: 8192,
            tags: vec![
                format!("id:{}", Uuid::new_v4()),
                "state:idle".to_string(),
                "os:linux".to_string(),
                "arch:x86_64".to_string(),
            ],
            ..WorkerCapabilities::default()
        };

        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let w = worker.clone();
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
                                        workers: vec![w.clone()],
                                    })
                                    .await;
                            }
                            // Stall silently on any blob upload request.
                            _ => {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                break;
                            }
                        }
                    }
                });
            }
        });

        let state = McpState::new(addr.to_string(), None);

        // 1. Stalled blob upload must time out under explicit wait_secs instead of hanging.
        let mut ctx_to = ToolCallContext::default();
        let args_to = json!({
            "count": 1,
            "command": "echo",
            "files": ["Cargo.toml"],
            "wait_secs": 1
        });
        let res_to = tokio::time::timeout(
            Duration::from_secs(4),
            tool_shard(&state, &args_to, &mut ctx_to),
        )
        .await
        .expect("stalled blob upload must time out within wait_secs, not hang");
        assert!(res_to.is_error, "timed-out upload must return error");
        let ToolContent::Text { text } = &res_to.content[0];
        assert!(
            text.to_ascii_lowercase().contains("timed out"),
            "expected upload timeout error, got: {text}"
        );

        // 2. Client cancellation during stalled blob upload must abort promptly.
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut ctx_cancel = ToolCallContext {
            cancel_rx,
            ..ToolCallContext::default()
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = cancel_tx.send(true);
        });
        let args_cancel = json!({
            "count": 1,
            "command": "echo",
            "files": ["Cargo.toml"],
            "wait_secs": 30
        });
        let res_cancel = tokio::time::timeout(
            Duration::from_secs(4),
            tool_shard(&state, &args_cancel, &mut ctx_cancel),
        )
        .await
        .expect("cancelled blob upload must abort promptly instead of waiting for wait_secs");
        assert!(res_cancel.is_error && ctx_cancel.aborted_by_cancel);
        let ToolContent::Text { text } = &res_cancel.content[0];
        assert!(
            text.to_ascii_lowercase().contains("cancelled"),
            "expected cancellation error, got: {text}"
        );

        srv.abort();
    }
}
