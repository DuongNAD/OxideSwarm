//! `oxideswarm status`, `cancel`, `result`, and `workers` client commands.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::TaskId;

use crate::config::{resolve_string, ConfigFile, SecretSection, CLIENT_MASTER_ENV_VARS};
use crate::connect::{connect_master, report_master_failure, DEFAULT_MASTER_ADDR};
use crate::members_cmd::sanitize_terminal_text;
use crate::secret_cmd::{client_secret, peer_insecure, SecretOpts};

use super::{
    exchange, resolve_relay_url, CancelArgs, ResultArgs, StatusArgs, TasksArgs, WorkersArgs,
};

const BLOB_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const BLOB_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const TRANSPORT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn run_status(
    args: StatusArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let relay_url = match resolve_relay_url(
        args.relay_url.clone(),
        config_file.as_ref().and_then(|c| c.status_relay_url()),
        crate::connect::client_p2p_minimal_requested(),
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    crate::connect::with_client_relay_url(
        relay_url,
        run_status_inner(args, config_file, secret_opts),
    )
    .await
}

async fn run_status_inner(
    args: StatusArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let status_cfg = config_file.as_ref().and_then(|c| c.status.clone());
    let master_addr = resolve_string(
        args.master,
        CLIENT_MASTER_ENV_VARS,
        status_cfg.as_ref().and_then(|s| s.target_master()),
        DEFAULT_MASTER_ADDR,
    );
    let secret = match client_secret(
        &secret_opts,
        config_file.as_ref(),
        SecretSection::Status,
        &master_addr,
        peer_insecure(args.insecure, status_cfg.as_ref().and_then(|s| s.insecure)),
    ) {
        Ok(secret) => secret,
        Err(code) => return code,
    };

    let mut transport = match connect_master(&master_addr, secret.as_ref()).await {
        Ok(t) => t,
        Err(e) => {
            return report_master_failure(
                &master_addr,
                secret.is_some(),
                "Failed to connect to Master",
                &e,
            )
        }
    };
    let had_secret = secret.is_some();

    let code = if let Some(task_uuid) = args.task_id {
        let task_id = TaskId(task_uuid);
        let msg = ClientMessage::GetTaskStatus { task_id };
        match exchange(
            &mut transport,
            &master_addr,
            had_secret,
            &msg,
            "Failed to query task status",
        )
        .await
        {
            Err(code) => code,
            Ok(ClientResponse::TaskStatusInfo {
                task_id,
                status,
                state_name,
                assigned_worker,
                error,
            }) => {
                if args.json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "task_id": task_id.to_string(),
                            "status": format!("{:?}", status),
                            "state": state_name,
                            "assigned_worker": assigned_worker,
                            "error": error
                        })
                    );
                } else {
                    println!("Task ID:        {task_id}");
                    println!("Status:         {:?}", status);
                    println!("State:          {}", sanitize_terminal_text(&state_name));
                    if let Some(w) = assigned_worker {
                        println!("Worker:         {w}");
                    }
                    if let Some(err) = error {
                        println!("Error:          {}", sanitize_terminal_text(&err));
                    }
                }
                ExitCode::SUCCESS
            }
            Ok(ClientResponse::Error { message }) => {
                eprintln!("Error: {}", sanitize_terminal_text(&message));
                ExitCode::FAILURE
            }
            Ok(other) => {
                eprintln!("Unexpected response: {other:?}");
                ExitCode::FAILURE
            }
        }
    } else if args.workers {
        let msg = ClientMessage::ListWorkers;
        match exchange(
            &mut transport,
            &master_addr,
            had_secret,
            &msg,
            "Failed to list workers",
        )
        .await
        {
            Err(code) => code,
            Ok(ClientResponse::WorkerList { workers }) => {
                if args.json {
                    let enriched_workers: Vec<serde_json::Value> =
                        workers.iter().map(enrich_listed_worker_json).collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&enriched_workers)
                            .unwrap_or_else(|_| "[]".to_string())
                    );
                } else {
                    let connected = workers.iter().filter(|w| worker_is_connected(w)).count();
                    println!(
                        "Workers ({} connected, {} registered):",
                        connected,
                        workers.len()
                    );
                    for w in &workers {
                        let state = match worker_state(w) {
                            Some(state) if state != "connected" => {
                                format!(" [{}]", sanitize_terminal_text(state))
                            }
                            _ => String::new(),
                        };
                        let speed_suffix = parse_worker_speed_str(w)
                            .map(|s| format!(", Speed: {}x", sanitize_terminal_text(s)))
                            .unwrap_or_default();
                        println!(
                            "- Worker [{}] (Cores: {}, RAM: {}MB, GPU: {}, Simulated: {}{}){}",
                            sanitize_terminal_text(&w.name),
                            w.cpu_cores,
                            w.ram_mb,
                            w.has_gpu,
                            w.is_simulated_gpu,
                            speed_suffix,
                            state,
                        );
                        if let Some(link) = parse_worker_link(w) {
                            println!("  └─ {}", sanitize_terminal_text(&link));
                        }
                    }
                }
                ExitCode::SUCCESS
            }
            Ok(other) => {
                eprintln!("Unexpected response: {other:?}");
                ExitCode::FAILURE
            }
        }
    } else {
        let msg = ClientMessage::ClusterStatus;
        match exchange(
            &mut transport,
            &master_addr,
            had_secret,
            &msg,
            "Failed to get cluster status",
        )
        .await
        {
            Err(code) => code,
            Ok(ClientResponse::ClusterStatus {
                total_tasks,
                pending_tasks,
                running_tasks,
                completed_tasks,
                failed_tasks,
                cancelled_tasks,
                active_bytes,
                max_active_bytes,
                store_error,
                workers,
            }) => {
                if args.json {
                    let enriched_workers: Vec<serde_json::Value> =
                        workers.iter().map(enrich_listed_worker_json).collect();
                    let mut out = serde_json::json!({
                        "total_tasks": total_tasks,
                        "pending_tasks": pending_tasks,
                        "running_tasks": running_tasks,
                        "completed_tasks": completed_tasks,
                        "failed_tasks": failed_tasks,
                        "cancelled_tasks": cancelled_tasks,
                        "active_bytes": active_bytes,
                        "max_active_bytes": max_active_bytes,
                        "worker_count": workers.len(),
                        "workers": enriched_workers
                    });
                    if let Some(ref err) = store_error {
                        out["store_error"] = serde_json::Value::String(err.clone());
                    }
                    println!("{}", out);
                } else {
                    println!("=== RustyGrid Cluster Status ===");
                    println!(
                        "Connected Workers: {} ({} registered)",
                        workers.iter().filter(|w| worker_is_connected(w)).count(),
                        workers.len()
                    );
                    println!("Total Tasks:      {}", total_tasks);
                    println!("Pending Tasks:    {}", pending_tasks);
                    println!("Running Tasks:    {}", running_tasks);
                    println!("Completed Tasks:  {}", completed_tasks);
                    println!("Failed Tasks:     {}", failed_tasks);
                    println!("Cancelled Tasks:  {}", cancelled_tasks);
                    println!(
                        "Active Budget:    {} / {} bytes ({:.2} / {:.2} MiB)",
                        active_bytes,
                        max_active_bytes,
                        active_bytes as f64 / (1024.0 * 1024.0),
                        max_active_bytes as f64 / (1024.0 * 1024.0),
                    );
                    if let Some(ref err) = store_error {
                        println!(
                            "Task Store Error: {} (durability is gone until restart)",
                            sanitize_terminal_text(err)
                        );
                    }
                    if !workers.is_empty() {
                        println!("\nWorkers:");
                        for w in &workers {
                            let speed_suffix = parse_worker_speed_str(w)
                                .map(|s| format!(", Speed: {}x", sanitize_terminal_text(s)))
                                .unwrap_or_default();
                            println!(
                                "  • [{}] (Cores: {}, RAM: {}MB, GPU: {}{})",
                                sanitize_terminal_text(&w.name),
                                w.cpu_cores,
                                w.ram_mb,
                                w.has_gpu,
                                speed_suffix
                            );
                            if let Some(link) = parse_worker_link(w) {
                                println!("    └─ {}", sanitize_terminal_text(&link));
                            }
                        }
                    }
                }
                ExitCode::SUCCESS
            }
            Ok(other) => {
                eprintln!("Unexpected response: {other:?}");
                ExitCode::FAILURE
            }
        }
    };
    let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, transport.close()).await;
    code
}

