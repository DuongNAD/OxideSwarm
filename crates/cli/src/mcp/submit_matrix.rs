//! MCP `submit` `matrix` fan-out handler (design 0101, AX-1).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::placement::Placement;
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::Task;

use crate::blobs::{PreparedInputs, UploadReport};
use crate::connect::{connect_master, save_output_artifacts};
use crate::matrix::{
    check_placeability, ensure_non_symlink_cell_dir, execute_matrix, expand_cells, CellExecution,
    MatrixCell, MatrixProgressEvent, MatrixReport, MatrixSpec, DEFAULT_MAX_MATRIX_CELLS,
    HARD_MAX_MATRIX_CELLS,
};

use super::submit::prepare_mcp_output_dir_in_dir;
use super::submit_support::WorkspaceSubmitMeta;
use super::{McpState, ToolCallContext, ToolCallResult, DEFAULT_MASTER_RPC_TIMEOUT};

/// Least time blob uploads and output downloads get when the caller set no `wait_secs`.
const BLOB_TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

enum IoOutcome<T> {
    Done(T),
    TimedOut,
    Cancelled,
}

async fn run_cancellable_until<F, T>(
    deadline: tokio::time::Instant,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    fut: F,
) -> IoOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    if *cancel_rx.borrow() {
        return IoOutcome::Cancelled;
    }
    let mut timed = std::pin::pin!(tokio::time::timeout_at(deadline, fut));
    let mut cancel_closed = false;
    loop {
        tokio::select! {
            biased;
            res = cancel_rx.changed(), if !cancel_closed => {
                if res.is_err() {
                    cancel_closed = true;
                } else if *cancel_rx.borrow() {
                    return IoOutcome::Cancelled;
                }
            }
            res = &mut timed => {
                return match res {
                    Ok(val) => IoOutcome::Done(val),
                    Err(_) => IoOutcome::TimedOut,
                };
            }
        }
    }
}

struct ParsedMatrixRequest {
    cells: Vec<MatrixCell>,
    base_out_dir: Option<PathBuf>,
}

fn parse_matrix_request(
    args: &Value,
    matrix_val: &Value,
    base_placement: &Placement,
    allow_env_axes: bool,
) -> Result<ParsedMatrixRequest, ToolCallResult> {
    let max_cells = match args.get("max_matrix_cells") {
        None | Some(Value::Null) => DEFAULT_MAX_MATRIX_CELLS,
        Some(v) => match v.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) if (1..=HARD_MAX_MATRIX_CELLS).contains(&n) => n,
            _ => {
                return Err(ToolCallResult::error(format!(
                    "Property 'max_matrix_cells' must be an integer between 1 and {HARD_MAX_MATRIX_CELLS}"
                )));
            }
        },
    };

    let spec = MatrixSpec::parse_mcp_value(matrix_val, max_cells).map_err(ToolCallResult::error)?;
    let cells =
        expand_cells(&spec, base_placement, allow_env_axes).map_err(ToolCallResult::error)?;

    // Validate and prepare `output_dir` upfront before contacting the master or executing tasks.
    let base_out_dir = match args.get("output_dir") {
        None | Some(Value::Null) => None,
        Some(Value::String(out_dir_str)) => {
            let cwd = std::env::current_dir().map_err(|e| {
                ToolCallResult::error(format!(
                    "Output directory error: cannot determine working directory: {e}"
                ))
            })?;
            let dir = prepare_mcp_output_dir_in_dir(&cwd, out_dir_str)
                .map_err(|e| ToolCallResult::error(format!("Output directory error: {e}")))?;
            Some(dir)
        }
        Some(_) => {
            return Err(ToolCallResult::error(
                "Output directory error: property 'output_dir' must be a string",
            ));
        }
    };

    Ok(ParsedMatrixRequest {
        cells,
        base_out_dir,
    })
}

