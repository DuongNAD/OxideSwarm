//! MCP `submit` tool implementation and input/output staging helpers, split out of `mcp.rs`
//! (design 0080, MAINT-2).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};

use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::placement::{IsolationLevel, Placement, REQUIRE_PREFIX};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};

use crate::connect::save_output_artifacts;

use super::{
    McpState, ToolCallContext, ToolCallResult, ToolContent, DEFAULT_MASTER_RPC_TIMEOUT,
    DEFAULT_MCP_MAX_OUTPUT_BYTES, DEFAULT_WAIT_MARGIN_SECS,
};

/// Maximum subdirectory nesting depth inspected when validating MCP staged directories.
const MAX_DIR_TREE_DEPTH: usize = 64;

/// Default upper bound for blob uploads/downloads performed inside MCP `submit`.
const DEFAULT_MCP_BLOB_TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

async fn connect_blob_bounded(
    target_addr: &str,
    secret: Option<&rusty_grid_core::cluster_auth::ClusterSecret>,
    ctx: &mut ToolCallContext,
    task_id: rusty_grid_core::task::TaskId,
    connect_timeout: Duration,
    kind: &str,
) -> Result<crate::blobs::BlobConnection, ToolCallResult> {
    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return Err(ToolCallResult::error(format!(
            "Task {task_id} cancelled by client"
        )));
    }
    let mut cancel_rx = ctx.cancel_rx.clone();
    let mut cancel_closed = false;
    let connect_fut = tokio::time::timeout(
        connect_timeout,
        crate::blobs::BlobConnection::connect(target_addr, secret),
    );
    tokio::pin!(connect_fut);
    loop {
        if *cancel_rx.borrow() {
            ctx.aborted_by_cancel = true;
            return Err(ToolCallResult::error(format!(
                "Task {task_id} cancelled by client"
            )));
        }
        tokio::select! {
            biased;
            res = cancel_rx.changed(), if !cancel_closed => {
                if res.is_err() {
                    cancel_closed = true;
                    continue;
                }
                if *cancel_rx.borrow() {
                    ctx.aborted_by_cancel = true;
                    return Err(ToolCallResult::error(format!(
                        "Task {task_id} cancelled by client"
                    )));
                }
            }
            res = &mut connect_fut => {
                return match res {
                    Ok(Ok(conn)) => Ok(conn),
                    Ok(Err(e)) => Err(ToolCallResult::error(format!(
                        "Failed to connect to Master for {kind}: {e}"
                    ))),
                    Err(_) => Err(ToolCallResult::error(format!(
                        "Timed out connecting to Master at {target_addr} for {kind}"
                    ))),
                };
            }
        }
    }
}

async fn upload_blobs_bounded(
    conn: &crate::blobs::BlobConnection,
    prepared: &crate::blobs::PreparedInputs,
    ctx: &mut ToolCallContext,
    task_id: rusty_grid_core::task::TaskId,
    upload_deadline: tokio::time::Instant,
    kind: &str,
) -> Result<crate::blobs::UploadReport, ToolCallResult> {
    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return Err(ToolCallResult::error(format!(
            "Task {task_id} cancelled by client"
        )));
    }
    let mut cancel_rx = ctx.cancel_rx.clone();
    let mut cancel_closed = false;
    let upload_fut =
        tokio::time::timeout_at(upload_deadline, crate::blobs::upload_inputs(conn, prepared));
    tokio::pin!(upload_fut);
    loop {
        if *cancel_rx.borrow() {
            ctx.aborted_by_cancel = true;
            return Err(ToolCallResult::error(format!(
                "Task {task_id} cancelled by client"
            )));
        }
        tokio::select! {
            biased;
            res = cancel_rx.changed(), if !cancel_closed => {
                if res.is_err() {
                    cancel_closed = true;
                    continue;
                }
                if *cancel_rx.borrow() {
                    ctx.aborted_by_cancel = true;
                    return Err(ToolCallResult::error(format!(
                        "Task {task_id} cancelled by client"
                    )));
                }
            }
            res = &mut upload_fut => {
                return match res {
                    Ok(Ok(report)) => Ok(report),
                    Ok(Err(e)) => Err(ToolCallResult::error(format!(
                        "Failed to upload {kind}: {e}"
                    ))),
                    Err(_) => Err(ToolCallResult::error(format!(
                        "Timed out uploading {kind} to Master"
                    ))),
                };
            }
        }
    }
}

fn reject_symlinks_in_dir_tree(root: &std::path::Path) -> Result<(), String> {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| format!("cannot read directory '{}': {e}", dir.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("cannot read directory '{}': {e}", dir.display()))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("cannot inspect '{}': {e}", path.display()))?;
            if is_link_or_reparse(&meta) {
                return Err(format!(
                    "'{}' is a symbolic link or reparse point; symbolic links are refused in MCP submit files",
                    path.display()
                ));
            }
            if meta.is_dir() {
                if depth >= MAX_DIR_TREE_DEPTH {
                    return Err(format!(
                        "directory '{}' exceeds maximum nesting depth of {MAX_DIR_TREE_DEPTH}",
                        path.display()
                    ));
                }
                stack.push((path, depth + 1));
            }
        }
    }
    Ok(())
}

fn rel_path_within_cwd(
    cwd: &std::path::Path,
    canon_cwd: &std::path::Path,
    path: &std::path::Path,
) -> Option<std::path::PathBuf> {
    if !path.is_absolute() {
        return Some(path.to_path_buf());
    }
    if let Ok(rel) = path
        .strip_prefix(cwd)
        .or_else(|_| path.strip_prefix(canon_cwd))
    {
        return Some(rel.to_path_buf());
    }
    let ancestors: Vec<&std::path::Path> = path.ancestors().collect();
    for anc in ancestors.into_iter().rev() {
        if let Ok(canon_anc) = std::fs::canonicalize(anc) {
            if canon_anc == *canon_cwd {
                return path
                    .strip_prefix(anc)
                    .ok()
                    .map(std::path::Path::to_path_buf);
            }
        }
    }
    None
}

/// Validates that every `LOCAL[:SANDBOX]` spec in `specs` stays inside `cwd` and neither is nor
/// traverses a symbolic link, then hashes the inputs via [`crate::blobs::scan_input_paths`].
pub fn scan_mcp_inputs_in_dir(
    cwd: &std::path::Path,
    specs: &[String],
) -> Result<crate::blobs::PreparedInputs, String> {
    use std::path::Component;

    let canon_cwd = std::fs::canonicalize(cwd)
        .map_err(|e| format!("cannot resolve working directory '{}': {e}", cwd.display()))?;

    let mut checked_specs = Vec::with_capacity(specs.len());
    for spec in specs {
        let (local, dest) = crate::blobs::parse_input_spec(spec)?;
        if local.as_os_str().is_empty() {
            return Err("input path cannot be empty".to_string());
        }
        if local
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(format!(
                "path '{}' must not contain '..' or leave the working directory",
                local.display()
            ));
        }

        let rel_path = rel_path_within_cwd(cwd, &canon_cwd, &local).ok_or_else(|| {
            format!(
                "path '{}' is outside the working directory '{}'",
                local.display(),
                cwd.display()
            )
        })?;

        let mut cur = cwd.to_path_buf();
        let mut normal_parts: Vec<String> = Vec::new();
        for comp in rel_path.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => {
                    normal_parts.push(part.to_string_lossy().into_owned());
                    cur.push(part);
                    let meta = std::fs::symlink_metadata(&cur)
                        .map_err(|e| format!("'{}': {e}", local.display()))?;
                    if is_link_or_reparse(&meta) {
                        return Err(format!(
                            "'{}' is or traverses a symbolic link or reparse point ('{}'), which is refused in MCP submit files",
                            local.display(),
                            cur.display()
                        ));
                    }
                }
                _ => {
                    return Err(format!(
                        "path '{}' is not a relative path inside the working directory",
                        local.display()
                    ));
                }
            }
        }

        let target_meta =
            std::fs::symlink_metadata(&cur).map_err(|e| format!("'{}': {e}", local.display()))?;
        if is_link_or_reparse(&target_meta) {
            return Err(format!(
                "'{}' is a symbolic link or reparse point, which is refused in MCP submit files",
                local.display()
            ));
        }
        let canon_target =
            std::fs::canonicalize(&cur).map_err(|e| format!("'{}': {e}", local.display()))?;
        if !canon_target.starts_with(&canon_cwd) {
            return Err(format!(
                "path '{}' resolves outside the working directory '{}'",
                local.display(),
                cwd.display()
            ));
        }
        if target_meta.is_dir() {
            reject_symlinks_in_dir_tree(&cur)?;
        }

        let effective_dest = match dest {
            Some(d) => Some(d),
            None if !normal_parts.is_empty() => Some(normal_parts.join("/")),
            None => Some(rusty_grid_core::blob::SANDBOX_ROOT.to_string()),
        };
        checked_specs.push((cur, effective_dest));
    }

    crate::blobs::scan_input_paths_with_limits(&checked_specs, crate::blobs::InputLimits::default())
}