pub async fn run_cancel(
    args: CancelArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let relay_url = match resolve_relay_url(
        args.relay_url.clone(),
        config_file.as_ref().and_then(|c| c.status_relay_url()),
        crate::connect::client_p2p_minimal_requested(),
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    crate::connect::with_client_relay_url(
        relay_url,
        run_cancel_inner(args, config_file, secret_opts),
    )
    .await
}

async fn run_cancel_inner(
    args: CancelArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let status_cfg = config_file.as_ref().and_then(|c| c.status.clone());
    let master_addr = resolve_string(
        args.master,
        CLIENT_MASTER_ENV_VARS,
        status_cfg.as_ref().and_then(|s| s.target_master()),
        DEFAULT_MASTER_ADDR,
    );
    let secret = match client_secret(
        &secret_opts,
        config_file.as_ref(),
        SecretSection::Status,
        &master_addr,
        peer_insecure(args.insecure, status_cfg.as_ref().and_then(|s| s.insecure)),
    ) {
        Ok(secret) => secret,
        Err(code) => return code,
    };

    let mut transport = match connect_master(&master_addr, secret.as_ref()).await {
        Ok(t) => t,
        Err(e) => {
            return report_master_failure(
                &master_addr,
                secret.is_some(),
                "Failed to connect to Master",
                &e,
            )
        }
    };
    let had_secret = secret.is_some();
    let task_id = TaskId(args.task_id);
    let msg = ClientMessage::CancelTask { task_id };
    let code = match exchange(
        &mut transport,
        &master_addr,
        had_secret,
        &msg,
        "Failed to cancel task",
    )
    .await
    {
        Err(code) => code,
        Ok(ClientResponse::TaskCancelled { task_id, success }) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "task_id": task_id.to_string(),
                        "cancelled": success,
                    })
                );
            } else if success {
                println!("Task {task_id} cancelled.");
            } else {
                eprintln!("Task {task_id} could not be cancelled (not found or already finished).");
            }
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Ok(ClientResponse::Error { message }) => {
            if args.json {
                println!("{}", serde_json::json!({ "error": message }));
            } else {
                eprintln!("Error: {}", sanitize_terminal_text(&message));
            }
            ExitCode::FAILURE
        }
        Ok(other) => {
            eprintln!("Unexpected response: {other:?}");
            ExitCode::FAILURE
        }
    };
    let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, transport.close()).await;
    code
}

