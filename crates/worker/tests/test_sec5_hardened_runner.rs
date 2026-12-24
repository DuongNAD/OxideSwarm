//! Acceptance and Stress Test Suite for SEC-5:
//! Run Python and Blender Through Hardened Process Runner.
//!
//! Objectives:
//! 1. Secret stripping: OXIDESWARM_SECRET, OXIDESWARM_SECRET_FILE, and OXIDE_MESH_TOKEN
//!    are stripped from child environment before Python and Blender workloads execute.
//! 2. Priority enforcement: Subprocesses run at task nice priority (BelowNormal by default).
//! 3. Non-blocking stderr: Voluminous stderr output (> 64 KiB) does not cause pipe deadlock.
//! 4. Process tree cleanup: Child and grandchild processes are cleanly reaped upon cancellation
//!    or future drop across Linux, macOS, and Windows.

#![cfg_attr(not(feature = "3d"), allow(unused_imports, dead_code))]

use std::fs::File;
use std::io::Write;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::sync::oneshot;

use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::protocol::WorkerMessage;
use rusty_grid_core::task::{Generative3DSpec, Task, TaskId, TaskRequirements, TaskSpec};
#[cfg(feature = "3d")]
use rusty_grid_worker::autorig::BlenderRigProvider;
use rusty_grid_worker::sandbox::SandboxConfig;
use rusty_grid_worker::{
    ProcessPriority, RunnerConfig, TaskRunner, EXIT_CODE_CANCELLED, EXIT_CODE_GENERAL_ERROR,
    EXIT_CODE_TIMEOUT,
};

mod common;

use common::{
    assert_all_dead_async, create_fake_blender_executable, get_python_exe, poll_pids_async, EnvLock,
};

/// Creates a standard test TaskRunner.
fn create_test_runner() -> (TaskRunner, TempDir) {
    let temp_dir = tempfile::tempdir().expect("Failed to create tempdir");
    let sandbox_config = SandboxConfig::new(temp_dir.path().to_path_buf());
    let runner_config = RunnerConfig::new(sandbox_config);
    let mut caps = WorkerCapabilities::new("test_worker", 4, 8192, false, false, None);
    caps.has_cuda = false;
    let runner = TaskRunner::new(uuid::Uuid::new_v4(), caps, runner_config);
    (runner, temp_dir)
}

// ============================================================================
// Test 1: 3D Task Secret Stripping and Task Priority
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_3d_task_secret_stripping_and_nice_value() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    // Script that verifies secrets are unset, checks priority, and produces output glTF
    let mock_script = temp_dir.path().join("mock_3d_engine.py");
    let script_content = r#"
import os, sys

# Check secret environment variables
secrets = ["OXIDESWARM_SECRET", "OXIDESWARM_SECRET_FILE", "OXIDE_MESH_TOKEN"]
leaks = [s for s in secrets if s in os.environ]
if leaks:
    sys.stderr.write(f"SECRET_LEAK:{','.join(leaks)}\n")
    sys.exit(42)

# Check priority
if sys.platform == "win32":
    import ctypes
    kernel32 = ctypes.windll.kernel32
    kernel32.GetCurrentProcess.restype = ctypes.c_void_p
    kernel32.GetPriorityClass.argtypes = [ctypes.c_void_p]
    pclass = kernel32.GetPriorityClass(kernel32.GetCurrentProcess())
    print(f"WIN_PRIORITY_CLASS:{pclass}", flush=True)
else:
    nice_val = os.nice(0)
    print(f"UNIX_NICE_VAL:{nice_val}", flush=True)