/// Validates that `raw_sync_dir` stays inside `cwd`, contains no `..`, and neither is nor
/// traverses a symbolic link along the path from `cwd` to `raw_sync_dir`, then scans the
/// workspace tree via [`crate::blobs::scan_workspace_source`].
pub fn scan_mcp_workspace_in_dir(
    cwd: &std::path::Path,
    raw_sync_dir: &str,
    limits: crate::blobs::WorkspaceLimits,
) -> Result<crate::blobs::WorkspaceScan, String> {
    use std::path::Component;

    let trimmed = raw_sync_dir.trim();
    if trimmed.is_empty() {
        return Err("workspace.sync_dir cannot be empty".to_string());
    }
    let sync_path = std::path::Path::new(trimmed);
    if sync_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!(
            "workspace.sync_dir '{}' must not contain '..' or leave the working directory",
            sync_path.display()
        ));
    }

    let canon_cwd = std::fs::canonicalize(cwd)
        .map_err(|e| format!("cannot resolve working directory '{}': {e}", cwd.display()))?;

    let rel_path = rel_path_within_cwd(cwd, &canon_cwd, sync_path).ok_or_else(|| {
        format!(
            "workspace.sync_dir '{}' is outside the working directory '{}'",
            sync_path.display(),
            cwd.display()
        )
    })?;

    let mut cur = cwd.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                cur.push(part);
                let meta = std::fs::symlink_metadata(&cur)
                    .map_err(|e| format!("'{}': {e}", sync_path.display()))?;
                if is_link_or_reparse(&meta) {
                    return Err(format!(
                        "'{}' is or traverses a symbolic link or reparse point ('{}'), which is refused in MCP workspace.sync_dir",
                        sync_path.display(),
                        cur.display()
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "workspace.sync_dir '{}' is not a relative path inside the working directory",
                    sync_path.display()
                ));
            }
        }
    }

    let target_meta =
        std::fs::symlink_metadata(&cur).map_err(|e| format!("'{}': {e}", sync_path.display()))?;
    if is_link_or_reparse(&target_meta) {
        return Err(format!(
            "'{}' is a symbolic link or reparse point, which is refused in MCP workspace.sync_dir",
            sync_path.display()
        ));
    }
    if !target_meta.is_dir() {
        return Err(format!(
            "workspace.sync_dir '{}' is not a directory",
            sync_path.display()
        ));
    }
    let canon_target =
        std::fs::canonicalize(&cur).map_err(|e| format!("'{}': {e}", sync_path.display()))?;
    if !canon_target.starts_with(&canon_cwd) {
        return Err(format!(
            "workspace.sync_dir '{}' resolves outside the working directory '{}'",
            sync_path.display(),
            cwd.display()
        ));
    }

    crate::blobs::scan_workspace_source(&cur, limits)
}

/// Validates that `raw` stays inside `cwd`, contains no `..`, and neither is nor traverses a
/// symbolic link, creating missing directory components one by one and returning the checked
/// directory path.
pub fn prepare_mcp_output_dir_in_dir(
    cwd: &std::path::Path,
    raw: &str,
) -> Result<std::path::PathBuf, String> {
    use std::path::Component;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("output_dir cannot be empty".to_string());
    }
    let out_path = std::path::Path::new(trimmed);
    if out_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!(
            "output_dir '{}' must not contain '..' or leave the working directory",
            out_path.display()
        ));
    }

    let canon_cwd = std::fs::canonicalize(cwd)
        .map_err(|e| format!("cannot resolve working directory '{}': {e}", cwd.display()))?;

    let rel_path = rel_path_within_cwd(cwd, &canon_cwd, out_path).ok_or_else(|| {
        format!(
            "output_dir '{}' is outside the working directory '{}'",
            out_path.display(),
            cwd.display()
        )
    })?;

    let mut cur = cwd.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                cur.push(part);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if is_link_or_reparse(&meta) {
                            return Err(format!(
                                "output_dir '{}' is or traverses a symbolic link or reparse point ('{}'), which is refused in MCP output_dir",
                                out_path.display(),
                                cur.display()
                            ));
                        }
                        if !meta.is_dir() {
                            return Err(format!(
                                "output_dir '{}': '{}' exists and is not a directory",
                                out_path.display(),
                                cur.display()
                            ));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        match std::fs::create_dir(&cur) {
                            Ok(()) => {}
                            Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(ce) => {
                                return Err(format!(
                                    "output_dir '{}': cannot create directory '{}': {ce}",
                                    out_path.display(),
                                    cur.display()
                                ));
                            }
                        }
                        let meta = std::fs::symlink_metadata(&cur)
                            .map_err(|e| format!("output_dir '{}': {e}", out_path.display()))?;
                        if is_link_or_reparse(&meta) || !meta.is_dir() {
                            return Err(format!(
                                "output_dir '{}': '{}' is not a regular directory",
                                out_path.display(),
                                cur.display()
                            ));
                        }
                    }
                    Err(e) => return Err(format!("output_dir '{}': {e}", out_path.display())),
                }
            }
            _ => {
                return Err(format!(
                    "output_dir '{}' is not a relative path inside the working directory",
                    out_path.display()
                ));
            }
        }
    }

    let target_meta =
        std::fs::symlink_metadata(&cur).map_err(|e| format!("output_dir '{}': {e}", raw))?;
    if is_link_or_reparse(&target_meta) {
        return Err(format!(
            "output_dir '{}' is a symbolic link or reparse point, which is refused in MCP output_dir",
            out_path.display()
        ));
    }
    if !target_meta.is_dir() {
        return Err(format!(
            "output_dir '{}': '{}' is not a directory",
            out_path.display(),
            cur.display()
        ));
    }
    let canon_target =
        std::fs::canonicalize(&cur).map_err(|e| format!("output_dir '{}': {e}", raw))?;
    if !canon_target.starts_with(&canon_cwd) {
        return Err(format!(
            "output_dir '{}' resolves outside the working directory '{}'",
            out_path.display(),
            cwd.display()
        ));
    }

    Ok(cur)
}

pub(super) const WORKER_TRUNCATION_NOTICE: &[u8] =
    b"\n[rusty_grid: output truncated after exceeding size limit]\n";

/// True when `bytes` was cut short by the worker's stream capture limit (`StreamCapture` inserts
/// [`WORKER_TRUNCATION_NOTICE`] at the exact midpoint between `head` and `tail` for any configured
/// worker cap). Short output that merely prints the marker text does not have matching non-empty
/// `head` and `tail` halves around the notice and therefore does not match.
pub fn stream_was_worker_truncated(bytes: &[u8]) -> bool {
    let notice_len = WORKER_TRUNCATION_NOTICE.len();
    if bytes.len() <= notice_len {
        return false;
    }
    let head_cap = (bytes.len() - notice_len) / 2;
    head_cap > 0
        && bytes
            .get(head_cap..head_cap + notice_len)
            .is_some_and(|s| s == WORKER_TRUNCATION_NOTICE)
}

/// Number of bytes `ch` occupies in the outer JSON-RPC response line after `ToolCallResult::ok_json`
/// encodes the tool body and `JsonRpcResponse` encodes that JSON string a second time.
fn escaped_char_bytes(ch: char) -> usize {
    match ch {
        '"' | '\\' => 4,
        '\n' | '\r' | '\t' | '\x08' | '\x0c' => 3,
        c if (c as u32) < 0x20 => 7,
        c => c.len_utf8(),
    }
}

pub(crate) fn escaped_str_bytes(s: &str) -> usize {
    s.chars()
        .map(escaped_char_bytes)
        .fold(0usize, usize::saturating_add)
}

fn take_head_escaped(s: &str, max_escaped: usize) -> (&str, usize) {
    let mut used = 0usize;
    let mut end_byte = 0usize;
    for (idx, ch) in s.char_indices() {
        let cost = escaped_char_bytes(ch);
        if used + cost > max_escaped {
            break;
        }
        used += cost;
        end_byte = idx + ch.len_utf8();
    }
    (&s[..end_byte], end_byte)
}

fn take_tail_escaped(s: &str, max_escaped: usize) -> (&str, usize) {
    let mut used = 0usize;
    let mut start_byte = s.len();
    for (idx, ch) in s.char_indices().rev() {
        let cost = escaped_char_bytes(ch);
        if used + cost > max_escaped {
            break;
        }
        used += cost;
        start_byte = idx;
    }
    (&s[start_byte..], s.len() - start_byte)
}

