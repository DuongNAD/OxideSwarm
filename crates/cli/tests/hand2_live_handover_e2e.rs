//! Real-binary end-to-end handover verification (design 0127 D1–D7, `HAND-2` + `HAND-3`).
//!
//! Spawns the actual `oxideswarm` executable in isolated temporary homes with a real worker
//! executing a 20-second task and no manual restart commands:
//! - `(a)` Happy path: `give` + `take` in-process new master + automatic signpost on the old
//!   master process; task finishes once on the new master; old port answers `[oxs-moved ...]`.
//! - `(b)` Closed taker port: `give` stops old master, step-5 probe to `--advertise-addr` fails,
//!   old master automatically resumes itself, and the 20-second task finishes once on old master.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::handover::{parse_handover_notice, HandoverNotice};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, MessageTransport, WireCodec,
};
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

    fn kill_and_wait(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.is_alive() {
            eprintln!("[hand2_live_e2e] stopping child '{}'", self.name);
        }
        self.kill_and_wait();
    }
}

fn base_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(oxideswarm_bin());
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
        .env("RUSTY_GRID_NO_BATTERY", "1")
        .env("RUSTY_GRID_HANDOVER_BIND_HOST", "127.0.0.1")
        .env("RUSTY_GRID_HANDOVER_UDP_PORT", "0");
    cmd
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

fn wait_for_worker_connected(
    home: &Path,
    master_addr: &str,
    secret_file: &Path,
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
                if workers >= 1 {
                    return;
                }
            }
        }
        thread::sleep(Duration::from_millis(150));
    }
    panic!("worker did not connect to {master_addr} within {timeout:?}");
}

fn write_20s_task_script(script_path: &Path, marker: &Path, done_token: &str) {
    #[cfg(unix)]
    let script = format!(
        "echo start >> '{}'\nsleep 20\necho {done_token}\n",
        marker.display()
    );
    #[cfg(windows)]
    let script = format!(
        "@echo off\r\necho start>>\"{}\"\r\nping -n 21 127.0.0.1 >nul\r\necho {done_token}\r\n",
        marker.display()
    );
    fs::write(script_path, script).expect("write 20s task script");
}

fn submit_script_task(
    home: &Path,
    master_addr: &str,
    secret_file: &Path,
    script_path: &Path,
) -> String {
    let out = base_cmd(home)
        .args([
            "submit",
            "--master",
            master_addr,
            "--secret-file",
            &secret_file.display().to_string(),
            "--type",
            "shell",
            "--script-file",
            &script_path.display().to_string(),
            "--timeout-secs",
            "120",
            "--json",
        ])
        .output()
        .expect("run oxideswarm submit");
    assert!(
        out.status.success(),
        "submit failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse submit --json output");
    val.get("task_id")
        .and_then(|v| v.as_str())
        .expect("task_id in submit output")
        .to_string()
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
        "timed out waiting for marker file {} after {:?}",
        path.display(),
        timeout
    );
}

struct LiveCluster {
    _root: tempfile::TempDir,
    giver_home: PathBuf,
    taker_home: PathBuf,
    worker_home: PathBuf,
    giver_state: PathBuf,
    taker_state: PathBuf,
    giver_secret: PathBuf,
    taker_secret: PathBuf,
    worker_cfg: PathBuf,
    old_addr: String,
    secret: ClusterSecret,
    old_master: ChildGuard,
    _worker: ChildGuard,
}

