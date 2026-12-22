//! End-to-end integration tests for `AX-3a` (design 0109 Part A, Q55/Q118):
//! - MCP `2026-07-28` negotiation (`io.modelcontextprotocol/tasks`) alongside `"2024-11-05"` fallback
//! - Preservation of all 13 `#684` MCP tool annotations and zero live-output wire changes
//! - `tasks/get`, `tasks/result` (including `output_dir` / `max_output_bytes`), `tasks/cancel`, `tasks/list`,
//!   and task-augmented `tools/call` for `submit`
//! - `Q55` bounded `wait_ms` (`1..=120_000`) validation, running slice expiration, `task_result` polling,
//!   and `cancel` process-tree cancellation.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::watch;
use uuid::Uuid;

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::registry::WorkerStatus;
use rusty_grid_master::scheduler::SchedulerConfig;
use rusty_grid_master::server::{MasterHandle, MasterServer, ServerConfig};
use rusty_grid_worker::client::{WorkerClient, WorkerConfig};

const BIN: &str = env!("CARGO_BIN_EXE_oxideswarm");

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct TestCluster {
    master: MasterHandle,
    master_addr: String,
    secret_hex: String,
    workers: Vec<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    _dirs: Vec<TempDir>,
}

impl TestCluster {
    async fn spawn(secret_seed: u8) -> Self {
        let secret = ClusterSecret::from_bytes(&[secret_seed; 32]).expect("valid secret");
        let secret_hex = secret.to_hex();
        let blob_dir = tempfile::tempdir().expect("blob dir");
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_cluster_secret(secret.clone())
            .with_blob_store(blob_dir.path(), 64 * 1024 * 1024);

        let master = MasterServer::spawn_with_config(
            cfg,
            SchedulerConfig::default().without_host_cpu_backpressure(),
            ReaperConfig::default(),
        )
        .await
        .expect("master starts");
        let master_addr = master.server_addr().to_string();

        let sandbox_dir = tempfile::tempdir().expect("sandbox dir");
        let wcfg = WorkerConfig::new(master_addr.clone())
            .with_no_battery(true)
            .with_name("worker-ax3a-e2e")
            .with_cluster_secret(secret.clone())
            .with_cores(4)
            .with_ram_mb(4096)
            .with_sandbox_base_dir(sandbox_dir.path())
            .with_redirection_portal(false);
        let mut client = WorkerClient::new(wcfg);
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let _ = client.run(rx).await;
        });

        let cluster = Self {
            master,
            master_addr,
            secret_hex,
            workers: vec![(tx, handle)],
            _dirs: vec![blob_dir, sandbox_dir],
        };

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(workers) = cluster.master.list_workers().await {
                if workers
                    .iter()
                    .any(|w| w.status != WorkerStatus::Disconnected)
                {
                    return cluster;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("worker failed to register within 10s");
    }
}

impl Drop for TestCluster {
    fn drop(&mut self) {
        for (tx, handle) in &self.workers {
            let _ = tx.send(true);
            handle.abort();
        }
    }
}

struct McpChild {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: std::sync::mpsc::Receiver<Value>,
}

impl McpChild {
    fn spawn(home: &Path, master_addr: &str, secret_hex: Option<&str>) -> Self {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
            .env_remove("OXIDESWARM_SECRET")
            .env_remove("OXIDESWARM_SECRET_FILE")
            .env_remove("RUSTY_GRID_CONFIG")
            .env_remove("RUSTY_GRID_MASTER")
            .env_remove("RUSTY_GRID_MASTER_ADDR")
            .env_remove("RUSTY_GRID_INSECURE")
            .env("NO_COLOR", "1")
            .args(["mcp", "--master", master_addr])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(sec) = secret_hex {
            cmd.args(["--secret", sec]);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().expect("spawn oxideswarm mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout: ChildStdout = child.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(l) = line else { break };
                let trimmed = l.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let val: Value = serde_json::from_str(trimmed).unwrap_or_else(|e| {
                    panic!("stdout line was not valid JSON-RPC '{trimmed}': {e}")
                });
                assert_eq!(
                    val["jsonrpc"], "2.0",
                    "stdout line missing jsonrpc 2.0: {val}"
                );
                if tx.send(val).is_err() {
                    break;
                }
            }
        });

