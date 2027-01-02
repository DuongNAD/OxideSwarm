//! End-to-end integration tests for planned master handover (`HAND-4`, design 0127).
//!
//! Exercises `HAND-2` (`give`/`take`/`status`/`cancel`/`retire`) and `HAND-3` (signpost,
//! worker/client authenticated following, config rewrite, epoch monotonicity) together with the
//! real `oxideswarm` executable in isolated temporary homes:
//!
//! 1. Full cluster lifecycle:
//!    - finished task with input and output blobs survives handover;
//!    - queued task with input blob stays queued across handover;
//!    - live running task with `--max-retries 0` survives handover and executes exactly once;
//!    - enrolled OXS-AUTH v3 client member (pinned `master_key`, no `cluster.secret`) transparently
//!      follows `[oxs-moved v1 ...]` from the signpost to the new master and updates its config;
//!    - `local-host` admin collision is avoided (old master's `local-host` is renamed);
//!    - `handover status --json` reports `role`, `epoch`, `moved_to`, and signpost `seen_workers`;
//!    - older-binary guard (`0xFFFF_FFFF` snapshot header) makes `TaskStore::open` refuse the moved
//!      state directory;
//!    - move back / second hop increments epoch (`epoch == 2`) and worker follows again;
//!    - `handover retire` removes cluster keys and old master state while preserving `node.key`.
//! 2. Signpost `0.5.1` compatibility sentence, unauthenticated refusal boundary, and `cancel` rules.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::error::GridError;
use rusty_grid_core::handover::{parse_handover_notice, HandoverNotice};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, MessageTransport, WireCodec,
};
use rusty_grid_master::store::TaskStore;
use rusty_grid_worker::backoff::ExponentialBackoff;
use tokio::net::TcpStream;

fn oxideswarm_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oxideswarm"))
}

struct ChildGuard {
    name: &'static str,
    child: Child,
}

impl ChildGuard {
    fn new(name: &'static str, child: Child) -> Self {
        Self { name, child }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.is_alive() {
            eprintln!("[handover_e2e] stopping child '{}'", self.name);
        }
        self.stop();
    }
}

fn base_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(oxideswarm_bin());
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
        .current_dir(home)
        .env_remove("OXIDESWARM_SECRET")
        .env_remove("OXIDESWARM_SECRET_FILE")
        .env_remove("RUSTY_GRID_MASTER_KEY")
        .env_remove("RUSTY_GRID_AUTH")
        .env_remove("RUSTY_GRID_CONFIG")
        .env_remove("RUSTY_GRID_MASTER")
        .env_remove("RUSTY_GRID_MASTER_ADDR")
        .env_remove("RUSTY_GRID_LISTEN")
        .env_remove("RUSTY_GRID_MASTER_LISTEN")
        .env_remove("RUSTY_GRID_INSECURE")
        .env_remove("RUSTY_GRID_P2P")
        .env_remove("RUSTY_GRID_P2P_TICKET")
        .env("RUSTY_GRID_NO_BATTERY", "1")
        .env("RUSTY_GRID_HANDOVER_BIND_HOST", "127.0.0.1")
        .env("RUSTY_GRID_HANDOVER_UDP_PORT", "0")
        .env("NO_COLOR", "1");
    cmd
}

fn run_with_stdin(mut cmd: Command, input: &str) -> Output {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn oxideswarm");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).expect("write stdin");
        stdin.flush().expect("flush stdin");
    }
    child.wait_with_output().expect("wait oxideswarm")
}

fn wait_for_port_file(port_file: &Path, timeout: Duration) -> u16 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(port_file) {
            if let Ok(port) = text.trim().parse::<u16>() {
                if port != 0 {
                    return port;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for port file {} after {:?}",
        port_file.display(),
        timeout
    );
}

fn wait_for_worker_count(
    home: &Path,
    master_addr: &str,
    secret_file: &Path,
    expected: usize,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let out = base_cmd(home)
            .args([
                "status",
                "--master",
                master_addr,
                "--secret-file",
                &secret_file.display().to_string(),
                "--json",
            ])
            .output()
            .expect("run oxideswarm status");
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let workers = val
                    .get("workers")
                    .and_then(|w| w.as_array())
                    .map_or(0, Vec::len);
                if workers >= expected {
                    return;
                }
            }
        }
        thread::sleep(Duration::from_millis(120));
    }
    panic!("expected >= {expected} worker(s) on {master_addr} within {timeout:?}");
}