pub(crate) fn split_stream_budgets(
    stdout_need: usize,
    stderr_need: usize,
    max_output_bytes: usize,
) -> (usize, usize) {
    if stdout_need.saturating_add(stderr_need) <= max_output_bytes {
        return (stdout_need, stderr_need);
    }
    let half = max_output_bytes / 2;
    let other_half = max_output_bytes - half;
    if stdout_need <= half {
        (stdout_need, max_output_bytes - stdout_need)
    } else if stderr_need <= other_half {
        (max_output_bytes - stderr_need, stderr_need)
    } else {
        (half, other_half)
    }
}

/// Formats a raw output stream (`stdout` or `stderr`) for an LLM tool reply, decoding first via
/// `String::from_utf8_lossy`, cutting at `char` boundaries within `max_output_bytes` escaped
/// bytes, and reporting `(formatted_text, was_truncated_by_mcp, captured_bytes)`.
pub fn truncate_stream_for_llm(bytes: &[u8], max_output_bytes: usize) -> (String, bool, usize) {
    let captured_bytes = bytes.len();
    let decoded = String::from_utf8_lossy(bytes);
    let total_escaped = escaped_str_bytes(&decoded);

    if total_escaped <= max_output_bytes {
        return (decoded.into_owned(), false, captured_bytes);
    }

    if max_output_bytes == 0 {
        return (String::new(), true, captured_bytes);
    }

    let worst_notice = format!("\n...[truncated {captured_bytes} bytes]...\n");
    let worst_notice_escaped = escaped_str_bytes(&worst_notice);
    if max_output_bytes <= worst_notice_escaped + 2 {
        let head_budget = max_output_bytes / 2;
        let tail_budget = max_output_bytes - head_budget;
        let (head, _) = take_head_escaped(&decoded, head_budget);
        let (tail, _) = take_tail_escaped(&decoded, tail_budget);
        return (format!("{head}{tail}"), true, captured_bytes);
    }

    let content_budget = max_output_bytes - worst_notice_escaped;
    let head_budget = content_budget / 2;
    let tail_budget = content_budget - head_budget;
    let (head, head_utf8) = take_head_escaped(&decoded, head_budget);
    let (tail, tail_utf8) = take_tail_escaped(&decoded, tail_budget);
    let kept_bytes = head_utf8.saturating_add(tail_utf8).min(captured_bytes);
    let omitted = captured_bytes.saturating_sub(kept_bytes).max(1);
    let notice = format!("\n...[truncated {omitted} bytes]...\n");
    (format!("{head}{notice}{tail}"), true, captured_bytes)
}

#[cfg(test)]
pub(super) async fn format_completed_task_result(
    state: &McpState,
    result: &rusty_grid_core::task::TaskResult,
    args: &Value,
    warning: Option<String>,
) -> ToolCallResult {
    format_completed_task_result_with_start(
        state,
        result,
        args,
        warning,
        Some(std::time::Instant::now()),
    )
    .await
}

pub(super) async fn format_completed_task_result_with_start(
    state: &McpState,
    result: &rusty_grid_core::task::TaskResult,
    args: &Value,
    warning: Option<String>,
    started_at: Option<std::time::Instant>,
) -> ToolCallResult {
    let output_dir_opt = args.get("output_dir").and_then(Value::as_str);
    let max_output_bytes = args
        .get("max_output_bytes")
        .and_then(Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .unwrap_or(DEFAULT_MCP_MAX_OUTPUT_BYTES);

    let mut saved_outputs: Option<Vec<std::path::PathBuf>> = None;
    let mut saved_artifacts: Option<Vec<std::path::PathBuf>> = None;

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
        let out_dir = match tokio::task::spawn_blocking(move || {
            prepare_mcp_output_dir_in_dir(&cwd, &out_dir_owned)
        })
        .await
        {
            Ok(Ok(dir)) => dir,
            Ok(Err(e)) => return ToolCallResult::error(format!("Output directory error: {e}")),
            Err(e) => {
                return ToolCallResult::error(format!(
                    "Output directory preparation task failed: {e}"
                ))
            }
        };
        if !result.outputs.is_empty() {
            let target_addr = match state.resolve_target_addr().await {
                Ok(addr) => addr,
                Err(e) => return ToolCallResult::error(e),
            };
            let conn = match tokio::time::timeout(
                DEFAULT_MASTER_RPC_TIMEOUT,
                crate::blobs::BlobConnection::connect(&target_addr, state.secret.as_ref()),
            )
            .await
            {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    return ToolCallResult::error(format!(
                        "Failed to connect to Master for output download: {e}"
                    ))
                }
                Err(_) => {
                    return ToolCallResult::error(format!(
                        "Timed out connecting to Master at {target_addr} for output download"
                    ))
                }
            };
            let dl_res = tokio::time::timeout(
                DEFAULT_MCP_BLOB_TRANSFER_TIMEOUT,
                crate::blobs::download_outputs(&conn, &result.outputs, &out_dir),
            )
            .await;
            conn.close().await;
            match dl_res {
                Ok(Ok(paths)) => saved_outputs = Some(paths),
                Ok(Err(e)) => {
                    return ToolCallResult::error(format!(
                        "Failed to download output files to '{}': {e}",
                        out_dir.display()
                    ))
                }
                Err(_) => {
                    return ToolCallResult::error(format!(
                        "Timed out downloading output files to '{}'",
                        out_dir.display()
                    ))
                }
            }
        }
        if !result.artifacts.is_empty() {
            let artifacts = result.artifacts.clone();
            let out_dir_clone = out_dir.clone();
            match tokio::task::spawn_blocking(move || {
                save_output_artifacts(&artifacts, &out_dir_clone)
            })
            .await
            {
                Ok(Ok(paths)) => saved_artifacts = Some(paths),
                Ok(Err(e)) => {
                    return ToolCallResult::error(format!(
                        "Failed to save output artifacts to '{}': {e}",
                        out_dir.display()
                    ))
                }
                Err(e) => {
                    return ToolCallResult::error(format!(
                        "Output artifact save task failed for '{}': {e}",
                        out_dir.display()
                    ))
                }
            }
        }
    }

    let mut out_artifacts: Vec<Value> = Vec::new();
    for (idx, output) in result.outputs.iter().enumerate() {
        let mut entry = json!({
            "path": output.path,
            "size_bytes": output.size,
            "blob_id": output.id.to_hex(),
            "checksum_blake3": output.id.to_hex(),
            "executable": output.executable,
        });
        if let Some(ref paths) = saved_outputs {
            if let Some(saved_path) = paths.get(idx) {
                entry["saved_path"] = Value::String(saved_path.display().to_string());
            }
        }
        out_artifacts.push(entry);
    }
    for (idx, artifact) in result.artifacts.iter().enumerate() {
        let mut entry = json!({
            "path": artifact.path,
            "size_bytes": artifact.size,
            "checksum_sha256": artifact.sha256_hex(),
        });
        if let Some(ref paths) = saved_artifacts {
            if let Some(saved_path) = paths.get(idx) {
                entry["saved_path"] = Value::String(saved_path.display().to_string());
            }
        }
        out_artifacts.push(entry);
    }

    let stdout_raw = result.stdout.as_bytes();
    let stderr_raw = result.stderr.as_bytes();
    let stdout_worker_truncated = stream_was_worker_truncated(stdout_raw);
    let stderr_worker_truncated = stream_was_worker_truncated(stderr_raw);
    let worker_truncated = stdout_worker_truncated || stderr_worker_truncated;

    let stdout_need = escaped_str_bytes(&String::from_utf8_lossy(stdout_raw));
    let stderr_need = escaped_str_bytes(&String::from_utf8_lossy(stderr_raw));
    let (stdout_budget, stderr_budget) =
        split_stream_budgets(stdout_need, stderr_need, max_output_bytes);

    let (stdout_str, stdout_mcp_truncated, stdout_captured_bytes) =
        truncate_stream_for_llm(stdout_raw, stdout_budget);
    let (stderr_str, stderr_mcp_truncated, stderr_captured_bytes) =
        truncate_stream_for_llm(stderr_raw, stderr_budget);
    let stdout_truncated = stdout_mcp_truncated || stdout_worker_truncated;
    let stderr_truncated = stderr_mcp_truncated || stderr_worker_truncated;
    let truncated = stdout_truncated || stderr_truncated;
    let captured_bytes = stdout_captured_bytes.saturating_add(stderr_captured_bytes);

    let status_str = if result.is_success() {
        "completed"
    } else {
        "failed"
    };

    let waited_ms: Option<u64> =
        started_at.map(|t| t.elapsed().as_millis().min(u64::MAX as u128) as u64);
    let summary = crate::run_summary::RunSummary::from_results(
        std::slice::from_ref(result),
        waited_ms.unwrap_or(0),
    );

    let mut body = json!({
        "task_id": result.task_id.to_string(),
        "status": status_str,
        "exit_code": result.exit_code,
        "cached": result.cached,
        "stdout": stdout_str,
        "stderr": stderr_str,
        "truncated": truncated,
        "worker_truncated": worker_truncated,
        "captured_bytes": captured_bytes,
        "stdout_truncated": stdout_truncated,
        "stdout_worker_truncated": stdout_worker_truncated,
        "stdout_captured_bytes": stdout_captured_bytes,
        "stderr_truncated": stderr_truncated,
        "stderr_worker_truncated": stderr_worker_truncated,
        "stderr_captured_bytes": stderr_captured_bytes,
        "duration_ms": result.execution_time_ms,
        "waited_ms": waited_ms,
        "task_time_sum_ms": summary.task_time_sum_ms,
        "machines": summary.machines,
        "error": result.error,
        "artifacts": out_artifacts,
    });
    if let Some(w) = warning {
        body["warning"] = Value::String(w);
    }
    ToolCallResult::ok_json(&body)
}