async fn fetch_matrix_workers(
    state: &McpState,
    template: &Task,
    explicit_wait_secs: Option<u64>,
) -> Result<(String, Vec<WorkerCapabilities>, u64), ToolCallResult> {
    let target_addr = state
        .resolve_target_addr()
        .await
        .map_err(ToolCallResult::error)?;

    let rpc_wait_secs = explicit_wait_secs.unwrap_or_else(|| {
        template
            .requirements
            .timeout_secs
            .saturating_add(crate::matrix::DEFAULT_WAIT_MARGIN_SECS)
    });
    let rpc_timeout =
        Duration::from_secs(rpc_wait_secs.clamp(2, 10)).max(DEFAULT_MASTER_RPC_TIMEOUT);
    let workers = match state
        .request_with_timeout(&ClientMessage::ListWorkers, rpc_timeout)
        .await
    {
        Ok(ClientResponse::WorkerList { workers }) => workers,
        Ok(ClientResponse::Error { message }) => {
            return Err(ToolCallResult::error(format!(
                "Failed to list workers: {message}"
            )));
        }
        Ok(other) => {
            return Err(ToolCallResult::error(format!(
                "Unexpected Master response to ListWorkers: {other:?}"
            )));
        }
        Err(e) => {
            return Err(ToolCallResult::error(format!(
                "Failed to list workers: {e}"
            )));
        }
    };

    Ok((target_addr, workers, rpc_wait_secs))
}

#[allow(clippy::too_many_arguments)]
async fn upload_matrix_blobs(
    state: &McpState,
    ctx: &mut ToolCallContext,
    io_cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    target_addr: &str,
    rpc_wait_secs: u64,
    upload_deadline: tokio::time::Instant,
    prepared_inputs: &PreparedInputs,
    ws_uploads: Option<&PreparedInputs>,
    ws_meta: &mut Option<WorkspaceSubmitMeta>,
) -> Result<Option<UploadReport>, ToolCallResult> {
    let mut input_upload: Option<UploadReport> = None;
    let blob_connect_timeout =
        Duration::from_secs(rpc_wait_secs.max(1)).min(DEFAULT_MASTER_RPC_TIMEOUT);
    if !prepared_inputs.inputs.is_empty() {
        let connect_deadline =
            crate::matrix::safe_deadline(blob_connect_timeout).min(upload_deadline);
        let conn = match run_cancellable_until(
            connect_deadline,
            io_cancel_rx,
            crate::blobs::BlobConnection::connect(target_addr, state.secret.as_ref()),
        )
        .await
        {
            IoOutcome::Done(Ok(c)) => c,
            IoOutcome::Done(Err(e)) => {
                return Err(ToolCallResult::error(format!(
                    "Failed to connect to Master for input blob upload: {e}"
                )));
            }
            IoOutcome::TimedOut => {
                return Err(ToolCallResult::error(format!(
                    "Timed out connecting to Master at {target_addr} for input blob upload"
                )));
            }
            IoOutcome::Cancelled => {
                ctx.aborted_by_cancel = true;
                return Err(ToolCallResult::error(
                    "Matrix submission cancelled by client",
                ));
            }
        };
        let up_outcome = run_cancellable_until(
            upload_deadline,
            io_cancel_rx,
            crate::blobs::upload_inputs(&conn, prepared_inputs),
        )
        .await;
        conn.close().await;
        match up_outcome {
            IoOutcome::Done(Ok(stats)) => input_upload = Some(stats),
            IoOutcome::Done(Err(e)) => {
                return Err(ToolCallResult::error(format!(
                    "Failed to upload input files: {e}"
                )));
            }
            IoOutcome::TimedOut => {
                return Err(ToolCallResult::error(format!(
                    "Timed out uploading input files to Master at {target_addr}"
                )));
            }
            IoOutcome::Cancelled => {
                ctx.aborted_by_cancel = true;
                return Err(ToolCallResult::error(
                    "Matrix submission cancelled by client",
                ));
            }
        }
    }

    if let Some(uploads) = ws_uploads {
        let connect_deadline =
            crate::matrix::safe_deadline(blob_connect_timeout).min(upload_deadline);
        let conn = match run_cancellable_until(
            connect_deadline,
            io_cancel_rx,
            crate::blobs::BlobConnection::connect(target_addr, state.secret.as_ref()),
        )
        .await
        {
            IoOutcome::Done(Ok(c)) => c,
            IoOutcome::Done(Err(e)) => {
                return Err(ToolCallResult::error(format!(
                    "Failed to connect to Master for workspace blob upload: {e}"
                )));
            }
            IoOutcome::TimedOut => {
                return Err(ToolCallResult::error(format!(
                    "Timed out connecting to Master at {target_addr} for workspace blob upload"
                )));
            }
            IoOutcome::Cancelled => {
                ctx.aborted_by_cancel = true;
                return Err(ToolCallResult::error(
                    "Matrix submission cancelled by client",
                ));
            }
        };
        let ws_up_outcome = run_cancellable_until(
            upload_deadline,
            io_cancel_rx,
            crate::blobs::upload_inputs(&conn, uploads),
        )
        .await;
        conn.close().await;
        match ws_up_outcome {
            IoOutcome::Done(Ok(stats)) => {
                if let Some(ref mut meta) = ws_meta {
                    meta.uploaded_bytes = stats.bytes;
                }
            }
            IoOutcome::Done(Err(e)) => {
                return Err(ToolCallResult::error(format!(
                    "Failed to upload workspace files: {e}"
                )));
            }
            IoOutcome::TimedOut => {
                return Err(ToolCallResult::error(format!(
                    "Timed out uploading workspace files to Master at {target_addr}"
                )));
            }
            IoOutcome::Cancelled => {
                ctx.aborted_by_cancel = true;
                return Err(ToolCallResult::error(
                    "Matrix submission cancelled by client",
                ));
            }
        }
    }

    Ok(input_upload)
}