fn wait_for_file_exists(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "timed out waiting for {} after {:?}",
        path.display(),
        timeout
    );
}

fn submit_script_args(script_path: &Path) -> Vec<String> {
    if cfg!(windows) {
        vec![
            "--type".into(),
            "command".into(),
            "--command".into(),
            "cmd".into(),
            "--".into(),
            "/C".into(),
            script_path.display().to_string(),
        ]
    } else {
        vec![
            "--type".into(),
            "command".into(),
            "--command".into(),
            "sh".into(),
            "--".into(),
            script_path.display().to_string(),
        ]
    }
}

fn write_blob_task_script(script_path: &Path) {
    #[cfg(unix)]
    let script = "cat in1.txt > out.txt\necho HAND4_OUT_BLOB_OK >> out.txt\n";
    #[cfg(windows)]
    let script = "@echo off\r\ntype in1.txt > out.txt\r\necho HAND4_OUT_BLOB_OK>>out.txt\r\n";
    fs::write(script_path, script).expect("write blob script");
}

fn write_sleep_marker_script(script_path: &Path, marker: &Path, secs: u32, token: &str) {
    #[cfg(unix)]
    let script = format!(
        "echo start >> '{}'\nsleep {secs}\necho {token}\n",
        marker.display()
    );
    #[cfg(windows)]
    let script = format!(
        "@echo off\r\necho start>>\"{}\"\r\nping -n {} 127.0.0.1 >nul\r\necho {token}\r\n",
        marker.display(),
        secs + 1
    );
    fs::write(script_path, script).expect("write sleep script");
}

fn write_echo_script(script_path: &Path, token: &str) {
    #[cfg(unix)]
    let script = format!("echo {token}\n");
    #[cfg(windows)]
    let script = format!("@echo off\r\necho {token}\r\n");
    fs::write(script_path, script).expect("write echo script");
}

fn parse_submitted_task_id(out: &Output) -> String {
    assert!(
        out.status.success(),
        "submit failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse submit --json");
    val.get("task_id")
        .and_then(|v| v.as_str())
        .expect("task_id in submit --json")
        .to_string()
}

fn wait_for_task_result_json(
    home: &Path,
    master_addr: &str,
    secret_file: &Path,
    task_id: &str,
    output_dir: Option<&Path>,
    timeout: Duration,
) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut cmd = base_cmd(home);
        cmd.args([
            "result",
            task_id,
            "--master",
            master_addr,
            "--secret-file",
            &secret_file.display().to_string(),
            "--json",
        ]);
        if let Some(dir) = output_dir {
            cmd.args(["--output-dir", &dir.display().to_string()]);
        }
        let out = cmd.output().expect("run oxideswarm result");
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let status = val
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default();
                if matches!(status, "Completed" | "completed" | "Failed" | "failed")
                    || val.get("output").is_some()
                    || val.get("exit_code").is_some()
                {
                    return val;
                }
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    panic!("timed out waiting for result of task {task_id} on {master_addr}");
}

struct SpawnedGive {
    child: Child,
    code: String,
    host_hint: String,
    stdout_lines: Arc<Mutex<Vec<String>>>,
    reader_thread: thread::JoinHandle<()>,
}

fn spawn_give_and_read_code(
    giver_home: &Path,
    giver_state: &Path,
    old_addr: &str,
    giver_secret: &Path,
) -> SpawnedGive {
    let mut child = base_cmd(giver_home)
        .args([
            "handover",
            "give",
            "--state-dir",
            &giver_state.display().to_string(),
            "--listen",
            old_addr,
            "--host",
            "127.0.0.1",
            "--secret-file",
            &giver_secret.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oxideswarm handover give");

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(b"y\n").expect("write y to give stdin");
        stdin.flush().expect("flush give stdin");
    }

    let stdout = child.stdout.take().expect("give stdout");
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let lines_bg = Arc::clone(&lines);
    let reader_thread = thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            lines_bg.lock().unwrap().push(line);
        }
    });

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut code = None;
    let mut host_hint = None;
    while Instant::now() < deadline {
        {
            let guard = lines.lock().unwrap();
            for line in guard.iter() {
                if let Some(rest) = line.strip_prefix("Handover code:") {
                    code = Some(rest.trim().to_string());
                }
                if let Some(pos) = line.find("--host ") {
                    let tail = &line[pos + "--host ".len()..];
                    host_hint = Some(tail.trim_end_matches(')').trim().to_string());
                }
            }
        }
        if code.is_some() && host_hint.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    let code = code.expect("did not see Handover code from give stdout");
    let host_hint = host_hint.expect("did not see --host hint from give stdout");
    SpawnedGive {
        child,
        code,
        host_hint,
        stdout_lines: lines,
        reader_thread,
    }
}