        Self {
            child,
            stdin: Some(stdin),
            stdout_rx: rx,
        }
    }

    fn send(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        let line = serde_json::to_string(msg).expect("serialize request");
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .expect("write request");
        stdin.flush().expect("flush stdin");
    }

    fn recv(&self, timeout: Duration) -> Value {
        self.stdout_rx
            .recv_timeout(timeout)
            .expect("timed out waiting for MCP JSON-RPC response")
    }

    fn recv_for_id(&self, expected_id: i64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for MCP response id={expected_id}"
            );
            let frame = self.recv(remaining);
            if frame.get("id").and_then(Value::as_i64) == Some(expected_id) {
                return frame;
            }
        }
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn sentinel_command(
    started_path: &Path,
    release_path: &Path,
    output_file: Option<&str>,
) -> (&'static str, Vec<String>) {
    #[cfg(windows)]
    {
        let s = started_path.display().to_string().replace('\'', "''");
        let r = release_path.display().to_string().replace('\'', "''");
        let write_out = match output_file {
            Some(name) => {
                format!("Set-Content -LiteralPath '{name}' -Value 'AX3A_ARTIFACT_OK' -NoNewline;")
            }
            None => String::new(),
        };
        let ps = format!(
            "Set-Content -LiteralPath '{s}' -Value 'ready'; [Console]::Out.WriteLine('AX3A_STARTED'); [Console]::Out.Flush(); $i=0; while (-not (Test-Path -LiteralPath '{r}') -and $i -lt 400) {{ Start-Sleep -Milliseconds 50; $i++ }}; {write_out} [Console]::Out.WriteLine('AX3A_FINISHED'); [Console]::Out.Flush()"
        );
        (
            "powershell.exe",
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                ps,
            ],
        )
    }
    #[cfg(not(windows))]
    {
        let s = started_path.display().to_string().replace('\'', "'\\''");
        let r = release_path.display().to_string().replace('\'', "'\\''");
        let write_out = match output_file {
            Some(name) => format!("printf 'AX3A_ARTIFACT_OK' > '{name}'; "),
            None => String::new(),
        };
        let sh = format!(
            "printf 'ready' > '{s}'; printf 'AX3A_STARTED\\n'; i=0; while [ ! -f '{r}' ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done; {write_out}printf 'AX3A_FINISHED\\n'"
        );
        ("sh", vec!["-c".to_string(), sh])
    }
}

async fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "sentinel file '{}' did not appear within {:?}",
        path.display(),
        timeout
    );
}