// ----------------------------------------------------------------------------
// Tool: submit
// ----------------------------------------------------------------------------

use super::submit_support::{
    attach_verify, attach_workspace_summary, check_matching_worker_warning, verify_completed,
    VerifyArgs, WorkspaceSubmitMeta,
};

struct McpSubmitSchedule {
    requirements: TaskRequirements,
    placement: Placement,
    wait_secs: u64,
    wait_duration: Duration,
}

struct McpStagedIo {
    prepared_inputs: crate::blobs::PreparedInputs,
    output_globs: Vec<String>,
}

struct McpBlobUploadPlan<'a> {
    target_addr: &'a str,
    task_id: rusty_grid_core::task::TaskId,
    wait_secs: u64,
    explicit_wait_secs: Option<u64>,
    prepared_inputs: &'a crate::blobs::PreparedInputs,
    ws_uploads: Option<&'a crate::blobs::PreparedInputs>,
}

struct McpWaitSubmitContext<'a> {
    args: &'a Value,
    task: Task,
    task_id: rusty_grid_core::task::TaskId,
    placement: &'a Placement,
    verify: VerifyArgs<'a>,
    verify_template: Option<Task>,
    ws_meta: Option<&'a WorkspaceSubmitMeta>,
    warning: Option<String>,
    wait_secs: u64,
    deadline: tokio::time::Instant,
    submit_started: std::time::Instant,
    submit_output_dir: Option<String>,
    submit_max_output_bytes: Option<u64>,
}

struct McpAsyncSubmitContext<'a> {
    args: &'a Value,
    task: Task,
    task_id: rusty_grid_core::task::TaskId,
    ws_meta: Option<&'a WorkspaceSubmitMeta>,
    warning: Option<String>,
    deadline: tokio::time::Instant,
    submit_started: std::time::Instant,
    submit_output_dir: Option<String>,
    submit_max_output_bytes: Option<u64>,
}

struct McpAsyncRecoveryContext<'a> {
    msg: &'a ClientMessage,
    task_id: rusty_grid_core::task::TaskId,
    ws_meta: Option<&'a WorkspaceSubmitMeta>,
    warning: Option<String>,
    submit_started: std::time::Instant,
    submit_output_dir: Option<String>,
    submit_max_output_bytes: Option<u64>,
    err: String,
}

fn build_mcp_task_spec(args: &Value, task_type: &str) -> Result<TaskSpec, ToolCallResult> {
    // Environment variables
    let mut env_map = HashMap::new();
    if let Some(env_val) = args.get("env").and_then(Value::as_object) {
        for (k, v) in env_val {
            if let Some(val_str) = v.as_str() {
                env_map.insert(k.clone(), val_str.to_string());
            }
        }
    }

    // Build TaskSpec
    let spec = match task_type {
        "gpu" => {
            let dim = super::parse_optional_u32(args, "matrix_dim")?.unwrap_or(64);
            let tile = super::parse_optional_u32(args, "work_group_size")?.unwrap_or(16);
            TaskSpec::gpu_compute_with_params("matrix_multiply", vec![1, 2, 3, 4], tile, dim)
        }
        "shell" => {
            let script = match args
                .get("script")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                Some(s) => s.to_string(),
                None => match args
                    .get("command")
                    .and_then(Value::as_str)
                    .filter(|c| !c.trim().is_empty())
                {
                    Some(c) => c.to_string(),
                    None => {
                        return Err(ToolCallResult::error(
                            "Shell task requires a non-empty 'script' or 'command' property",
                        ))
                    }
                },
            };
            let interpreter = args
                .get("interpreter")
                .and_then(Value::as_str)
                .map(str::to_string);
            TaskSpec::ShellScript {
                script,
                interpreter,
                env: env_map,
            }
        }
        "command" => {
            let program = match args
                .get("command")
                .and_then(Value::as_str)
                .filter(|c| !c.trim().is_empty())
            {
                Some(c) => c.to_string(),
                None => {
                    return Err(ToolCallResult::error(
                        "Command task requires a non-empty 'command' property",
                    ))
                }
            };

            let cmd_args: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            let stdin = args
                .get("stdin")
                .and_then(Value::as_str)
                .map(|s| s.as_bytes().to_vec());

            let working_dir = match args
                .get("workspace")
                .and_then(Value::as_object)
                .and_then(|ws| ws.get("cwd"))
                .and_then(Value::as_str)
            {
                Some(raw_cwd) => match crate::cli_app::normalize_workspace_cwd(raw_cwd) {
                    Ok(dir) => dir,
                    Err(e) => return Err(ToolCallResult::error(e)),
                },
                None => None,
            };

            TaskSpec::Command {
                program,
                args: cmd_args,
                env: env_map,
                working_dir,
                stdin,
            }
        }
        "compile" => {
            let mut source_files = HashMap::new();
            if let Some(sf_obj) = args.get("source_files").and_then(Value::as_object) {
                for (k, v) in sf_obj {
                    if let Some(s) = v.as_str() {
                        source_files.insert(k.clone(), s.to_string());
                    }
                }
            }
            let compiler_flags: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let crate_name = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    source_files
                        .get("Cargo.toml")
                        .and_then(|manifest| toml::from_str::<toml::Value>(manifest).ok())
                        .and_then(|val| {
                            val.get("package")?
                                .get("name")?
                                .as_str()
                                .map(|s| s.trim().to_string())
                        })
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| "crate".to_string());
            TaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir: None,
            }
        }
        other => {
            return Err(ToolCallResult::error(format!(
                "Invalid task 'type': '{other}' (expected 'command', 'shell', 'gpu', or 'compile')"
            )));
        }
    };
    Ok(spec)
}

