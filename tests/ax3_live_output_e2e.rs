//! End-to-end tests for live output streaming, `oxideswarm logs`, and MCP `2026-07-28` / `Q55` (`AX-3`).
//!
//! Covers:
//! 1. Deterministic live streaming before task exit via BOTH `oxideswarm submit --follow` AND
//!    `oxideswarm logs <TASK_ID> --follow` (gated on a sentinel file so line 1 is guaranteed to be
//!    observed while the child process is still running, with `CREATE_NO_WINDOW` on Windows).
//! 2. Transparent fallback of `oxideswarm logs <TASK_ID>` to `GetTaskResult` for non-live-output
//!    tasks and `v10` protocol workers.
//! 3. MCP `2026-07-28` (`io.modelcontextprotocol/tasks`: task-augmented `submit`, `tasks/list`,
//!    `tasks/get` live tail, `task_logs`, `tasks/result`, `tasks/cancel`) AND `2024-11-05` `Q55`
//!    bounded `wait_ms` tail excerpt fallback.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::watch;
use uuid::Uuid;

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::protocol::{
    MasterMessage, MessageTransport, ProtocolCapabilities, WorkerMessage,
};
use rusty_grid_core::task::Bytes;
use rusty_grid_core::WorkerCapabilities;
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::registry::WorkerStatus;
use rusty_grid_master::scheduler::SchedulerConfig;
use rusty_grid_master::server::{MasterHandle, MasterServer, ServerConfig};
use rusty_grid_worker::client::{WorkerClient, WorkerConfig};

