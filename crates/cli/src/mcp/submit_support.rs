//! Helpers of the MCP `submit` tool (workspace summary, worker preflight), split out of `mcp.rs`
//! to keep that file under its size allowance (design 0080).

use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use rusty_grid_core::placement::{
    listed_supports_workspaces, listed_usable_vram_mb, tag_value, Placement, STATE_TAG_PREFIX,
};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::TaskRequirements;

use super::{McpState, ToolCallResult, ToolContent};

pub(super) struct WorkspaceSubmitMeta {
    pub(super) name: String,
    pub(super) spec: rusty_grid_core::task::WorkspaceRef,
    pub(super) files: usize,
    pub(super) uploaded_bytes: u64,
    pub(super) skipped: usize,
    pub(super) skipped_entries: Vec<String>,
}

pub(super) fn attach_workspace_summary(
    res: ToolCallResult,
    ws_meta: Option<&WorkspaceSubmitMeta>,
    worker: Option<Uuid>,
) -> ToolCallResult {
    let Some(meta) = ws_meta else {
        return res;
    };
    if res.is_error {
        return res;
    }
    let Some(ToolContent::Text { text }) = res.content.first() else {
        return res;
    };
    let Ok(mut body) = serde_json::from_str::<Value>(text) else {
        return res;
    };
    let Some(obj) = body.as_object_mut() else {
        return res;
    };
    let mut ws_summary = json!({
        "name": meta.name,
        "worker": worker.filter(|w| !w.is_nil()).map(|w| w.to_string()),
        "files": meta.files,
        "uploaded_bytes": meta.uploaded_bytes,
        "skipped": meta.skipped,
    });
    if !meta.skipped_entries.is_empty() {
        ws_summary["skipped_entries"] = json!(meta.skipped_entries);
    }
    obj.insert("workspace".to_string(), ws_summary);
    ToolCallResult::ok_json(&body)
}

pub(super) async fn check_matching_worker_warning(
    state: &McpState,
    placement: &Placement,
    requirements: &TaskRequirements,
    has_workspace: bool,
    timeout: Duration,
) -> Option<String> {
    let Ok(ClientResponse::WorkerList { workers }) = state
        .request_with_timeout(&ClientMessage::ListWorkers, timeout)
        .await
    else {
        return None;
    };

    if has_workspace
        && !workers.iter().any(|w| {
            let connected = tag_value(&w.tags, STATE_TAG_PREFIX) != Some("disconnected");
            connected && listed_supports_workspaces(w)
        })
    {
        let msg =
            "Warning: no connected worker supports workspaces yet; the task will wait".to_string();
        eprintln!("[mcp] {msg}");
        return Some(msg);
    }

    let req_vram = requirements.effective_vram_mb();
    let any_matches = workers.iter().any(|w| {
        let connected = tag_value(&w.tags, STATE_TAG_PREFIX) != Some("disconnected");
        let usable_vram = listed_usable_vram_mb(&w.tags).or(w.vram_mb);
        connected
            && (!has_workspace || listed_supports_workspaces(w))
            && placement.matches_listed(w)
            && (!requirements.requires_gpu_or_vram() || w.can_execute_gpu())
            && w.cpu_cores >= requirements.cpu_cores
            && w.ram_mb >= requirements.ram_mb
            && (req_vram == 0 || usable_vram.is_some_and(|v| v >= req_vram))
    });

    if any_matches {
        None
    } else {
        let msg = if !placement.is_empty() {
            format!(
                "Warning: no connected worker matches the placement constraints ({placement}); the task waits in the queue until one does"
            )
        } else if has_workspace {
            "Warning: no connected worker matches both the workspace and task resource requirements; the task waits in the queue until one does".to_string()
        } else {
            "Warning: no connected worker matches the task resource requirements; the task waits in the queue until one does".to_string()
        };
        eprintln!("[mcp] {msg}");
        Some(msg)
    }
}