fn parse_mcp_requirements_and_placement(
    args: &Value,
    task_type: &str,
    wait: bool,
    explicit_wait_ms: Option<u64>,
    explicit_wait_secs: Option<u64>,
) -> Result<McpSubmitSchedule, ToolCallResult> {
    // Requirements
    let cores = args
        .get("cores")
        .and_then(Value::as_u64)
        .map_or(1, |n| usize::try_from(n).unwrap_or(usize::MAX));
    let ram_mb = args.get("ram_mb").and_then(Value::as_u64).unwrap_or(0);
    let vram_mb = args
        .get("vram_mb")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    let gpu = args
        .get("gpu")
        .and_then(Value::as_bool)
        .unwrap_or(task_type == "gpu")
        || vram_mb.is_some();
    let has_workspace = args.get("workspace").is_some_and(|v| !v.is_null());
    let default_timeout_secs = if has_workspace { 1800 } else { 60 };
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(default_timeout_secs);
    let wait_secs =
        explicit_wait_secs.unwrap_or_else(|| timeout_secs.saturating_add(DEFAULT_WAIT_MARGIN_SECS));
    // Q55 bounded wait slice: explicit `wait_ms` (validated 1..=120_000), explicit `wait_secs`,
    // or default `30_000 ms` (capped by `timeout_secs + 5` when the task timeout is shorter).
    let wait_duration = if let Some(ms) = explicit_wait_ms {
        Duration::from_millis(ms)
    } else if let Some(secs) = explicit_wait_secs {
        Duration::from_secs(secs)
    } else if wait {
        Duration::from_millis(super::tasks::DEFAULT_Q55_WAIT_MS).min(Duration::from_secs(wait_secs))
    } else {
        Duration::from_secs(wait_secs)
    };

    let mut requirements = TaskRequirements::new(cores, ram_mb, gpu, timeout_secs);
    if let Some(vram) = vram_mb {
        requirements = requirements.with_vram_mb(vram);
    }
    if let Some(retries) = super::parse_optional_u32(args, "max_retries")? {
        requirements = requirements.with_max_retries(retries);
    }

    // Placement
    let mut placement_tags = Vec::new();
    if let Some(os) = args.get("os").and_then(Value::as_str) {
        placement_tags.push(format!("{REQUIRE_PREFIX}os={os}"));
    }
    if let Some(arch) = args.get("arch").and_then(Value::as_str) {
        placement_tags.push(format!("{REQUIRE_PREFIX}arch={arch}"));
    }
    if let Some(worker) = args.get("worker").and_then(Value::as_str) {
        placement_tags.push(format!("{REQUIRE_PREFIX}worker={worker}"));
    }
    if let Some(level) = args.get("isolation").and_then(Value::as_str) {
        match IsolationLevel::parse_required(level) {
            Ok(level) => placement_tags.push(format!("{REQUIRE_PREFIX}iso={level}")),
            Err(e) => {
                return Err(ToolCallResult::error(format!(
                    "Invalid placement constraints: {e}"
                )))
            }
        }
    }
    if let Some(tags_arr) = args.get("require_tags").and_then(Value::as_array) {
        for t in tags_arr.iter().filter_map(Value::as_str) {
            placement_tags.push(format!("{REQUIRE_PREFIX}tag={t}"));
        }
    }
    if let Some(tools_arr) = args.get("tools").and_then(Value::as_array) {
        for t in tools_arr.iter().filter_map(Value::as_str) {
            placement_tags.push(format!("{REQUIRE_PREFIX}tool={t}"));
        }
    }

    let placement = match Placement::from_task_tags(&placement_tags) {
        Ok(p) => p,
        Err(e) => {
            return Err(ToolCallResult::error(format!(
                "Invalid placement constraints: {e}"
            )))
        }
    };

    Ok(McpSubmitSchedule {
        requirements,
        placement,
        wait_secs,
        wait_duration,
    })
}

async fn prepare_mcp_submit_io(
    args: &Value,
    spec: &TaskSpec,
    placement: &mut Placement,
    verify: VerifyArgs<'_>,
) -> Result<McpStagedIo, ToolCallResult> {
    // Validate output_dir upfront if provided
    if let Some(out_dir_str) = args.get("output_dir").and_then(Value::as_str) {
        let cwd = match std::env::current_dir() {
            Ok(dir) => dir,
            Err(e) => {
                return Err(ToolCallResult::error(format!(
                    "Output directory error: cannot determine working directory: {e}"
                )))
            }
        };
        let out_dir_owned = out_dir_str.to_string();
        match tokio::task::spawn_blocking(move || {
            prepare_mcp_output_dir_in_dir(&cwd, &out_dir_owned)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                return Err(ToolCallResult::error(format!(
                    "Output directory error: {e}"
                )))
            }
            Err(e) => {
                return Err(ToolCallResult::error(format!(
                    "Output directory preparation task failed: {e}"
                )))
            }
        }
    }

    // Staged files (content-addressed blobs, restricted to non-symlink paths inside the working directory)
    let mut prepared_inputs = crate::blobs::PreparedInputs::default();
    if let Some(files_arr) = args.get("files").and_then(Value::as_array) {
        let string_paths: Vec<String> = files_arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if !string_paths.is_empty() {
            let cwd = match std::env::current_dir() {
                Ok(dir) => dir,
                Err(e) => {
                    return Err(ToolCallResult::error(format!(
                        "Staged files error: cannot determine working directory: {e}"
                    )))
                }
            };
            let scan_res =
                tokio::task::spawn_blocking(move || scan_mcp_inputs_in_dir(&cwd, &string_paths))
                    .await
                    .map_err(|e| format!("input scan task failed: {e}"))
                    .and_then(|r| r);
            match scan_res {
                Ok(inputs) => prepared_inputs = inputs,
                Err(e) => return Err(ToolCallResult::error(format!("Staged files error: {e}"))),
            }
        }
    }

    if let TaskSpec::RustCompilation { source_files, .. } = spec {
        if placement.tools.is_empty() {
            let has_cargo_manifest = source_files.contains_key("Cargo.toml")
                || prepared_inputs
                    .inputs
                    .iter()
                    .any(|inp| inp.path == "Cargo.toml");
            let default_tool = if has_cargo_manifest { "cargo" } else { "rustc" };
            placement.tools.push(default_tool.to_string());
        }
    }

    // Expected outputs (blob output globs)
    let mut output_globs = Vec::new();
    if let Some(outputs_arr) = args.get("outputs").and_then(Value::as_array) {
        let string_outputs: Vec<String> = outputs_arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if !string_outputs.is_empty() {
            if let Err(e) = rusty_grid_core::blob::validate_output_patterns(&string_outputs) {
                return Err(ToolCallResult::error(format!(
                    "Expected outputs error: {e}"
                )));
            }
            output_globs = string_outputs;
        }
    }

    if let Some(replicas) = verify.replicas {
        let pinned = placement.worker.is_some();
        if let Err(e) =
            crate::verify::check_options(replicas, verify.file, !output_globs.is_empty(), pinned)
        {
            return Err(ToolCallResult::error(e));
        }
        if let Some(f) = verify.file.filter(|f| !output_globs.iter().any(|g| g == f)) {
            output_globs.push(f.to_string());
        }
    }

    Ok(McpStagedIo {
        prepared_inputs,
        output_globs,
    })
}

async fn prepare_mcp_workspace_sync(
    state: &McpState,
    args: &Value,
) -> Result<
    (
        Option<WorkspaceSubmitMeta>,
        Option<crate::blobs::PreparedInputs>,
    ),
    ToolCallResult,
> {
    // Persistent workspace sync (mutually exclusive with `files`)
    let mut ws_meta: Option<WorkspaceSubmitMeta> = None;
    let mut ws_uploads: Option<crate::blobs::PreparedInputs> = None;
    if let Some(ws_obj) = args.get("workspace").and_then(Value::as_object) {
        let ws_name = match ws_obj.get("name").and_then(Value::as_str) {
            Some(n) => n.to_string(),
            None => {
                return Err(ToolCallResult::error(
                    "Missing required property 'workspace.name'",
                ))
            }
        };
        if let Err(e) = rusty_grid_core::task::validate_workspace_name(&ws_name) {
            return Err(ToolCallResult::error(e));
        }
        let sync_dir_opt: Option<String> = match ws_obj.get("sync_dir") {
            None => Some(".".to_string()),
            Some(Value::Null) => None,
            Some(v) => match v.as_str() {
                Some(s) => Some(s.to_string()),
                None => {
                    return Err(ToolCallResult::error(
                        "Property 'workspace.sync_dir' must be a string",
                    ))
                }
            },
        };
        if let Some(sync_dir_str) = sync_dir_opt {
            let cwd = match std::env::current_dir() {
                Ok(dir) => dir,
                Err(e) => {
                    return Err(ToolCallResult::error(format!(
                        "Workspace sync error: cannot determine working directory: {e}"
                    )))
                }
            };
            let limits = state.workspace_limits;
            let scan_res = tokio::task::spawn_blocking(move || {
                scan_mcp_workspace_in_dir(&cwd, &sync_dir_str, limits)
            })
            .await
            .map_err(|e| format!("workspace scan task failed: {e}"))
            .and_then(|r| r);
            let prepared_ws = match scan_res {
                Ok(ws) => ws,
                Err(e) => return Err(ToolCallResult::error(format!("Workspace sync error: {e}"))),
            };
            let files = prepared_ws.prepared.files;
            let skipped = prepared_ws.prepared.skipped.len();
            let skipped_entries = prepared_ws.prepared.skipped.clone();
            let manifest_id = prepared_ws.manifest_id;
            let manifest_len = prepared_ws.manifest_len;
            ws_uploads = Some(prepared_ws.prepared);
            ws_meta = Some(WorkspaceSubmitMeta {
                name: ws_name.clone(),
                spec: rusty_grid_core::task::WorkspaceRef::new(ws_name)
                    .with_tree(manifest_id, manifest_len),
                files,
                uploaded_bytes: 0,
                skipped,
                skipped_entries,
            });
        } else {
            ws_meta = Some(WorkspaceSubmitMeta {
                name: ws_name.clone(),
                spec: rusty_grid_core::task::WorkspaceRef::new(ws_name),
                files: 0,
                uploaded_bytes: 0,
                skipped: 0,
                skipped_entries: Vec::new(),
            });
        }
    }
    Ok((ws_meta, ws_uploads))
}