fn spawn_master_a(
    home: &Path,
    state_dir: &Path,
    port_file: &Path,
    secret_file: &Path,
) -> (ChildGuard, String) {
    let child = base_cmd(home)
        .args([
            "master",
            "--state-dir",
            &state_dir.display().to_string(),
            "--listen",
            "127.0.0.1:0",
            "--port-file",
            &port_file.display().to_string(),
            "--auth",
            "both",
            "--dashboard-port",
            "0",
            "--discovery-port",
            "0",
            "--reaper-interval",
            "1",
            "--session-resume-hold-secs",
            "60",
            "--secret-file",
            &secret_file.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn master A");
    let guard = ChildGuard::new("master-a", child);
    let port = wait_for_port_file(port_file, Duration::from_secs(20));
    (guard, format!("127.0.0.1:{port}"))
}

fn handover_status_json(home: &Path, state_dir: &Path) -> serde_json::Value {
    let out = base_cmd(home)
        .args([
            "handover",
            "status",
            "--state-dir",
            &state_dir.display().to_string(),
            "--json",
        ])
        .output()
        .expect("run oxideswarm handover status");
    assert!(
        out.status.success(),
        "handover status failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("parse handover status --json")
}

/// Full HAND-2 + HAND-3 end-to-end lifecycle with the real `oxideswarm` binary:
/// finished task + blobs, queued task + blob, live `--max-retries 0` task, v3 member with pinned
/// `master_key` following signpost and rewriting config, `local-host` rename, `handover status`
/// `seen_workers`, `0xFFFF_FFFF` old-binary guard, epoch-2 move back, and `handover retire`.
#[tokio::test]
async fn handover_e2e_full_lifecycle_v3_member_blobs_max_retries_zero_move_back_and_retire() {
    let root = tempfile::tempdir().expect("tempdir");
    let master_a_home = root.path().join("master-a-home");
    let master_b_home = root.path().join("master-b-home");
    let master_c_home = root.path().join("master-c-home");
    let worker_home = root.path().join("worker-home");
    let member_home = root.path().join("member-home");
    let state_a = root.path().join("state-a");
    let state_b = root.path().join("state-b");
    let state_c = root.path().join("state-c");
    let worker_sb = root.path().join("worker-sb");
    for d in [
        &master_a_home,
        &master_b_home,
        &master_c_home,
        &worker_home,
        &member_home,
        &state_a,
        &worker_sb,
    ] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let secret = ClusterSecret::generate().expect("secret");
    let secret_a = master_a_home.join("cluster.secret");
    let secret_b = master_b_home.join("cluster.secret");
    let secret_c = master_c_home.join("cluster.secret");
    let worker_secret = worker_home.join("cluster.secret");
    secret.save_file(&secret_a, true).expect("save secret_a");
    secret
        .save_file(&worker_secret, true)
        .expect("save worker_secret");

    let port_file_a = root.path().join("master_a.port");
    let (mut master_a, addr_a) = spawn_master_a(&master_a_home, &state_a, &port_file_a, &secret_a);

    // 1. Enroll a real OXS-AUTH v3 client member (pinned master_key, NO cluster.secret).
    let invite_out = base_cmd(&master_a_home)
        .args([
            "invite",
            "--master",
            &addr_a,
            "--secret-file",
            &secret_a.display().to_string(),
            "--roles",
            "client",
            "--no-approval",
        ])
        .output()
        .expect("create v3 invite");
    assert!(
        invite_out.status.success(),
        "invite failed: stderr={}",
        String::from_utf8_lossy(&invite_out.stderr)
    );
    let invite_str = String::from_utf8_lossy(&invite_out.stdout)
        .lines()
        .find(|l| l.trim().starts_with("oxs1-invite:"))
        .expect("oxs1-invite token on stdout")
        .trim()
        .to_string();

    let join_out = run_with_stdin(
        {
            let mut c = base_cmd(&member_home);
            c.args(["join", "--confirm-on-stdin", "--no-doctor"]);
            c
        },
        &format!("{invite_str}\ny\n"),
    );
    assert!(
        join_out.status.success(),
        "v3 member join failed: stdout={} stderr={}",
        String::from_utf8_lossy(&join_out.stdout),
        String::from_utf8_lossy(&join_out.stderr)
    );
    let member_cfg_path = member_home.join(".oxideswarm").join("rusty-grid.toml");
    let member_cfg_before = fs::read_to_string(&member_cfg_path).expect("read member config");
    assert!(
        member_cfg_before.contains(&addr_a) && member_cfg_before.contains("master_key"),
        "expected v3 member config to pin master_key and addr_a, got:\n{member_cfg_before}"
    );
    assert!(
        !member_home
            .join(".oxideswarm")
            .join("cluster.secret")
            .exists(),
        "v3 member must not hold cluster.secret"
    );

    // 2. Start a real secret-authenticated worker pointing at Master A via config file.
    let worker_cfg = worker_home.join("worker.toml");
    fs::write(&worker_cfg, format!("[worker]\nmaster = \"{addr_a}\"\n"))
        .expect("write worker config");
    let _worker = ChildGuard::new(
        "worker",
        base_cmd(&worker_home)
            .args([
                "--config",
                &worker_cfg.display().to_string(),
                "--secret-file",
                &worker_secret.display().to_string(),
                "worker",
                "--name",
                "hand4-worker",
                "--cores",
                "2",
                "--ram-mb",
                "2048",
                "--no-gpu",
                "--no-blender",
                "--sandbox-base-dir",
                &worker_sb.display().to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn worker"),
    );
    wait_for_worker_count(
        &master_a_home,
        &addr_a,
        &secret_a,
        1,
        Duration::from_secs(20),
    );

    // 3. Submit Task 1 (finished + input blob + output blob).
    let in1 = root.path().join("in1.txt");
    fs::write(&in1, "HAND4_IN_BLOB_OK\n").expect("write in1");
    let blob_script = root.path().join("blob_task.cmd");
    write_blob_task_script(&blob_script);
    let mut task1_cmd = base_cmd(&master_a_home);
    task1_cmd
        .args([
            "submit",
            "--master",
            &addr_a,
            "--secret-file",
            &secret_a.display().to_string(),
            "--input",
            &in1.display().to_string(),
            "--output",
            "out.txt",
            "--timeout-secs",
            "60",
            "--json",
        ])
        .args(submit_script_args(&blob_script));
    let task1_out = task1_cmd.output().expect("submit task1");
    let task1_id = parse_submitted_task_id(&task1_out);
    let _ = wait_for_task_result_json(
        &master_a_home,
        &addr_a,
        &secret_a,
        &task1_id,
        None,
        Duration::from_secs(30),
    );

    // 4. Submit Task 3 (queued with input blob, pinned to a tag not present on our worker).
    let in3 = root.path().join("queued_in.txt");
    fs::write(&in3, "HAND4_QUEUED_INPUT_BLOB\n").expect("write in3");
    let echo_queued = root.path().join("queued_task.cmd");
    write_echo_script(&echo_queued, "QUEUED_ONLY");
    let mut task3_cmd = base_cmd(&master_a_home);
    task3_cmd
        .args([
            "submit",
            "--master",
            &addr_a,
            "--secret-file",
            &secret_a.display().to_string(),
            "--input",
            &in3.display().to_string(),
            "--require-tag",
            "hand4-deferred-tag",
            "--json",
        ])
        .args(submit_script_args(&echo_queued));
    let task3_out = task3_cmd.output().expect("submit task3");
    let task3_id = parse_submitted_task_id(&task3_out);

    // 5. Submit Task 2 (running 18s task with `--max-retries 0` — must execute once).
    let marker = root.path().join("task2_marker.log");
    let task2_script = root.path().join("task2_sleep.cmd");
    write_sleep_marker_script(&task2_script, &marker, 18, "HAND4_MAX_RETRIES_ZERO_ONCE");
    let mut task2_cmd = base_cmd(&master_a_home);
    task2_cmd
        .args([
            "submit",
            "--master",
            &addr_a,
            "--secret-file",
            &secret_a.display().to_string(),
            "--max-retries",
            "0",
            "--timeout-secs",
            "120",
            "--json",
        ])
        .args(submit_script_args(&task2_script));
    let task2_out = task2_cmd.output().expect("submit task2");
    let task2_id = parse_submitted_task_id(&task2_out);
    wait_for_file_exists(&marker, Duration::from_secs(20));

    // 6. Move 1: Master A -> Master B (epoch 1).
    let t_move_start = Instant::now();
    let mut give1 = spawn_give_and_read_code(&master_a_home, &state_a, &addr_a, &secret_a);

    let port_file_b = root.path().join("master_b.port");
    let mut master_b = ChildGuard::new(
        "master-b",
        base_cmd(&master_b_home)
            .env("RUSTY_GRID_PORT_FILE", &port_file_b)
            .env("RUSTY_GRID_DASHBOARD_PORT", "0")
            .env("RUSTY_GRID_DISCOVERY_PORT", "0")
            .args([
                "handover",
                "take",
                &give1.code,
                "--state-dir",
                &state_b.display().to_string(),
                "--host",
                &give1.host_hint,
                "--listen",
                "127.0.0.1:0",
                "--secret-file",
                &secret_b.display().to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn take B"),
    );

    let give1_status = give1.child.wait().expect("wait give1");
    let _ = give1.reader_thread.join();
    let give1_out = give1.stdout_lines.lock().unwrap().join("\n");
    assert!(give1_status.success(), "give1 failed:\n{give1_out}");

    let port_b = wait_for_port_file(&port_file_b, Duration::from_secs(20));
    let addr_b = format!("127.0.0.1:{port_b}");
    assert!(master_b.is_alive(), "take must stay alive as master B");
    assert!(master_a.is_alive(), "master A must stay alive as signpost");

    // Wait for worker to register on Master B and log the observed handover duration (no time assert).
    wait_for_worker_count(
        &master_b_home,
        &addr_b,
        &secret_b,
        1,
        Duration::from_secs(20),
    );
    let move1_elapsed = t_move_start.elapsed();
    eprintln!(
        "[handover_e2e] Move 1 (A -> B, epoch 1): worker registered on {addr_b} in {:.2}s",
        move1_elapsed.as_secs_f64()
    );

    // 7. Verify Task 2 (`--max-retries 0`) completed ONCE on Master B!
    let task2_res = wait_for_task_result_json(
        &master_b_home,
        &addr_b,
        &secret_b,
        &task2_id,
        None,
        Duration::from_secs(60),
    );
    assert!(
        task2_res
            .to_string()
            .contains("HAND4_MAX_RETRIES_ZERO_ONCE"),
        "expected task2 output on master B, got: {task2_res}"
    );
    let marker_text = fs::read_to_string(&marker).expect("read task2 marker");
    let marker_runs = marker_text.lines().filter(|l| !l.trim().is_empty()).count();
    assert_eq!(
        marker_runs, 1,
        "max_retries=0 task must run exactly once across handover (marker: {marker_text:?})"
    );

    // 8. Verify Task 1 finished result & output blob survived on Master B!
    let fetched_out_dir = root.path().join("fetched_task1_out");
    fs::create_dir_all(&fetched_out_dir).expect("mkdir fetched_out_dir");
    let _ = wait_for_task_result_json(
        &master_b_home,
        &addr_b,
        &secret_b,
        &task1_id,
        Some(&fetched_out_dir),
        Duration::from_secs(15),
    );
    let fetched_out =
        fs::read_to_string(fetched_out_dir.join("out.txt")).expect("read fetched out.txt");
    assert!(
        fetched_out.contains("HAND4_IN_BLOB_OK") && fetched_out.contains("HAND4_OUT_BLOB_OK"),
        "expected task1 output blob contents on master B, got: {fetched_out:?}"
    );

    // 9. Verify Task 3 stayed Queued on Master B!
    let task3_status_out = base_cmd(&master_b_home)
        .args([
            "status",
            "--master",
            &addr_b,
            "--secret-file",
            &secret_b.display().to_string(),
            "--task-id",
            &task3_id,
            "--json",
        ])
        .output()
        .expect("query task3 status on master B");
    assert!(
        task3_status_out.status.success(),
        "task3 status failed: stderr={}",
        String::from_utf8_lossy(&task3_status_out.stderr)
    );
    let task3_json = String::from_utf8_lossy(&task3_status_out.stdout);
    assert!(
        task3_json.to_ascii_lowercase().contains("queued"),
        "expected task3 to remain queued on master B, got: {task3_json}"
    );

    // 10. Enrolled v3 member (pinned master_key, NO secret) follows signpost & rewrites config!
    let member_status_out = base_cmd(&member_home)
        .args(["status", "--json"])
        .output()
        .expect("run v3 member status against old signpost");
    assert!(
        member_status_out.status.success(),
        "v3 member failed to follow signpost: stdout={} stderr={}",
        String::from_utf8_lossy(&member_status_out.stdout),
        String::from_utf8_lossy(&member_status_out.stderr)
    );
    let member_cfg_after = fs::read_to_string(&member_cfg_path).expect("read updated member cfg");
    assert!(
        member_cfg_after.contains(&addr_b) && member_cfg_after.contains("master_key"),
        "expected v3 member config to update to {addr_b} while keeping master_key, got:\n{member_cfg_after}"
    );

    // 11. `local-host` admin collision guard on Master B (at most one `local-host` entry).
    let members_out = base_cmd(&master_b_home)
        .args([
            "members",
            "list",
            "--master",
            &addr_b,
            "--secret-file",
            &secret_b.display().to_string(),
            "--json",
        ])
        .output()
        .expect("run members list on master B");
    assert!(
        members_out.status.success(),
        "members list failed: stderr={}",
        String::from_utf8_lossy(&members_out.stderr)
    );
    let members_val: serde_json::Value =
        serde_json::from_slice(&members_out.stdout).expect("parse members list --json");
    let local_host_count = members_val
        .as_array()
        .expect("members array")
        .iter()
        .filter(|m| m.get("name").and_then(|n| n.as_str()) == Some("local-host"))
        .count();
    assert!(
        local_host_count <= 1,
        "expected at most one 'local-host' entry after handover, got {local_host_count}: {members_val}"
    );

    // 12. `handover status --json` on A (moved + seen_workers) and B (active + epoch 1).
    let status_a = handover_status_json(&master_a_home, &state_a);
    assert_eq!(status_a.get("role").and_then(|v| v.as_str()), Some("moved"));
    assert_eq!(status_a.get("epoch").and_then(|v| v.as_u64()), Some(1));
    let moved_to = status_a
        .get("moved_to")
        .and_then(|v| v.as_array())
        .expect("moved_to array");
    assert!(
        moved_to.iter().any(|v| v.as_str() == Some(addr_b.as_str())),
        "expected moved_to to contain {addr_b}, got: {status_a}"
    );
    let seen_workers = status_a
        .get("seen_workers")
        .and_then(|v| v.as_array())
        .expect("seen_workers array");
    assert!(
        !seen_workers.is_empty(),
        "expected signpost handover_seen.json to record redirected worker, got: {status_a}"
    );

    let status_b = handover_status_json(&master_b_home, &state_b);
    assert_eq!(
        status_b.get("role").and_then(|v| v.as_str()),
        Some("active")
    );
    assert_eq!(status_b.get("epoch").and_then(|v| v.as_u64()), Some(1));

    // 13. Guard on moved `state_a`: new binary refuses via `handover.json` ("moved"), and an older
    // binary that ignores `handover.json` still fails on `snapshot.bin`'s `0xFFFF_FFFF` header!
    master_a.stop();
    let moved_dir_err =
        TaskStore::open(&state_a).expect_err("TaskStore::open must refuse moved state_a");
    let moved_err_text = moved_dir_err.to_string().to_ascii_lowercase();
    assert!(
        moved_err_text.contains("moved"),
        "expected moved-state refusal on state_a, got: {moved_dir_err}"
    );
    let old_bin_probe = root.path().join("old-bin-probe");
    fs::create_dir_all(&old_bin_probe).expect("mkdir old_bin_probe");
    fs::copy(
        state_a.join("snapshot.bin"),
        old_bin_probe.join("snapshot.bin"),
    )
    .expect("copy moved snapshot.bin");
    let old_bin_err = TaskStore::open(&old_bin_probe)
        .expect_err("older binary without handover.json must refuse 0xFFFF_FFFF snapshot header");
    let err_text = old_bin_err.to_string().to_ascii_lowercase();
    assert!(
        err_text.contains("version")
            || err_text.contains("format")
            || err_text.contains("4294967295"),
        "expected store-format version refusal on moved snapshot.bin, got: {old_bin_err}"
    );

    // 14. Move 2 (B -> C, epoch 2): verify epoch increments and worker follows again!
    let mut give2 = spawn_give_and_read_code(&master_b_home, &state_b, &addr_b, &secret_b);
    let port_file_c = root.path().join("master_c.port");
    let mut master_c = ChildGuard::new(
        "master-c",
        base_cmd(&master_c_home)
            .env("RUSTY_GRID_PORT_FILE", &port_file_c)
            .env("RUSTY_GRID_DASHBOARD_PORT", "0")
            .env("RUSTY_GRID_DISCOVERY_PORT", "0")
            .args([
                "handover",
                "take",
                &give2.code,
                "--state-dir",
                &state_c.display().to_string(),
                "--host",
                &give2.host_hint,
                "--listen",
                "127.0.0.1:0",
                "--secret-file",
                &secret_c.display().to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn take C"),
    );

    let give2_status = give2.child.wait().expect("wait give2");
    let _ = give2.reader_thread.join();
    assert!(
        give2_status.success(),
        "give2 failed:\n{}",
        give2.stdout_lines.lock().unwrap().join("\n")
    );

    let port_c = wait_for_port_file(&port_file_c, Duration::from_secs(20));
    let addr_c = format!("127.0.0.1:{port_c}");
    assert!(master_c.is_alive(), "take must stay alive as master C");
    assert!(
        master_b.is_alive(),
        "master B must stay alive as epoch-2 signpost"
    );
    let status_c = handover_status_json(&master_c_home, &state_c);
    assert_eq!(
        status_c.get("role").and_then(|v| v.as_str()),
        Some("active")
    );
    assert_eq!(status_c.get("epoch").and_then(|v| v.as_u64()), Some(2));

    wait_for_worker_count(
        &master_c_home,
        &addr_c,
        &secret_c,
        1,
        Duration::from_secs(20),
    );
    let echo_c = root.path().join("echo_c.cmd");
    write_echo_script(&echo_c, "HAND4_EPOCH2_OK");
    let mut task_c_cmd = base_cmd(&master_c_home);
    task_c_cmd
        .args([
            "submit",
            "--master",
            &addr_c,
            "--secret-file",
            &secret_c.display().to_string(),
            "--json",
        ])
        .args(submit_script_args(&echo_c));
    let task_c_out = task_c_cmd.output().expect("submit task on master C");
    let task_c_id = parse_submitted_task_id(&task_c_out);
    let task_c_res = wait_for_task_result_json(
        &master_c_home,
        &addr_c,
        &secret_c,
        &task_c_id,
        None,
        Duration::from_secs(30),
    );
    assert!(
        task_c_res.to_string().contains("HAND4_EPOCH2_OK"),
        "expected epoch-2 task output on master C, got: {task_c_res}"
    );

    // 15. `handover retire` on old Master A removes cluster keys/state while preserving `node.key`!
    let node_key_a = master_a_home.join(".oxideswarm").join("node.key");
    assert!(
        node_key_a.is_file(),
        "expected master A's local node.key at {}",
        node_key_a.display()
    );
    let retire_out = run_with_stdin(
        {
            let mut c = base_cmd(&master_a_home);
            c.args([
                "handover",
                "retire",
                "--state-dir",
                &state_a.display().to_string(),
                "--secret-file",
                &secret_a.display().to_string(),
            ]);
            c
        },
        "y\n",
    );
    assert!(
        retire_out.status.success(),
        "handover retire failed: stdout={} stderr={}",
        String::from_utf8_lossy(&retire_out.stdout),
        String::from_utf8_lossy(&retire_out.stderr)
    );
    assert!(!state_a.join("master_noise.key").exists());
    assert!(!state_a.join("members.json").exists());
    assert!(!state_a.join("snapshot.bin").exists());
    assert!(!state_a.join("handover.json").exists());
    assert!(!secret_a.exists());
    assert!(
        node_key_a.is_file(),
        "handover retire MUST preserve this machine's node.key"
    );
}

/// Verifies `0.5.1` worker/client readable signpost sentence + retryability, unauthenticated
/// refusal boundary (wrong secret never learns `[oxs-moved ...]`), and `handover cancel` rules.
#[tokio::test]
async fn handover_e2e_signpost_051_sentence_auth_boundary_and_cancel_rules() {
    let root = tempfile::tempdir().expect("tempdir");
    let giver_home = root.path().join("giver-home");
    let taker_home = root.path().join("taker-home");
    let state_a = root.path().join("state-a");
    let state_b = root.path().join("state-b");
    for d in [&giver_home, &taker_home, &state_a] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let secret = ClusterSecret::generate().expect("secret");
    let secret_a = giver_home.join("cluster.secret");
    let secret_b = taker_home.join("cluster.secret");
    secret.save_file(&secret_a, true).expect("save secret_a");

    let port_file_a = root.path().join("master_a.port");
    let (mut master_a, addr_a) = spawn_master_a(&giver_home, &state_a, &port_file_a, &secret_a);

    let mut give = spawn_give_and_read_code(&giver_home, &state_a, &addr_a, &secret_a);
    let take_out = base_cmd(&taker_home)
        .env("RUSTY_GRID_DASHBOARD_PORT", "0")
        .env("RUSTY_GRID_DISCOVERY_PORT", "0")
        .args([
            "handover",
            "take",
            &give.code,
            "--state-dir",
            &state_b.display().to_string(),
            "--host",
            &give.host_hint,
            "--listen",
            "127.0.0.1:0",
            "--no-start",
            "--secret-file",
            &secret_b.display().to_string(),
        ])
        .output()
        .expect("run handover take --no-start");
    let give_status = give.child.wait().expect("wait give");
    let _ = give.reader_thread.join();
    assert!(give_status.success(), "give failed");
    assert!(
        take_out.status.success(),
        "take --no-start failed: stderr={}",
        String::from_utf8_lossy(&take_out.stderr)
    );
    assert!(master_a.is_alive(), "master A must stay alive as signpost");

    // 1. Authenticated v2 peer receives the exact human-readable 0.5.1 sentence + `[oxs-moved ...]`,
    // and the resulting `RegistrationRejected` error is retryable so a 0.5.1 worker stays alive.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut moved_msg = None;
    while Instant::now() < deadline {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&addr_a)).await
        {
            let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
            if let Ok(Ok(session_key)) = tokio::time::timeout(
                Duration::from_secs(2),
                client_handshake(&mut transport, &secret),
            )
            .await
            {
                transport.enable_encryption(&session_key, EndpointRole::Client);
                if transport
                    .send_msg(&ClientMessage::ClusterStatus)
                    .await
                    .is_ok()
                {
                    if let Ok(Ok(Some(ClientResponse::Error { message }))) = tokio::time::timeout(
                        Duration::from_secs(2),
                        transport.recv_msg::<ClientResponse>(),
                    )
                    .await
                    {
                        if matches!(
                            parse_handover_notice(&message),
                            Some(HandoverNotice::Moved(_))
                        ) {
                            moved_msg = Some(message);
                            break;
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let msg = moved_msg.expect("signpost did not answer [oxs-moved v1 ...] to authenticated peer");
    assert!(
        msg.contains("This master moved to ")
            && msg.contains("Start this machine with --master ")
            && msg.contains("[oxs-moved v1 epoch=1 "),
        "signpost message must contain 0.5.1 human sentence and marker, got: {msg:?}"
    );
    assert!(
        ExponentialBackoff::is_retryable_error(&GridError::RegistrationRejected(msg)),
        "0.5.1 worker must treat signpost rejection as retryable so it stays alive"
    );

    // 2. Wrong-secret peer is rejected at handshake and NEVER receives `[oxs-moved ...]`.
    let wrong_secret = ClusterSecret::generate().expect("wrong secret");
    let stream = TcpStream::connect(&addr_a)
        .await
        .expect("connect signpost with wrong secret");
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let wrong_res = client_handshake(&mut transport, &wrong_secret).await;
    let wrong_err = wrong_res.expect_err("signpost must reject wrong secret");
    assert!(
        !wrong_err.to_string().contains("oxs-moved"),
        "unauthenticated peer must never receive redirect details: {wrong_err}"
    );

    // 3. `handover cancel` removes uncommitted `.incoming-1` staging dir, but refuses committed `state_a`.
    let staged_target = root.path().join("staged-target");
    let incoming_dir = root.path().join("staged-target.incoming-1");
    fs::create_dir_all(&incoming_dir).expect("mkdir incoming_dir");
    let cancel_ok = base_cmd(&taker_home)
        .args([
            "handover",
            "cancel",
            "--state-dir",
            &staged_target.display().to_string(),
        ])
        .output()
        .expect("run handover cancel on staged dir");
    assert!(
        cancel_ok.status.success(),
        "cancel on uncommitted incoming dir should succeed: stderr={}",
        String::from_utf8_lossy(&cancel_ok.stderr)
    );
    assert!(
        !incoming_dir.exists(),
        "handover cancel must remove uncommitted .incoming-1 directory"
    );

    let cancel_committed = base_cmd(&giver_home)
        .args([
            "handover",
            "cancel",
            "--state-dir",
            &state_a.display().to_string(),
        ])
        .output()
        .expect("run handover cancel on moved state_a");
    assert!(
        !cancel_committed.status.success(),
        "cancel must refuse committed role: moved state directory"
    );
    let cancel_err = String::from_utf8_lossy(&cancel_committed.stderr).to_ascii_lowercase();
    assert!(
        cancel_err.contains("retire"),
        "committed cancel refusal should point operator to `handover retire`, got: {cancel_err}"
    );
}
