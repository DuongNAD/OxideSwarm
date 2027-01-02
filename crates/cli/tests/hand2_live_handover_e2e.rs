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

    let mut give = spawn_give_and_read_code(&cluster);

    let mut take_child = base_cmd(&cluster.taker_home)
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
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn oxideswarm handover take with closed advertise-addr");

    let give_status = give.child.wait().expect("wait for give");
    let _ = give.reader_thread.join();
    let take_status = take_child.wait().expect("wait for take");

    assert!(
        !give_status.success(),
        "give must fail step 5 when taker's advertised port is closed"
    );
    assert!(
        !take_status.success(),
        "take must fail when giver aborts at step 5"
    );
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

    // Verify transferred TOML config records auth/p2p settings and zero file paths from old host.
    let cfg_text = fs::read_to_string(taker_home.join(".oxideswarm").join("rusty-grid.toml"))
        .expect("read taker rusty-grid.toml");
    assert!(cfg_text.contains("auth = \"members\""), "cfg={cfg_text}");
    assert!(cfg_text.contains("p2p = true"), "cfg={cfg_text}");
    assert!(!cfg_text.contains("state_dir"), "cfg={cfg_text}");
    assert!(!cfg_text.contains("p2p_ticket_file"), "cfg={cfg_text}");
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