async fn upload_mcp_submit_blobs(
    state: &McpState,
    ctx: &mut ToolCallContext,
    plan: &McpBlobUploadPlan<'_>,
    ws_meta: &mut Option<WorkspaceSubmitMeta>,
) -> Result<(), ToolCallResult> {
    let blob_connect_timeout =
        Duration::from_secs(plan.wait_secs.max(1)).min(DEFAULT_MASTER_RPC_TIMEOUT);
    let upload_timeout = if plan.explicit_wait_secs.is_some() {
        Duration::from_secs(plan.wait_secs.max(1))
    } else {
        Duration::from_secs(plan.wait_secs).max(DEFAULT_MCP_BLOB_TRANSFER_TIMEOUT)
    };
    let upload_deadline = crate::matrix::safe_deadline(upload_timeout);

    if !plan.prepared_inputs.inputs.is_empty() {
        let conn = connect_blob_bounded(
            plan.target_addr,
            state.secret.as_ref(),
            ctx,
            plan.task_id,
            blob_connect_timeout,
            "input blob upload",
        )
        .await?;
        let up_res = upload_blobs_bounded(
            &conn,
            plan.prepared_inputs,
            ctx,
            plan.task_id,
            upload_deadline,
            "input files",
        )
        .await;
        conn.close().await;
        up_res?;
    }

    if let Some(uploads) = plan.ws_uploads {
        let conn = connect_blob_bounded(
            plan.target_addr,
            state.secret.as_ref(),
            ctx,
            plan.task_id,
            blob_connect_timeout,
            "workspace blob upload",
        )
        .await?;
        let ws_up_res = upload_blobs_bounded(
            &conn,
            uploads,
            ctx,
            plan.task_id,
            upload_deadline,
            "workspace files",
        )
        .await;
        conn.close().await;
        match ws_up_res {
            Ok(stats) => {
                if let Some(ref mut meta) = ws_meta {
                    meta.uploaded_bytes = stats.bytes;
                }
            }
            Err(err_res) => return Err(err_res),
        }
    }

    Ok(())
}

async fn submit_mcp_task_wait(
    state: &McpState,
    ctx: &mut ToolCallContext,
    req: McpWaitSubmitContext<'_>,
) -> ToolCallResult {
    let McpWaitSubmitContext {
        args,
        task,
        task_id,
        placement,
        verify,
        verify_template,
        ws_meta,
        warning,
        wait_secs,
        deadline,
        submit_started,
        submit_output_dir,
        submit_max_output_bytes,
    } = req;

    let submit_rpc_timeout = Duration::from_secs(wait_secs.max(1)).min(DEFAULT_MASTER_RPC_TIMEOUT);
    let mut transport = match state
        .connect_dedicated_with_timeout(submit_rpc_timeout)
        .await
    {
        Ok(t) => t,
        Err(e) => return ToolCallResult::error(e),
    };

    let msg = ClientMessage::SubmitTask { task, wait: true };
    if let Err(e) = transport
        .send_msg_with_idle_timeout(&msg, submit_rpc_timeout)
        .await
    {
        transport.close().await;
        return if matches!(e, rusty_grid_core::protocol::ProtocolError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::TimedOut)
        {
            ToolCallResult::error(format!(
                "Timed out submitting task to Master at {}",
                state.master_addr
            ))
        } else {
            ToolCallResult::error(format!("Failed to submit task: {e}"))
        };
    }

    state
        .record_submitted_with_options(
            task_id,
            submit_started,
            submit_output_dir.clone(),
            submit_max_output_bytes,
        )
        .await;
    ctx.send_progress(
        0,
        None,
        format!("Task {task_id} submitted; waiting for completion"),
    );

    let mut cancel_rx = ctx.cancel_rx.clone();
    let mut cancel_closed = false;
    let mut progress_tick = tokio::time::interval(Duration::from_millis(500));
    progress_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Skip immediate first tick since we already sent progress 0 above.
    progress_tick.tick().await;
    let mut step = 0u64;

    let recv_outcome = loop {
        if *cancel_rx.borrow() {
            ctx.aborted_by_cancel = true;
            transport.close().await;
            let _ = state
                .request_with_timeout(
                    &ClientMessage::CancelTask { task_id },
                    Duration::from_millis(500),
                )
                .await;
            return ToolCallResult::error(format!("Task {task_id} cancelled by client"));
        }

        tokio::select! {
            biased;
            res = cancel_rx.changed(), if !cancel_closed => {
                if res.is_err() {
                    cancel_closed = true;
                    continue;
                }
                if *cancel_rx.borrow() {
                    ctx.aborted_by_cancel = true;
                    transport.close().await;
                    let _ = state
                        .request_with_timeout(
                            &ClientMessage::CancelTask { task_id },
                            Duration::from_millis(500),
                        )
                        .await;
                    return ToolCallResult::error(format!("Task {task_id} cancelled by client"));
                }
            }
            res = transport.recv_msg::<ClientResponse>() => {
                break Some(res);
            }
            _ = tokio::time::sleep_until(deadline) => {
                break None;
            }
            _ = progress_tick.tick() => {
                step = step.saturating_add(1);
                ctx.send_progress(step, None, format!("Waiting for task {task_id}"));
            }
        }
    };
    transport.close().await;

    match recv_outcome {
        Some(Ok(Some(ClientResponse::TaskCompleted { result, .. }))) => {
            ctx.send_progress(
                step.saturating_add(1),
                Some(step.saturating_add(1)),
                format!("Task {task_id} completed"),
            );
            let worker_id = result.worker_id;
            let res = format_completed_task_result_with_start(
                state,
                &result,
                args,
                warning,
                Some(submit_started),
            )
            .await;
            let verify_outcome = match (verify.replicas, &verify_template) {
                (Some(n), Some(tpl)) if result.is_success() => {
                    Some(verify_completed(state, tpl, placement, &result, n, verify).await)
                }
                _ => None,
            };
            let res = attach_verify(res, verify_outcome);
            attach_workspace_summary(res, ws_meta, Some(worker_id))
        }
        Some(Ok(Some(ClientResponse::Error { message }))) => ToolCallResult::error(message),
        Some(Ok(Some(other))) => {
            ToolCallResult::error(format!("Unexpected Master response: {other:?}"))
        }
        Some(Ok(None)) => ToolCallResult::error("Master closed connection while waiting for task"),
        Some(Err(e)) => ToolCallResult::error(format!("Communication error: {e}")),
        None => {
            let (status_str, state_name) = match state
                .request_with_timeout(
                    &ClientMessage::GetTaskStatus { task_id },
                    Duration::from_millis(500),
                )
                .await
            {
                Ok(ClientResponse::TaskStatusInfo {
                    status, state_name, ..
                }) => {
                    let s = if status.is_terminal() {
                        format!("{status:?}")
                    } else {
                        "running".to_string()
                    };
                    (s, state_name)
                }
                _ => ("Unknown".to_string(), "unknown".to_string()),
            };
            let tail = Box::pin(super::logs::fetch_live_tail_for_task(state, task_id)).await;
            let mut body = json!({
                "task_id": task_id.to_string(),
                "status": status_str,
                "state": state_name,
                "timed_out": true,
                "tail": tail,
            });
            if let Some(w) = warning {
                body["warning"] = Value::String(w);
            }
            attach_workspace_summary(ToolCallResult::ok_json(&body), ws_meta, None)
        }
    }
}

