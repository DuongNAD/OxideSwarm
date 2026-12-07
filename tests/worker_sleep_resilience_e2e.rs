//! End-to-end worker sleep simulation tests (`PWR-1`, design 0121 D2).
//!
//! Uses [`sleep_sim::BlackHoleTcpProxy`] and [`sleep_sim::ProcessTreeFreezer`] to simulate a
//! laptop worker entering sleep mid-task without touching host power settings or sleeping the
//! machine (Rule `O-R5`). Runs on Linux, macOS, and Windows CI.

#[path = "common/sleep_sim.rs"]
mod sleep_sim;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rusty_grid_core::task::{Task, TaskId, TaskRequirements, TaskSpec};
use rusty_grid_master::queue::TaskState;
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::registry::WorkerStatus;
use rusty_grid_master::scheduler::SchedulerConfig;
use rusty_grid_master::server::{MasterHandle, MasterServer, ServerConfig};
use sleep_sim::{BlackHoleTcpProxy, ProcessTreeFreezer};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

const WORKER_BIN: &str = env!("CARGO_BIN_EXE_oxideswarm");

/// Spawned `oxideswarm worker` subprocess with private home/sandbox; killed on drop.
struct SpawnedWorker {
    child: Child,
    log_path: PathBuf,
    pid: u32,
}

impl SpawnedWorker {
    fn spawn(home: &Path, master_addr: &str, name: &str, heartbeat_secs: u64) -> Self {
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
                "--isolation",
                "off",
                "--no-portal",
                "--heartbeat-interval",
                &heartbeat_secs.to_string(),
            ])
            .arg("--sandbox-base-dir")
            .arg(&sandbox_dir);

        let child = cmd.spawn().expect("spawn oxideswarm worker");
        let pid = child.id();
        Self {
            child,
            log_path,
            pid,
        }
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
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

