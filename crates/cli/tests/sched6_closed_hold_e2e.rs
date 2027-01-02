//! End-to-end tests for `SCHED-6` (design 0126): shorter adoption hold after a closed TCP
//! connection (`T4`, `T5`, and `T6` live-worker survival sweep across 2 s / 5 s / 9 s in both
//! "closed" and "no packets" proxy modes).
//!
//! `T4` and `T5` run in CI. The six `T6` sweep tests (30 live runs total) are measurements and
//! therefore marked `#[ignore]`. Run them manually with:
//! `cargo test -p rusty_grid_cli --test sched6_closed_hold_e2e --locked -- --ignored --nocapture`

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusty_grid_core::task::{Task, TaskId, TaskRequirements, TaskSpec};
use rusty_grid_master::queue::TaskState;
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::registry::WorkerStatus;
use rusty_grid_master::scheduler::SchedulerConfig;
use rusty_grid_master::server::{MasterHandle, MasterServer, ServerConfig};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

const WORKER_BIN: &str = env!("CARGO_BIN_EXE_oxideswarm");

const MODE_OPEN: u8 = 0;
const MODE_CLOSED: u8 = 1;
const MODE_NO_PACKETS: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CutMode {
    Closed,
    NoPackets,
}

impl CutMode {
    fn label(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::NoPackets => "no-packets",
        }
    }
}

struct ProxyState {
    mode: AtomicU8,
    cut_gen: AtomicU64,
    changed: Notify,
}

impl ProxyState {
    fn current_mode(&self) -> u8 {
        self.mode.load(Ordering::Acquire)
    }

    fn is_blackholed_for(&self, conn_gen: u64) -> bool {
        self.current_mode() == MODE_NO_PACKETS || conn_gen < self.cut_gen.load(Ordering::Acquire)
    }
}

/// Loopback TCP proxy that can cut a live worker's connection in either:
/// - "closed" mode: immediately closes active TCP sockets (sending FIN/EOF to both sides) and
///   immediately closes any new connections accepted during the cut; or
/// - "no packets" mode: silently drops bytes without FIN/RST (and leaves pre-cut sockets silently
///   black-holed after restore while forwarding fresh reconnect sockets).
struct DualModeTcpProxy {
    listen_addr: SocketAddr,
    state: Arc<ProxyState>,
    accept_task: JoinHandle<()>,
}

impl DualModeTcpProxy {
    async fn start(upstream: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let listen_addr = listener.local_addr()?;
        let state = Arc::new(ProxyState {
            mode: AtomicU8::new(MODE_OPEN),
            cut_gen: AtomicU64::new(0),
            changed: Notify::new(),
        });
        let accept_state = Arc::clone(&state);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&accept_state);
                tokio::spawn(async move {
                    handle_proxy_conn(client, upstream, st).await;
                });
            }
        });
        Ok(Self {
            listen_addr,
            state,
            accept_task,
        })
    }

    fn addr(&self) -> SocketAddr {
        self.listen_addr
    }

    fn cut(&self, mode: CutMode) {
        self.state.cut_gen.fetch_add(1, Ordering::AcqRel);
        let raw = match mode {
            CutMode::Closed => MODE_CLOSED,
            CutMode::NoPackets => MODE_NO_PACKETS,
        };
        self.state.mode.store(raw, Ordering::Release);
        self.state.changed.notify_waiters();
    }

    fn restore(&self) {
        self.state.mode.store(MODE_OPEN, Ordering::Release);
        self.state.changed.notify_waiters();
    }
}

impl Drop for DualModeTcpProxy {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

async fn handle_proxy_conn(
    mut client: TcpStream,
    upstream_addr: SocketAddr,
    state: Arc<ProxyState>,
) {
    let conn_gen = state.cut_gen.load(Ordering::Acquire);
    match state.current_mode() {
        MODE_CLOSED => {
            // Immediately close so the worker sees a closed/reset connection during the outage.
            let _ = client.shutdown().await;
            return;
        }
        MODE_NO_PACKETS => {
            // Hold new dials open and silent until restored (or closed by client).
            let mut sink = [0u8; 4096];
            while state.current_mode() == MODE_NO_PACKETS {
                let notified = state.changed.notified();
                if state.current_mode() != MODE_NO_PACKETS {
                    break;
                }
                tokio::select! {
                    _ = notified => {}
                    res = client.read(&mut sink) => {
                        match res {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {}
                        }
                    }
                }
            }
            if state.current_mode() == MODE_CLOSED
                || conn_gen < state.cut_gen.load(Ordering::Acquire)
            {
                return;
            }
        }
        _ => {}
    }

    let Ok(upstream) = TcpStream::connect(upstream_addr).await else {
        return;
    };
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);