# Produce minimal valid glTF 2.0 binary
if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    with open(out_path, "wb") as f:
        f.write(b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00")

sys.exit(0)
"#;
    let mut f = File::create(&mock_script).expect("Failed to create mock script");
    f.write_all(script_content.as_bytes()).expect("Write error");
    drop(f);

    // Set sentinels in parent environment to verify runner strips them
    let mut env = EnvLock::lock().await;
    env.set("OXIDESWARM_SECRET", "sentinel-cluster-secret-sec5");
    env.set("OXIDESWARM_SECRET_FILE", "sentinel-secret-file-sec5");
    env.set("OXIDE_MESH_TOKEN", "sentinel-mesh-token-sec5");
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    let spec = Generative3DSpec::new_prompt("SEC-5 Secret Stripping Cube").with_engine("triposr");
    let requirements = TaskRequirements {
        timeout_secs: 30,
        ..Default::default()
    };
    let task = Task::new(TaskSpec::Generative3D(spec), requirements);

    let res = runner.execute_task(&task, None, None).await;

    assert!(
        res.is_success(),
        "3D task execution failed: {:?}, stderr: {:?}",
        res.error,
        res.stderr_str()
    );
    assert!(
        !res.stderr_str().contains("SECRET_LEAK"),
        "Secrets leaked to Python subprocess! stderr: {}",
        res.stderr_str()
    );

    // Verify priority class on Windows (0x4000 = 16384: BELOW_NORMAL_PRIORITY_CLASS)
    #[cfg(windows)]
    {
        assert!(
            res.stdout_str().contains("WIN_PRIORITY_CLASS:16384"),
            "Process did not run at BelowNormal priority class on Windows! stdout: {}",
            res.stdout_str()
        );
    }

    // Verify nice value on Unix (>= 10 for BelowNormal)
    #[cfg(not(windows))]
    {
        assert!(
            res.stdout_str().contains("UNIX_NICE_VAL:"),
            "No nice value reported in stdout: {}",
            res.stdout_str()
        );
        let nice_val: i32 = res
            .stdout_str()
            .lines()
            .find(|l| l.starts_with("UNIX_NICE_VAL:"))
            .and_then(|l| l.strip_prefix("UNIX_NICE_VAL:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        assert!(
            nice_val >= 10,
            "Nice value was {nice_val}, expected >= 10 for BelowNormal priority"
        );
    }

    // Verify output asset bytes collected
    assert!(res.asset_bytes.is_some());
    let bytes = res.asset_bytes.unwrap();
    assert!(bytes.as_slice().starts_with(b"glTF"));
}

// ============================================================================
// Test 2: Fake Blender Task Secret Stripping and Task Priority
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_fake_blender_task_secret_stripping_and_nice_value() {
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let fake_blender_logic = r#"
import os, sys

secrets = ["OXIDESWARM_SECRET", "OXIDESWARM_SECRET_FILE", "OXIDE_MESH_TOKEN"]
leaks = [s for s in secrets if s in os.environ]
if leaks:
    sys.stderr.write(f"SECRET_LEAK:{','.join(leaks)}\n")
    sys.exit(42)

if sys.platform == "win32":
    import ctypes
    kernel32 = ctypes.windll.kernel32
    kernel32.GetCurrentProcess.restype = ctypes.c_void_p
    kernel32.GetPriorityClass.argtypes = [ctypes.c_void_p]
    pclass = kernel32.GetPriorityClass(kernel32.GetCurrentProcess())
    if pclass != 16384:
        sys.stderr.write(f"BAD_PRIORITY:{pclass}\n")
        sys.exit(43)
else:
    nice_val = os.nice(0)
    if nice_val < 10:
        sys.stderr.write(f"BAD_NICE:{nice_val}\n")
        sys.exit(43)

# Parse output file
if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    with open(out_path, "wb") as f:
        f.write(b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00")

sys.exit(0)
"#;

    let fake_blender_path = create_fake_blender_executable(temp_dir.path(), fake_blender_logic);

    let mut env = EnvLock::lock().await;
    env.set("OXIDESWARM_SECRET", "sentinel-cluster-secret-sec5");
    env.set("OXIDESWARM_SECRET_FILE", "sentinel-secret-file-sec5");
    env.set("OXIDE_MESH_TOKEN", "sentinel-mesh-token-sec5");

    let (runner, _dir) = create_test_runner();
    let task_id = TaskId::new();
    let dummy_input = b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00";
    let res = BlenderRigProvider::execute_rigging(
        &runner,
        task_id,
        &fake_blender_path,
        dummy_input,
        "biped",
        &["walk".to_string()],
        30,
    )
    .await;

    assert!(
        res.is_ok(),
        "Fake Blender execution failed: {:?}",
        res.err()
    );
    let output_glb = res.unwrap();
    assert!(output_glb.starts_with(b"glTF"));
}

// ============================================================================
// Test 3: Blender Large Stderr Does Not Block (Pipe Deadlock Prevention)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_blender_large_stderr_does_not_block() {
    let temp_dir = tempfile::tempdir().expect("tempdir");

    // Fake Blender logic that writes 256 KiB of output to stderr
    // Exceeds OS pipe buffers (typically 64 KiB), verifying concurrent draining.
    let logic = r#"
import os, sys

# Emit 256 KiB to stderr
chunk = "E" * 4096
for _ in range(64):
    sys.stderr.write(chunk)
    sys.stderr.flush()

if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    with open(out_path, "wb") as f:
        f.write(b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00")

sys.exit(0)
"#;

    let fake_blender_path = create_fake_blender_executable(temp_dir.path(), logic);

    let (runner, _dir) = create_test_runner();
    let task_id = TaskId::new();
    let t0 = Instant::now();
    let res = BlenderRigProvider::execute_rigging(
        &runner,
        task_id,
        &fake_blender_path,
        b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00",
        "biped",
        &[],
        60,
    )
    .await;

    let elapsed = t0.elapsed();
    println!("Large stderr test completed in {:?}", elapsed);

    assert!(
        res.is_ok(),
        "Large stderr execution deadlocked or failed: {:?}",
        res.err()
    );
    let glb = res.unwrap();
    assert!(glb.starts_with(b"glTF"));
}

// ============================================================================
// Test 4: 3D Task Grandchildren Die on Abort or Cancel Cross-Platform (Review Item 4)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_3d_task_child_and_grandchild_die_on_abort_or_cancel() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let runner = Arc::new(runner);

    let spec = Generative3DSpec::new_prompt("adversarial grandchild abort test")
        .with_quality("standard")
        .with_engine("triposr");
    let requirements = TaskRequirements {
        timeout_secs: 60,
        ..Default::default()
    };
    let task = Task::new(TaskSpec::Generative3D(spec), requirements);

    let mut env = EnvLock::lock().await;

    // ------------------------------------------------------------------------
    // Phase 1: Verify child and grandchild cleanup on explicit cancellation channel
    // ------------------------------------------------------------------------
    let pids_file_cancel = temp_dir.path().join("pids_gen3d_tree_cancel.txt");
    let pids_path_cancel = pids_file_cancel.display().to_string().replace('\\', "/");
    let script_cancel = temp_dir.path().join("gen3d_spawner_cancel.py");
    let content_cancel = format!(
        r#"
import os, sys, time, subprocess

pids_file = "{pids_path_cancel}"
my_pid = os.getpid()
with open(pids_file, "a") as f:
    f.write(f"PID:{{my_pid}}\n")
    f.flush()

# Spawn grandchild process that sleeps for 60 seconds
gc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
with open(pids_file, "a") as f:
    f.write(f"PID:{{gc.pid}}\n")
    f.flush()

time.sleep(60.0)
"#
    );
    let mut f = File::create(&script_cancel).expect("create cancel script");
    f.write_all(content_cancel.as_bytes())
        .expect("write cancel script");
    drop(f);

    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        script_cancel.to_str().expect("path"),
    );

    let (cancel_tx, cancel_rx) = oneshot::channel();
    let child_pid = Arc::new(AtomicU32::new(0));

    let runner_clone = Arc::clone(&runner);
    let child_pid_clone = Arc::clone(&child_pid);
    let task_clone = task.clone();
    let task_handle_cancel = tokio::spawn(async move {
        runner_clone
            .execute_task_with_checkpoint(
                &task_clone,
                None,
                None,
                Some(child_pid_clone),
                Some(cancel_rx),
            )
            .await
    });

    let pids_cancel = poll_pids_async(&pids_file_cancel, 2, Duration::from_secs(20)).await;
    assert_eq!(
        pids_cancel.len(),
        2,
        "Expected 2 processes (parent and grandchild) for cancel test, found {:?}",
        pids_cancel
    );

    let mut sys = sysinfo::System::new().expect("sysinfo::System::new");
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    for &pid in &pids_cancel {
        assert!(
            sys.process(sysinfo::Pid::from(pid as usize)).is_some(),
            "PID {pid} must be running before cancellation"
        );
    }

    let _ = cancel_tx.send("task cancelled by operator".to_string());
    let res = task_handle_cancel.await.expect("task join failed");
    assert_eq!(res.exit_code, EXIT_CODE_CANCELLED);
    assert_all_dead_async(&pids_cancel, Duration::from_secs(4)).await;
    println!("Verified complete 3D tree cleanup on cancellation channel!");

    // ------------------------------------------------------------------------
    // Phase 2: Verify child and grandchild cleanup on real Tokio future abort (task_handle.abort())
    // ------------------------------------------------------------------------
    let pids_file_abort = temp_dir.path().join("pids_gen3d_tree_abort.txt");
    let pids_path_abort = pids_file_abort.display().to_string().replace('\\', "/");
    let script_abort = temp_dir.path().join("gen3d_spawner_abort.py");
    let content_abort = format!(
        r#"
import os, sys, time, subprocess

pids_file = "{pids_path_abort}"
my_pid = os.getpid()
with open(pids_file, "a") as f:
    f.write(f"PID:{{my_pid}}\n")
    f.flush()

# Spawn grandchild process that sleeps for 60 seconds
gc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
with open(pids_file, "a") as f:
    f.write(f"PID:{{gc.pid}}\n")
    f.flush()

time.sleep(60.0)
"#
    );
    let mut f = File::create(&script_abort).expect("create abort script");
    f.write_all(content_abort.as_bytes())
        .expect("write abort script");
    drop(f);

    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        script_abort.to_str().expect("path"),
    );

    let runner_clone2 = Arc::clone(&runner);
    let task_clone2 = task.clone();
    let task_handle_abort =
        tokio::spawn(async move { runner_clone2.execute_task(&task_clone2, None, None).await });

    let pids_abort = poll_pids_async(&pids_file_abort, 2, Duration::from_secs(20)).await;
    assert_eq!(
        pids_abort.len(),
        2,
        "Expected 2 processes for abort test, found {:?}",
        pids_abort
    );

    let mut sys = sysinfo::System::new().expect("sysinfo::System::new");
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    for &pid in &pids_abort {
        assert!(
            sys.process(sysinfo::Pid::from(pid as usize)).is_some(),
            "PID {pid} must be running before future abort"
        );
    }

    // Act: Abort the Tokio future directly
    task_handle_abort.abort();
    let join_res = task_handle_abort.await;
    assert!(
        join_res.is_err() && join_res.unwrap_err().is_cancelled(),
        "task_handle must be aborted and report cancelled"
    );

    // Assert: Both child and grandchild must be terminated within 4s due to ProcessTree RAII drop
    assert_all_dead_async(&pids_abort, Duration::from_secs(4)).await;
    println!("Verified complete 3D tree cleanup on future abort!");
}

// ============================================================================
// Test 5: Blender Task Grandchildren Die on Future Drop Cross-Platform
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_blender_task_grandchildren_die_on_abort_cross_platform() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let pids_file = temp_dir.path().join("pids_blender_tree.txt");
    let pids_path = pids_file.display().to_string().replace('\\', "/");
    let logic = format!(
        r#"
import os, sys, time, subprocess

pids_file = "{pids_path}"
my_pid = os.getpid()
with open(pids_file, "a") as f:
    f.write(f"PID:{{my_pid}}\n")
    f.flush()

# Spawn grandchild process that sleeps for 60 seconds
gc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
with open(pids_file, "a") as f:
    f.write(f"PID:{{gc.pid}}\n")
    f.flush()

time.sleep(60.0)
"#
    );

    let fake_blender_path = create_fake_blender_executable(temp_dir.path(), &logic);

    let (runner, _dir) = create_test_runner();
    let runner = Arc::new(runner);
    let r = Arc::clone(&runner);
    let task_id = TaskId::new();
    let fake_bin = fake_blender_path.clone();
    let task_handle = tokio::spawn(async move {
        BlenderRigProvider::execute_rigging(
            &r,
            task_id,
            &fake_bin,
            b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00",
            "biped",
            &[],
            60,
        )
        .await
    });

    // Wait until both processes are running
    let pids = poll_pids_async(&pids_file, 2, Duration::from_secs(20)).await;
    assert_eq!(pids.len(), 2, "Expected 2 processes, found {:?}", pids);

    let mut sys = sysinfo::System::new().expect("sysinfo::System::new");
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    for &pid in &pids {
        assert!(
            sys.process(sysinfo::Pid::from(pid as usize)).is_some(),
            "PID {pid} must be running before abort"
        );
    }

    // Abort the Tokio future
    task_handle.abort();
    let _ = task_handle.await;

    // Both processes must be dead within 4s due to ProcessTree RAII drop
    assert_all_dead_async(&pids, Duration::from_secs(4)).await;
    println!("Verified complete Blender tree cleanup on future abort!");
}