/// Builds a cross-platform command task that writes `started_file` immediately, ticks `ticks`
/// times (`100 ms` each so wall-clock sleep timers do not finish the task while frozen), appends
/// one line to `done_file`, and prints `"ok"`.
fn cooperative_tick_task(
    started_file: &Path,
    done_file: &Path,
    ticks: u32,
    tags: Vec<String>,
) -> Task {
    #[cfg(unix)]
    let spec = {
        let script = format!(
            "echo started >> \"{started}\"; i=0; while [ $i -lt {ticks} ]; do sleep 0.1; i=$((i+1)); done; echo done >> \"{done}\"; echo ok",
            started = started_file.display(),
            done = done_file.display(),
            ticks = ticks
        );
        TaskSpec::new_command("sh", vec!["-c".into(), script])
    };
    #[cfg(windows)]
    let spec = {
        let started_s = started_file.display().to_string().replace('\'', "''");
        let done_s = done_file.display().to_string().replace('\'', "''");
        let script = format!(
            "Add-Content -Path '{started_s}' -Value 'started'; for ($i = 0; $i -lt {ticks}; $i++) {{ Start-Sleep -Milliseconds 100 }}; Add-Content -Path '{done_s}' -Value 'done'; Write-Output 'ok'"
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
    let mut task = Task::new(spec, TaskRequirements::generic(1, 120));
    task.tags = tags;
    task
}

fn quick_probe_task(label: &str, tags: Vec<String>) -> Task {
    #[cfg(unix)]
    let spec = TaskSpec::new_command("sh", vec!["-c".into(), format!("echo {label}")]);
    #[cfg(windows)]
    let spec = TaskSpec::new_command("cmd", vec!["/C".into(), format!("echo {label}")]);
    let mut task = Task::new(spec, TaskRequirements::generic(1, 30));
    task.tags = tags;
    task
}

async fn wait_until<F, Fut>(timeout: Duration, mut pred: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    pred().await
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

async fn spawn_sleep_test_master(
    heartbeat_secs: u64,
    reaper_timeout_secs: u64,
    session_resume_hold_secs: u64,
) -> MasterHandle {
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
        .with_web_ui(false)
        .with_discovery(false)
        .with_heartbeat_interval(heartbeat_secs)
        .with_session_resume_hold(Duration::from_secs(session_resume_hold_secs))
        .with_max_retries(3)
        .with_max_failovers(5);
    MasterServer::spawn_with_config(
        cfg,
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::new(
            Duration::from_millis(500),
            Duration::from_secs(reaper_timeout_secs),
        ),
    )
    .await
    .expect("spawn master")
}

// ---------------------------------------------------------------------------
// Harness self-tests (`BlackHoleTcpProxy` + `ProcessTreeFreezer`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pwr1_blackhole_proxy_drops_bytes_without_fin_and_allows_post_thaw_connections() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let echo = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = upstream.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 || sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let proxy = BlackHoleTcpProxy::start(upstream_addr).await.unwrap();

    // 1. Live forwarding works before freeze.
    let mut pre = TcpStream::connect(proxy.addr()).await.unwrap();
    pre.write_all(b"ping").await.unwrap();
    let mut reply = [0u8; 4];
    pre.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ping");

    // 2. While frozen, bytes are silently dropped with NO FIN/RST.
    proxy.freeze();
    pre.write_all(b"lost").await.unwrap();
    let mut silence_buf = [0u8; 4];
    let read_during_freeze =
        tokio::time::timeout(Duration::from_millis(250), pre.read(&mut silence_buf)).await;
    assert!(
        read_during_freeze.is_err(),
        "frozen black-hole proxy must neither reply nor send FIN/RST, got {read_during_freeze:?}"
    );

    // 3. After thaw (default drop_existing_on_thaw = true), pre-sleep socket stays silent while a
    //    fresh post-thaw connection forwards immediately.
    proxy.thaw();
    pre.write_all(b"dead").await.unwrap();
    let still_dead =
        tokio::time::timeout(Duration::from_millis(200), pre.read(&mut silence_buf)).await;
    assert!(
        still_dead.is_err(),
        "pre-sleep socket must remain black-holed when drop_existing_on_thaw is true"
    );

    let mut post = TcpStream::connect(proxy.addr()).await.unwrap();
    post.write_all(b"wake").await.unwrap();
    post.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"wake");

    echo.abort();
}

#[tokio::test]
async fn pwr1_process_tree_freezer_pauses_child_and_auto_thaws_on_drop() {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct KillOnDrop(Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // Stream ticks over stdout (avoiding Windows file-sharing locks while polling).
    #[cfg(unix)]
    let mut child = KillOnDrop(
        Command::new("sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 40 ]; do echo $i; sleep 0.05; i=$((i+1)); done",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ticker"),
    );
    #[cfg(windows)]
    let mut child = KillOnDrop(
        Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "for ($i = 0; $i -lt 40; $i++) { [Console]::Out.WriteLine($i); [Console]::Out.Flush(); Start-Sleep -Milliseconds 50 }",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ticker"),
    );

    let pid = child.0.id();
    let stdout = child.0.stdout.take().expect("piped stdout");
    let ticks = Arc::new(AtomicUsize::new(0));
    let reader_ticks = Arc::clone(&ticks);
    let reader_thread = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if line.is_err() {
                break;
            }
            reader_ticks.fetch_add(1, Ordering::AcqRel);
        }
    });

    let started = wait_until(Duration::from_secs(10), || async {
        ticks.load(Ordering::Acquire) >= 2
    })
    .await;
    assert!(started, "ticker child never produced initial ticks");

    {
        let frozen = ProcessTreeFreezer::freeze(pid).expect("freeze ticker tree");
        assert!(frozen.frozen_target_count() >= 1);
        // Let any in-flight stdout line drain, then verify zero new ticks arrive while frozen.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let count_at_freeze = ticks.load(Ordering::Acquire);
        tokio::time::sleep(Duration::from_millis(450)).await;
        let count_still_frozen = ticks.load(Ordering::Acquire);
        assert_eq!(
            count_at_freeze, count_still_frozen,
            "frozen child must emit 0 new ticks while suspended"
        );
        // Dropping `frozen` must auto-thaw without explicit `.thaw()` call.
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut resumed = false;
    while Instant::now() < deadline {
        if matches!(child.0.try_wait(), Ok(Some(status)) if status.success()) {
            resumed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(child);
    let _ = reader_thread.join();
    assert!(resumed, "auto-thawed ticker child must finish cleanly");
    let final_lines = ticks.load(Ordering::Acquire);
    assert_eq!(final_lines, 40, "child must resume and finish all 40 ticks");
}

// ---------------------------------------------------------------------------
// End-to-end sleep resilience scenarios (`PWR-1`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pwr1_freeze_with_healthy_peer_fails_over_exact_once_and_rejoins_same_pid() {
    let home = TempDir::new().unwrap();
    let master = spawn_sleep_test_master(1, 2, 2).await;
    let proxy = BlackHoleTcpProxy::start(master.server_addr())
        .await
        .unwrap();

    // Start Worker A behind the black-hole proxy first so it deterministically picks up the task.
    let mut worker_a = SpawnedWorker::spawn(home.path(), &proxy.addr().to_string(), "sleep-a", 1);
    let worker_a_pid = worker_a.pid();
    let worker_a_id = wait_worker_connected(&master, "sleep-a", Duration::from_secs(20))
        .await
        .unwrap_or_else(|| panic!("sleep-a never registered:\n{}", worker_a.log()));

    let started_file = home.path().join("failover_started.log");
    let done_file = home.path().join("failover_done.log");
    let tid = master
        .queue()
        .submit(cooperative_tick_task(&started_file, &done_file, 25, vec![]))
        .await
        .expect("submit task");

    assert!(
        wait_until(Duration::from_secs(15), || async { started_file.exists() }).await,
        "task never started on sleep-a:\n{}",
        worker_a.log()
    );

    // Freeze Worker A + its task tree and black-hole its TCP link.
    proxy.freeze();
    let frozen = ProcessTreeFreezer::freeze(worker_a_pid).expect("freeze sleep-a tree");

    // Bring up healthy peer Worker B directly on the master so it absorbs the failed-over task.
    let worker_b =
        SpawnedWorker::spawn(home.path(), &master.server_addr().to_string(), "peer-b", 1);
    let worker_b_id = wait_worker_connected(&master, "peer-b", Duration::from_secs(20))
        .await
        .unwrap_or_else(|| panic!("peer-b never registered:\n{}", worker_b.log()));

    // Wait for master to reap sleep-a, expire its hold, fail over to peer-b, and complete the task.
    let final_state = wait_task_terminal(&master, &tid, Duration::from_secs(30))
        .await
        .unwrap_or_else(|| {
            panic!(
                "task never completed on peer-b while sleep-a was frozen.\nsleep-a log:\n{}\npeer-b log:\n{}",
                worker_a.log(),
                worker_b.log()
            )
        });
    assert_eq!(final_state, TaskState::Completed);
    let result_before_wake = master
        .queue()
        .get_result(&tid)
        .await
        .expect("result present");
    assert_eq!(result_before_wake.exit_code, 0);
    assert_eq!(result_before_wake.worker_id, worker_b_id);

    // Thaw Worker A and open the proxy for fresh reconnects.
    proxy.thaw();
    frozen.thaw();

    // Worker A must stay the exact same OS PID and rejoin with the same worker UUID.
    assert!(worker_a.is_alive(), "sleep-a must not exit on wake");
    let rejoined_id = wait_worker_connected(&master, "sleep-a", Duration::from_secs(25))
        .await
        .unwrap_or_else(|| panic!("sleep-a did not rejoin after wake:\n{}", worker_a.log()));
    assert_eq!(rejoined_id, worker_a_id, "worker UUID must stay identical");
    assert_eq!(
        worker_a.pid(),
        worker_a_pid,
        "worker PID must stay identical"
    );

    // Verify stale thawed attempt from sleep-a never overwrote peer-b's completed result.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let info_after_wake = master.queue().get_task(&tid).await.expect("task retained");
    assert_eq!(info_after_wake.state, TaskState::Completed);
    assert!(info_after_wake.failover_count >= 1);
    let result_after_wake = master
        .queue()
        .get_result(&tid)
        .await
        .expect("result retained");
    assert_eq!(result_after_wake.worker_id, worker_b_id);
    assert_eq!(result_after_wake.exit_code, 0);

    // Post-wake probe pinned to sleep-a must execute cleanly.
    let probe_id = master
        .queue()
        .submit(quick_probe_task(
            "post-wake-ok",
            vec!["require:worker=sleep-a".into()],
        ))
        .await
        .unwrap();
    let probe_state = wait_task_terminal(&master, &probe_id, Duration::from_secs(20))
        .await
        .unwrap_or_else(|| panic!("post-wake probe stalled:\n{}", worker_a.log()));
    assert_eq!(probe_state, TaskState::Completed);
    let probe_res = master.queue().get_result(&probe_id).await.unwrap();
    assert_eq!(probe_res.exit_code, 0);
    assert_eq!(probe_res.worker_id, worker_a_id);

    let _ = master.shutdown();
}

#[tokio::test]
async fn pwr1_pinned_worker_freeze_past_hold_expiry_readopts_without_sandbox_race() {
    // Reproduces the 2026-12-06 16:43 BUG-53 sleep incident end-to-end:
    // a single pinned worker sleeps strictly longer than `reaper_timeout + session_resume_hold`,
    // leaving its running task Queued on master, then wakes and reconnects with the same PID.
    let home = TempDir::new().unwrap();
    // heartbeat=1s -> dead_after=4s; hold=10s -> worker effective_resume_grace = 10 - 4 - 3 = 3s
    let master = spawn_sleep_test_master(1, 2, 10).await;
    let proxy = BlackHoleTcpProxy::start(master.server_addr())
        .await
        .unwrap();

    let mut worker = SpawnedWorker::spawn(home.path(), &proxy.addr().to_string(), "pinned-w1", 1);
    let worker_pid = worker.pid();
    let worker_id = wait_worker_connected(&master, "pinned-w1", Duration::from_secs(20))
        .await
        .unwrap_or_else(|| panic!("pinned-w1 never registered:\n{}", worker.log()));

    let started_file = home.path().join("pinned_started.log");
    let done_file = home.path().join("pinned_done.log");
    let tid = master
        .queue()
        .submit(cooperative_tick_task(
            &started_file,
            &done_file,
            45,
            vec!["require:worker=pinned-w1".into()],
        ))
        .await
        .expect("submit pinned task");

    assert!(
        wait_until(Duration::from_secs(15), || async { started_file.exists() }).await,
        "pinned task never started:\n{}",
        worker.log()
    );

    proxy.freeze();
    let frozen = ProcessTreeFreezer::freeze(worker_pid).expect("freeze pinned-w1 tree");

    // Wait while frozen until master has both reaped pinned-w1 AND expired the 10s hold
    // (`failover_count >= 1` and `state == Queued`, unassigned).
    let expired_to_queued = wait_until(Duration::from_secs(20), || async {
        master.queue().get_task(&tid).await.is_some_and(|info| {
            info.state == TaskState::Queued
                && info.assigned_worker_id.is_none()
                && info.failover_count >= 1
        })
    })
    .await;
    assert!(
        expired_to_queued,
        "expected task to return to unassigned Queued after hold expiry while frozen; info={:?}",
        master.queue().get_task(&tid).await
    );

    // Wake the worker and allow fresh reconnects.
    proxy.thaw();
    frozen.thaw();

    assert!(worker.is_alive(), "pinned-w1 must remain alive after wake");
    let Some(final_state) = wait_task_terminal(&master, &tid, Duration::from_secs(30)).await else {
        panic!(
            "pinned task never finished after wake; info={:?}\nworker log:\n{}",
            master.queue().get_task(&tid).await,
            worker.log()
        );
    };
    assert_eq!(
        final_state,
        TaskState::Completed,
        "pinned task must NOT fail terminally (BUG-53 regression); result={:?}\nworker log:\n{}",
        master.queue().get_result(&tid).await,
        worker.log()
    );
    let res = master.queue().get_result(&tid).await.unwrap();
    assert_eq!(res.exit_code, 0, "result={res:?}");
    assert_eq!(res.worker_id, worker_id);
    assert!(
        !worker.log().contains("Sandbox directory already exists"),
        "wake must never hit BUG-53 sandbox collision:\n{}",
        worker.log()
    );

    // Verify exact-once completion on disk (1 completion line in `done_file`).
    let done_lines = fs::read_to_string(&done_file)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        done_lines, 1,
        "task must complete exactly once on disk, saw {done_lines} completions"
    );

    let rejoined_id = wait_worker_connected(&master, "pinned-w1", Duration::from_secs(10))
        .await
        .expect("pinned-w1 connected");
    assert_eq!(rejoined_id, worker_id);
    assert_eq!(worker.pid(), worker_pid);

    let _ = master.shutdown();
}

#[tokio::test]
async fn pwr1_real_30s_freeze_mid_task_completes_exactly_once_and_rejoins_same_pid() {
    // Runs a real 30-second freeze in CI (or 5 minutes when `OXIDESWARM_PWR_REAL_5MIN=1` is set
    // for extended soak verification) across a full heartbeat timeout + session-resume hold expiry.
    let freeze_secs: u64 = if std::env::var("OXIDESWARM_PWR_REAL_5MIN").as_deref() == Ok("1") {
        300
    } else {
        30
    };
    let home = TempDir::new().unwrap();
    // heartbeat=2s -> dead_after=8s; reaper_timeout=6s; hold=10s -> total expiry ~16s < 30s.
    let master = spawn_sleep_test_master(2, 6, 10).await;
    let proxy = BlackHoleTcpProxy::start(master.server_addr())
        .await
        .unwrap();

    let mut worker_a = SpawnedWorker::spawn(home.path(), &proxy.addr().to_string(), "sleep30-a", 2);
    let worker_a_pid = worker_a.pid();
    let worker_a_id = wait_worker_connected(&master, "sleep30-a", Duration::from_secs(20))
        .await
        .unwrap_or_else(|| panic!("sleep30-a never registered:\n{}", worker_a.log()));

    let started_file = home.path().join("sleep30_started.log");
    let done_file = home.path().join("sleep30_done.log");
    let tid = master
        .queue()
        .submit(cooperative_tick_task(
            &started_file,
            &done_file,
            45,
            vec!["require:worker=sleep30-a".into()],
        ))
        .await
        .expect("submit 30s freeze task");

    assert!(
        wait_until(Duration::from_secs(15), || async { started_file.exists() }).await,
        "task never started on sleep30-a:\n{}",
        worker_a.log()
    );

    proxy.freeze();
    let frozen = ProcessTreeFreezer::freeze(worker_a_pid).expect("freeze sleep30-a tree");
    tokio::time::sleep(Duration::from_secs(freeze_secs)).await;
    proxy.thaw();
    frozen.thaw();

    assert!(
        worker_a.is_alive(),
        "sleep30-a must remain alive after 30s freeze"
    );
    let Some(final_state) = wait_task_terminal(&master, &tid, Duration::from_secs(35)).await else {
        panic!(
            "task never completed after {freeze_secs}s freeze; info={:?}\nlog:\n{}",
            master.queue().get_task(&tid).await,
            worker_a.log()
        );
    };
    assert_eq!(
        final_state,
        TaskState::Completed,
        "result={:?}\nlog:\n{}",
        master.queue().get_result(&tid).await,
        worker_a.log()
    );
    let res = master.queue().get_result(&tid).await.unwrap();
    assert_eq!(res.exit_code, 0, "result={res:?}");
    assert_eq!(res.worker_id, worker_a_id);
    assert!(
        !worker_a.log().contains("Sandbox directory already exists"),
        "30s freeze must not hit sandbox race:\n{}",
        worker_a.log()
    );
    assert_eq!(
        fs::read_to_string(&done_file)
            .unwrap_or_default()
            .lines()
            .count(),
        1,
        "task must complete exactly once on disk"
    );

    let rejoined_id = wait_worker_connected(&master, "sleep30-a", Duration::from_secs(20))
        .await
        .unwrap_or_else(|| panic!("sleep30-a did not rejoin:\n{}", worker_a.log()));
    assert_eq!(rejoined_id, worker_a_id);
    assert_eq!(worker_a.pid(), worker_a_pid);

    let _ = master.shutdown();
}