/// The `verify`, `verify_file` and `verify_any_system` arguments of `submit` (design 0089 D3, D6).
#[derive(Clone, Copy)]
pub(super) struct VerifyArgs<'a> {
    /// The number of replicas; `None` when the task is not verified.
    pub(super) replicas: Option<usize>,
    pub(super) file: Option<&'a str>,
    /// Replicas may run on another operating system or CPU architecture (default: they do not).
    pub(super) any_system: bool,
}

impl<'a> VerifyArgs<'a> {
    pub(super) fn parse(args: &'a Value) -> Self {
        Self {
            replicas: args
                .get("verify")
                .and_then(Value::as_u64)
                .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
            file: args.get("verify_file").and_then(Value::as_str),
            any_system: args
                .get("verify_any_system")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    /// Checks the types of the three arguments (part of the `submit` argument validation).
    pub(super) fn check(obj: &serde_json::Map<String, Value>) -> Result<(), String> {
        super::check_opt_u64(obj, "verify")?;
        super::check_opt_str(obj, "verify_file")?;
        super::check_opt_bool(obj, "verify_any_system")
    }
}

/// `submit` with `verify`: runs the completed task again on other workers (design 0089 D3), on
/// the first worker's operating system and architecture unless `verify_any_system` (D6).
pub(super) async fn verify_completed(
    state: &McpState,
    template: &rusty_grid_core::task::Task,
    placement: &Placement,
    first: &rusty_grid_core::task::TaskResult,
    replicas: usize,
    args: VerifyArgs<'_>,
) -> Result<crate::verify::Report, String> {
    let timeout = Duration::from_secs(template.requirements.timeout_secs.saturating_add(30));
    let workers = match state
        .request_with_timeout(
            &ClientMessage::ListWorkers,
            super::DEFAULT_MASTER_RPC_TIMEOUT,
        )
        .await
    {
        Ok(ClientResponse::WorkerList { workers }) => workers,
        _ => return Err("could not list the workers".to_string()),
    };
    let first_name = workers
        .iter()
        .find(|w| rusty_grid_core::placement::listed_worker_id(w) == Some(first.worker_id))
        .map(|w| w.name.clone());
    crate::verify::verify_on_workers(
        crate::verify::Request {
            workers: &workers,
            template,
            placement,
            first,
            first_name,
            replicas,
            file: args.file,
            any_system: args.any_system,
        },
        || state.connect_dedicated_with_timeout(timeout),
    )
    .await
}

/// Adds the `verify` object to a completed `submit` reply; a mismatch or an error makes the reply
/// an error result (the CLI's non-zero exit).
pub(super) fn attach_verify(
    mut res: ToolCallResult,
    outcome: Option<Result<crate::verify::Report, String>>,
) -> ToolCallResult {
    let Some(outcome) = outcome else {
        return res;
    };
    let (verify_json, failed) = match &outcome {
        Ok(report) => (report.to_json(), !report.verified()),
        Err(e) => (json!({"status": "error", "error": e}), true),
    };
    let Some(ToolContent::Text { text }) = res.content.first() else {
        res.is_error = res.is_error || failed;
        return res;
    };
    let Ok(mut body) = serde_json::from_str::<Value>(text) else {
        res.is_error = res.is_error || failed;
        return res;
    };
    let Some(obj) = body.as_object_mut() else {
        res.is_error = res.is_error || failed;
        return res;
    };
    obj.insert("verify".to_string(), verify_json);
    let mut out = ToolCallResult::ok_json(&body);
    out.is_error = res.is_error || failed;
    out
}

#[cfg(test)]
mod e5_submit_support_tests {
    use super::*;
    use rusty_grid_core::capabilities::WorkerCapabilities;
    use rusty_grid_core::placement::FEAT_WORKSPACES_TAG;
    use rusty_grid_core::protocol::{MessageTransport, PROTOCOL_VERSION_CURRENT};
    use rusty_grid_core::task::WorkspaceRef;
    use tokio::net::TcpListener;

    fn sample_worker(name: &str, has_gpu: bool, workspaces: bool) -> WorkerCapabilities {
        let mut tags = vec![format!("{STATE_TAG_PREFIX}idle")];
        if workspaces {
            tags.push(FEAT_WORKSPACES_TAG.to_string());
        }
        WorkerCapabilities {
            name: name.to_string(),
            cpu_cores: 8,
            ram_mb: 16_384,
            has_gpu,
            is_simulated_gpu: false,
            gpu_device_name: has_gpu.then(|| "Mock GPU".to_string()),
            tags,
            mobile: None,
            has_blender: false,
            blender_version: None,
            vram_mb: has_gpu.then_some(8_192),
            has_cuda: has_gpu,
        }
    }

    #[test]
    fn e5_attach_workspace_summary_does_not_panic_on_non_object_json() {
        let meta = WorkspaceSubmitMeta {
            name: "demo".to_string(),
            spec: WorkspaceRef {
                name: "demo".to_string(),
                source: None,
            },
            files: 2,
            uploaded_bytes: 128,
            skipped: 0,
            skipped_entries: Vec::new(),
        };
        let out = attach_workspace_summary(ToolCallResult::ok("null"), Some(&meta), None);
        assert!(!out.is_error);
        let out_arr = attach_workspace_summary(ToolCallResult::ok("[1, 2, 3]"), Some(&meta), None);
        assert!(!out_arr.is_error);
    }

    #[test]
    fn e5_attach_verify_does_not_panic_on_non_object_json_and_preserves_failure() {
        let out = attach_verify(
            ToolCallResult::ok("null"),
            Some(Err("verify worker disconnected".to_string())),
        );
        assert!(
            out.is_error,
            "failed verify must mark null JSON result as error without panicking"
        );
        let out_arr = attach_verify(
            ToolCallResult::ok("[1, 2, 3]"),
            Some(Err("verify worker disconnected".to_string())),
        );
        assert!(
            out_arr.is_error,
            "failed verify must mark array JSON result as error without panicking"
        );
        let out_plain = attach_verify(
            ToolCallResult::ok("not-json"),
            Some(Err("verify failed".to_string())),
        );
        assert!(
            out_plain.is_error,
            "failed verify must mark plain-text result as error"
        );
    }

    #[tokio::test]
    async fn e5_check_matching_worker_warning_requires_same_worker_for_workspace_and_gpu() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let workers = vec![
            sample_worker("cpu-ws", false, true),
            sample_worker("gpu-no-ws", true, false),
        ];

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut transport = MessageTransport::new(stream);
            match transport.recv_msg::<ClientMessage>().await.expect("hello") {
                Some(ClientMessage::Hello) => {
                    transport
                        .send_msg(&ClientResponse::Hello {
                            min_compatible_version: PROTOCOL_VERSION_CURRENT,
                        })
                        .await
                        .expect("send hello");
                }
                other => panic!("expected Hello, got {other:?}"),
            }
            match transport
                .recv_msg::<ClientMessage>()
                .await
                .expect("list workers")
            {
                Some(ClientMessage::ListWorkers) => {
                    transport
                        .send_msg(&ClientResponse::WorkerList { workers })
                        .await
                        .expect("send workers");
                }
                other => panic!("expected ListWorkers, got {other:?}"),
            }
        });