    let (c_read, c_write) = client.into_split();
    let (u_read, u_write) = upstream.into_split();

    let st_a = Arc::clone(&state);
    let st_b = Arc::clone(&state);
    let c2u = tokio::spawn(relay_half(c_read, u_write, conn_gen, st_a));
    let u2c = tokio::spawn(relay_half(u_read, c_write, conn_gen, st_b));

    let _ = tokio::join!(c2u, u2c);
}

async fn relay_half(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    conn_gen: u64,
    state: Arc<ProxyState>,
) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        let notified = state.changed.notified();
        // If a closed cut occurred for this connection, shut down immediately so both peers see FIN.
        if state.current_mode() == MODE_CLOSED && conn_gen < state.cut_gen.load(Ordering::Acquire) {
            let _ = writer.shutdown().await;
            break;
        }
        tokio::select! {
            _ = notified => {
                if state.current_mode() == MODE_CLOSED && conn_gen < state.cut_gen.load(Ordering::Acquire) {
                    let _ = writer.shutdown().await;
                    break;
                }
            }
            res = reader.read(&mut buf) => {
                match res {
                    Ok(0) => {
                        if !state.is_blackholed_for(conn_gen) || state.current_mode() == MODE_CLOSED {
                            let _ = writer.shutdown().await;
                            break;
                        }
                        // Pre-cut black-holed connection: hold peer half open without FIN.
                        loop {
                            let n2 = state.changed.notified();
                            if state.current_mode() == MODE_CLOSED {
                                let _ = writer.shutdown().await;
                                return;
                            }
                            n2.await;
                        }
                    }
                    Ok(n) => {
                        if state.current_mode() == MODE_CLOSED && conn_gen < state.cut_gen.load(Ordering::Acquire) {
                            let _ = writer.shutdown().await;
                            break;
                        }
                        if state.is_blackholed_for(conn_gen) {
                            continue;
                        }
                        if writer.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        if !state.is_blackholed_for(conn_gen) || state.current_mode() == MODE_CLOSED {
                            let _ = writer.shutdown().await;
                        }
                        break;
                    }
                }
            }
        }
    }
}

struct SpawnedWorker {
    child: Child,
    log_path: PathBuf,
}