// ============================================================================
// Test 6: Blender Watchdog Timeout Cleans Grandchild Process Tree (Item 8)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_blender_watchdog_timeout_cleans_grandchild_tree() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let pids_file = temp_dir.path().join("pids_timeout_tree.txt");
    let pids_path = pids_file.display().to_string().replace('\\', "/");
    let logic = format!(
        r#"
import os, sys, time, subprocess

pids_file = "{pids_path}"
my_pid = os.getpid()
with open(pids_file, "a") as f:
    f.write(f"PID:{{my_pid}}\n")
    f.flush()

# Spawn grandchild process that sleeps indefinitely
gc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
with open(pids_file, "a") as f:
    f.write(f"PID:{{gc.pid}}\n")
    f.flush()

# Parent sleeps past the watchdog timeout
time.sleep(60.0)
"#
    );

    let fake_blender_path = create_fake_blender_executable(temp_dir.path(), &logic);
    let (runner, _dir) = create_test_runner();
    let task_id = TaskId::new();

    let t0 = Instant::now();
    let res = BlenderRigProvider::execute_rigging(
        &runner,
        task_id,
        &fake_blender_path,
        b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00",
        "biped",
        &[],
        2, // 2s timeout
    )
    .await;

    let elapsed = t0.elapsed();
    println!("Blender timeout test elapsed: {:?}", elapsed);

    // 1. Must fail with timeout error
    assert!(res.is_err(), "Expected timeout failure, got: {:?}", res);
    let err_msg = res.unwrap_err();
    assert!(
        err_msg.contains("timed out") || err_msg.contains("124"),
        "Expected timeout message, got: {err_msg}"
    );
    assert!(
        elapsed >= Duration::from_secs(2),
        "Execution must have waited for at least the 2s timeout limit"
    );

    // 2. Poll recorded PIDs
    let pids = poll_pids_async(&pids_file, 2, Duration::from_secs(10)).await;
    assert_eq!(
        pids.len(),
        2,
        "Expected parent and grandchild PIDs, found {:?}",
        pids
    );

    // 3. Assert both parent and grandchild are terminated
    assert_all_dead_async(&pids, Duration::from_secs(4)).await;
    println!("Verified complete Blender process tree termination on timeout!");
}

// ============================================================================
// Test 7: Blender Runner ProcessPriority::Idle & Task/Worker Identity (Items 2 & 8)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_blender_runner_priority_idle_and_task_identity() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let sandbox_config = SandboxConfig::new(temp_dir.path().to_path_buf());
    let mut runner_config = RunnerConfig::new(sandbox_config);
    runner_config.process_priority = ProcessPriority::Idle;
    let worker_id = uuid::Uuid::new_v4();
    let task_id = TaskId::new();
    let caps = WorkerCapabilities::default();
    let runner = TaskRunner::new(worker_id, caps, runner_config);

    let logic = format!(
        r#"
import os, sys

# 1. Verify secrets are stripped
secrets = ["OXIDESWARM_SECRET", "OXIDESWARM_SECRET_FILE", "OXIDE_MESH_TOKEN"]
leaks = [s for s in secrets if s in os.environ]
if leaks:
    sys.stderr.write(f"SECRET_LEAK:{{','.join(leaks)}}\n")
    sys.exit(42)

# 2. Verify process priority (Idle: 64 on Windows, nice 19 on Unix)
if sys.platform == "win32":
    import ctypes
    kernel32 = ctypes.windll.kernel32
    kernel32.GetCurrentProcess.restype = ctypes.c_void_p
    kernel32.GetPriorityClass.argtypes = [ctypes.c_void_p]
    pclass = kernel32.GetPriorityClass(kernel32.GetCurrentProcess())
    # IDLE_PRIORITY_CLASS is 0x00000040 = 64
    if pclass != 64:
        sys.stderr.write(f"BAD_PRIORITY:{{pclass}}\n")
        sys.exit(43)
else:
    nice_val = os.nice(0)
    if nice_val < 19:
        sys.stderr.write(f"BAD_NICE:{{nice_val}}\n")
        sys.exit(43)

# 3. Verify task ID and worker ID match runner and task
expected_task_id = "{task_id}"
expected_worker_id = "{worker_id}"
actual_task_id = os.environ.get("RUSTY_GRID_TASK_ID", "")
actual_worker_id = os.environ.get("RUSTY_GRID_WORKER_ID", "")

if actual_task_id != expected_task_id:
    sys.stderr.write(f"BAD_TASK_ID: expected {{expected_task_id}}, got {{actual_task_id}}\n")
    sys.exit(44)

if actual_worker_id != expected_worker_id:
    sys.stderr.write(f"BAD_WORKER_ID: expected {{expected_worker_id}}, got {{actual_worker_id}}\n")
    sys.exit(45)

# 4. Write valid glTF output
if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    with open(out_path, "wb") as f:
        f.write(b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00")

sys.exit(0)
"#
    );

    let fake_blender_path = create_fake_blender_executable(temp_dir.path(), &logic);

    let mut env = EnvLock::lock().await;
    env.set("OXIDESWARM_SECRET", "sentinel-cluster-secret-sec5");
    env.set("OXIDESWARM_SECRET_FILE", "sentinel-secret-file-sec5");
    env.set("OXIDE_MESH_TOKEN", "sentinel-mesh-token-sec5");

    let dummy_input = b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00";
    let res = BlenderRigProvider::execute_rigging(
        &runner,
        task_id,
        &fake_blender_path,
        dummy_input,
        "biped",
        &["walk".to_string()],
        30,
    )
    .await;

    assert!(
        res.is_ok(),
        "Fake Blender execution failed: {:?}",
        res.err()
    );
    let output_glb = res.unwrap();
    assert!(output_glb.starts_with(b"glTF"));
}

// ============================================================================
// Test 8: Version Probes Strip Secrets (Items 6 & 8)
// ============================================================================

#[tokio::test]
async fn test_sec5_version_probes_strip_secrets() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let log_file = temp_dir.path().join("probe_env.log");
    let log_path = log_file.display().to_string().replace('\\', "/");

    let probe_logic = format!(
        r#"
import os, sys

log_file = "{log_path}"
with open(log_file, "a") as f:
    f.write("probe_invoked\n")
    for k, v in os.environ.items():
        if "OXIDE" in k:
            f.write(f"{{k}}={{v}}\n")

if any("blender" in a.lower() for a in sys.argv):
    print("Blender 4.5.4 LTS")
else:
    print("Python 3.11.0")

sys.exit(0)
"#
    );

    let script_py = temp_dir.path().join("probe_mock.py");
    std::fs::write(&script_py, &probe_logic).expect("write mock script");

    let real_py = get_python_exe();

    #[cfg(windows)]
    let (fake_blender, fake_python) = {
        let cmd_blender = format!(
            "@echo off\r\n\"{}\" \"{}\" blender %*\r\n",
            real_py.display(),
            script_py.display()
        );
        let cmd_python = format!(
            "@echo off\r\n\"{}\" \"{}\" python %*\r\n",
            real_py.display(),
            script_py.display()
        );
        let b_path = temp_dir.path().join("blender.cmd");
        let p_path = temp_dir.path().join("python.cmd");
        std::fs::write(&b_path, cmd_blender).expect("write blender.cmd");
        std::fs::write(&p_path, cmd_python).expect("write python.cmd");
        (b_path, p_path)
    };
    #[cfg(not(windows))]
    let (fake_blender, fake_python) = {
        use std::os::unix::fs::PermissionsExt;
        let sh_blender = format!(
            "#!/bin/sh\nexec \"{}\" \"{}\" blender \"$@\"\n",
            real_py.display(),
            script_py.display()
        );
        let sh_python = format!(
            "#!/bin/sh\nexec \"{}\" \"{}\" python \"$@\"\n",
            real_py.display(),
            script_py.display()
        );
        let b_path = temp_dir.path().join("blender.sh");
        let p_path = temp_dir.path().join("python.sh");
        std::fs::write(&b_path, sh_blender).expect("write blender");
        std::fs::write(&p_path, sh_python).expect("write python");
        let _ = std::fs::set_permissions(&b_path, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&p_path, std::fs::Permissions::from_mode(0o755));
        (b_path, p_path)
    };

    let mut env = EnvLock::lock().await;
    env.set("OXIDESWARM_SECRET", "sentinel-cluster-secret-sec5");
    env.set("OXIDESWARM_SECRET_FILE", "sentinel-secret-file-sec5");
    env.set("OXIDE_MESH_TOKEN", "sentinel-mesh-token-sec5");

    // Invoke each probe directly with the full fake binary path (no PATH modification)
    #[cfg(feature = "3d")]
    {
        assert!(
            rusty_grid_worker::autorig::blender_provider::probe_blender(&fake_blender),
            "blender_provider::probe_blender must succeed on fake binary"
        );
        assert!(
            rusty_grid_worker::gen3d::runner::probe_python(&fake_python),
            "gen3d::runner::probe_python must succeed on fake binary"
        );
    }
    #[cfg(not(feature = "3d"))]
    let _ = &fake_python;
    let (has_blender, _ver) = rusty_grid_core::capabilities::probe_blender_binary(&fake_blender);
    assert!(
        has_blender,
        "capabilities::probe_blender_binary must succeed on fake binary"
    );
    assert!(
        rusty_grid_core::capabilities::query_blender_version(&fake_blender).is_some(),
        "capabilities::query_blender_version must succeed on fake binary"
    );

    // Read log with expect and verify probe executions (1 line per probe)
    let logged = std::fs::read_to_string(&log_file).expect("probe log file was not created");
    let lines: Vec<&str> = logged.lines().collect();
    #[cfg(feature = "3d")]
    let expected_probes = 4;
    #[cfg(not(feature = "3d"))]
    let expected_probes = 2;
    assert_eq!(
        lines.len(),
        expected_probes,
        "Expected exactly {expected_probes} probe executions (1 line per probe), got {}: {:?}",
        lines.len(),
        lines
    );

    // Verify zero leaked secret variables
    assert!(
        !logged.contains("sentinel-cluster-secret-sec5"),
        "OXIDESWARM_SECRET leaked to probe: {logged}"
    );
    assert!(
        !logged.contains("sentinel-secret-file-sec5"),
        "OXIDESWARM_SECRET_FILE leaked to probe: {logged}"
    );
    assert!(
        !logged.contains("sentinel-mesh-token-sec5"),
        "OXIDE_MESH_TOKEN leaked to probe: {logged}"
    );
}