#[allow(clippy::too_many_arguments)]
async fn collect_matrix_outputs(
    state: &McpState,
    ctx: &mut ToolCallContext,
    io_cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    target_addr: &str,
    wait_secs: u64,
    transfer_timeout: Duration,
    base_out_dir: &Path,
    executions: &mut [CellExecution],
) -> Result<(), ToolCallResult> {
    let any_outputs = executions
        .iter()
        .any(|e| e.result.as_ref().is_some_and(|r| !r.outputs.is_empty()));
    if any_outputs {
        let dl_timeout = Duration::from_secs(wait_secs.max(1)).min(DEFAULT_MASTER_RPC_TIMEOUT);
        let dl_connect_deadline = crate::matrix::safe_deadline(dl_timeout);
        let dl_io_deadline = crate::matrix::safe_deadline(transfer_timeout);
        match run_cancellable_until(
            dl_connect_deadline,
            io_cancel_rx,
            crate::blobs::BlobConnection::connect(target_addr, state.secret.as_ref()),
        )
        .await
        {
            IoOutcome::Done(Ok(conn)) => {
                let mut cancelled_during_download = false;
                for exec in executions.iter_mut() {
                    let Some(ref result) = exec.result else {
                        continue;
                    };
                    if result.outputs.is_empty() {
                        continue;
                    }
                    let cell_dir = match ensure_non_symlink_cell_dir(base_out_dir, &exec.cell.slug)
                    {
                        Ok(dir) => dir,
                        Err(e) => {
                            exec.download_error = Some(e);
                            continue;
                        }
                    };
                    match run_cancellable_until(
                        dl_io_deadline,
                        io_cancel_rx,
                        crate::blobs::download_outputs(&conn, &result.outputs, &cell_dir),
                    )
                    .await
                    {
                        IoOutcome::Done(Ok(paths)) => exec.saved_outputs = Some(paths),
                        IoOutcome::Done(Err(e)) => {
                            exec.download_error =
                                Some(format!("Failed to download output files: {e}"));
                        }
                        IoOutcome::TimedOut => {
                            // Go on: every later cell then reports its own error.
                            exec.download_error =
                                Some("Timed out downloading output files".to_string());
                        }
                        IoOutcome::Cancelled => {
                            cancelled_during_download = true;
                            break;
                        }
                    }
                }
                conn.close().await;
                if cancelled_during_download {
                    ctx.aborted_by_cancel = true;
                    return Err(ToolCallResult::error(
                        "Matrix submission cancelled by client",
                    ));
                }
            }
            IoOutcome::Done(Err(e)) => {
                return Err(ToolCallResult::error(format!(
                    "Failed to connect to Master for output download: {e}"
                )));
            }
            IoOutcome::TimedOut => {
                return Err(ToolCallResult::error(format!(
                    "Timed out connecting to Master at {target_addr} for output download"
                )));
            }
            IoOutcome::Cancelled => {
                ctx.aborted_by_cancel = true;
                return Err(ToolCallResult::error(
                    "Matrix submission cancelled by client",
                ));
            }
        }
    }

    for exec in executions.iter_mut() {
        let Some(ref result) = exec.result else {
            continue;
        };
        if !result.artifacts.is_empty() {
            let cell_dir = match ensure_non_symlink_cell_dir(base_out_dir, &exec.cell.slug) {
                Ok(dir) => dir,
                Err(e) => {
                    exec.download_error.get_or_insert(e);
                    continue;
                }
            };
            match save_output_artifacts(&result.artifacts, &cell_dir) {
                Ok(paths) => exec.saved_artifacts = Some(paths),
                Err(e) => {
                    exec.download_error
                        .get_or_insert_with(|| format!("Failed to save artifacts: {e}"));
                }
            }
        }
    }

    Ok(())
}