async fn recover_mcp_async_submit_after_transport_error(
    state: &McpState,
    ctx: &mut ToolCallContext,
    rec: McpAsyncRecoveryContext<'_>,
) -> ToolCallResult {
    let McpAsyncRecoveryContext {
        msg,
        task_id,
        ws_meta,
        warning,
        submit_started,
        submit_output_dir,
        submit_max_output_bytes,
        err: e,
    } = rec;

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        let _ = state
            .request_with_timeout(
                &ClientMessage::CancelTask { task_id },
                Duration::from_millis(500),
            )
            .await;
        return ToolCallResult::error(format!("Task {task_id} cancelled by client"));
    }
    let (status_str, state_name, is_error, detail) = match state
        .request_with_timeout(
            &ClientMessage::GetTaskStatus { task_id },
            Duration::from_millis(500),
        )
        .await
    {
        Ok(ClientResponse::TaskStatusInfo {
            status, state_name, ..
        }) => {
            state
                .record_submitted_with_options(
                    task_id,
                    submit_started,
                    submit_output_dir.clone(),
                    submit_max_output_bytes,
                )
                .await;
            (
                format!("{:?}", status),
                state_name,
                false,
                format!(
                    "Task {task_id} was submitted ({e}); query its outcome with task_result or status"
                ),
            )
        }
        Ok(ClientResponse::Error { message }) if message.contains("not found") => {
            // A frame written before a receive timeout may still be in flight or may
            // have been lost when the pooled connection closed. Resend the same
            // `SubmitTask` (with the same `task_id`) once on a fresh connection: the
            // Master deduplicates by `task_id`, so treating `already exists` as
            // submitted guarantees at most one task is queued.
            match state
                .request_with_timeout(msg, DEFAULT_MASTER_RPC_TIMEOUT)
                .await
            {
                Ok(ClientResponse::TaskSubmitted { task_id }) => {
                    if ctx.is_cancelled() {
                        ctx.aborted_by_cancel = true;
                        let _ = state
                            .request_with_timeout(
                                &ClientMessage::CancelTask { task_id },
                                Duration::from_millis(500),
                            )
                            .await;
                        return ToolCallResult::error(format!(
                            "Task {task_id} cancelled by client"
                        ));
                    }
                    state
                        .record_submitted_with_options(
                            task_id,
                            submit_started,
                            submit_output_dir.clone(),
                            submit_max_output_bytes,
                        )
                        .await;
                    ctx.send_progress(1, Some(1), format!("Task {task_id} submitted"));
                    let mut body = json!({
                        "task_id": task_id.to_string(),
                        "status": "submitted",
                    });
                    if let Some(w) = warning {
                        body["warning"] = Value::String(w);
                    }
                    return attach_workspace_summary(ToolCallResult::ok_json(&body), ws_meta, None);
                }
                Ok(ClientResponse::Error { ref message })
                    if message.contains("already exists") =>
                {
                    if ctx.is_cancelled() {
                        ctx.aborted_by_cancel = true;
                        let _ = state
                            .request_with_timeout(
                                &ClientMessage::CancelTask { task_id },
                                Duration::from_millis(500),
                            )
                            .await;
                        return ToolCallResult::error(format!(
                            "Task {task_id} cancelled by client"
                        ));
                    }
                    state
                        .record_submitted_with_options(
                            task_id,
                            submit_started,
                            submit_output_dir.clone(),
                            submit_max_output_bytes,
                        )
                        .await;
                    ctx.send_progress(1, Some(1), format!("Task {task_id} submitted"));
                    let mut body = json!({
                        "task_id": task_id.to_string(),
                        "status": "submitted",
                    });
                    if let Some(w) = warning {
                        body["warning"] = Value::String(w);
                    }
                    return attach_workspace_summary(ToolCallResult::ok_json(&body), ws_meta, None);
                }
                Ok(ClientResponse::Error { message }) => {
                    return ToolCallResult::error(message);
                }
                _ => (
                    "Unknown".to_string(),
                    "unknown".to_string(),
                    false,
                    format!(
                        "Task {task_id} may have been submitted ({e}); query its outcome with task_result or status"
                    ),
                ),
            }
        }
        _ => (
            "Unknown".to_string(),
            "unknown".to_string(),
            false,
            format!(
                "Task {task_id} may have been submitted ({e}); query its outcome with task_result or status"
            ),
        ),
    };
    let mut body = json!({
        "task_id": task_id.to_string(),
        "status": status_str,
        "state": state_name,
        "timed_out": true,
        "message": detail,
    });
    if let Some(w) = warning {
        body["warning"] = Value::String(w);
    }
    let res = ToolCallResult {
        content: vec![ToolContent::Text {
            text: serde_json::to_string_pretty(&body).unwrap_or_else(|_| body.to_string()),
        }],
        is_error,
    };
    attach_workspace_summary(res, ws_meta, None)
}

async fn submit_mcp_task_async(
    state: &McpState,
    ctx: &mut ToolCallContext,
    req: McpAsyncSubmitContext<'_>,
) -> ToolCallResult {
    let McpAsyncSubmitContext {
        args,
        task,
        task_id,
        ws_meta,
        warning,
        deadline,
        submit_started,
        submit_output_dir,
        submit_max_output_bytes,
    } = req;

    // Submit asynchronously
    let msg = ClientMessage::SubmitTask { task, wait: false };
    let submit_timeout = args
        .get("wait_secs")
        .and_then(Value::as_u64)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_MASTER_RPC_TIMEOUT);
    let remaining = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(submit_timeout)
        .max(Duration::from_millis(100));

    match state.request_with_timeout(&msg, remaining).await {
        Ok(ClientResponse::TaskSubmitted { task_id }) => {
            if ctx.is_cancelled() {
                ctx.aborted_by_cancel = true;
                let _ = state
                    .request_with_timeout(
                        &ClientMessage::CancelTask { task_id },
                        Duration::from_millis(500),
                    )
                    .await;
                return ToolCallResult::error(format!("Task {task_id} cancelled by client"));
            }
            state
                .record_submitted_with_options(
                    task_id,
                    submit_started,
                    submit_output_dir.clone(),
                    submit_max_output_bytes,
                )
                .await;
            ctx.send_progress(1, Some(1), format!("Task {task_id} submitted"));
            let mut body = json!({
                "task_id": task_id.to_string(),
                "status": "submitted",
            });
            if let Some(w) = warning {
                body["warning"] = Value::String(w);
            }
            attach_workspace_summary(ToolCallResult::ok_json(&body), ws_meta, None)
        }
        Ok(ClientResponse::Error { message }) => ToolCallResult::error(message),
        Ok(other) => ToolCallResult::error(format!("Unexpected Master response: {other:?}")),
        Err(e)
            if e.starts_with("Timed out waiting for response")
                || e == "Master closed connection unexpectedly"
                || e.starts_with("Failed to receive response from Master") =>
        {
            recover_mcp_async_submit_after_transport_error(
                state,
                ctx,
                McpAsyncRecoveryContext {
                    msg: &msg,
                    task_id,
                    ws_meta,
                    warning,
                    submit_started,
                    submit_output_dir,
                    submit_max_output_bytes,
                    err: e,
                },
            )
            .await
        }
        Err(e) => ToolCallResult::error(e),
    }
}