pub async fn run_result(
    args: ResultArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let relay_url = match resolve_relay_url(
        args.relay_url.clone(),
        config_file.as_ref().and_then(|c| c.status_relay_url()),
        crate::connect::client_p2p_minimal_requested(),
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    crate::connect::with_client_relay_url(
        relay_url,
        run_result_inner(args, config_file, secret_opts),
    )
    .await
}

async fn run_result_inner(
    args: ResultArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let status_cfg = config_file.as_ref().and_then(|c| c.status.clone());
    let master_addr = resolve_string(
        args.master,
        CLIENT_MASTER_ENV_VARS,
        status_cfg.as_ref().and_then(|s| s.target_master()),
        DEFAULT_MASTER_ADDR,
    );
    let secret = match client_secret(
        &secret_opts,
        config_file.as_ref(),
        SecretSection::Status,
        &master_addr,
        peer_insecure(args.insecure, status_cfg.as_ref().and_then(|s| s.insecure)),
    ) {
        Ok(secret) => secret,
        Err(code) => return code,
    };

    let mut transport = match connect_master(&master_addr, secret.as_ref()).await {
        Ok(t) => t,
        Err(e) => {
            return report_master_failure(
                &master_addr,
                secret.is_some(),
                "Failed to connect to Master",
                &e,
            )
        }
    };
    let had_secret = secret.is_some();
    let task_id = TaskId(args.task_id);
    let msg = ClientMessage::GetTaskResult { task_id };

    let code = loop {
        let response = match exchange(
            &mut transport,
            &master_addr,
            had_secret,
            &msg,
            "Failed to fetch task result",
        )
        .await
        {
            Ok(response) => response,
            Err(code) => break code,
        };

        match response {
            ClientResponse::TaskCompleted { task_id, result } => {
                let output_dir = args.output_dir.as_deref().unwrap_or(Path::new("."));
                let mut output_download_error: Option<String> = None;
                let saved_outputs = if result.outputs.is_empty() {
                    None
                } else {
                    let downloaded = match tokio::time::timeout(
                        BLOB_CONNECT_TIMEOUT,
                        crate::blobs::BlobConnection::connect(&master_addr, secret.as_ref()),
                    )
                    .await
                    {
                        Ok(Ok(connection)) => {
                            let res = match tokio::time::timeout(
                                BLOB_DOWNLOAD_TIMEOUT,
                                crate::blobs::download_outputs(
                                    &connection,
                                    &result.outputs,
                                    output_dir,
                                ),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => Err(format!(
                                    "timed out downloading output files after {}s",
                                    BLOB_DOWNLOAD_TIMEOUT.as_secs()
                                )),
                            };
                            connection.close().await;
                            res
                        }
                        Ok(Err(e)) => Err(e.to_string()),
                        Err(_) => Err(format!(
                            "timed out connecting to Master for output download after {}s",
                            BLOB_CONNECT_TIMEOUT.as_secs()
                        )),
                    };
                    match downloaded {
                        Ok(saved) => Some(saved),
                        Err(e) => {
                            output_download_error = Some(e);
                            None
                        }
                    }
                };
                let mut artifact_save_error: Option<String> = None;
                let saved_artifacts = if !result.artifacts.is_empty() {
                    match crate::connect::save_output_artifacts(&result.artifacts, output_dir) {
                        Ok(saved) => Some(saved),
                        Err(e) => {
                            artifact_save_error = Some(e);
                            None
                        }
                    }
                } else {
                    None
                };

                if args.json {
                    let mut value = serde_json::to_value(&result).unwrap_or_default();
                    if let Some(obj) = value.as_object_mut() {
                        if let Some(ref saved) = saved_artifacts {
                            let saved_strs: Vec<String> =
                                saved.iter().map(|p| p.display().to_string()).collect();
                            obj.insert(
                                "saved_artifacts".to_string(),
                                serde_json::json!(saved_strs),
                            );
                        }
                        if let Some(ref err) = artifact_save_error {
                            obj.insert("artifact_save_error".to_string(), serde_json::json!(err));
                        }
                        if let Some(ref saved) = saved_outputs {
                            let saved_strs: Vec<String> =
                                saved.iter().map(|p| p.display().to_string()).collect();
                            obj.insert("saved_outputs".to_string(), serde_json::json!(saved_strs));
                        }
                        if let Some(ref err) = output_download_error {
                            obj.insert("output_download_error".to_string(), serde_json::json!(err));
                        }
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                    );
                } else {
                    if result.is_success() {
                        println!("Task {task_id} completed successfully.");
                    } else if result.exit_code == 130 {
                        println!("Task {task_id} was cancelled.");
                    } else {
                        println!("Task {task_id} failed.");
                    }
                    if !result.worker_id.is_nil() {
                        println!("Worker: {}", result.worker_id);
                    }
                    println!("Exit Code: {}", result.exit_code);
                    println!("Execution Time: {}ms", result.execution_time_ms);
                    if result.cached {
                        println!("Cached: yes");
                    }
                    if let Some(ref saved) = saved_artifacts {
                        println!(
                            "Artifacts ({} saved to {}):",
                            saved.len(),
                            output_dir.display()
                        );
                        for (artifact, path) in result.artifacts.iter().zip(saved.iter()) {
                            println!(
                                "  - {} ({} bytes, sha256: {}) -> {}",
                                sanitize_terminal_text(&artifact.path),
                                artifact.size,
                                artifact.sha256_hex(),
                                path.display()
                            );
                        }
                    }
                    if let Some(ref saved) = saved_outputs {
                        println!(
                            "Output files ({} saved to {}):",
                            saved.len(),
                            output_dir.display()
                        );
                        for (output, path) in result.outputs.iter().zip(saved.iter()) {
                            println!(
                                "  - {} ({} bytes, blake3: {}) -> {}",
                                sanitize_terminal_text(&output.path),
                                output.size,
                                output.id.short(),
                                path.display()
                            );
                        }
                    }
                    if !result.stdout.is_empty() {
                        println!("Stdout:\n{}", result.stdout_str().trim());
                    }
                    if !result.stderr.is_empty() {
                        eprintln!("Stderr:\n{}", result.stderr_str().trim());
                    }
                    if let Some(ref err) = result.error {
                        eprintln!("Error: {}", sanitize_terminal_text(err));
                    }
                }
                if let Some(err) = output_download_error {
                    eprintln!(
                        "Downloading the output files failed: {}",
                        sanitize_terminal_text(&err)
                    );
                    break ExitCode::FAILURE;
                }
                if let Some(err) = artifact_save_error {
                    eprintln!(
                        "Failed to save output artifacts: {}",
                        sanitize_terminal_text(&err)
                    );
                    break ExitCode::FAILURE;
                }
                break if result.is_success() {
                    ExitCode::SUCCESS
                } else {
                    let code = u8::try_from(result.exit_code.clamp(1, 255)).unwrap_or(1);
                    ExitCode::from(if code == 3 { 1 } else { code })
                };
            }
            ClientResponse::TaskStatusInfo {
                task_id,
                status,
                state_name,
                assigned_worker,
                error,
            } => {
                let is_terminal = status.is_terminal();
                if args.wait && !is_terminal {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                if args.json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "task_id": task_id.to_string(),
                            "status": format!("{:?}", status),
                            "state": state_name,
                            "assigned_worker": assigned_worker,
                            "error": error,
                        })
                    );
                } else {
                    println!("Task ID:        {task_id}");
                    println!("Status:         {:?}", status);
                    println!("State:          {}", sanitize_terminal_text(&state_name));
                    if let Some(w) = assigned_worker {
                        println!("Worker:         {w}");
                    }
                    if let Some(err) = error {
                        eprintln!("Error:          {}", sanitize_terminal_text(&err));
                    }
                }
                break if status == rusty_grid_core::TaskStatus::Completed {
                    ExitCode::SUCCESS
                } else if !is_terminal {
                    ExitCode::from(3)
                } else {
                    ExitCode::FAILURE
                };
            }
            ClientResponse::Error { message } => {
                if args.json {
                    println!("{}", serde_json::json!({ "error": message }));
                } else {
                    eprintln!("Error: {}", sanitize_terminal_text(&message));
                }
                break ExitCode::FAILURE;
            }
            other => {
                eprintln!("Unexpected response: {other:?}");
                break ExitCode::FAILURE;
            }
        }
    };
    let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, transport.close()).await;
    code
}