fn build_matrix_tool_result(
    executions: Vec<CellExecution>,
    ws_meta: Option<&WorkspaceSubmitMeta>,
    input_upload: Option<UploadReport>,
    max_output_bytes: usize,
    submit_started: Instant,
) -> ToolCallResult {
    let workspace_summary = ws_meta.map(|meta| {
        let mut ws = json!({
            "name": meta.name,
            "files": meta.files,
            "uploaded_bytes": meta.uploaded_bytes,
            "skipped": meta.skipped,
        });
        if !meta.skipped_entries.is_empty() {
            ws["skipped_entries"] = json!(meta.skipped_entries);
        }
        ws
    });

    let executed_count = executions
        .iter()
        .filter(|e| e.result.is_some())
        .count()
        .max(1);
    let per_cell_max_bytes = if max_output_bytes == 0 {
        0
    } else {
        (max_output_bytes / executed_count)
            .max(512)
            .min(max_output_bytes)
    };

    let waited_ms = submit_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let report = MatrixReport::from_executions(
        executions,
        waited_ms,
        per_cell_max_bytes,
        input_upload,
        workspace_summary,
    );

    let is_error = report.any_failed();
    let mut out = ToolCallResult::ok_json(&report.to_json());
    out.is_error = is_error;
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_mcp_matrix(
    state: &McpState,
    args: &Value,
    ctx: &mut ToolCallContext,
    matrix_val: &Value,
    template: Task,
    base_placement: &Placement,
    allow_env_axes: bool,
    prepared_inputs: PreparedInputs,
    ws_uploads: Option<PreparedInputs>,
    mut ws_meta: Option<WorkspaceSubmitMeta>,
    explicit_wait_secs: Option<u64>,
    max_output_bytes: usize,
    submit_started: Instant,
) -> ToolCallResult {
    let ParsedMatrixRequest {
        cells,
        base_out_dir,
    } = match parse_matrix_request(args, matrix_val, base_placement, allow_env_axes) {
        Ok(parsed) => parsed,
        Err(err) => return err,
    };

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Matrix submission cancelled by client");
    }

    let (target_addr, workers, rpc_wait_secs) =
        match fetch_matrix_workers(state, &template, explicit_wait_secs).await {
            Ok(fetched) => fetched,
            Err(err) => return err,
        };

    let placeability =
        check_placeability(&cells, &workers, &template.requirements, ws_meta.is_some());
    let placeable_count = placeability.iter().filter(|r| r.is_none()).count();
    let total_cells = cells.len();
    let wait_secs = crate::matrix::resolve_run_wait_secs(
        explicit_wait_secs,
        placeable_count,
        template.requirements.timeout_secs,
    );

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Matrix submission cancelled by client");
    }

    // An explicit `wait_secs` bounds the whole run, uploads included. Without it, transfers get
    // their own bound, so a large tree does not fail or eat the default run budget.
    let explicit_deadline = explicit_wait_secs
        .map(|secs| crate::matrix::safe_deadline(Duration::from_secs(secs.max(1))));
    let transfer_timeout = Duration::from_secs(wait_secs.max(1)).max(BLOB_TRANSFER_TIMEOUT);
    let upload_deadline =
        explicit_deadline.unwrap_or_else(|| crate::matrix::safe_deadline(transfer_timeout));
    let mut io_cancel_rx = ctx.cancel_rx.clone();
    let input_upload = if placeable_count > 0 {
        match upload_matrix_blobs(
            state,
            ctx,
            &mut io_cancel_rx,
            &target_addr,
            rpc_wait_secs,
            upload_deadline,
            &prepared_inputs,
            ws_uploads.as_ref(),
            &mut ws_meta,
        )
        .await
        {
            Ok(report) => report,
            Err(err) => return err,
        }
    } else {
        None
    };

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Matrix submission cancelled by client");
    }

    ctx.send_progress(
        0,
        Some(total_cells as u64),
        format!("Starting matrix submission ({placeable_count}/{total_cells} cell(s) placeable)"),
    );

    let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<MatrixProgressEvent>();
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

    let cancel_rx = ctx.cancel_rx.clone();
    let exec_budget = match explicit_deadline {
        Some(deadline) => deadline.saturating_duration_since(tokio::time::Instant::now()),
        None => Duration::from_secs(wait_secs.max(1)),
    };
    let exec_fut = execute_matrix(
        cells,
        &workers,
        placeability,
        &template,
        exec_budget,
        Some(cancel_rx),
        Some(prog_tx),
        connect,
    );

    let progress_fut = async {
        let mut completed = 0u64;
        while let Some(ev) = prog_rx.recv().await {
            match ev {
                MatrixProgressEvent::Submitted { task_id, .. } => {
                    state.record_submitted(task_id, submit_started).await;
                }
                MatrixProgressEvent::Finished { label, status, .. } => {
                    completed += 1;
                    ctx.send_progress(
                        completed,
                        Some(total_cells as u64),
                        format!("Cell {label} -> {}", status.as_str()),
                    );
                }
            }
        }
    };

    let (mut executions, ()) = tokio::join!(exec_fut, progress_fut);

    if ctx.is_cancelled() {
        ctx.aborted_by_cancel = true;
        return ToolCallResult::error("Matrix submission cancelled by client");
    }

    if let Some(ref base_out_dir) = base_out_dir {
        if let Err(err) = collect_matrix_outputs(
            state,
            ctx,
            &mut io_cancel_rx,
            &target_addr,
            wait_secs,
            transfer_timeout,
            base_out_dir,
            &mut executions,
        )
        .await
        {
            return err;
        }
    }

    build_matrix_tool_result(
        executions,
        ws_meta.as_ref(),
        input_upload,
        max_output_bytes,
        submit_started,
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::ensure_non_symlink_cell_dir;

    #[test]
    fn rejects_preexisting_symlink_cell_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let base_out = tmp.path().join("out");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&base_out).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let slug = "cell-00-a";
        std::os::unix::fs::symlink(&outside, base_out.join(slug)).unwrap();

        let err = ensure_non_symlink_cell_dir(&base_out, slug).unwrap_err();
        assert!(err.contains("symbolic link"), "unexpected error: {err}");

        assert!(ensure_non_symlink_cell_dir(&base_out, "cell-01-b").is_ok());
    }
}