pub(super) async fn tool_submit(
    state: &McpState,
    args: &Value,
    ctx: &mut ToolCallContext,
) -> ToolCallResult {
    let task_type = args
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("command")
        .to_lowercase();
    let verify = VerifyArgs::parse(args);
    let cache = args.get("cache").and_then(Value::as_bool).unwrap_or(false);
    if cache && verify.replicas.is_some() {
        return ToolCallResult::error(
            "Property 'cache' cannot be combined with 'verify': verification runs replicas directly on workers"
                .to_string(),
        );
    }
    let explicit_wait_ms = match args.get("wait_ms").and_then(Value::as_u64) {
        Some(ms) => match super::tasks::validate_wait_ms(ms) {
            Ok(valid) => Some(valid),
            Err(err) => return ToolCallResult::error(err),
        },
        None => None,
    };
    let explicit_wait_secs = args.get("wait_secs").and_then(Value::as_u64);
    let wait = verify.replicas.is_some()
        || explicit_wait_ms.is_some()
        || args.get("wait").and_then(Value::as_bool).unwrap_or(false);
    let live_output = args
        .get("live_output")
        .and_then(Value::as_bool)
        .unwrap_or(wait);
    let submit_output_dir = args
        .get("output_dir")
        .and_then(Value::as_str)
        .map(str::to_string);
    let submit_max_output_bytes = args.get("max_output_bytes").and_then(Value::as_u64);

    let spec = match build_mcp_task_spec(args, task_type.as_str()) {
        Ok(spec) => spec,
        Err(err) => return err,
    };
    let McpSubmitSchedule {
        requirements,
        mut placement,
        wait_secs,
        wait_duration,
    } = match parse_mcp_requirements_and_placement(
        args,
        task_type.as_str(),
        wait,
        explicit_wait_ms,
        explicit_wait_secs,
    ) {
        Ok(schedule) => schedule,
        Err(err) => return err,
    };
    let McpStagedIo {
        prepared_inputs,
        output_globs,
    } = match prepare_mcp_submit_io(args, &spec, &mut placement, verify).await {
        Ok(io) => io,
        Err(err) => return err,
    };
    let (mut ws_meta, ws_uploads) = match prepare_mcp_workspace_sync(state, args).await {
        Ok(ws) => ws,
        Err(err) => return err,
    };

    let mut task = Task::new(spec, requirements.clone()).with_placement(&placement);
    if args
        .get("repeatable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        task.tags
            .push(rusty_grid_core::placement::OPT_REPEATABLE_TAG.to_string());
    }
    if !prepared_inputs.inputs.is_empty() {
        task = task.with_inputs(prepared_inputs.inputs.clone());
    }
    if let Some(ref meta) = ws_meta {
        task = task.with_workspace(meta.spec.clone());
    }
    if !output_globs.is_empty() {
        task = task.with_output_globs(output_globs);
    }
    if cache {
        task = task.with_action_cache();
        if let Err(e) = task.validate() {
            return ToolCallResult::error(format!("Invalid cached submission: {e}"));
        }
    }

    let submit_started = std::time::Instant::now();
    if let Some(matrix_val) = args.get("matrix").filter(|v| !v.is_null()) {
        let allow_env_axes = matches!(
            task.spec,
            TaskSpec::Command { .. } | TaskSpec::ShellScript { .. }
        );
        let max_output_bytes = args
            .get("max_output_bytes")
            .and_then(Value::as_u64)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
            .unwrap_or(DEFAULT_MCP_MAX_OUTPUT_BYTES);
        return super::submit_matrix::run_mcp_matrix(
            state,
            args,
            ctx,
            matrix_val,
            task,
            &placement,
            allow_env_axes,
            prepared_inputs,
            ws_uploads,
            ws_meta,
            explicit_wait_secs,
            max_output_bytes,
            submit_started,
        )
        .await;
    }

    if live_output {
        task = task.with_live_output();
    }
    let task_id = task.id;
    let verify_template = verify.replicas.map(|_| task.clone());
    *ctx.submitted_task_id.lock().await = Some(task_id);

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error(format!("Task {task_id} cancelled by client"));
    }

    let target_addr = match state.resolve_target_addr().await {
        Ok(addr) => addr,
        Err(e) => return ToolCallResult::error(e),
    };

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error(format!("Task {task_id} cancelled by client"));
    }

    let upload_plan = McpBlobUploadPlan {
        target_addr: &target_addr,
        task_id,
        wait_secs,
        explicit_wait_secs,
        prepared_inputs: &prepared_inputs,
        ws_uploads: ws_uploads.as_ref(),
    };
    if let Err(err_res) = upload_mcp_submit_blobs(state, ctx, &upload_plan, &mut ws_meta).await {
        return err_res;
    }

    let deadline = crate::matrix::safe_deadline(wait_duration);
    let preflight_timeout =
        Duration::from_millis(500).min((wait_duration / 2).max(Duration::from_millis(50)));
    let warning = check_matching_worker_warning(
        state,
        &placement,
        &requirements,
        ws_meta.is_some(),
        preflight_timeout,
    )
    .await;

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error(format!("Task {task_id} cancelled by client"));
    }

    if wait {
        submit_mcp_task_wait(
            state,
            ctx,
            McpWaitSubmitContext {
                args,
                task,
                task_id,
                placement: &placement,
                verify,
                verify_template,
                ws_meta: ws_meta.as_ref(),
                warning,
                wait_secs,
                deadline,
                submit_started,
                submit_output_dir,
                submit_max_output_bytes,
            },
        )
        .await
    } else {
        submit_mcp_task_async(
            state,
            ctx,
            McpAsyncSubmitContext {
                args,
                task,
                task_id,
                ws_meta: ws_meta.as_ref(),
                warning,
                deadline,
                submit_started,
                submit_output_dir,
                submit_max_output_bytes,
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn mcp_submit_refuses_ntfs_junctions_in_inputs_workspace_and_output_dir() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("cwd");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(cwd.join("sub")).unwrap();
        std::fs::create_dir_all(cwd.join("real_dir")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(cwd.join("sub").join("inside.txt"), b"ok").unwrap();
        std::fs::write(cwd.join("real_dir").join("a.txt"), b"inside").unwrap();
        std::fs::write(outside.join("secret.txt"), b"host-secret").unwrap();

        let mk_junction = |link: &std::path::Path, target: &std::path::Path| {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("spawn mklink /J");
            assert!(status.success(), "mklink /J failed for {}", link.display());
        };

        mk_junction(&cwd.join("sub").join("junc_escape"), &outside);
        mk_junction(&cwd.join("junc_inside"), &cwd.join("real_dir"));

        // 1. Directory input containing an NTFS junction to outside must be rejected.
        let err_tree = scan_mcp_inputs_in_dir(&cwd, &["sub".to_string()])
            .err()
            .expect("directory containing NTFS junction must be rejected");
        assert!(
            err_tree.contains("symbolic link") || err_tree.contains("reparse"),
            "unexpected tree junction error: {err_tree}"
        );

        // 2. Input path traversing an NTFS junction even to an in-cwd target must be rejected.
        let err_in = scan_mcp_inputs_in_dir(&cwd, &["junc_inside/a.txt".to_string()])
            .err()
            .expect("input path traversing NTFS junction must be rejected");
        assert!(
            err_in.contains("symbolic link") || err_in.contains("reparse"),
            "unexpected input junction error: {err_in}"
        );

        // 3. Workspace sync_dir pointing through an NTFS junction must be rejected.
        let err_ws = scan_mcp_workspace_in_dir(
            &cwd,
            "junc_inside",
            crate::blobs::WorkspaceLimits::default(),
        )
        .err()
        .expect("workspace.sync_dir traversing NTFS junction must be rejected");
        assert!(
            err_ws.contains("symbolic link") || err_ws.contains("reparse"),
            "unexpected workspace junction error: {err_ws}"
        );

        // 4. Output dir traversing an NTFS junction must be rejected.
        let err_out = prepare_mcp_output_dir_in_dir(&cwd, "junc_inside/nested").unwrap_err();
        assert!(
            err_out.contains("symbolic link") || err_out.contains("reparse"),
            "unexpected output_dir junction error: {err_out}"
        );
    }

    #[test]
    fn reject_symlinks_in_dir_tree_bounds_excessive_nesting_depth() {
        let temp = tempfile::tempdir().unwrap();
        let mut cur = temp.path().join("r");
        std::fs::create_dir(&cur).unwrap();
        for i in 0..70 {
            cur.push(format!("d{i}"));
            std::fs::create_dir(&cur).unwrap();
        }
        let err = reject_symlinks_in_dir_tree(&temp.path().join("r")).unwrap_err();
        assert!(
            err.contains("depth"),
            "expected depth limit error, got: {err}"
        );
    }

    #[test]
    fn scan_mcp_inputs_normalizes_leading_dot_slash_in_sandbox_dest() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("cwd");
        std::fs::create_dir_all(cwd.join("sub")).unwrap();
        std::fs::write(cwd.join("sub").join("inside.txt"), b"hello").unwrap();

        let prepared = scan_mcp_inputs_in_dir(&cwd, &["./sub/./inside.txt".to_string()])
            .expect("./sub/./inside.txt must normalize to a valid sandbox destination");
        assert_eq!(prepared.inputs.len(), 1);
        assert_eq!(prepared.inputs[0].path, "sub/inside.txt");
    }

    #[tokio::test]
    async fn tool_submit_honors_client_cancel_during_stalled_input_blob_upload() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept connection and stall forever without answering BlobRequest::Missing.
        let _staller = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                std::future::pending::<()>().await;
            }
        });

        let state = McpState::new(addr.to_string(), None);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut ctx = ToolCallContext {
            cancel_rx,
            ..ToolCallContext::default()
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = cancel_tx.send(true);
        });

        let args = json!({
            "type": "command",
            "command": "echo",
            "args": ["hi"],
            "files": ["Cargo.toml"],
            "wait": false,
            "wait_secs": 30
        });
        let res =
            tokio::time::timeout(Duration::from_secs(2), tool_submit(&state, &args, &mut ctx))
                .await
                .expect(
                    "tool_submit must not hang indefinitely when cancelled during stalled upload",
                );
        assert!(res.is_error);
        assert!(ctx.aborted_by_cancel);
        let ToolContent::Text { text } = &res.content[0];
        assert!(
            text.contains("cancelled"),
            "expected cancellation error, got: {text}"
        );
    }

    #[tokio::test]
    async fn upload_blobs_bounded_honors_timeout_on_stalled_blob_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _staller = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                std::future::pending::<()>().await;
            }
        });
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let transport = rusty_grid_core::protocol::MessageTransport::new(
            rusty_grid_core::transport::GridStream::Tcp(stream),
        );
        let conn = crate::blobs::BlobConnection::new(transport);
        let temp = tempfile::tempdir().unwrap();
        let fpath = temp.path().join("sample.txt");
        std::fs::write(&fpath, b"hello").unwrap();
        let prepared = crate::blobs::scan_input_paths(&[(fpath, Some("sample.txt".into()))])
            .expect("scan sample input");

        let mut ctx = ToolCallContext::default();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(60);
        let err = upload_blobs_bounded(
            &conn,
            &prepared,
            &mut ctx,
            rusty_grid_core::task::TaskId::new(),
            deadline,
            "input files",
        )
        .await
        .expect_err("stalled blob upload must time out at deadline");
        conn.close().await;
        assert!(err.is_error);
        let ToolContent::Text { text } = &err.content[0];
        assert!(
            text.contains("Timed out uploading input files"),
            "unexpected timeout error: {text}"
        );
    }
}