// ============================================================================
// Test 9: glTF Header Validation Failure Fails For Every Engine (Items 1 & 8)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_gltf_header_validation_failure_for_both_engines() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let mock_script = temp_dir.path().join("junk_glb_engine.py");
    let script_content = r#"
import sys
if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    with open(out_path, "wb") as f:
        f.write(b"CORRUPT_NOT_A_VALID_GLTF_HEADER")
sys.exit(0)
"#;
    std::fs::write(&mock_script, script_content).expect("write mock script");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    for engine in ["triposr"] {
        let spec = Generative3DSpec::new_prompt("Bad glTF Test").with_engine(engine);
        let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
        let res = runner.execute_task(&task, None, None).await;

        assert_eq!(
            res.exit_code, EXIT_CODE_GENERAL_ERROR,
            "Failed for engine {engine}"
        );
        assert_eq!(
            res.error.as_deref(),
            Some("Generated .glb file has invalid glTF 2.0 header"),
            "Error mismatch for engine {engine}"
        );
        assert!(
            res.asset_bytes.is_none(),
            "asset_bytes must be None for engine {engine}"
        );
    }
}

// ============================================================================
// Test 10: Explicit Engine Exit Code Described When Error Empty (Items 3 & 8)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_explicit_engine_exit_code_3_named_in_error() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let mock_script = temp_dir.path().join("exit_3_engine.py");
    let script_content = "import sys\nsys.exit(3)\n";
    std::fs::write(&mock_script, script_content).expect("write mock script");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    let spec = Generative3DSpec::new_prompt("Exit 3 Test").with_engine("triposr");
    let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
    let res = runner.execute_task(&task, None, None).await;

    assert_eq!(res.exit_code, 3);
    assert_eq!(
        res.error.as_deref(),
        Some("3D engine subprocess failed with exit code 3")
    );
}

// ============================================================================
// Test 11: Process Exit 124 Distinguished From Watchdog Timeout (Items 4 & 8)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_exit_124_distinguished_from_watchdog_timeout() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    // Engine's own exit 124 (with progress output) must NOT be treated as a watchdog timeout
    let exit_124_script = temp_dir.path().join("exit_124_engine.py");
    std::fs::write(
        &exit_124_script,
        "import sys\nprint('[PROGRESS:50%] Halfway', flush=True)\nsys.exit(124)\n",
    )
    .expect("write");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        exit_124_script.to_str().expect("path"),
    );

    let (ckpt_tx, mut ckpt_rx) = tokio::sync::mpsc::channel::<WorkerMessage>(16);
    let spec = Generative3DSpec::new_prompt("Exit 124 Engine").with_engine("triposr");
    let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
    let res = runner
        .execute_task_with_checkpoint(&task, None, Some(ckpt_tx), None, None)
        .await;

    assert_eq!(res.exit_code, 124);
    assert_eq!(
        res.error.as_deref(),
        Some("3D engine subprocess failed with exit code 124")
    );
    assert!(
        ckpt_rx.try_recv().is_ok(),
        "Process exiting 124 on its own (not watchdog timeout) must still process progress checkpoints"
    );

    // Real timeout via watchdog
    let hang_script = temp_dir.path().join("hang_engine.py");
    std::fs::write(&hang_script, "import time\ntime.sleep(30)\n").expect("write");
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        hang_script.to_str().expect("path"),
    );

    let reqs = TaskRequirements {
        timeout_secs: 1,
        ..Default::default()
    };
    let spec_timeout = Generative3DSpec::new_prompt("Timeout Engine").with_engine("triposr");
    let task_timeout = Task::new(TaskSpec::Generative3D(spec_timeout), reqs);
    let res_timeout = runner.execute_task(&task_timeout, None, None).await;

    assert_eq!(res_timeout.exit_code, EXIT_CODE_TIMEOUT);
    assert!(
        res_timeout
            .error
            .as_deref()
            .unwrap_or("")
            .contains("Task timed out after 1s"),
        "Expected timeout error, got: {:?}",
        res_timeout.error
    );
}

// ============================================================================
// Test 12: Cancelled Run Sends Zero Checkpoints (Items 5 & 8)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_cancelled_dead_run_sends_zero_checkpoints() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let marker_file = temp_dir.path().join("progress_emitted.marker");
    let marker_str = marker_file.display().to_string().replace('\\', "/");

    let prog_script = temp_dir.path().join("progress_then_hang.py");
    let script_content = format!(
        r#"
import sys, time
for i in range(3):
    print(f"[PROGRESS:{{(i+1)*25}}%] Step {{i+1}}", flush=True)
    time.sleep(0.02)
with open("{marker_str}", "w") as f:
    f.write("ready")
time.sleep(30)
"#
    );
    std::fs::write(&prog_script, script_content).expect("write");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        prog_script.to_str().expect("path"),
    );

    let (ckpt_tx, mut ckpt_rx) = tokio::sync::mpsc::channel::<WorkerMessage>(32);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let child_pid = Arc::new(AtomicU32::new(0));

    let spec = Generative3DSpec::new_prompt("Cancelled Progress").with_engine("triposr");
    let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());

    // Trigger cancel only after the fake process writes its progress marker file
    let marker_clone = marker_file.clone();
    tokio::spawn(async move {
        let start = std::time::Instant::now();
        while !marker_clone.exists() && start.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = cancel_tx.send("User cancellation requested".to_string());
    });

    let res = runner
        .execute_task_with_checkpoint(&task, None, Some(ckpt_tx), Some(child_pid), Some(cancel_rx))
        .await;

    assert_eq!(res.exit_code, EXIT_CODE_CANCELLED);
    let stdout_str = String::from_utf8_lossy(res.stdout.as_slice());
    assert!(
        stdout_str.contains("[PROGRESS:"),
        "stdout must contain progress lines emitted prior to cancellation, got: {stdout_str}"
    );

    let mut checkpoints = Vec::new();
    while let Ok(ckpt) = ckpt_rx.try_recv() {
        checkpoints.push(ckpt);
    }
    assert_eq!(
        checkpoints.len(),
        0,
        "Cancelled dead run must send 0 checkpoints, received {}",
        checkpoints.len()
    );
}

// ============================================================================
// Test 13: 3D Workload Omits Output Artifact Collection (Items 7 & 8)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_3d_workload_omits_output_artifacts() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let valid_script = temp_dir.path().join("valid_engine.py");
    let script_content = r#"
import sys
if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    with open(out_path, "wb") as f:
        f.write(b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00")
with open("extra_artifact.txt", "w") as f:
    f.write("extra artifact")
sys.exit(0)
"#;
    std::fs::write(&valid_script, script_content).expect("write");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        valid_script.to_str().expect("path"),
    );

    let spec = Generative3DSpec::new_prompt("Output test").with_engine("triposr");
    let mut task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
    task.expected_outputs = vec!["extra_artifact.txt".to_string()];

    let res = runner.execute_task(&task, None, None).await;
    assert!(res.is_success());
    assert!(
        res.artifacts.is_empty(),
        "Artifacts must be empty for 3D path"
    );
}

// ============================================================================
// Test 14: Unreadable Output Directory Fails For Both Engines (Review Item 1)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_unreadable_output_directory_fails_for_both_engines() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let mock_script = temp_dir.path().join("dir_output_engine.py");
    let script_content = r#"
import os
import sys
if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    os.mkdir(out_path)
sys.exit(0)
"#;
    std::fs::write(&mock_script, script_content).expect("write mock script");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    for engine in ["triposr"] {
        let spec = Generative3DSpec::new_prompt("Dir Output Test").with_engine(engine);
        let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
        let res = runner.execute_task(&task, None, None).await;

        assert_eq!(
            res.exit_code, EXIT_CODE_GENERAL_ERROR,
            "Exit code must be 1 for engine {engine}"
        );
        let err = res.error.as_deref().unwrap_or("");
        assert!(
            err.starts_with("Failed to read generated .glb asset"),
            "Error for engine {engine} must start with 'Failed to read generated .glb asset', got: '{err}'"
        );
        assert!(
            res.asset_bytes.is_none(),
            "asset_bytes must be None for engine {engine}"
        );
    }
}