const BIN: &str = env!("CARGO_BIN_EXE_oxideswarm");

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn isolated_cli_command(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("OXIDESWARM_HOME")
        .env_remove("OXIDESWARM_SECRET")
        .env_remove("OXIDESWARM_SECRET_FILE")
        .env_remove("RUSTY_GRID_CONFIG")
        .env_remove("RUSTY_GRID_MASTER")
        .env_remove("RUSTY_GRID_MASTER_ADDR")
        .env_remove("RUSTY_GRID_INSECURE")
        .env("NO_COLOR", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Builds a cross-platform `(program, args)` command that prints and flushes `LIVE_LINE_ONE`,
/// blocks until `flag_path` exists (with a safety cap so a failed test never hangs), then prints
/// and flushes `LIVE_LINE_TWO`. Using explicit `powershell.exe` on Windows / `sh` on Unix avoids
/// any ambiguity between Git Bash `sh` and `cmd.exe` on Windows runners and explicitly flushes
/// piped stdout (design 0109 D2).
fn sentinel_live_command(flag_path: &Path) -> (&'static str, Vec<String>) {
    #[cfg(windows)]
    {
        let p = flag_path.display().to_string().replace('\'', "''");
        let ps = format!(
            "[Console]::Out.WriteLine('LIVE_LINE_ONE'); [Console]::Out.Flush(); $i=0; while (-not (Test-Path -LiteralPath '{p}') -and $i -lt 300) {{ Start-Sleep -Milliseconds 50; $i++ }}; [Console]::Out.WriteLine('LIVE_LINE_TWO'); [Console]::Out.Flush()"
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
        let p = flag_path.display().to_string().replace('\'', "'\\''");
        let sh = format!(
            "printf 'LIVE_LINE_ONE\\n'; i=0; while [ ! -f '{p}' ] && [ $i -lt 300 ]; do sleep 0.05; i=$((i+1)); done; printf 'LIVE_LINE_TWO\\n'"
        );
        ("sh", vec!["-c".to_string(), sh])
    }
}

struct LiveCluster {
    master: MasterHandle,
    master_addr: String,
    secret: ClusterSecret,
    secret_hex: String,
    workers: Vec<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    _dirs: Vec<TempDir>,
}

impl LiveCluster {
    async fn spawn(secret_seed: u8, with_worker: bool) -> Self {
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

        let mut cluster = Self {
            master,
            master_addr,
            secret,
            secret_hex,
            workers: Vec::new(),
            _dirs: vec![blob_dir],
        };

        if with_worker {
            let sandbox_dir = tempfile::tempdir().expect("sandbox dir");
            let wcfg = WorkerConfig::new(cluster.master_addr.clone())
                .with_no_battery(true)
                .with_name("worker-ax3-e2e")
                .with_cluster_secret(cluster.secret.clone())
                .with_cores(4)
                .with_ram_mb(4096)
                .with_sandbox_base_dir(sandbox_dir.path())
                .with_redirection_portal(false);
            cluster._dirs.push(sandbox_dir);
            let mut client = WorkerClient::new(wcfg);
            let (tx, rx) = watch::channel(false);
            let handle = tokio::spawn(async move {
                let _ = client.run(rx).await;
            });
            cluster.workers.push((tx, handle));

            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Ok(workers) = cluster.master.list_workers().await {
                    if workers
                        .iter()
                        .any(|w| w.status != WorkerStatus::Disconnected)
                    {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        cluster
    }
}

impl Drop for LiveCluster {
    fn drop(&mut self) {
        for (tx, handle) in &self.workers {
            let _ = tx.send(true);
            handle.abort();
        }
        let _ = self.master.shutdown();
    }
}

struct McpChild {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
}

impl McpChild {
    fn spawn(home: &Path, master_addr: &str, secret_hex: &str) -> Self {
        let mut cmd = isolated_cli_command(home);
        cmd.args(["mcp", "--master", master_addr, "--secret", secret_hex])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn oxideswarm mcp");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        Self { child, stdout }
    }

    fn send(&mut self, msg: &Value) {
        let stdin = self.child.stdin.as_mut().expect("mcp stdin");
        writeln!(stdin, "{msg}").expect("write jsonrpc");
        stdin.flush().expect("flush jsonrpc");
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read jsonrpc");
        let trimmed = line.trim();
        assert!(!trimmed.is_empty(), "empty jsonrpc line from mcp");
        serde_json::from_str(trimmed)
            .unwrap_or_else(|e| panic!("invalid JSON from mcp '{trimmed}': {e}"))
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3_submit_follow_and_logs_stream_before_exit() {
    let cluster = LiveCluster::spawn(0x71, true).await;
    let home = tempfile::tempdir().expect("home dir");
    let flag_path = home.path().join("release.flag");
    let (prog, cmd_args) = sentinel_live_command(&flag_path);

    // 1. Spawn `oxideswarm submit --follow` on the sentinel-gated command.
    let mut submit_cmd = isolated_cli_command(home.path());
    submit_cmd
        .args([
            "submit",
            "--master",
            &cluster.master_addr,
            "--secret",
            &cluster.secret_hex,
            "--follow",
            "--timeout-secs",
            "30",
            "--command",
            prog,
            "--",
        ])
        .args(&cmd_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut submit_child = submit_cmd.spawn().expect("spawn submit --follow");
    let submit_stdout = submit_child.stdout.take().expect("submit stdout");

    // Read stdout lines asynchronously on a blocking reader thread so we can assert
    // LIVE_LINE_ONE arrives strictly BEFORE `release.flag` is created.
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let reader_task = tokio::task::spawn_blocking(move || {
        let reader = BufReader::new(submit_stdout);
        for line in reader.lines().map_while(Result::ok) {
            let _ = line_tx.send(line);
        }
    });

    let mut submit_lines = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_line_one = false;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), line_rx.recv()).await {
            Ok(Some(line)) => {
                if line.contains("LIVE_LINE_ONE") {
                    saw_line_one = true;
                    submit_lines.push(line);
                    break;
                }
                submit_lines.push(line);
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }
    assert!(
        saw_line_one,
        "submit --follow must receive LIVE_LINE_ONE BEFORE sentinel release; got: {submit_lines:?}"
    );
    assert!(
        !flag_path.exists(),
        "sentinel must not exist yet while verifying pre-exit streaming"
    );

    // 2. While the task is STILL running, attach `oxideswarm logs <TASK_ID> --follow` and verify
    //    it also receives LIVE_LINE_ONE BEFORE the task exits.
    let active_tasks = cluster.master.queue().list_tasks().await;
    assert_eq!(active_tasks.len(), 1);
    let task_id = active_tasks[0].task_id;

    let mut logs_cmd = isolated_cli_command(home.path());
    logs_cmd
        .args([
            "logs",
            &task_id.to_string(),
            "--master",
            &cluster.master_addr,
            "--secret",
            &cluster.secret_hex,
            "--follow",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut logs_child = logs_cmd.spawn().expect("spawn oxideswarm logs --follow");
    let logs_stdout = logs_child.stdout.take().expect("logs stdout");
    let (logs_tx, mut logs_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let logs_reader_task = tokio::task::spawn_blocking(move || {
        let reader = BufReader::new(logs_stdout);
        for line in reader.lines().map_while(Result::ok) {
            let _ = logs_tx.send(line);
        }
    });

    let mut logs_lines = Vec::new();
    let mut logs_saw_one = false;
    let logs_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < logs_deadline {
        match tokio::time::timeout(Duration::from_millis(200), logs_rx.recv()).await {
            Ok(Some(line)) => {
                if line.contains("LIVE_LINE_ONE") {
                    logs_saw_one = true;
                    logs_lines.push(line);
                    break;
                }
                logs_lines.push(line);
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }
    assert!(
        logs_saw_one,
        "oxideswarm logs --follow must receive LIVE_LINE_ONE before task exit; got: {logs_lines:?}"
    );

    // 3. Release the sentinel so the task prints LIVE_LINE_TWO and exits 0.
    std::fs::write(&flag_path, b"go").expect("create release sentinel");

    while let Some(line) = tokio::time::timeout(Duration::from_secs(10), line_rx.recv())
        .await
        .expect("submit stdout finish")
    {
        submit_lines.push(line);
    }
    let _ = reader_task.await;
    let submit_status = submit_child.wait().expect("wait submit");
    assert!(submit_status.success(), "submit --follow must exit 0");

    while let Some(line) = tokio::time::timeout(Duration::from_secs(10), logs_rx.recv())
        .await
        .expect("logs stdout finish")
    {
        logs_lines.push(line);
    }
    let _ = logs_reader_task.await;
    let logs_status = logs_child.wait().expect("wait logs");
    assert!(
        logs_status.success(),
        "oxideswarm logs --follow must exit 0"
    );

    // Verify both observed LIVE_LINE_TWO and `submit --follow` did not double-print LIVE_LINE_ONE.
    let one_count = submit_lines
        .iter()
        .filter(|l| l.contains("LIVE_LINE_ONE"))
        .count();
    assert_eq!(
        one_count, 1,
        "clean submit --follow must not duplicate stdout at exit: {submit_lines:?}"
    );
    assert!(
        submit_lines.iter().any(|l| l.contains("LIVE_LINE_TWO")),
        "submit --follow missing LIVE_LINE_TWO: {submit_lines:?}"
    );
    assert!(
        logs_lines.iter().any(|l| l.contains("LIVE_LINE_TWO")),
        "logs --follow missing LIVE_LINE_TWO: {logs_lines:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3_logs_falls_back_to_task_result_for_v10_and_non_live_tasks() {
    // Part A: Task submitted without `--follow` (no `live-output` extension) on a v11 worker.
    let cluster = LiveCluster::spawn(0x72, true).await;
    let home = tempfile::tempdir().expect("home dir");

    let out = isolated_cli_command(home.path())
        .args([
            "submit",
            "--master",
            &cluster.master_addr,
            "--secret",
            &cluster.secret_hex,
            "--wait",
            "--json",
            "--type",
            "shell",
            "--command",
            "echo alpha && echo beta && echo gamma",
        ])
        .output()
        .expect("run submit --wait");
    assert!(
        out.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).expect("submit json");
    let tid = body["task_id"].as_str().expect("task_id");

    let logs_out = isolated_cli_command(home.path())
        .args([
            "logs",
            tid,
            "--master",
            &cluster.master_addr,
            "--secret",
            &cluster.secret_hex,
            "--tail",
            "1",
            "--json",
        ])
        .output()
        .expect("run logs --tail 1 --json");
    assert!(
        logs_out.status.success(),
        "logs fallback failed: {}",
        String::from_utf8_lossy(&logs_out.stderr)
    );
    let stdout_text = String::from_utf8_lossy(&logs_out.stdout);
    let lines: Vec<Value> = stdout_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid ndjson line"))
        .collect();
    assert!(
        lines
            .iter()
            .any(|v| v["event"] == "output" && v["text"].as_str().unwrap_or("").contains("gamma")),
        "expected tail=1 line containing gamma, got {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|v| v["event"] == "end" && v["source"] == "result"),
        "expected GetTaskResult fallback source='result', got {lines:?}"
    );

    // Part B: Simulated protocol v10 worker (no LIVE_OUTPUT bit) completes a live-output task;
    // `oxideswarm logs` transparently falls back to `GetTaskResult`.
    let v10_cluster = LiveCluster::spawn(0x73, false).await;
    let mut v10_worker = MessageTransport::new(
        TcpStream::connect(&v10_cluster.master_addr)
            .await
            .expect("connect v10 worker"),
    );
    let sk = rusty_grid_core::cluster_auth::client_handshake(&mut v10_worker, &v10_cluster.secret)
        .await
        .expect("v10 auth");
    v10_worker.enable_encryption(&sk, rusty_grid_core::protocol::EndpointRole::Client);
    let wid = Uuid::new_v4();
    v10_worker
        .send_msg(&WorkerMessage::Register {
            worker_id: wid,
            capabilities: WorkerCapabilities::new("v10-worker", 2, 4096, false, false, None),
            protocol_version: 10,
            features: ProtocolCapabilities::empty(),
        })
        .await
        .expect("register v10");
    assert!(matches!(
        v10_worker.recv_msg::<MasterMessage>().await.unwrap(),
        Some(MasterMessage::RegisterAck {
            accepted: true,
            protocol_version: 10,
            ..
        })
    ));

    // Spawn worker responder task that completes the assigned task without emitting live chunks.
    let v10_handle = tokio::spawn(async move {
        if let Ok(Some(MasterMessage::AssignTask { task })) =
            v10_worker.recv_msg::<MasterMessage>().await
        {
            let _ = v10_worker
                .send_msg(&WorkerMessage::TaskResult {
                    worker_id: wid,
                    task_id: task.id,
                    exit_code: 0,
                    stdout: Bytes::from_static(b"from-v10-worker\n"),
                    stderr: Bytes::new(),
                    execution_time_ms: 5,
                    is_gpu_executed: false,
                    device_name: None,
                    error: None,
                    asset_bytes: None,
                    artifacts: vec![],
                    outputs: vec![],
                })
                .await;
        }
    });

    let v10_submit = isolated_cli_command(home.path())
        .args([
            "submit",
            "--master",
            &v10_cluster.master_addr,
            "--secret",
            &v10_cluster.secret_hex,
            "--follow",
            "--json",
            "--",
            "echo",
            "ignored",
        ])
        .output()
        .expect("run submit --follow against v10 worker");
    assert!(
        v10_submit.status.success(),
        "submit --follow against v10 worker failed: {}",
        String::from_utf8_lossy(&v10_submit.stderr)
    );
    let v10_json: Value = serde_json::from_str(
        String::from_utf8_lossy(&v10_submit.stdout)
            .lines()
            .last()
            .expect("final json line"),
    )
    .expect("parse v10 submit json");
    let v10_tid = v10_json["task_id"].as_str().expect("v10 task_id");
    assert_eq!(v10_json["stdout"], "from-v10-worker\n");
    let _ = v10_handle.await;

    let v10_logs = isolated_cli_command(home.path())
        .args([
            "logs",
            v10_tid,
            "--master",
            &v10_cluster.master_addr,
            "--secret",
            &v10_cluster.secret_hex,
        ])
        .output()
        .expect("run logs against v10 task");
    assert!(v10_logs.status.success());
    assert!(
        String::from_utf8_lossy(&v10_logs.stdout).contains("from-v10-worker"),
        "expected v10 fallback stdout, got: {}",
        String::from_utf8_lossy(&v10_logs.stdout)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3_mcp_2026_07_28_tasks_and_q55_tail_fallback() {
    let cluster = LiveCluster::spawn(0x74, true).await;
    let home = tempfile::tempdir().expect("home dir");

    // Part A: MCP 2026-07-28 client negotiating `io.modelcontextprotocol/tasks`.
    let mut mcp26 = McpChild::spawn(home.path(), &cluster.master_addr, &cluster.secret_hex);
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2026-07-28",
            "capabilities": { "tasks": {} },
            "clientInfo": { "name": "ax3-tasks-agent", "version": "1.0" }
        }
    }));
    let init26 = mcp26.recv();
    assert_eq!(init26["result"]["protocolVersion"], "2026-07-28");
    assert!(
        init26["result"]["capabilities"].get("tasks").is_some(),
        "2026-07-28 client with tasks capability must receive server tasks capability: {init26}"
    );
    mcp26.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let flag_a = home.path().join("mcp26.flag");
    let (prog_a, args_a) = sentinel_live_command(&flag_a);
    mcp26.send(&json!({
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
                "timeout_secs": 30
            }
        }
    }));
    let create_resp = mcp26.recv();
    let task_id = create_resp["result"]["task"]["taskId"]
        .as_str()
        .unwrap_or_else(|| panic!("expected CreateTaskResult taskId, got: {create_resp}"))
        .to_string();
    assert_eq!(create_resp["result"]["task"]["status"], "working");

    // `tasks/list` contains the newly created task.
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tasks/list"
    }));
    let list_resp = mcp26.recv();
    assert!(
        list_resp["result"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["taskId"] == task_id),
        "tasks/list must contain {task_id}: {list_resp}"
    );

    // Poll `tasks/get` until live tail shows LIVE_LINE_ONE while task is still `working`.
    let mut saw_working_tail = false;
    let poll_deadline = Instant::now() + Duration::from_secs(10);
    let mut rpc_id = 10;
    while Instant::now() < poll_deadline {
        mcp26.send(&json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "tasks/get",
            "params": { "taskId": task_id }
        }));
        rpc_id += 1;
        let get_resp = mcp26.recv();
        if get_resp["result"]["status"] == "working"
            && get_resp["result"]["tail"]
                .as_str()
                .unwrap_or("")
                .contains("LIVE_LINE_ONE")
        {
            saw_working_tail = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_working_tail,
        "tasks/get must return live tail containing LIVE_LINE_ONE while status=='working'"
    );

    // `task_logs` tool also observes LIVE_LINE_ONE live before exit.
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "tools/call",
        "params": {
            "name": "task_logs",
            "arguments": { "task_id": task_id, "tail_lines": 20 }
        }
    }));
    rpc_id += 1;
    let logs_tool_resp = mcp26.recv();
    let logs_body: Value = serde_json::from_str(
        logs_tool_resp["result"]["content"][0]["text"]
            .as_str()
            .expect("task_logs text"),
    )
    .expect("task_logs json");
    assert_eq!(logs_body["source"], "live");
    assert!(
        logs_body["tail"]
            .as_str()
            .unwrap_or("")
            .contains("LIVE_LINE_ONE"),
        "task_logs tail must contain LIVE_LINE_ONE: {logs_body}"
    );

    // Release sentinel and fetch final result via `tasks/result`.
    std::fs::write(&flag_a, b"go").expect("release mcp26 sentinel");
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "tasks/result",
        "params": { "taskId": task_id, "wait_ms": 10000 }
    }));
    rpc_id += 1;
    let result_resp = mcp26.recv();
    assert_eq!(
        result_resp["result"]["_meta"]["io.modelcontextprotocol/related-task"]["taskId"],
        task_id
    );
    let result_text = result_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tasks/result content text");
    assert!(
        result_text.contains("LIVE_LINE_TWO"),
        "tasks/result must include LIVE_LINE_TWO: {result_text}"
    );

    // Verify `tasks/cancel` cancels an active task.
    let flag_cancel = home.path().join("mcp26_cancel.flag");
    let (prog_c, args_c) = sentinel_live_command(&flag_cancel);
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "tools/call",
        "params": {
            "name": "submit",
            "task": {},
            "arguments": {
                "type": "command",
                "command": prog_c,
                "args": args_c,
                "timeout_secs": 30
            }
        }
    }));
    rpc_id += 1;
    let cancel_create = mcp26.recv();
    let cancel_tid = cancel_create["result"]["task"]["taskId"]
        .as_str()
        .expect("cancel taskId");
    mcp26.send(&json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "tasks/cancel",
        "params": { "taskId": cancel_tid }
    }));
    let cancel_resp = mcp26.recv();
    assert_eq!(cancel_resp["result"]["status"], "cancelled");
    drop(mcp26);

    // Part B: 2024-11-05 client using Q55 bounded `wait_ms` tail excerpt fallback.
    let mut mcp24 = McpChild::spawn(home.path(), &cluster.master_addr, &cluster.secret_hex);
    mcp24.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "clientInfo": { "name": "legacy-agent", "version": "1.0" }
        }
    }));
    let init24 = mcp24.recv();
    assert_eq!(init24["result"]["protocolVersion"], "2024-11-05");
    assert!(init24["result"]["capabilities"].get("tasks").is_none());
    mcp24.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let flag_b = home.path().join("mcp24_q55.flag");
    let (prog_b, args_b) = sentinel_live_command(&flag_b);
    mcp24.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "submit",
            "arguments": {
                "type": "command",
                "command": prog_b,
                "args": args_b,
                "wait": true,
                "wait_ms": 900,
                "timeout_secs": 30
            }
        }
    }));
    let q55_resp = mcp24.recv();
    let q55_body: Value = serde_json::from_str(
        q55_resp["result"]["content"][0]["text"]
            .as_str()
            .expect("q55 submit text"),
    )
    .expect("q55 json");
    assert_eq!(
        q55_body["timed_out"], true,
        "expected bounded wait_ms slice: {q55_body}"
    );
    assert_eq!(q55_body["status"], "running", "{q55_body}");
    let q55_tid = q55_body["task_id"].as_str().expect("q55 task_id");
    // Live tail may already contain LIVE_LINE_ONE or appear on immediate `task_result` poll.
    let mut saw_q55_tail = q55_body["tail"]
        .as_str()
        .unwrap_or("")
        .contains("LIVE_LINE_ONE");
    let mut q55_id = 10;
    let q55_deadline = Instant::now() + Duration::from_secs(8);
    while !saw_q55_tail && Instant::now() < q55_deadline {
        mcp24.send(&json!({
            "jsonrpc": "2.0",
            "id": q55_id,
            "method": "tools/call",
            "params": {
                "name": "task_result",
                "arguments": { "task_id": q55_tid, "wait_ms": 300 }
            }
        }));
        q55_id += 1;
        let poll_resp = mcp24.recv();
        let poll_body: Value =
            serde_json::from_str(poll_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        if poll_body["tail"]
            .as_str()
            .unwrap_or("")
            .contains("LIVE_LINE_ONE")
        {
            saw_q55_tail = true;
        }
    }
    assert!(
        saw_q55_tail,
        "Q55 bounded wait_ms submit / task_result must expose live tail containing LIVE_LINE_ONE"
    );

    // Release sentinel and collect final completed result via `task_result { wait_ms }`.
    std::fs::write(&flag_b, b"go").expect("release q55 sentinel");
    mcp24.send(&json!({
        "jsonrpc": "2.0",
        "id": q55_id,
        "method": "tools/call",
        "params": {
            "name": "task_result",
            "arguments": { "task_id": q55_tid, "wait_ms": 10000 }
        }
    }));
    let done_resp = mcp24.recv();
    let done_body: Value =
        serde_json::from_str(done_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(done_body["exit_code"], 0, "{done_body}");
    assert!(
        done_body["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("LIVE_LINE_TWO"),
        "expected final stdout with LIVE_LINE_TWO: {done_body}"
    );
}
