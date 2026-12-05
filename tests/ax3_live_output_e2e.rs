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
        Self::spawn_with_slots(secret_seed, with_worker, None).await
    }

    async fn spawn_with_slots(
        secret_seed: u8,
        with_worker: bool,
        max_concurrency: Option<usize>,
    ) -> Self {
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
            let mut wcfg = WorkerConfig::new(cluster.master_addr.clone())
                .with_no_battery(true)
                .with_name("worker-ax3-e2e")
                .with_cluster_secret(cluster.secret.clone())
                .with_cores(4)
                .with_ram_mb(4096)
                .with_sandbox_base_dir(sandbox_dir.path())
                .with_redirection_portal(false);
            if let Some(slots) = max_concurrency {
                wcfg = wcfg.with_max_concurrency(slots);
            }
            cluster._dirs.push(sandbox_dir);
            let mut client = WorkerClient::new(wcfg);
            let (tx, rx) = watch::channel(false);
            let handle = tokio::spawn(async move {
                if let Err(e) = client.run(rx).await {
                    eprintln!("[LiveCluster worker exit error]: {e}");
                }
            });
            cluster.workers.push((tx, handle));

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut connected = false;
            while Instant::now() < deadline {
                if let Ok(workers) = cluster.master.list_workers().await {
                    if workers
                        .iter()
                        .any(|w| w.status != WorkerStatus::Disconnected)
                    {
                        connected = true;
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                connected,
                "LiveCluster worker failed to register within 10s"
            );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3_submit_follow_honors_wait_secs_budget() {
    // 1-slot worker: task 1 occupies the single slot for ~3s; task 2 has `--timeout-secs 2`
    // (plenty for its <1s runtime) and `--wait-secs 15` (covers queue + runtime).
    let cluster = LiveCluster::spawn_with_slots(0x75, true, Some(1)).await;
    let home = tempfile::tempdir().expect("home dir");
    let flag_path = home.path().join("hold_slot.flag");
    let (hold_prog, hold_args) = sentinel_live_command(&flag_path);

    let mut holder = isolated_cli_command(home.path())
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
            hold_prog,
            "--",
        ])
        .args(&hold_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slot holder");

    let holder_stdout = holder.stdout.take().expect("holder stdout");
    let (h_tx, mut h_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let h_reader = tokio::task::spawn_blocking(move || {
        for line in BufReader::new(holder_stdout).lines().map_while(Result::ok) {
            let _ = h_tx.send(line);
        }
    });
    let mut holder_running = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < dl {
        if let Ok(Some(line)) = tokio::time::timeout(Duration::from_millis(200), h_rx.recv()).await
        {
            if line.contains("LIVE_LINE_ONE") {
                holder_running = true;
                break;
            }
        }
    }
    assert!(holder_running, "holder task must be occupying the 1 slot");

    // Release the slot after 2.6s (strictly > task 2's `--timeout-secs 2`, well inside `--wait-secs 15`).
    let flag_release = flag_path.clone();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2600)).await;
        let _ = std::fs::write(&flag_release, b"go");
    });

    let follow_out = tokio::task::spawn_blocking({
        let home_path = home.path().to_path_buf();
        let addr = cluster.master_addr.clone();
        let secret_hex = cluster.secret_hex.clone();
        move || {
            isolated_cli_command(&home_path)
                .args([
                    "submit",
                    "--master",
                    &addr,
                    "--secret",
                    &secret_hex,
                    "--follow",
                    "--timeout-secs",
                    "2",
                    "--wait-secs",
                    "15",
                    "--type",
                    "shell",
                    "--command",
                    "echo FOLLOW_AFTER_QUEUE",
                ])
                .output()
                .expect("run queued submit --follow")
        }
    })
    .await
    .expect("join queued submit");

    let _ = releaser.await;
    let _ = holder.wait();
    let _ = h_reader.await;

    let stdout_s = String::from_utf8_lossy(&follow_out.stdout);
    let stderr_s = String::from_utf8_lossy(&follow_out.stderr);
    assert!(
        follow_out.status.success(),
        "submit --follow must honor --wait-secs 15 instead of timing out at --timeout-secs 2; stdout={stdout_s} stderr={stderr_s}"
    );
    assert!(
        stdout_s.contains("FOLLOW_AFTER_QUEUE"),
        "expected FOLLOW_AFTER_QUEUE in stdout, got: {stdout_s}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3_cancel_while_following_stops_stream_and_kills_tree() {
    let cluster = LiveCluster::spawn(0x76, true).await;
    let home = tempfile::tempdir().expect("home dir");
    let flag_path = home.path().join("never_created.flag");
    let (prog, cmd_args) = sentinel_live_command(&flag_path);

    let mut submit_child = isolated_cli_command(home.path())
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
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn submit --follow");

    let submit_stdout = submit_child.stdout.take().expect("submit stdout");
    let (s_tx, mut s_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let s_reader = tokio::task::spawn_blocking(move || {
        for line in BufReader::new(submit_stdout).lines().map_while(Result::ok) {
            let _ = s_tx.send(line);
        }
    });

    let mut saw_one = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < dl {
        if let Ok(Some(line)) = tokio::time::timeout(Duration::from_millis(200), s_rx.recv()).await
        {
            if line.contains("LIVE_LINE_ONE") {
                saw_one = true;
                break;
            }
        }
    }
    assert!(
        saw_one,
        "submit --follow must emit LIVE_LINE_ONE before cancel"
    );

    let active_tasks = cluster.master.queue().list_tasks().await;
    assert_eq!(active_tasks.len(), 1);
    let task_id = active_tasks[0].task_id;

    let mut logs_child = isolated_cli_command(home.path())
        .args([
            "logs",
            &task_id.to_string(),
            "--master",
            &cluster.master_addr,
            "--secret",
            &cluster.secret_hex,
            "--follow",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn logs --follow --json");
    let logs_stdout = logs_child.stdout.take().expect("logs stdout");
    let (l_tx, mut l_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let l_reader = tokio::task::spawn_blocking(move || {
        for line in BufReader::new(logs_stdout).lines().map_while(Result::ok) {
            let _ = l_tx.send(line);
        }
    });

    let mut logs_lines = Vec::new();
    let mut logs_saw_one = false;
    let l_dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < l_dl {
        if let Ok(Some(line)) = tokio::time::timeout(Duration::from_millis(200), l_rx.recv()).await
        {
            let hit = line.contains("LIVE_LINE_ONE");
            logs_lines.push(line);
            if hit {
                logs_saw_one = true;
                break;
            }
        }
    }
    assert!(
        logs_saw_one,
        "logs --follow --json must see LIVE_LINE_ONE before cancel; got {logs_lines:?}"
    );

    // Cancel the running task externally via `oxideswarm cancel`.
    let cancel_out = isolated_cli_command(home.path())
        .args([
            "cancel",
            &task_id.to_string(),
            "--master",
            &cluster.master_addr,
            "--secret",
            &cluster.secret_hex,
        ])
        .output()
        .expect("run oxideswarm cancel");
    assert!(
        cancel_out.status.success(),
        "oxideswarm cancel failed: {}",
        String::from_utf8_lossy(&cancel_out.stderr)
    );

    // `logs --follow --json` must terminate cleanly with `terminal_status: "Cancelled"`.
    while let Ok(Some(line)) = tokio::time::timeout(Duration::from_secs(10), l_rx.recv()).await {
        logs_lines.push(line);
    }
    let _ = l_reader.await;
    let logs_status = logs_child.wait().expect("wait logs after cancel");
    assert!(
        logs_status.success(),
        "logs --follow must exit 0 on terminal task"
    );
    let parsed_logs: Vec<Value> = logs_lines
        .iter()
        .map(|l| serde_json::from_str(l).expect("valid ndjson"))
        .collect();
    assert!(
        parsed_logs
            .iter()
            .any(|v| v["event"] == "end" && v["terminal_status"] == "Cancelled"),
        "logs --follow --json must report terminal_status='Cancelled', got {parsed_logs:?}"
    );

    // `submit --follow` must also finish promptly with non-zero exit code (cancelled).
    let submit_status = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || submit_child.wait().expect("wait submit after cancel")),
    )
    .await
    .expect("submit --follow must exit promptly on cancel")
    .expect("join submit wait");
    let _ = s_reader.await;
    assert!(
        !submit_status.success(),
        "cancelled submit --follow must exit non-zero"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax3_windows_appcontainer_live_pipe_and_partial_line_flush() {
    if rusty_grid_worker::isolation::windows::OwnedSid::oxideswarm_toolchain().is_err() {
        assert!(
            std::env::var_os("RUSTY_GRID_REQUIRE_APPCONTAINER").is_none(),
            "AppContainer required (RUSTY_GRID_REQUIRE_APPCONTAINER) but unavailable"
        );
        eprintln!("skipped: AppContainer unavailable on this Windows host");
        return;
    }

    let cluster = LiveCluster::spawn(0x77, false).await;
    let home = tempfile::tempdir().expect("home dir");
    let sb_dir = home.path().join(".oxideswarm").join("sandboxes");
    let empty_cargo = home.path().join("cargo_home");
    let empty_rustup = home.path().join("rustup_home");
    std::fs::create_dir_all(&sb_dir).expect("create sandbox dir");
    std::fs::create_dir_all(&empty_cargo).expect("create cargo dir");
    std::fs::create_dir_all(&empty_rustup).expect("create rustup dir");
    let secret_file = home.path().join("cluster.secret");
    std::fs::write(&secret_file, format!("{}\n", cluster.secret_hex)).expect("write secret file");

    // Spawn a real `oxideswarm worker --isolation fs` with isolated empty toolchain dirs so
    // AppContainer setup runs in milliseconds without touching host `~/.cargo` or `~/.oxideswarm`.
    let mut worker_child = isolated_cli_command(home.path())
        .env("CARGO_HOME", &empty_cargo)
        .env("RUSTUP_HOME", &empty_rustup)
        .env("RUSTY_GRID_DISABLE_DISCOVERY", "1")
        .env("RUSTY_GRID_DISABLE_WEB_UI", "1")
        .env("RUSTY_GRID_NO_BATTERY", "1")
        .args([
            "worker",
            "--master",
            &cluster.master_addr,
            "--name",
            "worker-ax3-appcontainer",
            "--secret-file",
        ])
        .arg(&secret_file)
        .args([
            "--isolation",
            "fs",
            "--no-portal",
            "--no-gpu",
            "--sandbox-base-dir",
        ])
        .arg(&sb_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oxideswarm worker --isolation fs");
    let worker_stderr = worker_child.stderr.take().expect("worker stderr");
    let worker_stderr_task = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut s = String::new();
        let mut r = worker_stderr;
        let _ = r.read_to_string(&mut s);
        s
    });

    struct KillChildOnDrop(Child);
    impl Drop for KillChildOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut worker_guard = KillChildOnDrop(worker_child);

    let reg_deadline = Instant::now() + Duration::from_secs(20);
    let mut worker_ready = false;
    while Instant::now() < reg_deadline {
        if let Ok(Some(exit)) = worker_guard.0.try_wait() {
            let err = worker_stderr_task.await.unwrap_or_default();
            panic!("AppContainer worker exited early ({exit}): {err}");
        }
        if let Ok(workers) = cluster.master.list_workers().await {
            if workers
                .iter()
                .any(|w| w.status != WorkerStatus::Disconnected)
            {
                worker_ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if !worker_ready {
        let _ = worker_guard.0.kill();
        let _ = worker_guard.0.wait();
        let err = worker_stderr_task.await.unwrap_or_default();
        panic!("AppContainer worker (--isolation fs) failed to register within 20s; stderr={err}");
    }

    // Emits a partial stdout token (no trailing newline) and a stderr line, sleeps 1.2s so the
    // 100 ms live-flush timer fires on AppContainerChild's tokio::fs::File anonymous pipe, then
    // finishes the line and exits 0.
    let ps = "[Console]::Out.Write('APPCONTAINER_PARTIAL_LIVE'); [Console]::Out.Flush(); \
              [Console]::Error.WriteLine('APPCONTAINER_STDERR_LIVE'); [Console]::Error.Flush(); \
              Start-Sleep -Milliseconds 1200; \
              [Console]::Out.WriteLine('_DONE'); [Console]::Out.Flush()";

    let started = Instant::now();
    let mut submit_child = isolated_cli_command(home.path())
        .args([
            "submit",
            "--master",
            &cluster.master_addr,
            "--secret",
            &cluster.secret_hex,
            "--follow",
            "--json",
            "--timeout-secs",
            "30",
            "--command",
            "powershell.exe",
            "--",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            ps,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn submit --follow under AppContainer");

    let submit_stdout = submit_child.stdout.take().expect("submit stdout");
    let submit_stderr = submit_child.stderr.take().expect("submit stderr");
    let stderr_reader = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut s = String::new();
        let mut r = submit_stderr;
        let _ = r.read_to_string(&mut s);
        s
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, String)>();
    let reader = tokio::task::spawn_blocking(move || {
        for line in BufReader::new(submit_stdout).lines().map_while(Result::ok) {
            let _ = tx.send((Instant::now(), line));
        }
    });

    let mut partial_at: Option<Instant> = None;
    let mut done_at: Option<Instant> = None;
    let mut saw_stderr_live = false;
    let mut lines = Vec::new();
    while let Ok(Some((at, line))) = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await
    {
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if val["event"] == "output" {
                let text = val["text"].as_str().unwrap_or("");
                if val["stream"] == "stdout"
                    && text.contains("APPCONTAINER_PARTIAL_LIVE")
                    && partial_at.is_none()
                {
                    partial_at = Some(at);
                }
                if val["stream"] == "stderr" && text.contains("APPCONTAINER_STDERR_LIVE") {
                    saw_stderr_live = true;
                }
                if val["stream"] == "stdout" && text.contains("_DONE") && done_at.is_none() {
                    done_at = Some(at);
                }
            }
        }
        lines.push(line);
    }
    let _ = reader.await;
    let status = submit_child.wait().expect("wait AppContainer submit");
    let stderr_text = stderr_reader.await.unwrap_or_default();
    let _ = started;
    assert!(
        status.success(),
        "AppContainer submit --follow must succeed; lines={lines:?} stderr={stderr_text}"
    );
    let partial_t = partial_at.unwrap_or_else(|| {
        panic!("expected live stdout partial chunk APPCONTAINER_PARTIAL_LIVE; lines={lines:?}")
    });
    let done_t =
        done_at.unwrap_or_else(|| panic!("expected final stdout chunk _DONE; lines={lines:?}"));
    assert!(
        done_t.saturating_duration_since(partial_t) >= Duration::from_millis(400),
        "partial line must flush via 100ms timer BEFORE the 1.2s sleep ends (delta={:?}); lines={lines:?}",
        done_t.saturating_duration_since(partial_t)
    );
    assert!(
        saw_stderr_live,
        "expected live stderr chunk APPCONTAINER_STDERR_LIVE under AppContainer; lines={lines:?}"
    );
    let final_json: Value = serde_json::from_str(lines.last().expect("final json")).expect("json");
    assert_eq!(
        final_json["stdout"].as_str().unwrap_or("").trim(),
        "APPCONTAINER_PARTIAL_LIVE_DONE",
        "TaskResult stdout must stay byte-for-byte intact under AppContainer live tee: {final_json}"
    );
    assert!(
        final_json["stderr"]
            .as_str()
            .unwrap_or("")
            .contains("APPCONTAINER_STDERR_LIVE"),
        "TaskResult stderr must stay intact under AppContainer live tee: {final_json}"
    );
}