impl SpawnedWorker {
    fn spawn(home: &Path, master_addr: &str, name: &str) -> Self {
        let worker_home = home.join(format!("home-{name}"));
        let sandbox_dir = home.join(format!("sandbox-{name}"));
        fs::create_dir_all(&worker_home).expect("create worker home");
        let log_path = home.join(format!("worker-{name}.log"));
        let out = fs::File::create(&log_path).expect("create worker log");
        let err = out.try_clone().expect("clone worker log handle");

        let mut cmd = Command::new(WORKER_BIN);
        cmd.env("HOME", &worker_home)
            .env("USERPROFILE", &worker_home)
            .env("LOCALAPPDATA", &worker_home)
            .env("OXIDESWARM_HOME", &worker_home)
            .current_dir(&worker_home)
            .env_remove("OXIDESWARM_SECRET")
            .env_remove("OXIDESWARM_SECRET_FILE")
            .env_remove("RUSTY_GRID_CONFIG")
            .env_remove("RUSTY_GRID_MASTER")
            .env_remove("RUSTY_GRID_MASTER_ADDR")
            .env_remove("RUSTY_GRID_WIRE_CODEC")
            .env("RUSTY_GRID_DISABLE_DISCOVERY", "1")
            .env("RUSTY_GRID_NO_BATTERY", "1")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .args([
                "worker",
                "--master",
                master_addr,
                "--name",
                name,
                "--cores",
                "1",
                "--no-gpu",
                "--isolation",
                "off",
                "--no-portal",
            ])
            .arg("--sandbox-base-dir")
            .arg(&sandbox_dir);

        let child = cmd.spawn().expect("spawn oxideswarm worker");
        Self { child, log_path }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for SpawnedWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn marker_sleep_task(started_file: &Path, done_file: &Path, sleep_secs: u64) -> Task {
    #[cfg(unix)]
    let spec = {
        let script = format!(
            "echo started >> \"{started}\"; sleep {sleep_secs}; echo done >> \"{done}\"; echo survived",
            started = started_file.display(),
            done = done_file.display(),
        );
        TaskSpec::new_command("sh", vec!["-c".into(), script])
    };
    #[cfg(windows)]
    let spec = {
        let started_s = started_file.display().to_string().replace('\'', "''");
        let done_s = done_file.display().to_string().replace('\'', "''");
        let script = format!(
            "Add-Content -Path '{started_s}' -Value 'started'; Start-Sleep -Seconds {sleep_secs}; Add-Content -Path '{done_s}' -Value 'done'; Write-Output 'survived'"
        );
        TaskSpec::new_command(
            "powershell",
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ],
        )
    };
    Task::new(spec, TaskRequirements::generic(1, 120))
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

async fn wait_worker_connected(
    master: &MasterHandle,
    name: &str,
    timeout: Duration,
) -> Option<Uuid> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(workers) = master.list_workers().await {
            if let Some(w) = workers.into_iter().find(|w| {
                w.capabilities.name == name
                    && matches!(w.status, WorkerStatus::Connected | WorkerStatus::Busy)
            }) {
                return Some(w.worker_id);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_task_terminal(
    master: &MasterHandle,
    tid: &TaskId,
    timeout: Duration,
) -> Option<TaskState> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(info) = master.queue().get_task(tid).await {
            if info.state.is_terminal() {
                return Some(info.state);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn spawn_sched6_master() -> MasterHandle {
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
        .with_web_ui(false)
        .with_discovery(false)
        .with_session_resume_hold(Duration::from_secs(30))
        .with_max_retries(3)
        .with_max_failovers(5);
    MasterServer::spawn_with_config(
        cfg,
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn sched6 master")
}

/// SCHED-6 T4 (E2E): a live worker whose TCP connection is closed for 2 s reconnects inside the
/// 12 s short hold, adopts the running task, charges 0 failovers, and runs it exactly once even
/// with a second idle worker online.
#[tokio::test]
async fn sched6_e2e_t4_closed_reconnect_inside_short_hold_adopts_without_failover() {
    let tmp = TempDir::new().unwrap();
    let master = spawn_sched6_master().await;
    let proxy = DualModeTcpProxy::start(master.server_addr()).await.unwrap();

    let _w1 = SpawnedWorker::spawn(tmp.path(), &proxy.addr().to_string(), "t4-w1");
    let w1_id = wait_worker_connected(&master, "t4-w1", Duration::from_secs(20))
        .await
        .expect("t4-w1 connected");

    let started = tmp.path().join("t4-started.log");
    let done = tmp.path().join("t4-done.log");
    let tid = master
        .submit_task(marker_sleep_task(&started, &done, 8))
        .await
        .unwrap();

    let start_deadline = Instant::now() + Duration::from_secs(15);
    while count_lines(&started) == 0 {
        assert!(Instant::now() < start_deadline, "task did not start on w1");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Bring up a second idle worker directly on master before cutting w1 so w2 would immediately
    // steal the task if the hold expired prematurely.
    let _w2 = SpawnedWorker::spawn(tmp.path(), &master.server_addr().to_string(), "t4-w2");
    wait_worker_connected(&master, "t4-w2", Duration::from_secs(20))
        .await
        .expect("t4-w2 connected");

    proxy.cut(CutMode::Closed);
    tokio::time::sleep(Duration::from_secs(2)).await;
    proxy.restore();

    let final_state = wait_task_terminal(&master, &tid, Duration::from_secs(30))
        .await
        .expect("task must reach terminal state");
    assert_eq!(final_state, TaskState::Completed);

    let info = master.queue().get_task(&tid).await.unwrap();
    let res = master.queue().get_result(&tid).await.unwrap();
    assert_eq!(
        res.worker_id, w1_id,
        "first worker must finish the adopted task"
    );
    assert_eq!(info.failover_count, 0, "no failover should be charged");
    assert_eq!(count_lines(&started), 1, "task must have run exactly once");

    let _ = master.shutdown();
}

/// SCHED-6 T5 (E2E): a live worker whose TCP connection stays closed past the 12 s short hold
/// loses the task to the second idle worker, receives `CancelTask` on reconnect, and only one
/// result is recorded.
#[tokio::test]
async fn sched6_e2e_t5_closed_hold_expires_second_worker_finishes_and_first_gets_cancel() {
    let tmp = TempDir::new().unwrap();
    let master = spawn_sched6_master().await;
    let proxy = DualModeTcpProxy::start(master.server_addr()).await.unwrap();

    let w1 = SpawnedWorker::spawn(tmp.path(), &proxy.addr().to_string(), "t5-w1");
    let w1_id = wait_worker_connected(&master, "t5-w1", Duration::from_secs(20))
        .await
        .expect("t5-w1 connected");

    let started = tmp.path().join("t5-started.log");
    let done = tmp.path().join("t5-done.log");
    let tid = master
        .submit_task(marker_sleep_task(&started, &done, 24))
        .await
        .unwrap();

    let start_deadline = Instant::now() + Duration::from_secs(15);
    while count_lines(&started) == 0 {
        assert!(Instant::now() < start_deadline, "task did not start on w1");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let _w2 = SpawnedWorker::spawn(tmp.path(), &master.server_addr().to_string(), "t5-w2");
    let w2_id = wait_worker_connected(&master, "t5-w2", Duration::from_secs(20))
        .await
        .expect("t5-w2 connected");

    let cut_at = Instant::now();
    proxy.cut(CutMode::Closed);

    // Wait until w2 claims the task after CLOSED_CONNECTION_HOLD (T1 already verifies the exact
    // stored deadline; here we verify ordering and print the elapsed time without a tight
    // wall-clock assertion).
    let takeover_deadline = Instant::now() + Duration::from_secs(25);
    let takeover_s = loop {
        if let Some(info) = master.queue().get_task(&tid).await {
            if info.assigned_worker_id == Some(w2_id) {
                break cut_at.elapsed().as_secs_f64();
            }
        }
        assert!(
            Instant::now() < takeover_deadline,
            "second worker did not take over within 25 s of Closed cut (state={:?})",
            master.queue().get_task(&tid).await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    eprintln!("SCHED6_T5 w2 takeover_s={takeover_s:.2}s");

    // Restore proxy so w1 reconnects while w2 is running and receives CancelTask for its stale copy.
    proxy.restore();
    let reconnect_deadline = Instant::now() + Duration::from_secs(20);
    while wait_worker_connected(&master, "t5-w1", Duration::from_millis(200)).await != Some(w1_id) {
        assert!(Instant::now() < reconnect_deadline, "w1 did not reconnect");
    }

    // Give w1 a brief moment to process CancelTask and log it.
    let cancel_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = w1.log();
        if log.contains("CancelTask") || log.contains("cancel") || log.contains("Cancelled") {
            break;
        }
        if Instant::now() >= cancel_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let final_state = wait_task_terminal(&master, &tid, Duration::from_secs(35))
        .await
        .expect("task must complete on w2");
    assert_eq!(final_state, TaskState::Completed);
    let res = master.queue().get_result(&tid).await.unwrap();
    assert_eq!(
        res.worker_id, w2_id,
        "second worker must produce the sole result"
    );
    assert!(res.stdout.contains("survived"));
    let w1_log = w1.log();
    assert!(
        w1_log.contains("cancel") || w1_log.contains("Cancel"),
        "expected returning first worker log to show task cancellation, got:\n{w1_log}"
    );

    let _ = master.shutdown();
}

async fn run_t6_sweep(mode: CutMode, cut_secs: u64, runs: usize) -> usize {
    let mut survived = 0usize;
    let task_sleep_secs = cut_secs + 12;

    for run_idx in 1..=runs {
        let tmp = TempDir::new().unwrap();
        let master = spawn_sched6_master().await;
        let proxy = DualModeTcpProxy::start(master.server_addr()).await.unwrap();

        let w1_name = format!("t6-{}-{}s-r{run_idx}-w1", mode.label(), cut_secs);
        let w2_name = format!("t6-{}-{}s-r{run_idx}-w2", mode.label(), cut_secs);
        let _w1 = SpawnedWorker::spawn(tmp.path(), &proxy.addr().to_string(), &w1_name);
        let w1_id = wait_worker_connected(&master, &w1_name, Duration::from_secs(20))
            .await
            .expect("w1 connected");

        let started = tmp.path().join("started.log");
        let done = tmp.path().join("done.log");
        let tid = master
            .submit_task(marker_sleep_task(&started, &done, task_sleep_secs))
            .await
            .unwrap();

        let start_deadline = Instant::now() + Duration::from_secs(15);
        while count_lines(&started) == 0 {
            assert!(Instant::now() < start_deadline, "task did not start on w1");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let _w2 = SpawnedWorker::spawn(tmp.path(), &master.server_addr().to_string(), &w2_name);
        wait_worker_connected(&master, &w2_name, Duration::from_secs(20))
            .await
            .expect("w2 connected");

        let cut_at = Instant::now();
        proxy.cut(mode);
        tokio::time::sleep(Duration::from_secs(cut_secs)).await;
        proxy.restore();

        let final_state = wait_task_terminal(&master, &tid, Duration::from_secs(60))
            .await
            .expect("T6 task must complete");
        assert_eq!(final_state, TaskState::Completed);

        let info = master.queue().get_task(&tid).await.unwrap();
        let res = master.queue().get_result(&tid).await.unwrap();
        let starts = count_lines(&started);
        let first_survived = res.worker_id == w1_id && info.failover_count == 0 && starts == 1;
        if first_survived {
            survived += 1;
        }
        eprintln!(
            "SCHED6_T6 mode={} cut={}s run={}/{} survived={} winner={} failovers={} starts={} wall={:.2}s",
            mode.label(),
            cut_secs,
            run_idx,
            runs,
            first_survived,
            if res.worker_id == w1_id { "w1" } else { "w2" },
            info.failover_count,
            starts,
            cut_at.elapsed().as_secs_f64(),
        );
        let _ = master.shutdown();
    }

    eprintln!(
        "SCHED6_T6_SUMMARY mode={} cut={}s survived={}/{}",
        mode.label(),
        cut_secs,
        survived,
        runs
    );
    survived
}

#[tokio::test]
#[ignore = "measurement, see design 0126 T6"]
async fn sched6_t6_closed_2s_five_runs() {
    let survived = run_t6_sweep(CutMode::Closed, 2, 5).await;
    assert_eq!(
        survived, 5,
        "2 s closed cut must survive 5/5 within 12 s hold"
    );
}

#[tokio::test]
#[ignore = "measurement, see design 0126 T6"]
async fn sched6_t6_closed_5s_five_runs() {
    let survived = run_t6_sweep(CutMode::Closed, 5, 5).await;
    assert_eq!(
        survived, 5,
        "5 s closed cut must survive 5/5 within 12 s hold"
    );
}

#[tokio::test]
#[ignore = "measurement, see design 0126 T6"]
async fn sched6_t6_closed_9s_five_runs() {
    let survived = run_t6_sweep(CutMode::Closed, 9, 5).await;
    assert_eq!(
        survived, 5,
        "9 s closed cut survived {survived}/5 — per design 0126 D2, if <5/5 report to coordinator to reconsider CLOSED_CONNECTION_HOLD"
    );
}

#[tokio::test]
#[ignore = "measurement, see design 0126 T6"]
async fn sched6_t6_no_packets_2s_five_runs() {
    let survived = run_t6_sweep(CutMode::NoPackets, 2, 5).await;
    assert_eq!(
        survived, 5,
        "2 s no-packets cut must survive 5/5 under Silent 30 s hold"
    );
}

#[tokio::test]
#[ignore = "measurement, see design 0126 T6"]
async fn sched6_t6_no_packets_5s_five_runs() {
    let survived = run_t6_sweep(CutMode::NoPackets, 5, 5).await;
    assert_eq!(
        survived, 5,
        "5 s no-packets cut must survive 5/5 under Silent 30 s hold"
    );
}

#[tokio::test]
#[ignore = "measurement, see design 0126 T6"]
async fn sched6_t6_no_packets_9s_five_runs() {
    let survived = run_t6_sweep(CutMode::NoPackets, 9, 5).await;
    assert_eq!(
        survived, 5,
        "9 s no-packets cut must survive 5/5 under Silent 30 s hold"
    );
}