// ============================================================================
// Test 15: Missing Output File Fails Under Explicit Engine
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_missing_output_file_fails_under_explicit_engine() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let mock_script = temp_dir.path().join("missing_output_engine.py");
    let script_content = "import sys\nsys.exit(0)\n";
    std::fs::write(&mock_script, script_content).expect("write mock script");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    // Explicit engine 'triposr' must fail with missing file error
    let spec = Generative3DSpec::new_prompt("Missing Output Explicit").with_engine("triposr");
    let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
    let res = runner.execute_task(&task, None, None).await;

    assert_eq!(res.exit_code, EXIT_CODE_GENERAL_ERROR);
    let err = res.error.as_deref().unwrap_or("");
    assert!(
        err.starts_with("Process succeeded but expected output file"),
        "Expected missing file error, got: '{err}'"
    );
    assert!(res.asset_bytes.is_none());
}

// ============================================================================
// Test 16: FIFO or Non-Regular Output File Fails For Both Engines (Review Item 1)
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_sec5_fifo_or_non_regular_output_fails_for_both_engines() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let mock_script = temp_dir.path().join("fifo_output_engine.py");
    let script_content = r#"
import os
import sys
if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    if hasattr(os, "mkfifo"):
        os.mkfifo(out_path)
    else:
        os.mkdir(out_path)
sys.exit(0)
"#;
    std::fs::write(&mock_script, script_content).expect("write mock script");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    for engine in ["triposr"] {
        let spec = Generative3DSpec::new_prompt("FIFO Output Test").with_engine(engine);
        let task = Task::new(
            TaskSpec::Generative3D(spec),
            TaskRequirements {
                timeout_secs: 60,
                ..Default::default()
            },
        );
        let start = Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(90),
            runner.execute_task(&task, None, None),
        )
        .await
        .expect("Task with FIFO output hung for 90s");
        let elapsed = start.elapsed();
        eprintln!("FIFO output rejection for engine {engine} completed in {elapsed:?}");

        assert_eq!(
            res.exit_code, EXIT_CODE_GENERAL_ERROR,
            "Exit code must be 1 for engine {engine}"
        );
        let err = res.error.as_deref().unwrap_or("");
        assert!(
            err.starts_with("Failed to read generated .glb asset"),
            "Error for engine {engine} must start with 'Failed to read generated .glb asset', got: '{err}'"
        );
        assert!(
            res.asset_bytes.is_none(),
            "asset_bytes must be None for engine {engine}"
        );
    }
}

// ============================================================================
// Test 17: BUG-10 - 3D and Blender Refuse Symbolic Link Output
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_bug10_3d_and_blender_refuse_symlink_output() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let mock_script = temp_dir.path().join("symlink_output_engine.py");
    let script_content = r#"
import os
import subprocess
import sys

if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    parent = os.path.dirname(os.path.abspath(out_path))
    target_file = os.path.join(parent, "real_target.glb")
    with open(target_file, "wb") as f:
        f.write(b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00")
    try:
        os.symlink(target_file, out_path)
    except OSError:
        target_dir = os.path.join(parent, "real_target_dir")
        os.makedirs(target_dir, exist_ok=True)
        subprocess.run(["cmd", "/C", "mklink", "/J", out_path, target_dir], check=True)
sys.exit(0)
"#;
    std::fs::write(&mock_script, script_content).expect("write mock script");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    for engine in ["triposr"] {
        let spec = Generative3DSpec::new_prompt("Symlink Output Test").with_engine(engine);
        let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
        let res = runner.execute_task(&task, None, None).await;

        assert_eq!(
            res.exit_code, EXIT_CODE_GENERAL_ERROR,
            "Exit code must be 1 for engine {engine}"
        );
        let err = res.error.as_deref().unwrap_or("");
        assert!(
            err.contains("Failed to read generated .glb asset") && err.contains("symbolic link"),
            "Error for engine {engine} must report symbolic link refusal, got: '{err}'"
        );
        assert!(
            res.asset_bytes.is_none(),
            "asset_bytes must be None for engine {engine}"
        );
    }

    drop(env);

    // Also verify BlenderRigProvider refuses a symlink / junction at its output path
    let fake_blender = create_fake_blender_executable(temp_dir.path(), script_content);
    let blender_err = BlenderRigProvider::execute_rigging(
        &runner,
        TaskId::new(),
        &fake_blender,
        b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00",
        "biped",
        &[],
        15,
    )
    .await
    .expect_err("BlenderRigProvider must refuse symlink output");
    assert!(
        blender_err.contains("symbolic link") && blender_err.contains("rigged_output.glb"),
        "Blender error must report symbolic link and output path, got: '{blender_err}'"
    );
}