#[test]
fn test_ax3a_initialize_negotiation_annotations_and_argument_validation() {
    let home = tempfile::tempdir().expect("temp home");

    // 1. Client requesting 2026-07-28 + capabilities.tasks negotiates 2026-07-28 with tasks capability.
    let mut mcp26 = McpChild::spawn(home.path(), "127.0.0.1:1", None);
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2026-07-28",
            "capabilities": { "tasks": {} },
            "clientInfo": { "name": "ax3a-client", "version": "1.0" }
        }
    }));
    let init26 = mcp26.recv_for_id(1, Duration::from_secs(5));
    assert_eq!(init26["result"]["protocolVersion"], "2026-07-28");
    assert_eq!(
        init26["result"]["capabilities"],
        json!({
            "tools": {},
            "tasks": {
                "list": {},
                "cancel": {},
                "requests": {
                    "tools": {
                        "call": {}
                    }
                }
            }
        })
    );

    // tools/list preserves all 13 #684 tools plus AX-3b's `task_logs` (14 tools total) with annotations.
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list"
    }));
    let tools_resp = mcp26.recv_for_id(2, Duration::from_secs(5));
    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(
        tools.len(),
        14,
        "AX-3a + AX-3b must expose exactly 14 tools (including task_logs)"
    );
    let mut saw_task_logs = false;
    for t in tools {
        let name = t["name"].as_str().expect("tool name");
        if name == "task_logs" {
            saw_task_logs = true;
        }
        let ann = t.get("annotations").expect("tool annotations preserved");
        assert!(ann["title"].is_string());
        assert!(ann["readOnlyHint"].is_boolean());
        assert!(ann["destructiveHint"].is_boolean());
        assert!(ann["idempotentHint"].is_boolean());
        assert!(ann["openWorldHint"].is_boolean());
    }
    assert!(saw_task_logs, "AX-3b must expose task_logs in tools/list");
    let submit_tool = tools.iter().find(|t| t["name"] == "submit").unwrap();
    assert_eq!(
        submit_tool["inputSchema"]["properties"]["wait_ms"]["minimum"],
        1
    );
    assert_eq!(
        submit_tool["inputSchema"]["properties"]["wait_ms"]["maximum"],
        120_000
    );
    assert!(
        submit_tool["inputSchema"]["properties"]
            .get("live_output")
            .is_some(),
        "AX-3b must expose submit.live_output"
    );
    let tr_tool = tools.iter().find(|t| t["name"] == "task_result").unwrap();
    assert_eq!(
        tr_tool["inputSchema"]["properties"]["wait_ms"]["minimum"],
        1
    );
    assert_eq!(
        tr_tool["inputSchema"]["properties"]["wait_ms"]["maximum"],
        120_000
    );

    // Invalid wait_ms values fail validation with -32602 (INVALID_PARAMS).
    let tid = Uuid::new_v4().to_string();
    let invalid_calls = [
        (
            10,
            json!({"name": "submit", "arguments": {"command": "echo", "wait_ms": 0}}),
        ),
        (
            11,
            json!({"name": "submit", "arguments": {"command": "echo", "wait_ms": 120_001}}),
        ),
        (
            12,
            json!({"name": "submit", "arguments": {"command": "echo", "wait": false, "wait_ms": 500}}),
        ),
        (
            13,
            json!({"name": "submit", "arguments": {"command": "echo", "matrix": ["os=linux"], "wait_ms": 500}}),
        ),
        (
            14,
            json!({"name": "task_result", "arguments": {"task_id": tid, "wait_ms": 0}}),
        ),
        (
            15,
            json!({"name": "task_result", "arguments": {"task_id": tid, "wait_ms": 120_001}}),
        ),
        (
            16,
            json!({"name": "task_result", "arguments": {"task_id": tid, "wait": false, "wait_ms": 500}}),
        ),
        (17, json!({"name": "status", "task": {}, "arguments": {}})),
        (
            18,
            json!({"name": "submit", "task": "bad", "arguments": {"command": "echo"}}),
        ),
        (
            19,
            json!({"name": "submit", "task": {}, "arguments": {"command": "echo", "matrix": ["os=linux"]}}),
        ),
    ];
    for (req_id, params) in invalid_calls {
        mcp26.send(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": params,
        }));
        let resp = mcp26.recv_for_id(req_id, Duration::from_secs(5));
        assert_eq!(
            resp["error"]["code"], -32602,
            "expected INVALID_PARAMS (-32602) for req {req_id}, got: {resp}"
        );
    }

    // Invalid tasks/* params fail with -32602.
    for (req_id, method, params) in [
        (30, "tasks/get", json!({"taskId": "not-a-uuid"})),
        (31, "tasks/result", json!({"taskId": tid, "wait_ms": 0})),
        (
            32,
            "tasks/result",
            json!({"taskId": tid, "wait_ms": 120_001}),
        ),
        (33, "tasks/cancel", json!({})),
    ] {
        mcp26.send(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }));
        let resp = mcp26.recv_for_id(req_id, Duration::from_secs(5));
        assert_eq!(
            resp["error"]["code"], -32602,
            "expected INVALID_PARAMS for {method} req {req_id}, got: {resp}"
        );
    }
    drop(mcp26);

    // 2. Client requesting 2026-07-28 WITHOUT capabilities.tasks falls back to 2024-11-05.
    let mut mcp_no_tasks = McpChild::spawn(home.path(), "127.0.0.1:1", None);
    mcp_no_tasks.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2026-07-28",
            "capabilities": { "tools": {} },
            "clientInfo": { "name": "no-tasks-client", "version": "1.0" }
        }
    }));
    let init_fallback = mcp_no_tasks.recv_for_id(1, Duration::from_secs(5));
    assert_eq!(init_fallback["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        init_fallback["result"]["capabilities"],
        json!({ "tools": {} })
    );
    drop(mcp_no_tasks);

    // 3. Legacy 2024-11-05 client receives 2024-11-05 without tasks capability.
    let mut mcp24 = McpChild::spawn(home.path(), "127.0.0.1:1", None);
    mcp24.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": { "tasks": {} },
            "clientInfo": { "name": "legacy-client", "version": "1.0" }
        }
    }));
    let init24 = mcp24.recv_for_id(1, Duration::from_secs(5));
    assert_eq!(init24["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init24["result"]["capabilities"], json!({ "tools": {} }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3a_mcp_2026_07_28_tasks_lifecycle_outputs_and_cancel() {
    let cluster = TestCluster::spawn(0xA3).await;
    let home = tempfile::tempdir().expect("temp home");

    let mut mcp = McpChild::spawn(home.path(), &cluster.master_addr, Some(&cluster.secret_hex));
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2026-07-28",
            "capabilities": { "tasks": {} },
            "clientInfo": { "name": "ax3a-tasks-e2e", "version": "1.0" }
        }
    }));
    let init = mcp.recv_for_id(1, Duration::from_secs(5));
    assert_eq!(init["result"]["protocolVersion"], "2026-07-28");
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // 1. Task-augmented submit with outputs + output_dir + max_output_bytes.
    let started_a = home.path().join("started_a.flag");
    let release_a = home.path().join("release_a.flag");
    let (prog_a, args_a) = sentinel_command(&started_a, &release_a, Some("artifact.txt"));

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "submit",
            "task": { "ttl": 60000 },
            "arguments": {
                "type": "command",
                "command": prog_a,
                "args": args_a,
                "outputs": ["artifact.txt"],
                "output_dir": "downloaded",
                "max_output_bytes": 4096,
                "timeout_secs": 30
            }
        }
    }));
    let create_resp = mcp.recv_for_id(2, Duration::from_secs(10));
    let task_id_a = create_resp["result"]["task"]["taskId"]
        .as_str()
        .unwrap_or_else(|| panic!("expected CreateTaskResult taskId, got: {create_resp}"))
        .to_string();
    assert_eq!(create_resp["result"]["task"]["status"], "working");
    assert_eq!(create_resp["result"]["task"]["pollInterval"], 500);

    // 2. tasks/list includes task_id_a.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tasks/list"
    }));
    let list_resp = mcp.recv_for_id(3, Duration::from_secs(5));
    let listed = list_resp["result"]["tasks"]
        .as_array()
        .expect("tasks array");
    assert!(
        listed.iter().any(|t| t["taskId"] == task_id_a),
        "tasks/list must include {task_id_a}: {list_resp}"
    );

    // 3. Wait for worker to actually start task A, then check tasks/get (working, no live tail in AX-3a).
    wait_for_file(&started_a, Duration::from_secs(15)).await;
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tasks/get",
        "params": { "taskId": task_id_a }
    }));
    let get_working = mcp.recv_for_id(4, Duration::from_secs(5));
    assert_eq!(get_working["result"]["taskId"], task_id_a);
    assert_eq!(get_working["result"]["status"], "working");
    assert!(
        get_working["result"].get("tail").is_none(),
        "AX-3a tasks/get must not attach live tail: {get_working}"
    );

    // 4. tasks/result with short wait_ms returns promptly while task is still working.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tasks/result",
        "params": { "taskId": task_id_a, "wait_ms": 150 }
    }));
    let partial_res = mcp.recv_for_id(5, Duration::from_secs(5));
    assert_eq!(
        partial_res["result"]["_meta"]["io.modelcontextprotocol/related-task"]["taskId"],
        task_id_a
    );
    let partial_body: Value = serde_json::from_str(
        partial_res["result"]["content"][0]["text"]
            .as_str()
            .expect("partial text"),
    )
    .expect("partial json");
    assert_eq!(partial_body["status"], "working");
    assert_eq!(partial_body["timed_out"], true);
    assert!(partial_body.get("tail").is_none());

    // 5. Release task A, fetch final result via tasks/result, and verify output_dir download.
    std::fs::write(&release_a, b"go").expect("release task A");
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tasks/result",
        "params": { "taskId": task_id_a, "wait_ms": 15000 }
    }));
    let done_res = mcp.recv_for_id(6, Duration::from_secs(20));
    assert_eq!(
        done_res["result"]["_meta"]["io.modelcontextprotocol/related-task"]["taskId"],
        task_id_a
    );
    assert_eq!(done_res["result"]["isError"], false, "{done_res}");
    let done_body: Value = serde_json::from_str(
        done_res["result"]["content"][0]["text"]
            .as_str()
            .expect("done text"),
    )
    .expect("done json");
    assert_eq!(done_body["status"], "completed");
    assert_eq!(done_body["exit_code"], 0);
    assert!(
        done_body["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("AX3A_FINISHED"),
        "expected AX3A_FINISHED in stdout: {done_body}"
    );
    let downloaded_file = home.path().join("downloaded").join("artifact.txt");
    assert_eq!(
        std::fs::read_to_string(&downloaded_file).expect("read downloaded artifact"),
        "AX3A_ARTIFACT_OK"
    );

    // 6. tasks/get reports completed; tasks/cancel on completed task reports completed (not cancelled).
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tasks/get",
        "params": { "taskId": task_id_a }
    }));
    let get_done = mcp.recv_for_id(7, Duration::from_secs(5));
    assert_eq!(get_done["result"]["status"], "completed");

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "tasks/cancel",
        "params": { "taskId": task_id_a }
    }));
    let cancel_done = mcp.recv_for_id(8, Duration::from_secs(5));
    assert_eq!(cancel_done["result"]["status"], "completed");

    // 7. Submit task B via task-augmented submit and cancel via tasks/cancel.
    let started_b = home.path().join("started_b.flag");
    let release_b = home.path().join("release_b.flag");
    let (prog_b, args_b) = sentinel_command(&started_b, &release_b, None);
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": {
            "name": "submit",
            "task": {},
            "arguments": {
                "type": "command",
                "command": prog_b,
                "args": args_b,
                "timeout_secs": 30
            }
        }
    }));
    let create_b = mcp.recv_for_id(9, Duration::from_secs(10));
    let task_id_b = create_b["result"]["task"]["taskId"]
        .as_str()
        .expect("task_id_b")
        .to_string();
    wait_for_file(&started_b, Duration::from_secs(15)).await;

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tasks/cancel",
        "params": { "taskId": task_id_b }
    }));
    let cancel_b = mcp.recv_for_id(10, Duration::from_secs(5));
    assert_eq!(cancel_b["result"]["status"], "cancelled");

    // Second cancel on an already-cancelled task still reports cancelled (not completed).
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tasks/cancel",
        "params": { "taskId": task_id_b }
    }));
    let cancel_b_again = mcp.recv_for_id(11, Duration::from_secs(5));
    assert_eq!(cancel_b_again["result"]["status"], "cancelled");

    // Unknown task UUID in tasks/cancel returns INVALID_PARAMS (-32602).
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "tasks/cancel",
        "params": { "taskId": Uuid::new_v4().to_string() }
    }));
    let cancel_unknown = mcp.recv_for_id(12, Duration::from_secs(5));
    assert_eq!(cancel_unknown["error"]["code"], -32602, "{cancel_unknown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3a_q55_bounded_wait_ms_slice_poll_and_cancel_fallback() {
    let cluster = TestCluster::spawn(0xA4).await;
    let home = tempfile::tempdir().expect("temp home");

    let mut mcp = McpChild::spawn(home.path(), &cluster.master_addr, Some(&cluster.secret_hex));
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "clientInfo": { "name": "q55-legacy-agent", "version": "1.0" }
        }
    }));
    let init = mcp.recv_for_id(1, Duration::from_secs(5));
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert!(init["result"]["capabilities"].get("tasks").is_none());
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // 1. submit with wait_ms (omitting wait) implies wait=true and returns running + timed_out=true promptly.
    let started_1 = home.path().join("q55_started_1.flag");
    let release_1 = home.path().join("q55_release_1.flag");
    let (prog_1, args_1) = sentinel_command(&started_1, &release_1, None);
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "submit",
            "arguments": {
                "type": "command",
                "command": prog_1,
                "args": args_1,
                "wait_ms": 250,
                "timeout_secs": 30
            }
        }
    }));
    let slice_resp = mcp.recv_for_id(2, Duration::from_secs(10));
    assert_eq!(slice_resp["result"]["isError"], false, "{slice_resp}");
    let slice_body: Value = serde_json::from_str(
        slice_resp["result"]["content"][0]["text"]
            .as_str()
            .expect("slice text"),
    )
    .expect("slice json");
    assert_eq!(slice_body["timed_out"], true, "{slice_body}");
    assert_eq!(slice_body["status"], "running", "{slice_body}");
    assert!(
        slice_body["tail"].is_string(),
        "AX-3b running slice must carry a UTF-8 tail string: {slice_body}"
    );
    let tid_1 = slice_body["task_id"].as_str().expect("tid_1").to_string();

    // 2. Follow-up task_result with wait_ms while still blocked returns running + timed_out=true.
    wait_for_file(&started_1, Duration::from_secs(15)).await;
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "task_result",
            "arguments": {
                "task_id": tid_1,
                "wait_ms": 200
            }
        }
    }));
    let poll_resp = mcp.recv_for_id(3, Duration::from_secs(5));
    assert_eq!(poll_resp["result"]["isError"], false, "{poll_resp}");
    let poll_body: Value = serde_json::from_str(
        poll_resp["result"]["content"][0]["text"]
            .as_str()
            .expect("poll text"),
    )
    .expect("poll json");
    assert_eq!(poll_body["timed_out"], true, "{poll_body}");
    assert_eq!(poll_body["status"], "running", "{poll_body}");
    assert!(
        poll_body["tail"].is_string(),
        "AX-3b running task_result poll must carry a UTF-8 tail string: {poll_body}"
    );

    // 3. Release task 1 and complete via task_result wait_ms.
    std::fs::write(&release_1, b"go").expect("release task 1");
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "task_result",
            "arguments": {
                "task_id": tid_1,
                "wait_ms": 15000
            }
        }
    }));
    let fin_resp = mcp.recv_for_id(4, Duration::from_secs(20));
    assert_eq!(fin_resp["result"]["isError"], false, "{fin_resp}");
    let fin_body: Value = serde_json::from_str(
        fin_resp["result"]["content"][0]["text"]
            .as_str()
            .expect("fin text"),
    )
    .expect("fin json");
    assert_eq!(fin_body["status"], "completed");
    assert_eq!(fin_body["exit_code"], 0);
    assert!(fin_body["stdout"]
        .as_str()
        .unwrap_or("")
        .contains("AX3A_FINISHED"));

    // 4. Start a second blocked task with wait_ms, then cancel via `cancel` tool.
    let started_2 = home.path().join("q55_started_2.flag");
    let release_2 = home.path().join("q55_release_2.flag");
    let (prog_2, args_2) = sentinel_command(&started_2, &release_2, None);
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "submit",
            "arguments": {
                "type": "command",
                "command": prog_2,
                "args": args_2,
                "wait_ms": 200,
                "timeout_secs": 30
            }
        }
    }));
    let slice_2 = mcp.recv_for_id(5, Duration::from_secs(10));
    let slice_2_body: Value = serde_json::from_str(
        slice_2["result"]["content"][0]["text"]
            .as_str()
            .expect("slice 2 text"),
    )
    .expect("slice 2 json");
    assert_eq!(slice_2_body["timed_out"], true);
    let tid_2 = slice_2_body["task_id"].as_str().expect("tid_2").to_string();
    wait_for_file(&started_2, Duration::from_secs(15)).await;

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {
            "name": "cancel",
            "arguments": { "task_id": tid_2 }
        }
    }));
    let cancel_resp = mcp.recv_for_id(6, Duration::from_secs(5));
    let cancel_body: Value = serde_json::from_str(
        cancel_resp["result"]["content"][0]["text"]
            .as_str()
            .expect("cancel text"),
    )
    .expect("cancel json");
    assert_eq!(cancel_body["cancelled"], true, "{cancel_body}");

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "status",
            "arguments": { "task_id": tid_2 }
        }
    }));
    let status_after_cancel = mcp.recv_for_id(7, Duration::from_secs(5));
    let status_body: Value = serde_json::from_str(
        status_after_cancel["result"]["content"][0]["text"]
            .as_str()
            .expect("status text"),
    )
    .expect("status json");
    assert_eq!(status_body["status"], "Cancelled", "{status_body}");

    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "tools/call",
        "params": {
            "name": "task_result",
            "arguments": { "task_id": tid_2, "wait_ms": 5000 }
        }
    }));
    let cancelled_res = mcp.recv_for_id(8, Duration::from_secs(10));
    let cancelled_body: Value = serde_json::from_str(
        cancelled_res["result"]["content"][0]["text"]
            .as_str()
            .expect("cancelled text"),
    )
    .expect("cancelled json");
    assert_ne!(
        cancelled_body["timed_out"], true,
        "cancelled task must not time out wait_ms poll: {cancelled_body}"
    );
    assert!(
        cancelled_body["status"] == "Cancelled" || cancelled_body["exit_code"] == 130,
        "expected terminal Cancelled status or exit_code 130, got: {cancelled_body}"
    );
}