#[cfg(test)]
mod e5_matrix_tests {
    use super::*;
    use crate::mcp::ToolContent;
    use rusty_grid_core::task::{TaskRequirements, TaskSpec};

    fn sample_template() -> Task {
        Task::new(
            TaskSpec::Command {
                program: "echo".to_string(),
                args: vec!["hi".to_string()],
                env: Default::default(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 30),
        )
    }

    #[tokio::test]
    async fn e5_run_mcp_matrix_validates_output_dir_and_max_cells_before_dialing_master() {
        let state = McpState::new("127.0.0.1:0".to_string(), None);
        let mut ctx = ToolCallContext::default();
        let matrix_val = json!({"os": ["linux"]});

        // Invalid output_dir must fail upfront before contacting the master.
        let res = run_mcp_matrix(
            &state,
            &json!({"output_dir": "../escape"}),
            &mut ctx,
            &matrix_val,
            sample_template(),
            &Placement::default(),
            true,
            PreparedInputs::default(),
            None,
            None,
            Some(5),
            4096,
            Instant::now(),
        )
        .await;
        assert!(res.is_error);
        let ToolContent::Text { text } = &res.content[0];
        assert!(
            text.contains("Output directory error"),
            "invalid output_dir must be rejected before ListWorkers, got: {text}"
        );

        // Non-integer max_matrix_cells must fail upfront rather than silently falling back.
        let res = run_mcp_matrix(
            &state,
            &json!({"max_matrix_cells": "huge"}),
            &mut ctx,
            &matrix_val,
            sample_template(),
            &Placement::default(),
            true,
            PreparedInputs::default(),
            None,
            None,
            Some(5),
            4096,
            Instant::now(),
        )
        .await;
        assert!(res.is_error);
        let ToolContent::Text { text } = &res.content[0];
        assert!(
            text.contains("max_matrix_cells"),
            "non-integer max_matrix_cells must fail upfront, got: {text}"
        );
    }

    #[tokio::test]
    async fn bug147_run_mcp_matrix_bounds_stalled_blob_upload_by_wait_budget_and_cancel() {
        use rusty_grid_core::capabilities::WorkerCapabilities;
        use rusty_grid_core::protocol::{MessageTransport, PROTOCOL_VERSION_CURRENT};
        use tokio::net::TcpListener;
        use uuid::Uuid;

        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let input_file = tmp.path().join("in.txt");
        std::fs::write(&input_file, b"hello").expect("write input");
        let prepared_to =
            crate::blobs::scan_input_paths(&[(input_file.clone(), None)]).expect("scan input");
        let prepared_cancel =
            crate::blobs::scan_input_paths(&[(input_file, None)]).expect("scan input");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let worker = WorkerCapabilities {
            name: "linux-w1".to_string(),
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
                            // Stall silently on any blob channel request.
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
        let matrix_val = json!({"os": ["linux"]});

        // 1. Stalled blob upload must time out under explicit_wait_secs instead of hanging forever.
        let mut ctx_to = ToolCallContext::default();
        let res_to = tokio::time::timeout(
            Duration::from_secs(4),
            run_mcp_matrix(
                &state,
                &json!({}),
                &mut ctx_to,
                &matrix_val,
                sample_template(),
                &Placement::default(),
                true,
                prepared_to,
                None,
                None,
                Some(1),
                4096,
                Instant::now(),
            ),
        )
        .await
        .expect("stalled blob upload must time out within explicit_wait_secs, not hang");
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
        let res_cancel = tokio::time::timeout(
            Duration::from_secs(4),
            run_mcp_matrix(
                &state,
                &json!({}),
                &mut ctx_cancel,
                &matrix_val,
                sample_template(),
                &Placement::default(),
                true,
                prepared_cancel,
                None,
                None,
                Some(30),
                4096,
                Instant::now(),
            ),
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