/// The `state:` tag the master adds to each worker in `ListWorkers` and `ClusterStatus`
/// (`connected`, `disconnected`, ...), or `None` when the master sent none.
pub(super) fn worker_state(w: &rusty_grid_core::WorkerCapabilities) -> Option<&str> {
    w.tags.iter().find_map(|tag| tag.strip_prefix("state:"))
}

/// Whether a listed worker is connected. A worker without a `state:` tag counts as connected,
/// which is how such a listing was meant before the master added the tag.
pub(super) fn worker_is_connected(w: &rusty_grid_core::WorkerCapabilities) -> bool {
    worker_state(w).is_none_or(|state| state != "disconnected")
}

pub(super) fn parse_worker_speed_str(w: &rusty_grid_core::WorkerCapabilities) -> Option<&str> {
    rusty_grid_core::placement::tag_value(&w.tags, rusty_grid_core::placement::SPEED_TAG_PREFIX)
        .filter(|v| v.parse::<f64>().is_ok_and(|f| f.is_finite() && f > 0.0))
}

pub(super) fn parse_worker_speed(w: &rusty_grid_core::WorkerCapabilities) -> Option<f64> {
    parse_worker_speed_str(w).and_then(|v| v.parse::<f64>().ok())
}

pub(super) fn enrich_listed_worker_json(
    w: &rusty_grid_core::WorkerCapabilities,
) -> serde_json::Value {
    let link = parse_worker_link(w);
    let speed = parse_worker_speed(w);
    let usable_vram_mb = rusty_grid_core::placement::listed_usable_vram_mb(&w.tags);
    let mut val = serde_json::to_value(w).unwrap_or_default();
    if let Some(obj) = val.as_object_mut() {
        if let Some(l) = link {
            obj.insert("link".to_string(), serde_json::Value::String(l));
        }
        if let Some(s) = speed {
            if let Some(num) = serde_json::Number::from_f64(s) {
                obj.insert("speed".to_string(), serde_json::Value::Number(num));
            }
        }
        if let Some(usable) = usable_vram_mb {
            obj.insert(
                "usable_vram_mb".to_string(),
                serde_json::Value::Number(serde_json::Number::from(usable)),
            );
        }
    }
    val
}