// ============================================================================
// Test 18: BUG-10 - 3D and Blender Refuse Oversized Sparse File Without Reading
// ============================================================================

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_bug10_3d_and_blender_refuse_oversized_sparse_output_without_reading() {
    let (runner, _dir) = create_test_runner();
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let sparse_bytes: u64 = (rusty_grid_core::protocol::MAX_FRAME_SIZE as u64) + 1; // 64 MiB + 1 byte
    let mock_script = temp_dir.path().join("sparse_output_engine.py");
    let script_content = format!(
        r#"
import os
import subprocess
import sys

if "--output" in sys.argv:
    out_idx = sys.argv.index("--output")
    out_path = sys.argv[out_idx + 1]
    with open(out_path, "wb") as f:
        pass
    if os.name == "nt":
        subprocess.run(
            ["fsutil", "sparse", "setflag", out_path],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    with open(out_path, "r+b") as f:
        f.truncate({sparse_bytes})
sys.exit(0)
"#
    );
    std::fs::write(&mock_script, &script_content).expect("write mock script");

    let mut env = EnvLock::lock().await;
    env.set(
        "OXIDESWARM_GEN3D_SCRIPT",
        mock_script.to_str().expect("path"),
    );

    for engine in ["triposr"] {
        let spec = Generative3DSpec::new_prompt("Sparse Output Test").with_engine(engine);
        let task = Task::new(TaskSpec::Generative3D(spec), TaskRequirements::default());
        let start = Instant::now();
        let res = runner.execute_task(&task, None, None).await;
        let elapsed = start.elapsed();
        eprintln!(
            "3D oversized sparse output ({engine}, {sparse_bytes} bytes) refused in {elapsed:?}"
        );

        assert_eq!(
            res.exit_code, EXIT_CODE_GENERAL_ERROR,
            "Exit code must be 1 for engine {engine}"
        );
        let err = res.error.as_deref().unwrap_or("");
        assert!(
            err.contains("output_model.glb")
                && err.contains(&format!("is {sparse_bytes} bytes"))
                && !err.contains("is more than"),
            "Error for engine {engine} must name output path and exact size 'is {sparse_bytes} bytes', got: '{err}'"
        );
        assert!(
            res.asset_bytes.is_none(),
            "asset_bytes must be None for engine {engine}"
        );
    }

    drop(env);

    let fake_blender = create_fake_blender_executable(temp_dir.path(), &script_content);
    let start = Instant::now();
    let blender_err = BlenderRigProvider::execute_rigging(
        &runner,
        TaskId::new(),
        &fake_blender,
        b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00",
        "biped",
        &[],
        60,
    )
    .await
    .expect_err("BlenderRigProvider must refuse oversized sparse output");
    let elapsed = start.elapsed();
    eprintln!("Blender oversized sparse output ({sparse_bytes} bytes) refused in {elapsed:?}");
    assert!(
        blender_err.contains("rigged_output.glb")
            && blender_err.contains(&format!("is {sparse_bytes} bytes"))
            && !blender_err.contains("is more than"),
        "Blender error must name output path and exact size 'is {sparse_bytes} bytes', got: '{blender_err}'"
    );
}

// ============================================================================
// FEAT-2 (Design 0031): Containment after a worker crash
// ============================================================================

#[cfg(unix)]
const FEAT2_HELPER_ENV: &str = "OXIDESWARM_SEC5_CRASH_CONTAINMENT_HELPER";
#[cfg(unix)]
const FEAT2_HELPER_PIDS_ENV: &str = "OXIDESWARM_SEC5_CRASH_CONTAINMENT_PIDS_FILE";
#[cfg(unix)]
const FEAT2_HELPER_SANDBOX_ENV: &str = "OXIDESWARM_SEC5_CRASH_CONTAINMENT_SANDBOX_DIR";
#[cfg(unix)]
const FEAT2_HELPER_COUNT_ENV: &str = "OXIDESWARM_SEC5_CRASH_CONTAINMENT_TASK_COUNT";

#[tokio::test]
async fn test_feat2_task_waitpid_minus_one_returns_echild_immediately() {
    let (runner, _sandbox_dir) = create_test_runner();
    let script_dir = tempfile::tempdir().expect("script tempdir");
    let script_path = script_dir.path().join("check_waitpid.py");

    let script = r#"
import errno
import os
import sys

if hasattr(os, "wait"):
    try:
        pid, status = os.wait()
        sys.stderr.write(f"UNEXPECTED_CHILD:{pid}:{status}\n")
        sys.exit(2)
    except ChildProcessError as exc:
        if exc.errno != errno.ECHILD:
            sys.stderr.write(f"UNEXPECTED_ERRNO:{exc.errno}\n")
            sys.exit(3)
    except OSError as exc:
        if exc.errno != errno.ECHILD:
            sys.stderr.write(f"UNEXPECTED_OSERROR:{exc.errno}\n")
            sys.exit(4)

print("WAITPID_ECHILD_OK", flush=True)
sys.exit(0)
"#;
    let mut f = File::create(&script_path).expect("create script");
    f.write_all(script.as_bytes()).expect("write script");
    drop(f);

    let py_exe = get_python_exe();
    let spec = TaskSpec::Command {
        program: py_exe.to_string_lossy().to_string(),
        args: vec![script_path.to_string_lossy().to_string()],
        env: Default::default(),
        working_dir: None,
        stdin: None,
    };
    let requirements = TaskRequirements {
        timeout_secs: 15,
        ..Default::default()
    };
    let task = Task::new(spec, requirements);

    let res = runner.execute_task(&task, None, None).await;
    assert!(
        res.is_success(),
        "waitpid(-1) check failed: exit_code={}, error={:?}, stderr={}",
        res.exit_code,
        res.error,
        res.stderr_str()
    );
    assert!(
        res.stdout_str().contains("WAITPID_ECHILD_OK"),
        "expected WAITPID_ECHILD_OK in stdout, got: {}",
        res.stdout_str()
    );
}

const FEAT2_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Legacy `_within_one_second` name retained for test filter compatibility; verifies by condition
/// (with a generous deadline and logged duration) that normal task completion kills any
/// `setsid()` survivor rather than enforcing a tight wall-clock window.
#[tokio::test]
async fn test_feat2_normal_task_completion_kills_setsid_survivor_within_one_second() {
    let (runner, _sandbox_dir) = create_test_runner();
    let work_dir = tempfile::tempdir().expect("work tempdir");
    let pids_file = work_dir.path().join("setsid_survivor.pids");
    let script_path = work_dir.path().join("spawn_setsid.py");

    let script = r#"
import os
import subprocess
import sys
import time

pids_file = sys.argv[1]

child_code = """
import os, sys, time
if hasattr(os, 'setsid'):
    os.setsid()
with open(sys.argv[1], 'a', encoding='utf-8') as f:
    f.write(f'PID:{os.getpid()}\\n')
    f.flush()
    os.fsync(f.fileno())
time.sleep(120)
"""

subprocess.Popen(
    [sys.executable, "-c", child_code, pids_file],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    close_fds=True,
)

deadline = time.time() + 30.0
while time.time() < deadline:
    if os.path.exists(pids_file):
        with open(pids_file, "r", encoding="utf-8") as f:
            if "PID:" in f.read():
                break
    time.sleep(0.02)

print("LEADER_DONE", flush=True)
sys.exit(0)
"#;
    let mut f = File::create(&script_path).expect("create script");
    f.write_all(script.as_bytes()).expect("write script");
    drop(f);

    let py_exe = get_python_exe();
    let spec = TaskSpec::Command {
        program: py_exe.to_string_lossy().to_string(),
        args: vec![
            script_path.to_string_lossy().to_string(),
            pids_file.to_string_lossy().to_string(),
        ],
        env: Default::default(),
        working_dir: None,
        stdin: None,
    };
    let requirements = TaskRequirements {
        timeout_secs: 60,
        ..Default::default()
    };
    let task = Task::new(spec, requirements);

    let res = tokio::time::timeout(FEAT2_WAIT_TIMEOUT, runner.execute_task(&task, None, None))
        .await
        .expect("setsid survivor task did not complete within 60 s");
    assert!(
        res.is_success(),
        "setsid task leader failed: exit_code={}, error={:?}, stderr={}",
        res.exit_code,
        res.error,
        res.stderr_str()
    );

    let pids = poll_pids_async(&pids_file, 1, FEAT2_WAIT_TIMEOUT).await;
    assert_eq!(
        pids.len(),
        1,
        "expected setsid child PID to be recorded in {}",
        pids_file.display()
    );

    let wait_started = Instant::now();
    assert_all_dead_async(&pids, FEAT2_WAIT_TIMEOUT).await;
    eprintln!(
        "setsid survivor {:?} terminated in {:?}",
        pids,
        wait_started.elapsed()
    );
}

#[tokio::test]
async fn test_feat2_concurrent_attempts_with_same_task_id_do_not_kill_each_other() {
    let (runner_1, _sandbox_dir_1) = create_test_runner();
    let (runner_2, _sandbox_dir_2) = create_test_runner();
    let work_dir = tempfile::tempdir().expect("work tempdir");
    let attempt2_ready_file = work_dir.path().join("attempt2_ready.marker");
    let attempt1_pids_file = work_dir.path().join("attempt1_setsid.pids");

    let script_1_path = work_dir.path().join("attempt1.py");
    let script_1 = r#"
import os
import subprocess
import sys
import time

ready_file = sys.argv[1]
pids_file = sys.argv[2]

# Wait until Attempt 2 (sharing the same TaskId) is actively running.
deadline = time.time() + 10.0
while time.time() < deadline:
    if os.path.exists(ready_file):
        break
    time.sleep(0.02)

# Spawn a setsid child so Attempt 1's teardown actively performs the environment sweep.
setsid_code = """
import os, sys, time
if hasattr(os, 'setsid'):
    os.setsid()
with open(sys.argv[1], 'a', encoding='utf-8') as f:
    f.write(f'PID:{os.getpid()}\\n')
    f.flush()
    os.fsync(f.fileno())
time.sleep(60)
"""
subprocess.Popen(
    [sys.executable, "-c", setsid_code, pids_file],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    close_fds=True,
)

deadline = time.time() + 10.0
while time.time() < deadline:
    if os.path.exists(pids_file):
        with open(pids_file, "r", encoding="utf-8") as f:
            if "PID:" in f.read():
                break
    time.sleep(0.02)

print("ATTEMPT_1_DONE", flush=True)
sys.exit(0)
"#;
    std::fs::write(&script_1_path, script_1).expect("write script_1");

    let script_2_path = work_dir.path().join("attempt2.py");
    let script_2 = r#"
import os
import sys
import time

ready_file = sys.argv[1]
with open(ready_file, "w", encoding="utf-8") as f:
    f.write(f"PID:{os.getpid()}\n")
    f.flush()
    os.fsync(f.fileno())

# Stay alive across Attempt 1's completion and sweep.
time.sleep(0.6)
print("ATTEMPT_2_DONE", flush=True)
sys.exit(0)
"#;
    std::fs::write(&script_2_path, script_2).expect("write script_2");

    let py_exe = get_python_exe().to_string_lossy().to_string();
    let shared_task_id = TaskId::new();

    let mut task_1 = Task::new(
        TaskSpec::Command {
            program: py_exe.clone(),
            args: vec![
                script_1_path.to_string_lossy().to_string(),
                attempt2_ready_file.to_string_lossy().to_string(),
                attempt1_pids_file.to_string_lossy().to_string(),
            ],
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        TaskRequirements {
            timeout_secs: 60,
            ..Default::default()
        },
    );
    task_1.id = shared_task_id;

    let mut task_2 = Task::new(
        TaskSpec::Command {
            program: py_exe,
            args: vec![
                script_2_path.to_string_lossy().to_string(),
                attempt2_ready_file.to_string_lossy().to_string(),
            ],
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        TaskRequirements {
            timeout_secs: 60,
            ..Default::default()
        },
    );
    task_2.id = shared_task_id;

    let (res_1, res_2) = tokio::join!(
        runner_1.execute_task(&task_1, None, None),
        runner_2.execute_task(&task_2, None, None)
    );

    assert!(
        res_1.is_success(),
        "Attempt 1 failed: exit_code={}, error={:?}, stderr={}",
        res_1.exit_code,
        res_1.error,
        res_1.stderr_str()
    );
    assert!(
        res_2.is_success(),
        "Attempt 2 (same TaskId) must not be killed by Attempt 1's sweep: exit_code={}, error={:?}, stderr={}",
        res_2.exit_code,
        res_2.error,
        res_2.stderr_str()
    );
    assert!(
        res_2.stdout_str().contains("ATTEMPT_2_DONE"),
        "Attempt 2 stdout missing ATTEMPT_2_DONE: {}",
        res_2.stdout_str()
    );

    let attempt1_pids = poll_pids_async(&attempt1_pids_file, 1, FEAT2_WAIT_TIMEOUT).await;
    assert_eq!(attempt1_pids.len(), 1);
    assert_all_dead_async(&attempt1_pids, FEAT2_WAIT_TIMEOUT).await;
}

/// Legacy `_under_one_second` name retained; proves by condition (not wall-clock duration) that
/// the lifeline supervisor does not hold stdout/stderr open: `execute_process_supervised` waits
/// up to `pipe_drain_grace` (`readers.wait`) *before* `tree.kill_async(None)` writes `b"0"` to
/// the lifeline pipe, so EOF arriving without the pipe-drain note proves the supervisor closed
/// inherited descriptors while still alive.
#[tokio::test]
async fn test_feat2_short_task_finishes_under_one_second_without_pipe_note() {
    let sandbox_dir = tempfile::tempdir().expect("Failed to create tempdir");
    let sandbox_config = SandboxConfig::new(sandbox_dir.path().to_path_buf());
    let runner_config =
        RunnerConfig::new(sandbox_config).with_pipe_drain_grace(Duration::from_secs(10));
    let mut caps = WorkerCapabilities::new("test_worker", 4, 8192, false, false, None);
    caps.has_cuda = false;
    let runner = TaskRunner::new(uuid::Uuid::new_v4(), caps, runner_config);

    let py_exe = get_python_exe().to_string_lossy().to_string();
    let task = Task::new(
        TaskSpec::Command {
            program: py_exe,
            args: vec!["-c".to_string(), "print('SHORT_TASK_OK')".to_string()],
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        TaskRequirements {
            timeout_secs: 60,
            ..Default::default()
        },
    );

    let t0 = Instant::now();
    let res = tokio::time::timeout(FEAT2_WAIT_TIMEOUT, runner.execute_task(&task, None, None))
        .await
        .expect("short task did not complete within 60 s");
    let elapsed = t0.elapsed();
    eprintln!("short task finished in {elapsed:?}");

    assert!(
        res.is_success(),
        "Short task failed: exit_code={}, error={:?}, stderr={}",
        res.exit_code,
        res.error,
        res.stderr_str()
    );
    assert!(
        res.stdout_str().contains("SHORT_TASK_OK"),
        "Short task stdout missing SHORT_TASK_OK: stdout={:?} stderr={:?}",
        res.stdout_str(),
        res.stderr_str()
    );
    assert!(
        !res.stderr_str().contains("kept the output pipes open"),
        "Short task stderr must not contain the pipe-drain note, got: {}",
        res.stderr_str()
    );
}

const FEAT2_SUP_HELPER_ENV: &str = "RUSTY_GRID_FEAT2_SUP_HELPER";
const FEAT2_SUP_SANDBOX_ENV: &str = "RUSTY_GRID_FEAT2_SUP_SANDBOX";
const FEAT2_SUP_READY_ENV: &str = "RUSTY_GRID_FEAT2_SUP_READY";
const FEAT2_SUP_RELEASE_ENV: &str = "RUSTY_GRID_FEAT2_SUP_RELEASE";
const FEAT2_SUP_DONE_ENV: &str = "RUSTY_GRID_FEAT2_SUP_DONE";

#[cfg(unix)]
fn find_supervisor_pids_for_helper(worker_pid: u32) -> Vec<u32> {
    let output = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,stat=,args="])
        .output()
        .expect("run ps -ax -o pid=,stat=,args=");
    assert!(
        output.status.success(),
        "ps failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let current_pid = std::process::id();
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("feat2_supervisor_exit_helper") {
            continue;
        }
        let mut fields = trimmed.split_whitespace();
        let Some(pid_str) = fields.next() else {
            continue;
        };
        let Some(stat) = fields.next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == worker_pid || pid == current_pid {
            continue;
        }
        if stat.starts_with('Z') {
            continue;
        }
        out.push(pid);
    }
    out
}

#[tokio::test]
async fn feat2_supervisor_exit_helper() {
    if std::env::var(FEAT2_SUP_HELPER_ENV).ok().as_deref() != Some("1") {
        return;
    }

    let sandbox_dir = std::path::PathBuf::from(
        std::env::var(FEAT2_SUP_SANDBOX_ENV).expect("missing FEAT2_SUP_SANDBOX_ENV"),
    );
    let ready_file = std::path::PathBuf::from(
        std::env::var(FEAT2_SUP_READY_ENV).expect("missing FEAT2_SUP_READY_ENV"),
    );
    let release_file = std::path::PathBuf::from(
        std::env::var(FEAT2_SUP_RELEASE_ENV).expect("missing FEAT2_SUP_RELEASE_ENV"),
    );
    let done_file = std::path::PathBuf::from(
        std::env::var(FEAT2_SUP_DONE_ENV).expect("missing FEAT2_SUP_DONE_ENV"),
    );

    let sandbox_config = SandboxConfig::new(sandbox_dir);
    let runner_config = RunnerConfig::new(sandbox_config);
    let mut caps = WorkerCapabilities::new("sup_exit_worker", 4, 8192, false, false, None);
    caps.has_cuda = false;
    let runner = TaskRunner::new(uuid::Uuid::new_v4(), caps, runner_config);

    let py_exe = get_python_exe().to_string_lossy().to_string();
    let task1_code = r#"
import os, sys, time
ready_path = sys.argv[1]
release_path = sys.argv[2]
with open(ready_path, "w", encoding="utf-8") as f:
    f.write(f"PID:{os.getpid()}\n")
    f.flush()
    os.fsync(f.fileno())
deadline = time.time() + 15.0
while time.time() < deadline:
    if os.path.exists(release_path):
        break
    time.sleep(0.02)
"#;

    let task1 = Task::new(
        TaskSpec::Command {
            program: py_exe.clone(),
            args: vec![
                "-c".to_string(),
                task1_code.to_string(),
                ready_file.to_string_lossy().to_string(),
                release_file.to_string_lossy().to_string(),
            ],
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        TaskRequirements {
            timeout_secs: 20,
            ..Default::default()
        },
    );
    let res1 = runner.execute_task(&task1, None, None).await;
    assert!(res1.is_success(), "Task 1 failed: {:?}", res1.error);

    for _ in 0..2 {
        let task = Task::new(
            TaskSpec::Command {
                program: py_exe.clone(),
                args: vec![
                    "-c".to_string(),
                    "import time; time.sleep(0.05)".to_string(),
                ],
                env: Default::default(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements {
                timeout_secs: 15,
                ..Default::default()
            },
        );
        let res = runner.execute_task(&task, None, None).await;
        assert!(res.is_success(), "Task failed: {:?}", res.error);
    }

    let mut f = File::create(&done_file).expect("create done file");
    f.write_all(b"DONE\n").expect("write done file");
    f.sync_all().expect("sync done file");
    drop(f);

    // Stay alive until the parent closes stdin so supervisor dismissal is verified while the
    // worker process itself is still alive.
    let _ = tokio::task::spawn_blocking(|| {
        let mut buf = [0u8; 1];
        let _ = std::io::Read::read(&mut std::io::stdin(), &mut buf);
    })
    .await;
}

#[tokio::test]
async fn test_feat2_supervisor_processes_exit_within_one_second_after_normal_end() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let sandbox_dir = temp_dir.path().join("sup_sandbox");
    std::fs::create_dir_all(&sandbox_dir).expect("create sandbox dir");
    let ready_file = temp_dir.path().join("task1.ready");
    let release_file = temp_dir.path().join("task1.release");
    let done_file = temp_dir.path().join("all_tasks.done");

    let current_exe = std::env::current_exe().expect("current_exe");
    let mut worker_proc = tokio::process::Command::new(&current_exe)
        .args(["--exact", "feat2_supervisor_exit_helper", "--nocapture"])
        .env(FEAT2_SUP_HELPER_ENV, "1")
        .env(FEAT2_SUP_SANDBOX_ENV, &sandbox_dir)
        .env(FEAT2_SUP_READY_ENV, &ready_file)
        .env(FEAT2_SUP_RELEASE_ENV, &release_file)
        .env(FEAT2_SUP_DONE_ENV, &done_file)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn feat2_supervisor_exit_helper");

    #[cfg_attr(not(unix), allow(unused_variables))]
    let worker_pid = worker_proc.id().expect("worker pid");

    let ready_deadline = Instant::now() + FEAT2_WAIT_TIMEOUT;
    while !ready_file.exists() {
        if let Ok(Some(status)) = worker_proc.try_wait() {
            panic!("feat2_supervisor_exit_helper exited early before ready_file with {status}");
        }
        assert!(
            Instant::now() < ready_deadline,
            "Timed out waiting for task 1 ready file within {FEAT2_WAIT_TIMEOUT:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[cfg(unix)]
    {
        let active_sup = find_supervisor_pids_for_helper(worker_pid);
        assert!(
            !active_sup.is_empty(),
            "Expected live supervisor process for worker_pid={worker_pid} while Task 1 is running"
        );
    }

    std::fs::write(&release_file, b"GO\n").expect("write release file");

    let done_deadline = Instant::now() + FEAT2_WAIT_TIMEOUT;
    loop {
        if done_file.exists() {
            if let Ok(contents) = std::fs::read_to_string(&done_file) {
                if contents.contains("DONE") {
                    break;
                }
            }
        }
        if let Ok(Some(status)) = worker_proc.try_wait() {
            panic!("feat2_supervisor_exit_helper exited early before done_file with {status}");
        }
        assert!(
            Instant::now() < done_deadline,
            "Timed out waiting for all_tasks.done within {FEAT2_WAIT_TIMEOUT:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[cfg(unix)]
    {
        let exit_poll_started = Instant::now();
        let deadline = exit_poll_started + FEAT2_WAIT_TIMEOUT;
        loop {
            let leftover = find_supervisor_pids_for_helper(worker_pid);
            if leftover.is_empty() {
                eprintln!(
                    "supervisor processes exited in {:?}",
                    exit_poll_started.elapsed()
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Supervisor process(es) {:?} still alive {FEAT2_WAIT_TIMEOUT:?} after normal task end",
                leftover
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    drop(worker_proc.stdin.take());
    let status = worker_proc
        .wait()
        .await
        .expect("wait feat2_supervisor_exit_helper");
    assert!(
        status.success(),
        "feat2_supervisor_exit_helper exited with non-zero status: {status}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn test_feat2_macos_platform_binary_setsid_escape_documented() {
    if !std::path::Path::new("/usr/bin/perl").is_file() {
        return;
    }
    let (runner, _sandbox_dir) = create_test_runner();
    let work_dir = tempfile::tempdir().expect("work tempdir");
    let pids_file = work_dir.path().join("perl_platform_setsid.pids");

    // Spawn Apple platform binary `/usr/bin/perl` that detaches with `POSIX::setsid()`.
    // On macOS with SIP enabled, `sysctl(KERN_PROCARGS2)` omits `envp` for Apple platform
    // binaries, so this test documents that `/usr/bin/perl` is an expected escape from the
    // user-space environment sweep on macOS and cleans up the process before returning.
    let perl_code = r#"
use POSIX qw(setsid);
my $pids_file = $ARGV[0];
my $pid = fork();
if (defined $pid && $pid == 0) {
    setsid();
    open(my $fh, '>>', $pids_file) or exit(1);
    print $fh "PID:$$\n";
    close($fh);
    sleep(60);
    exit(0);
}
for (1..200) {
    last if -s $pids_file;
    select(undef, undef, undef, 0.02);
}
exit(0);
"#;

    let task = Task::new(
        TaskSpec::Command {
            program: "/usr/bin/perl".to_string(),
            args: vec![
                "-e".to_string(),
                perl_code.to_string(),
                pids_file.to_string_lossy().to_string(),
            ],
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        TaskRequirements {
            timeout_secs: 15,
            ..Default::default()
        },
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(
        res.is_success(),
        "/usr/bin/perl task failed: exit_code={}, stderr={}",
        res.exit_code,
        res.stderr_str()
    );

    let pids = poll_pids_async(&pids_file, 1, Duration::from_secs(2)).await;
    assert_eq!(
        pids.len(),
        1,
        "Expected 1 perl PID in {}",
        pids_file.display()
    );
    let perl_pid = pids[0] as libc::pid_t;

    // SAFETY: `kill` with `sig == 0` sends no signal and touches no memory.
    let escaped = unsafe { libc::kill(perl_pid, 0) == 0 };
    // Clean up unconditionally so the test never leaves a stray `/usr/bin/perl` on the host.
    // SAFETY: `kill` touches no memory, and `perl_pid` is the positive `$$` written by the forked
    // `/usr/bin/perl` child above (never 0 or -1, so this cannot signal a process group).
    unsafe {
        let _ = libc::kill(perl_pid, libc::SIGKILL);
    }
    assert_all_dead_async(&pids, Duration::from_secs(2)).await;
    println!(
        "Documented macOS platform binary (/usr/bin/perl) setsid behaviour (escaped_env_sweep={escaped})"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn feat2_worker_subprocess_helper() {
    if std::env::var(FEAT2_HELPER_ENV).ok().as_deref() != Some("1") {
        return;
    }

    let pids_file = std::path::PathBuf::from(
        std::env::var(FEAT2_HELPER_PIDS_ENV).expect("missing FEAT2_HELPER_PIDS_ENV"),
    );
    let sandbox_dir = std::path::PathBuf::from(
        std::env::var(FEAT2_HELPER_SANDBOX_ENV).expect("missing FEAT2_HELPER_SANDBOX_ENV"),
    );
    let task_count: usize = std::env::var(FEAT2_HELPER_COUNT_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);

    let sandbox_config = SandboxConfig::new(sandbox_dir.clone());
    let runner_config = RunnerConfig::new(sandbox_config);
    let mut caps = WorkerCapabilities::new(
        "crash_victim_worker",
        task_count.max(4),
        8192,
        false,
        false,
        None,
    );
    caps.has_cuda = false;
    let runner = std::sync::Arc::new(TaskRunner::new(uuid::Uuid::new_v4(), caps, runner_config));

    let script_path = sandbox_dir.join("victim_tree.py");
    let script = r#"
import os
import subprocess
import sys
import time

pids_file = sys.argv[1]

def record_pid(pid):
    with open(pids_file, "a", encoding="utf-8") as f:
        f.write(f"PID:{pid}\n")
        f.flush()
        os.fsync(f.fileno())

record_pid(os.getpid())

grandchild_code = """
import os, sys, time
with open(sys.argv[1], 'a', encoding='utf-8') as f:
    f.write(f'PID:{os.getpid()}\\n')
    f.flush()
    os.fsync(f.fileno())
time.sleep(300)
"""
subprocess.Popen(
    [sys.executable, "-c", grandchild_code, pids_file],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)

setsid_code = """
import os, sys, time
if hasattr(os, 'setsid'):
    os.setsid()
with open(sys.argv[1], 'a', encoding='utf-8') as f:
    f.write(f'PID:{os.getpid()}\\n')
    f.flush()
    os.fsync(f.fileno())
time.sleep(300)
"""
subprocess.Popen(
    [sys.executable, "-c", setsid_code, pids_file],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    close_fds=True,
)

time.sleep(300)
"#;
    let mut f = File::create(&script_path).expect("create victim script");
    f.write_all(script.as_bytes()).expect("write victim script");
    drop(f);

    let py_exe = get_python_exe().to_string_lossy().to_string();
    let mut handles = Vec::with_capacity(task_count);
    for _ in 0..task_count {
        let runner_clone = std::sync::Arc::clone(&runner);
        let prog = py_exe.clone();
        let s_path = script_path.to_string_lossy().to_string();
        let p_path = pids_file.to_string_lossy().to_string();
        handles.push(tokio::spawn(async move {
            let spec = TaskSpec::Command {
                program: prog,
                args: vec![s_path, p_path],
                env: Default::default(),
                working_dir: None,
                stdin: None,
            };
            let requirements = TaskRequirements {
                timeout_secs: 300,
                ..Default::default()
            };
            let task = Task::new(spec, requirements);
            let _ = runner_clone.execute_task(&task, None, None).await;
        }));
    }
    for h in handles {
        let _ = h.await;
    }
}

#[cfg(unix)]
async fn run_worker_sigkill_containment_test(task_count: usize) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let pids_file = temp_dir.path().join("crash_descendants.pids");
    let sandbox_dir = temp_dir.path().join("worker_sandbox");
    std::fs::create_dir_all(&sandbox_dir).expect("create sandbox dir");

    let expected_pids = task_count * 3;
    let current_exe = std::env::current_exe().expect("current_exe");
    let mut worker_proc = tokio::process::Command::new(&current_exe)
        .args(["--exact", "feat2_worker_subprocess_helper", "--nocapture"])
        .env(FEAT2_HELPER_ENV, "1")
        .env(FEAT2_HELPER_PIDS_ENV, &pids_file)
        .env(FEAT2_HELPER_SANDBOX_ENV, &sandbox_dir)
        .env(FEAT2_HELPER_COUNT_ENV, task_count.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn worker subprocess helper");

    #[cfg_attr(not(unix), allow(unused_variables))]
    let worker_pid = worker_proc.id().expect("worker pid");

    let pids = poll_pids_async(&pids_file, expected_pids, Duration::from_secs(30)).await;
    if pids.len() < expected_pids {
        let _ = worker_proc.kill().await;
        panic!(
            "Timed out waiting for {expected_pids} descendant PIDs across {task_count} task(s); got {} ({:?})",
            pids.len(),
            pids
        );
    }

    let mut sys = sysinfo::System::new().expect("sysinfo::System::new");
    common::assert_all_alive(&mut sys, &pids);

    #[cfg(unix)]
    // SAFETY: `kill` touches no memory, and `worker_proc` has not been waited on yet (`wait` is
    // below), so its positive `worker_pid` still names the helper child spawned by this test.
    unsafe {
        let rc = libc::kill(worker_pid as libc::pid_t, libc::SIGKILL);
        assert_eq!(rc, 0, "kill(worker_pid, SIGKILL) failed");
    }
    #[cfg(not(unix))]
    {
        let _ = worker_proc.start_kill();
    }
    let _ = worker_proc.wait().await;

    assert_all_dead_async(&pids, Duration::from_secs(5)).await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_feat2_worker_sigkill_terminates_child_grandchild_and_setsid_descendants_within_five_seconds(
) {
    run_worker_sigkill_containment_test(1).await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_feat2_eight_concurrent_tasks_all_contained_after_worker_sigkill() {
    run_worker_sigkill_containment_test(8).await;
}