        let state = McpState::new(addr.to_string(), None);
        let req = TaskRequirements {
            gpu_required: true,
            ..Default::default()
        };
        let warning = check_matching_worker_warning(
            &state,
            &Placement::default(),
            &req,
            true,
            Duration::from_secs(5),
        )
        .await;
        server.await.expect("server");

        assert!(
            warning.is_some(),
            "must warn when workspace-capable worker lacks GPU and GPU worker lacks workspace support"
        );
    }

    async fn serve_worker_list_once(
        workers: Vec<WorkerCapabilities>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut transport = MessageTransport::new(stream);
            match transport.recv_msg::<ClientMessage>().await.expect("hello") {
                Some(ClientMessage::Hello) => {
                    transport
                        .send_msg(&ClientResponse::Hello {
                            min_compatible_version: PROTOCOL_VERSION_CURRENT,
                        })
                        .await
                        .expect("send hello");
                }
                other => panic!("expected Hello, got {other:?}"),
            }
            match transport
                .recv_msg::<ClientMessage>()
                .await
                .expect("list workers")
            {
                Some(ClientMessage::ListWorkers) => {
                    transport
                        .send_msg(&ClientResponse::WorkerList { workers })
                        .await
                        .expect("send workers");
                }
                other => panic!("expected ListWorkers, got {other:?}"),
            }
        });
        (addr, server)
    }

    #[tokio::test]
    async fn check_matching_worker_warning_uses_clamped_usable_vram_tag() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let mut unified = sample_worker("mac-unified", true, false);
        unified.vram_mb = Some(24_576);
        unified
            .tags
            .push(rusty_grid_core::placement::OPT_UNIFIED_VRAM_TAG.to_string());
        unified.tags.push(format!(
            "{}4096",
            rusty_grid_core::placement::OPT_USABLE_VRAM_MB_PREFIX
        ));

        let (addr, server) = serve_worker_list_once(vec![unified]).await;
        let state = McpState::new(addr.to_string(), None);
        let req = TaskRequirements {
            gpu_required: true,
            vram_mb: Some(16_384),
            ..Default::default()
        };
        let warning = check_matching_worker_warning(
            &state,
            &Placement::default(),
            &req,
            false,
            Duration::from_secs(5),
        )
        .await;
        server.await.expect("server");

        assert!(
            warning.is_some(),
            "must warn when master-computed opt:usable-vram-mb (4096) is below requested vram_mb (16384)"
        );
    }

    #[tokio::test]
    async fn check_matching_worker_warning_accepts_usable_vram_tag_without_raw_vram() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let mut worker = sample_worker("gpu-usable-tag-only", true, false);
        worker.vram_mb = None;
        worker.tags.push(format!(
            "{}12288",
            rusty_grid_core::placement::OPT_USABLE_VRAM_MB_PREFIX
        ));

        let (addr, server) = serve_worker_list_once(vec![worker]).await;
        let state = McpState::new(addr.to_string(), None);
        let req = TaskRequirements {
            gpu_required: true,
            vram_mb: Some(8_192),
            ..Default::default()
        };
        let warning = check_matching_worker_warning(
            &state,
            &Placement::default(),
            &req,
            false,
            Duration::from_secs(5),
        )
        .await;
        server.await.expect("server");

        assert!(
            warning.is_none(),
            "must not warn when opt:usable-vram-mb (12288) satisfies requested vram_mb (8192), got: {warning:?}"
        );
    }

    #[tokio::test]
    async fn check_matching_worker_warning_falls_back_to_raw_vram_when_tag_absent() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let worker = sample_worker("legacy-gpu", true, false); // vram_mb = Some(8_192), no usable tag

        let (addr_ok, server_ok) = serve_worker_list_once(vec![worker.clone()]).await;
        let state_ok = McpState::new(addr_ok.to_string(), None);
        let req_ok = TaskRequirements {
            gpu_required: true,
            vram_mb: Some(8_192),
            ..Default::default()
        };
        let warn_ok = check_matching_worker_warning(
            &state_ok,
            &Placement::default(),
            &req_ok,
            false,
            Duration::from_secs(5),
        )
        .await;
        server_ok.await.expect("server_ok");
        assert!(warn_ok.is_none(), "expected no warning, got: {warn_ok:?}");

        let (addr_short, server_short) = serve_worker_list_once(vec![worker]).await;
        let state_short = McpState::new(addr_short.to_string(), None);
        let req_short = TaskRequirements {
            gpu_required: true,
            vram_mb: Some(12_288),
            ..Default::default()
        };
        let warn_short = check_matching_worker_warning(
            &state_short,
            &Placement::default(),
            &req_short,
            false,
            Duration::from_secs(5),
        )
        .await;
        server_short.await.expect("server_short");
        assert!(
            warn_short.is_some(),
            "expected warning when raw vram_mb (8192) is below requested 12288"
        );
    }
}