pub(super) fn parse_worker_link(w: &rusty_grid_core::WorkerCapabilities) -> Option<String> {
    for tag in &w.tags {
        if let Some(rest) = tag.strip_prefix("link:") {
            if let Some((kind, rtt)) = rest.split_once(':') {
                return Some(format!("Link: {} | RTT: {}", kind, rtt));
            } else {
                return Some(format!("Link: {}", rest));
            }
        }
    }
    Some("Link: TCP/LAN".to_string())
}

pub(super) async fn run_workers(
    args: WorkersArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let status_args = StatusArgs {
        master: args.master,
        relay_url: args.relay_url,
        task_id: None,
        workers: true,
        json: args.json,
        insecure: args.insecure,
    };
    run_status(status_args, config_file, secret_opts).await
}

pub(super) async fn run_tasks(
    args: TasksArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let relay_url = match resolve_relay_url(
        args.relay_url.clone(),
        config_file.as_ref().and_then(|c| c.status_relay_url()),
        crate::connect::client_p2p_minimal_requested(),
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    crate::connect::with_client_prefer_local_v3(
        true,
        crate::connect::with_client_relay_url(
            relay_url,
            run_tasks_inner(args, config_file, secret_opts),
        ),
    )
    .await
}

async fn run_tasks_inner(
    args: TasksArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    use rusty_grid_core::protocol::{TaskListFilter, MAX_TASK_LIST_LIMIT};

    let status_cfg = config_file.as_ref().and_then(|c| c.status.clone());
    let master_addr = resolve_string(
        args.master,
        CLIENT_MASTER_ENV_VARS,
        status_cfg.as_ref().and_then(|s| s.target_master()),
        DEFAULT_MASTER_ADDR,
    );
    let secret = match client_secret(
        &secret_opts,
        config_file.as_ref(),
        SecretSection::Status,
        &master_addr,
        peer_insecure(args.insecure, status_cfg.as_ref().and_then(|s| s.insecure)),
    ) {
        Ok(secret) => secret,
        Err(code) => return code,
    };
    let had_secret = secret.is_some();
    let mut transport = match connect_master(&master_addr, secret.as_ref()).await {
        Ok(t) => t,
        Err(e) => {
            return report_master_failure(
                &master_addr,
                had_secret,
                "Failed to connect to Master",
                &e,
            )
        }
    };

    let filter = if args.finished {
        TaskListFilter::Finished
    } else {
        TaskListFilter::Active
    };
    let follow_pages = args.limit.is_some_and(|n| n > MAX_TASK_LIST_LIMIT);
    let target = args.limit.filter(|&n| n > 0).unwrap_or(MAX_TASK_LIST_LIMIT) as usize;

    let mut tasks = Vec::new();
    let mut next_cursor = None;
    let mut exit_code = ExitCode::SUCCESS;

    while tasks.len() < target {
        let remaining = (target - tasks.len()).min(MAX_TASK_LIST_LIMIT as usize) as u32;
        let msg = ClientMessage::ListTasks {
            filter,
            before: next_cursor,
            limit: remaining,
        };
        match exchange(
            &mut transport,
            &master_addr,
            had_secret,
            &msg,
            "Failed to list tasks",
        )
        .await
        {
            Err(code) => {
                exit_code = code;
                break;
            }
            Ok(ClientResponse::TasksList { tasks: page, next }) => {
                let page_empty = page.is_empty();
                tasks.extend(page);
                let prev_cursor = next_cursor;
                next_cursor = next;
                if !follow_pages
                    || next_cursor.is_none()
                    || page_empty
                    || next_cursor == prev_cursor
                {
                    break;
                }
            }
            Ok(ClientResponse::Error { message }) => {
                eprintln!("Error: {}", sanitize_terminal_text(&message));
                exit_code = ExitCode::FAILURE;
                break;
            }
            Ok(other) => {
                eprintln!("Unexpected response from Master: {other:?}");
                exit_code = ExitCode::FAILURE;
                break;
            }
        }
    }

    if exit_code == ExitCode::SUCCESS {
        tasks.truncate(target);
        if args.json {
            println!(
                "{}",
                serde_json::json!({
                    "filter": filter.as_str(),
                    "tasks": tasks,
                    "next": next_cursor,
                })
            );
        } else if tasks.is_empty() {
            println!("No {} tasks.", filter.as_str());
        } else {
            for t in &tasks {
                let program = t
                    .program
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .unwrap_or_else(|| "-".into());
                let worker = t
                    .worker_name
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .unwrap_or_else(|| "-".into());
                let submitter = t
                    .submitter_member_name
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .unwrap_or_else(|| "-".into());
                let started = t
                    .started_at_utc
                    .map(|ts| ts.to_string())
                    .unwrap_or_else(|| "-".into());
                println!(
                    "{}  state={:?}  kind={}  program={}  worker={}  submitter={}  tries={}  gpu={}  submitted_at={}  started_at={}",
                    t.task_id,
                    t.state,
                    sanitize_terminal_text(&t.kind),
                    program,
                    worker,
                    submitter,
                    t.tries,
                    t.gpu,
                    t.submitted_at_utc,
                    started,
                );
            }
            if next_cursor.is_some() {
                println!("(more {} tasks available)", filter.as_str());
            }
        }
    }
    let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, transport.close()).await;
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::cluster_auth::{server_handshake, ClusterSecret};
    use rusty_grid_core::protocol::{
        EndpointRole, MessageTransport, PROTOCOL_VERSION_MIN_COMPATIBLE,
    };
    use rusty_grid_core::TaskStatus;
    use uuid::Uuid;

    #[tokio::test]
    async fn run_result_wait_stops_promptly_on_timed_out_terminal_status() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let secret = ClusterSecret::generate().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let secret_file = dir.path().join("cluster.secret");
        secret.save_file(&secret_file, true).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_secret = secret.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(stream);
            let session_key = server_handshake(&mut transport, &srv_secret).await.unwrap();
            transport.enable_encryption(&session_key, EndpointRole::Server);

            while let Ok(Some(msg)) = transport.recv_msg::<ClientMessage>().await {
                match msg {
                    ClientMessage::Hello => {
                        let _ = transport
                            .send_msg(&ClientResponse::Hello {
                                min_compatible_version: PROTOCOL_VERSION_MIN_COMPATIBLE,
                            })
                            .await;
                    }
                    ClientMessage::GetTaskResult { task_id } => {
                        let _ = transport
                            .send_msg(&ClientResponse::TaskStatusInfo {
                                task_id,
                                status: TaskStatus::TimedOut,
                                state_name: "timed_out".to_string(),
                                assigned_worker: None,
                                error: Some("task exceeded timeout".to_string()),
                            })
                            .await;
                    }
                    _ => break,
                }
            }
        });

        let args = ResultArgs {
            task_id: Uuid::new_v4(),
            master: Some(addr.to_string()),
            relay_url: None,
            wait: true,
            json: true,
            output_dir: None,
            insecure: false,
        };
        let secret_opts = SecretOpts {
            value: None,
            file: Some(secret_file),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(2),
            run_result(args, None, secret_opts),
        )
        .await
        .expect("run_result --wait must exit promptly on TaskStatus::TimedOut instead of polling forever");
        server.abort();
        assert_eq!(code, ExitCode::FAILURE);
    }
}