fn start_live_cluster() -> LiveCluster {
    let root = tempfile::tempdir().expect("tempdir");
    let giver_home = root.path().join("giver-home");
    let taker_home = root.path().join("taker-home");
    let worker_home = root.path().join("worker-home");
    let giver_state = root.path().join("giver-state");
    let taker_state = root.path().join("taker-state");
    let worker_sb = root.path().join("worker-sb");
    for d in [
        &giver_home,
        &taker_home,
        &worker_home,
        &giver_state,
        &worker_sb,
    ] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let secret = ClusterSecret::generate().expect("secret");
    let giver_secret = giver_home.join("cluster.secret");
    let worker_secret = worker_home.join("cluster.secret");
    let taker_secret = taker_home.join("cluster.secret");
    secret
        .save_file(&giver_secret, true)
        .expect("save giver secret");
    secret
        .save_file(&worker_secret, true)
        .expect("save worker secret");

    let old_port_file = root.path().join("old_master.port");
    let old_master_child = base_cmd(&giver_home)
        .args([
            "master",
            "--state-dir",
            &giver_state.display().to_string(),
            "--listen",
            "127.0.0.1:0",
            "--port-file",
            &old_port_file.display().to_string(),
            "--dashboard-port",
            "0",
            "--discovery-port",
            "0",
            "--reaper-interval",
            "1",
            "--session-resume-hold-secs",
            "60",
            "--secret-file",
            &giver_secret.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn old oxideswarm master");
    let old_master = ChildGuard::new("old-master", old_master_child);
    let old_port = wait_for_port_file(&old_port_file, Duration::from_secs(20));
    let old_addr = format!("127.0.0.1:{old_port}");

    let worker_cfg = worker_home.join("oxideswarm.toml");
    fs::write(&worker_cfg, format!("[worker]\nmaster = \"{old_addr}\"\n"))
        .expect("write worker config");

    let worker_child = base_cmd(&worker_home)
        .args([
            "--config",
            &worker_cfg.display().to_string(),
            "--secret-file",
            &worker_secret.display().to_string(),
            "worker",
            "--name",
            "live-e2e-worker",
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
        .expect("spawn oxideswarm worker");
    let worker = ChildGuard::new("worker", worker_child);

    wait_for_worker_connected(
        &giver_home,
        &old_addr,
        &giver_secret,
        Duration::from_secs(20),
    );

    LiveCluster {
        _root: root,
        giver_home,
        taker_home,
        worker_home,
        giver_state,
        taker_state,
        giver_secret,
        taker_secret,
        worker_cfg,
        old_addr,
        secret,
        old_master,
        _worker: worker,
    }
}

struct SpawnedGive {
    child: Child,
    code: String,
    host_hint: String,
    stdout_lines: Arc<Mutex<Vec<String>>>,
    reader_thread: thread::JoinHandle<()>,
}

fn spawn_give_and_read_code(cluster: &LiveCluster) -> SpawnedGive {
    let mut child = base_cmd(&cluster.giver_home)
        .args([
            "handover",
            "give",
            "--state-dir",
            &cluster.giver_state.display().to_string(),
            "--listen",
            &cluster.old_addr,
            "--host",
            "127.0.0.1",
            "--secret-file",
            &cluster.giver_secret.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oxideswarm handover give");

    // Pre-approve the `[y/N]` prompt on stdin.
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
                    let trimmed = tail.trim_end_matches(')').trim();
                    host_hint = Some(trimmed.to_string());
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

async fn wait_for_old_port_moved_notice(
    old_addr: &str,
    secret: &ClusterSecret,
    expected_epoch: u64,
    timeout: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(old_addr)).await
        {
            let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
            if let Ok(Ok(session_key)) = tokio::time::timeout(
                Duration::from_secs(2),
                client_handshake(&mut transport, secret),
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
                        if let Some(HandoverNotice::Moved(notice)) = parse_handover_notice(&message)
                        {
                            if notice.epoch == expected_epoch {
                                return notice.to;
                            }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("old master port {old_addr} did not answer [oxs-moved v1 epoch={expected_epoch} ...] within {timeout:?}");
}

fn wait_for_task_result_json(
    home: &Path,
    master_addr: &str,
    secret_file: &Path,
    task_id: &str,
    timeout: Duration,
) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let out = base_cmd(home)
            .args([
                "result",
                task_id,
                "--master",
                master_addr,
                "--secret-file",
                &secret_file.display().to_string(),
                "--json",
            ])
            .output()
            .expect("run oxideswarm result");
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
        thread::sleep(Duration::from_millis(300));
    }
    panic!("timed out waiting for task {task_id} result on {master_addr}");
}

fn assert_marker_ran_once(marker: &Path) {
    let text = fs::read_to_string(marker).expect("read marker file");
    let count = text.lines().filter(|l| !l.trim().is_empty()).count();
    assert_eq!(
        count, 1,
        "20s task must execute exactly once across handover (marker content: {text:?})"
    );
}

/// Real-binary scenario (a): live 20s worker task, operator runs ONLY `handover give` and
/// `handover take` (no other command typed). New master starts inside `take`, old master stays
/// alive as the HAND-3 signpost, and the 20s task finishes once on the new master.
#[tokio::test]
async fn hand2_live_binary_happy_path_20s_task_and_automatic_signpost() {
    let mut cluster = start_live_cluster();
    let marker = cluster._root.path().join("happy_marker.log");
    let script = cluster._root.path().join("task_20s_happy.cmd");
    write_20s_task_script(&script, &marker, "HAND2_HAPPY_ONCE");

    let task_id = submit_script_task(
        &cluster.giver_home,
        &cluster.old_addr,
        &cluster.giver_secret,
        &script,
    );
    wait_for_file_exists(&marker, Duration::from_secs(20));

    let mut give = spawn_give_and_read_code(&cluster);

    let new_port_file = cluster._root.path().join("new_master.port");
    let take_child = base_cmd(&cluster.taker_home)
        .env("RUSTY_GRID_PORT_FILE", &new_port_file)
        .env("RUSTY_GRID_DASHBOARD_PORT", "0")
        .env("RUSTY_GRID_DISCOVERY_PORT", "0")
        .args([
            "handover",
            "take",
            &give.code,
            "--state-dir",
            &cluster.taker_state.display().to_string(),
            "--host",
            &give.host_hint,
            "--listen",
            "127.0.0.1:0",
            "--secret-file",
            &cluster.taker_secret.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn oxideswarm handover take");
    let mut take_master = ChildGuard::new("take-new-master", take_child);

    let give_status = give.child.wait().expect("wait for give");
    let _ = give.reader_thread.join();
    let give_out = give.stdout_lines.lock().unwrap().join("\n");
    assert!(give_status.success(), "give failed:\n{give_out}");
    for line in give_out.lines() {
        if line.contains("Handover committed") {
            eprintln!("[hand2_live_e2e happy path] {line}");
        }
    }

    // `take` started the new master in the same process on the proved port!
    let new_port = wait_for_port_file(&new_port_file, Duration::from_secs(20));
    let new_addr = format!("127.0.0.1:{new_port}");
    assert!(
        take_master.is_alive(),
        "take process must remain running as the new master"
    );

    // Old master process stayed alive and transitioned into the HAND-3 signpost!
    assert!(
        cluster.old_master.is_alive(),
        "old master process must stay alive as the handover signpost"
    );
    let moved_to = wait_for_old_port_moved_notice(
        &cluster.old_addr,
        &cluster.secret,
        1,
        Duration::from_secs(15),
    )
    .await;
    assert!(
        moved_to.contains(&new_addr),
        "old port signpost moved_to={moved_to:?} should include new master {new_addr}"
    );

    // The 20s task finishes once on the new master!
    let result_json = wait_for_task_result_json(
        &cluster.taker_home,
        &new_addr,
        &cluster.taker_secret,
        &task_id,
        Duration::from_secs(60),
    );
    let json_text = result_json.to_string();
    assert!(
        json_text.contains("HAND2_HAPPY_ONCE"),
        "expected 20s task output on new master, got: {json_text}"
    );
    assert_marker_ran_once(&marker);

    // Worker updated its config file to the new master address.
    let updated_cfg = fs::read_to_string(&cluster.worker_cfg).expect("read worker config");
    assert!(
        updated_cfg.contains(&new_addr),
        "expected worker config to point to {new_addr}, got:\n{updated_cfg}"
    );
}

/// Real-binary scenario (b): taker advertises a closed port (`--advertise-addr`), so giver fails
/// step 5 verification and aborts before commit. With no extra command typed, the old master
/// process automatically resumes itself and the running 20s task finishes once on the old master.
#[tokio::test]
async fn hand2_live_binary_closed_taker_port_resumes_old_master_and_finishes_20s_task() {
    let mut cluster = start_live_cluster();
    let marker = cluster._root.path().join("rollback_marker.log");
    let script = cluster._root.path().join("task_20s_rollback.cmd");
    write_20s_task_script(&script, &marker, "HAND2_RESUMED_ONCE");

    let task_id = submit_script_task(
        &cluster.giver_home,
        &cluster.old_addr,
        &cluster.giver_secret,
        &script,
    );
    wait_for_file_exists(&marker, Duration::from_secs(20));

    // Reserve and immediately release a loopback port so dialing it fails cleanly (connection refused).
    let unused_listener = TcpListener::bind("127.0.0.1:0").expect("bind unused port");
    let closed_addr: SocketAddr = unused_listener.local_addr().expect("unused local addr");
    drop(unused_listener);

    let give = spawn_give_and_read_code(&cluster);

    let take_out = base_cmd(&cluster.taker_home)
        .env("RUSTY_GRID_DASHBOARD_PORT", "0")
        .env("RUSTY_GRID_DISCOVERY_PORT", "0")
        .args([
            "handover",
            "take",
            &give.code,
            "--state-dir",
            &cluster.taker_state.display().to_string(),
            "--host",
            &give.host_hint,
            "--listen",
            "127.0.0.1:0",
            "--advertise-addr",
            &closed_addr.to_string(),
            "--secret-file",
            &cluster.taker_secret.display().to_string(),
        ])
        .output()
        .expect("run oxideswarm handover take with closed advertise-addr");

    let give_out = give.child.wait_with_output().expect("wait for give");
    let _ = give.reader_thread.join();

    assert!(
        !give_out.status.success(),
        "give must fail step 5 when taker's advertised port is closed"
    );
    assert!(
        !take_out.status.success(),
        "take must fail when giver aborts at step 5"
    );
    let give_stderr = String::from_utf8_lossy(&give_out.stderr);
    let take_stderr = String::from_utf8_lossy(&take_out.stderr);
    let expected_fw = if cfg!(windows) {
        "Windows Defender Firewall"
    } else {
        "its firewall"
    };
    let closed_port_phrase = format!("does not answer on port {}", closed_addr.port());
    for (side, text) in [("give", &give_stderr), ("take", &take_stderr)] {
        assert!(
            !text.contains("Configuration error"),
            "[{side}] stderr must not call a blocked port a Configuration error:\n{text}"
        );
        assert!(
            text.contains(&closed_port_phrase)
                && text.contains("so nothing was moved")
                && text.contains(expected_fw),
            "[{side}] stderr must explain blocked port and firewall:\n{text}"
        );
    }
    assert!(
        !cluster.taker_state.exists(),
        "failed pre-commit handover must not leave an active taker state dir"
    );

    // Old master process stayed alive and resumed automatically without any extra command!
    assert!(
        cluster.old_master.is_alive(),
        "old master process must stay alive and resume automatically after step-5 rollback"
    );

    let result_json = wait_for_task_result_json(
        &cluster.giver_home,
        &cluster.old_addr,
        &cluster.giver_secret,
        &task_id,
        Duration::from_secs(60),
    );
    let json_text = result_json.to_string();
    assert!(
        json_text.contains("HAND2_RESUMED_ONCE"),
        "expected 20s task to finish on resumed old master, got: {json_text}"
    );
    assert_marker_ran_once(&marker);
    let _ = &cluster.worker_home;
}

/// Real-binary scenario (c): old master started with `--auth members --p2p` as CLI flags and NO
/// config file. After `give` + `take`, the new master started inside `take` must preserve BOTH
/// `--auth members` (refusing v2 shared-secret peers) AND `--p2p` (preserving the cluster P2P
/// node identity without copying any file paths).
#[tokio::test]
async fn hand2_live_binary_transfers_cli_flag_auth_members_and_p2p_without_config_file() {
    let root = tempfile::tempdir().expect("tempdir");
    let giver_home = root.path().join("giver-home");
    let taker_home = root.path().join("taker-home");
    let giver_state = root.path().join("giver-state");
    let taker_state = root.path().join("taker-state");
    for d in [&giver_home, &taker_home, &giver_state] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let old_port_file = root.path().join("old_flags.port");
    let mut old_master_child = base_cmd(&giver_home)
        .env("RUSTY_GRID_P2P_MINIMAL", "1")
        .args([
            "master",
            "--state-dir",
            &giver_state.display().to_string(),
            "--listen",
            "127.0.0.1:0",
            "--port-file",
            &old_port_file.display().to_string(),
            "--auth",
            "members",
            "--p2p",
            "--dashboard-port",
            "0",
            "--discovery-port",
            "0",
            "--reaper-interval",
            "1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn old master with --auth members --p2p");
    let old_stdout = old_master_child.stdout.take().expect("old stdout");
    let old_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let old_lines_bg = Arc::clone(&old_lines);
    let _old_reader = thread::spawn(move || {
        let reader = BufReader::new(old_stdout);
        for line in reader.lines().map_while(Result::ok) {
            old_lines_bg.lock().unwrap().push(line);
        }
    });
    let mut old_master = ChildGuard::new("old-flags-master", old_master_child);
    let old_port = wait_for_port_file(&old_port_file, Duration::from_secs(20));
    let old_addr = format!("127.0.0.1:{old_port}");

    // Wait for old master to announce both `--auth members` and P2P ticket on stdout.
    let old_ticket = wait_for_stdout_ticket(&old_lines, Duration::from_secs(15));
    let old_out = old_lines.lock().unwrap().join("\n");
    assert!(
        old_out.contains("members only"),
        "expected old master members-only banner, got:\n{old_out}"
    );

    // Run `give` (no config file, no secret file).
    let mut give_child = base_cmd(&giver_home)
        .args([
            "handover",
            "give",
            "--state-dir",
            &giver_state.display().to_string(),
            "--listen",
            &old_addr,
            "--host",
            "127.0.0.1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn give");
    if let Some(mut stdin) = give_child.stdin.take() {
        stdin.write_all(b"y\n").expect("write y");
        stdin.flush().expect("flush");
    }
    let give_stdout = give_child.stdout.take().expect("give stdout");
    let give_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let give_lines_bg = Arc::clone(&give_lines);
    let give_reader = thread::spawn(move || {
        let reader = BufReader::new(give_stdout);
        for line in reader.lines().map_while(Result::ok) {
            give_lines_bg.lock().unwrap().push(line);
        }
    });

    let (code, host_hint) = wait_for_give_code_and_host(&give_lines, Duration::from_secs(15));

    // Run `take` (no config file, no --auth or --p2p flags; it must inherit both from old master!).
    let new_port_file = root.path().join("new_flags.port");
    let mut take_child = base_cmd(&taker_home)
        .env("RUSTY_GRID_P2P_MINIMAL", "1")
        .env("RUSTY_GRID_PORT_FILE", &new_port_file)
        .args([
            "handover",
            "take",
            &code,
            "--state-dir",
            &taker_state.display().to_string(),
            "--host",
            &host_hint,
            "--listen",
            "127.0.0.1:0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn take");
    let take_stdout = take_child.stdout.take().expect("take stdout");
    let take_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let take_lines_bg = Arc::clone(&take_lines);
    let _take_reader = thread::spawn(move || {
        let reader = BufReader::new(take_stdout);
        for line in reader.lines().map_while(Result::ok) {
            take_lines_bg.lock().unwrap().push(line);
        }
    });
    let mut take_master = ChildGuard::new("take-flags-master", take_child);

    let give_status = give_child.wait().expect("wait give");
    let _ = give_reader.join();
    assert!(
        give_status.success(),
        "give failed:\n{}",
        give_lines.lock().unwrap().join("\n")
    );

    let new_port = wait_for_port_file(&new_port_file, Duration::from_secs(20));
    let new_addr = format!("127.0.0.1:{new_port}");
    assert!(take_master.is_alive(), "take must keep running as master");
    assert!(
        old_master.is_alive(),
        "old master must keep running as signpost"
    );

    // Verify new master reports BOTH `--auth members` AND `--p2p` with the SAME P2P identity!
    let new_ticket = wait_for_stdout_ticket(&take_lines, Duration::from_secs(15));
    let take_out = take_lines.lock().unwrap().join("\n");
    assert!(
        take_out.contains("members only"),
        "new master must inherit --auth members from old master flags, got:\n{take_out}"
    );
    let old_p2p_addr =
        rusty_grid_core::transport::parse_p2p_ticket(&old_ticket).expect("parse old P2P ticket");
    let new_p2p_addr =
        rusty_grid_core::transport::parse_p2p_ticket(&new_ticket).expect("parse new P2P ticket");
    assert_eq!(
        old_p2p_addr.id, new_p2p_addr.id,
        "new master must keep the exact same P2P node identity (master_key.bin)"
    );

    // Verify `--auth members` is actually enforced on the wire: a v2 shared-secret peer MUST fail.
    let bogus_secret = ClusterSecret::generate().expect("bogus secret");
    let stream = TcpStream::connect(&new_addr)
        .await
        .expect("connect new master");
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let v2_res = client_handshake(&mut transport, &bogus_secret).await;
    assert!(
        v2_res.is_err(),
        "new members-only master must reject v2 shared-secret peers"
    );

    // Verify transferred TOML config records auth/p2p settings, taker's own absolute `state_dir`
    // and proved `listen`, and zero file paths from the old host (design 0127 D1, BUG-184).
    let cfg_text = fs::read_to_string(taker_home.join(".oxideswarm").join("rusty-grid.toml"))
        .expect("read taker rusty-grid.toml");
    assert!(cfg_text.contains("auth = \"members\""), "cfg={cfg_text}");
    assert!(cfg_text.contains("p2p = true"), "cfg={cfg_text}");
    assert!(
        cfg_text.contains(&format!("listen = \"{new_addr}\"")),
        "expected taker listen in cfg={cfg_text}"
    );
    assert!(cfg_text.contains("state_dir = "), "cfg={cfg_text}");
    assert!(
        !cfg_text.contains("giver-state"),
        "old machine state_dir must never transfer: cfg={cfg_text}"
    );
    assert!(!cfg_text.contains("p2p_ticket_file"), "cfg={cfg_text}");
}

/// Real-binary BUG-184 verification: after a handover where BOTH old master, `give`, and `take`
/// were started with flags only (no `rusty-grid.toml`), stop both processes (simulating reboot)
/// and start a **plain `oxideswarm master`** (zero flags) in each private home:
/// - On the new machine, plain `oxideswarm master` binds its persisted `listen`, opens its
///   persisted `state_dir`, and serves the old completed and queued tasks (never an empty queue).
/// - On the old machine, plain `oxideswarm master` opens the moved `state_dir` and runs as the
///   handover signpost answering `[oxs-moved v1 epoch=1 to=...]`, never a second empty master.
#[tokio::test]
async fn bug184_plain_master_after_flags_only_handover_loads_tasks_and_runs_signpost() {
    let root = tempfile::tempdir().expect("tempdir");
    let giver_home = root.path().join("giver-home");
    let taker_home = root.path().join("taker-home");
    let worker_home = root.path().join("worker-home");
    let giver_state = root.path().join("giver-state");
    let taker_state = root.path().join("taker-state");
    let worker_sb = root.path().join("worker-sb");
    for d in [
        &giver_home,
        &taker_home,
        &worker_home,
        &giver_state,
        &worker_sb,
    ] {
        fs::create_dir_all(d).expect("mkdir");
    }

    // Store cluster secret at the default `~/.oxideswarm/cluster.secret` inside `giver_home` so
    // neither `master` nor `give`/`take` needs `--secret-file` (100% plain restart afterward).
    let secret = ClusterSecret::generate().expect("secret");
    let giver_secret = giver_home.join(".oxideswarm").join("cluster.secret");
    let worker_secret = worker_home.join(".oxideswarm").join("cluster.secret");
    fs::create_dir_all(giver_secret.parent().unwrap()).expect("mkdir giver .oxideswarm");
    fs::create_dir_all(worker_secret.parent().unwrap()).expect("mkdir worker .oxideswarm");
    secret
        .save_file(&giver_secret, true)
        .expect("save giver default secret");
    secret
        .save_file(&worker_secret, true)
        .expect("save worker default secret");

    // 1. Start old master with FLAGS ONLY (no rusty-grid.toml).
    let old_port_file = root.path().join("bug184_old.port");
    let old_master_child = base_cmd(&giver_home)
        .args([
            "master",
            "--state-dir",
            &giver_state.display().to_string(),
            "--listen",
            "127.0.0.1:0",
            "--port-file",
            &old_port_file.display().to_string(),
            "--dashboard-port",
            "0",
            "--discovery-port",
            "0",
            "--reaper-interval",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn old flags-only master");
    let mut old_master = ChildGuard::new("bug184-old-master", old_master_child);
    let old_port = wait_for_port_file(&old_port_file, Duration::from_secs(20));
    let old_addr = format!("127.0.0.1:{old_port}");

    // Start a worker briefly to complete one task, then stop the worker and submit a second task
    // that stays queued across the handover and reboot.
    let worker_child = base_cmd(&worker_home)
        .args([
            "worker",
            "--master",
            &old_addr,
            "--name",
            "bug184-worker",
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
        .expect("spawn worker");
    let mut worker = ChildGuard::new("bug184-worker", worker_child);
    wait_for_worker_connected(
        &giver_home,
        &old_addr,
        &giver_secret,
        Duration::from_secs(20),
    );

    let fast_script = root.path().join("bug184_done.cmd");
    #[cfg(unix)]
    fs::write(&fast_script, "echo BUG184_PERSISTED_RESULT\n").expect("write fast script");
    #[cfg(windows)]
    fs::write(
        &fast_script,
        "@echo off\r\necho BUG184_PERSISTED_RESULT\r\n",
    )
    .expect("write fast script");

    let completed_task_id = submit_script_task(&giver_home, &old_addr, &giver_secret, &fast_script);
    let pre_res = wait_for_task_result_json(
        &giver_home,
        &old_addr,
        &giver_secret,
        &completed_task_id,
        Duration::from_secs(30),
    );
    assert!(
        pre_res.to_string().contains("BUG184_PERSISTED_RESULT"),
        "expected completed task before move: {pre_res}"
    );
    worker.kill_and_wait();

    // Submit a second task that stays queued (no workers connected).
    let queued_out = base_cmd(&giver_home)
        .args([
            "submit",
            "--master",
            &old_addr,
            "--type",
            "shell",
            "--script-file",
            &fast_script.display().to_string(),
            "--json",
        ])
        .output()
        .expect("submit queued task");
    assert!(
        queued_out.status.success(),
        "submit queued task failed: {}",
        String::from_utf8_lossy(&queued_out.stderr)
    );

    // Neither home has a config file before handover.
    let giver_cfg = giver_home.join(".oxideswarm").join("rusty-grid.toml");
    let taker_cfg = taker_home.join(".oxideswarm").join("rusty-grid.toml");
    assert!(!giver_cfg.exists());
    assert!(!taker_cfg.exists());

    // 2. Run `handover give` WITHOUT `--listen` (matching the HAND-4 short guide) and `handover
    //    take` with FLAGS ONLY (no config file on either side). `give` must learn the running
    //    master's non-8088 bound address (`old_addr`) from `handover.settings.json`, serve
    //    temporary moving/moved replies on it, save it in `rusty-grid.toml`, and print it in the
    //    next-start line.
    let mut give_child = base_cmd(&giver_home)
        .args([
            "handover",
            "give",
            "--state-dir",
            &giver_state.display().to_string(),
            "--host",
            "127.0.0.1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn give without --listen");
    if let Some(mut stdin) = give_child.stdin.take() {
        stdin.write_all(b"y\n").expect("write y");
        stdin.flush().expect("flush");
    }
    let give_stdout = give_child.stdout.take().expect("give stdout");
    let give_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let give_lines_bg = Arc::clone(&give_lines);
    let give_reader = thread::spawn(move || {
        let reader = BufReader::new(give_stdout);
        for line in reader.lines().map_while(Result::ok) {
            give_lines_bg.lock().unwrap().push(line);
        }
    });
    let (code, host_hint) = wait_for_give_code_and_host(&give_lines, Duration::from_secs(15));

    let new_port_file = root.path().join("bug184_new.port");
    let mut take_child = base_cmd(&taker_home)
        .env("RUSTY_GRID_PORT_FILE", &new_port_file)
        .args([
            "handover",
            "take",
            &code,
            "--state-dir",
            &taker_state.display().to_string(),
            "--host",
            &host_hint,
            "--listen",
            "127.0.0.1:0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn take");
    let take_stdout = take_child.stdout.take().expect("take stdout");
    let take_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let take_lines_bg = Arc::clone(&take_lines);
    let _take_reader = thread::spawn(move || {
        let reader = BufReader::new(take_stdout);
        for line in reader.lines().map_while(Result::ok) {
            take_lines_bg.lock().unwrap().push(line);
        }
    });
    let mut take_master = ChildGuard::new("bug184-take-master", take_child);

    let give_status = give_child.wait().expect("wait give");
    let _ = give_reader.join();
    let give_out = give_lines.lock().unwrap().join("\n");
    assert!(give_status.success(), "give failed:\n{give_out}");
    assert!(
        give_out.contains(&format!(
            "For the next start (signpost on {old_addr}), run: oxideswarm master"
        )),
        "give without --listen must print the running master's real address in the next-start line:\n{give_out}"
    );

    let new_port = wait_for_port_file(&new_port_file, Duration::from_secs(20));
    let new_addr = format!("127.0.0.1:{new_port}");
    {
        let take_out = take_lines.lock().unwrap().join("\n");
        assert!(
            take_out.contains("For the next start, run: oxideswarm master"),
            "take must print the next-start command:\n{take_out}"
        );
    }

    // 3. Stop BOTH masters (simulating reboot of both machines).
    take_master.kill_and_wait();
    old_master.kill_and_wait();

    // Verify both machines persisted their own `state_dir` and real non-default `listen` in `rusty-grid.toml`.
    assert!(taker_cfg.is_file(), "taker rusty-grid.toml must be written");
    assert!(giver_cfg.is_file(), "giver rusty-grid.toml must be written");
    let giver_cfg_text = fs::read_to_string(&giver_cfg).expect("read giver rusty-grid.toml");
    assert!(
        giver_cfg_text.contains(&format!("listen = \"{old_addr}\"")),
        "giver without --listen must still persist the running master's listen ({old_addr}):\n{giver_cfg_text}"
    );

    // 4. Start a PLAIN `oxideswarm master` (ZERO flags!) on the NEW machine and verify old tasks.
    let plain_new_child = base_cmd(&taker_home)
        .args(["master"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn plain oxideswarm master on new machine");
    let mut plain_new = ChildGuard::new("bug184-plain-new-master", plain_new_child);

    let taker_secret = taker_home.join(".oxideswarm").join("cluster.secret");
    let after_res = wait_for_task_result_json(
        &taker_home,
        &new_addr,
        &taker_secret,
        &completed_task_id,
        Duration::from_secs(20),
    );
    assert!(
        after_res.to_string().contains("BUG184_PERSISTED_RESULT"),
        "plain `oxideswarm master` on new machine must serve old completed task, got: {after_res}"
    );

    let status_out = base_cmd(&taker_home)
        .args(["status", "--master", &new_addr, "--json"])
        .output()
        .expect("run oxideswarm status against plain restarted new master");
    assert!(
        status_out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("parse status json");
    let pending_count = status_json
        .get("pending_tasks")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total_count = status_json
        .get("total_tasks")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    assert!(
        pending_count >= 1 && total_count >= 2,
        "plain `oxideswarm master` on new machine must keep both old tasks (not an empty queue): {status_json}"
    );
    assert!(plain_new.is_alive());

    // 5. Start a PLAIN `oxideswarm master` (ZERO flags!) on the OLD machine and verify it is a
    //    handover signpost on `old_addr`, NOT a second empty master (G3).
    let mut plain_old_child = base_cmd(&giver_home)
        .args(["master"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn plain oxideswarm master on old machine");
    let plain_old_stdout = plain_old_child.stdout.take().expect("plain old stdout");
    let plain_old_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let plain_old_bg = Arc::clone(&plain_old_lines);
    let _plain_old_reader = thread::spawn(move || {
        let reader = BufReader::new(plain_old_stdout);
        for line in reader.lines().map_while(Result::ok) {
            plain_old_bg.lock().unwrap().push(line);
        }
    });
    let mut plain_old = ChildGuard::new("bug184-plain-old-signpost", plain_old_child);

    let moved_to =
        wait_for_old_port_moved_notice(&old_addr, &secret, 1, Duration::from_secs(20)).await;
    assert!(
        moved_to.contains(&new_addr),
        "plain `oxideswarm master` on old machine must serve signpost pointing to {new_addr}, got {moved_to:?}"
    );
    assert!(plain_old.is_alive());
    let signpost_banner = plain_old_lines.lock().unwrap().join("\n");
    assert!(
        signpost_banner.contains("Running handover signpost"),
        "expected signpost banner from plain `oxideswarm master` on old machine, got:\n{signpost_banner}"
    );
}

fn wait_for_stdout_ticket(lines: &Arc<Mutex<Vec<String>>>, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        {
            let guard = lines.lock().unwrap();
            for line in guard.iter() {
                if let Some(rest) = line.strip_prefix("P2P Connection Ticket:") {
                    let ticket = rest.trim();
                    if !ticket.is_empty() {
                        return ticket.to_string();
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for P2P Connection Ticket in stdout:\n{}",
        lines.lock().unwrap().join("\n")
    );
}

fn wait_for_give_code_and_host(
    lines: &Arc<Mutex<Vec<String>>>,
    timeout: Duration,
) -> (String, String) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut code = None;
        let mut host_hint = None;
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
        if let (Some(c), Some(h)) = (code, host_hint) {
            return (c, h);
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for Handover code / --host in give stdout:\n{}",
        lines.lock().unwrap().join("\n")
    );
}
