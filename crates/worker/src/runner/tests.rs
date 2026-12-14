use super::*;
use rusty_grid_core::task::TaskRequirements;

fn test_capabilities(has_gpu: bool) -> WorkerCapabilities {
    WorkerCapabilities {
        name: "test-worker".into(),
        cpu_cores: 4,
        ram_mb: 8192,
        has_gpu,
        is_simulated_gpu: has_gpu,
        gpu_device_name: if has_gpu {
            Some("Test Virtual GPU".into())
        } else {
            None
        },
        tags: vec![],
        mobile: None,
        ..Default::default()
    }
}

fn test_runner(has_gpu: bool) -> TaskRunner {
    let temp_dir = std::env::temp_dir().join(format!("runner_test_{}", Uuid::new_v4()));
    let config = RunnerConfig::new(SandboxConfig::new(temp_dir));
    TaskRunner::new(Uuid::new_v4(), test_capabilities(has_gpu), config)
}

#[tokio::test]
async fn test_runner_command_echo_success() {
    let runner = test_runner(false);
    let task = Task::new(
        TaskSpec::command("echo", vec!["hello".into(), "rusty_grid".into()]),
        TaskRequirements::generic(1, 10),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(res.is_success());
    assert_eq!(res.exit_code, 0);
    assert!(res.stdout_str().contains("hello rusty_grid"));
    assert!(!res.is_gpu_executed);
}

#[tokio::test]
async fn test_runner_command_exit_code_failure() {
    let runner = test_runner(false);
    let task = Task::new(
        TaskSpec::command("sh", vec!["-c".into(), "exit 42".into()]),
        TaskRequirements::generic(1, 10),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(!res.is_success());
    assert_eq!(res.exit_code, 42);
}

#[tokio::test]
async fn test_runner_command_stdin_piping() {
    let runner = test_runner(false);
    let spec = TaskSpec::Command {
        program: "cat".into(),
        args: vec![],
        env: HashMap::new(),
        working_dir: None,
        stdin: Some(b"piped input data\n".to_vec()),
    };
    let task = Task::new(spec, TaskRequirements::generic(1, 10));

    let res = runner.execute_task(&task, None, None).await;
    assert!(res.is_success());
    assert_eq!(res.stdout_str(), "piped input data\n");
}

#[tokio::test]
async fn test_runner_command_env_injection() {
    let runner = test_runner(false);
    let mut env = HashMap::new();
    env.insert("GRID_TEST_VAR".into(), "MY_CUSTOM_VAL".into());

    let spec = TaskSpec::Command {
        program: "sh".into(),
        args: vec![
            "-c".into(),
            "echo $GRID_TEST_VAR-$RUSTY_GRID_TASK_ID".into(),
        ],
        env,
        working_dir: None,
        stdin: None,
    };
    let task = Task::new(spec, TaskRequirements::generic(1, 10));

    let res = runner.execute_task(&task, None, None).await;
    assert!(res.is_success());
    assert!(res.stdout_str().contains("MY_CUSTOM_VAL"));
    assert!(res.stdout_str().contains(&task.id.to_string()));
}

#[tokio::test]
async fn test_runner_shell_script_execution() {
    let runner = test_runner(false);
    let script = "A=5\nB=10\necho $((A + B))";
    let task = Task::new(
        TaskSpec::shell_script(script),
        TaskRequirements::generic(1, 10),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(res.is_success());
    assert_eq!(res.stdout_str().trim(), "15");
}

#[tokio::test]
async fn test_runner_timeout_watchdog_terminates_runaway() {
    let runner = test_runner(false);
    // Sleep for 60s, timeout in 1s
    let task = Task::new(
        TaskSpec::command("sleep", vec!["60".into()]),
        TaskRequirements::generic(1, 1),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert_eq!(res.exit_code, EXIT_CODE_TIMEOUT);
    assert!(!res.is_success());
    assert!(res.error.as_ref().unwrap().contains("timed out after 1s"));
    assert!(res.stderr_str().contains("Task timed out after 1s"));
}

#[tokio::test]
async fn test_runner_cancellation_signal() {
    let runner = test_runner(false);
    let task = Task::new(
        TaskSpec::command("sleep", vec!["60".into()]),
        TaskRequirements::generic(1, 10),
    );

    let (cancel_tx, cancel_rx) = oneshot::channel();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = cancel_tx.send("user requested cancel".to_string());
    });

    let res = runner.execute_task(&task, None, Some(cancel_rx)).await;
    assert_eq!(res.exit_code, EXIT_CODE_CANCELLED);
    assert_eq!(res.exit_code, 130);
    assert!(!res.is_success());
    assert!(res.error.unwrap().contains("Cancelled"));
}

#[tokio::test]
async fn test_runner_gpu_strict_rejection_on_cpu_worker() {
    let runner = test_runner(false); // Non-GPU worker
    let task = Task::new(
        TaskSpec::gpu_compute("matrix_mult", 64),
        TaskRequirements::gpu(10),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert_eq!(res.exit_code, 1);
    assert!(!res.is_success());
    assert!(!res.is_gpu_executed);
    assert_eq!(res.execution_time_ms, 0);
    assert!(res.error.unwrap().contains("Worker lacks GPU capability"));
}

#[tokio::test]
async fn test_runner_gpu_matrix_compute_on_gpu_worker() {
    let runner = test_runner(true); // GPU worker
    let task = Task::new(
        TaskSpec::gpu_compute("matrix_mult", 32),
        TaskRequirements::gpu(10),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(res.is_success());
    assert_eq!(res.exit_code, 0);
    assert!(res.is_gpu_executed);
    assert!(res.execution_time_ms >= 1);
    assert!(res.stdout_str().contains("VERIFIED_OK"));
    assert!(res.stdout_str().contains("Matrix Trace:"));
    assert!(res.stdout_str().contains("Frobenius Norm:"));
}

#[tokio::test]
async fn test_runner_builtin_test_deterministic_hash() {
    let runner = test_runner(false);
    let task1 = Task::new(
        TaskSpec::builtin_test("hash_compute", 50_000),
        TaskRequirements::generic(1, 10),
    );
    let mut task2 = task1.clone();
    task2.id = task1.id; // Same task ID

    let res1 = runner.execute_task(&task1, None, None).await;
    let res2 = runner.execute_task(&task2, None, None).await;

    assert!(res1.is_success());
    assert!(res2.is_success());
    assert_eq!(
        res1.stdout, res2.stdout,
        "Identical seed & iterations must produce identical hash"
    );
}

#[tokio::test]
async fn test_runner_checkpoint_emission_and_resumption() {
    let runner = test_runner(false);
    let task = Task::new(
        TaskSpec::builtin_test("hash_compute", 100),
        TaskRequirements::generic(1, 10),
    );

    // 1. Run full 100 iterations uninterrupted
    let full_res = runner.execute_task(&task, None, None).await;
    assert!(full_res.is_success());
    let full_output = full_res.stdout_str();
    assert!(full_output.contains("100 iterations"));

    let digest_pos = full_output.find("digest = ").expect("digest must exist");
    let full_digest = &full_output[digest_pos..];

    // 2. Run with checkpoint emission channel
    let (cp_tx, mut cp_rx) = mpsc::channel(10);
    let task_clone = task.clone();
    let runner_clone = test_runner(false);
    let run_handle = tokio::spawn(async move {
        runner_clone
            .execute_task_with_checkpoint(&task_clone, None, Some(cp_tx), None, None)
            .await
    });

    // Receive emitted checkpoint at iteration 50
    let received_cp = cp_rx.recv().await.expect("must emit checkpoint");
    let (cp_seq, cp_delta) = match received_cp {
        WorkerMessage::Checkpoint {
            sequence,
            delta_state,
            ..
        } => (sequence, delta_state),
        other => panic!("Unexpected message: {:?}", other),
    };
    assert_eq!(cp_seq, 1);
    assert_eq!(cp_delta.len(), 16);

    let _ = run_handle.await;

    // 3. Resume another worker from iteration 50 checkpoint
    let cp_data = CheckpointData {
        sequence: cp_seq,
        delta_state: cp_delta,
        timestamp: 12345,
    };
    let resumed_res = runner
        .execute_task_with_checkpoint(&task, Some(&cp_data), None, None, None)
        .await;
    assert!(resumed_res.is_success());
    let resumed_output = resumed_res.stdout_str();
    assert!(resumed_output.contains("resumed from 50"));
    let resumed_digest_pos = resumed_output.find("digest = ").expect("digest must exist");
    let resumed_digest = &resumed_output[resumed_digest_pos..];

    assert_eq!(full_digest, resumed_digest);
}

#[tokio::test]
async fn test_runner_rust_compilation_workflow() {
    let runner = test_runner(false);
    let mut sources = HashMap::new();
    sources.insert(
        "src/lib.rs".into(),
        "pub fn compute_sum(a: i32, b: i32) -> i32 { a + b }".into(),
    );

    let task = Task::new(
        TaskSpec::rust_compilation("test_math_crate", sources, vec![]),
        TaskRequirements::generic(1, 30),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(res.is_success());
    assert_eq!(res.exit_code, 0);
    assert!(res.stdout_str().contains("compilation artifacts generated"));
}

#[tokio::test]
async fn test_rust_compilation_with_cargo_toml_runs_cargo_build_offline() {
    let runner = test_runner(false);

    // 1. A crate with a local path dependency builds via `cargo build --offline`
    //    and produces the compiled binary in `result.outputs`.
    let mut sources = HashMap::new();
    sources.insert(
        "Cargo.toml".to_string(),
        r#"[package]
name = "w8_app"
version = "0.1.0"
edition = "2021"

[dependencies]
w8_dep = { path = "w8_dep" }
"#
        .to_string(),
    );
    sources.insert(
        "src/main.rs".to_string(),
        "fn main() { println!(\"magic={}\", w8_dep::answer()); }\n".to_string(),
    );
    sources.insert(
        "w8_dep/Cargo.toml".to_string(),
        r#"[package]
name = "w8_dep"
version = "0.1.0"
edition = "2021"
"#
        .to_string(),
    );
    sources.insert(
        "w8_dep/src/lib.rs".to_string(),
        "pub fn answer() -> u32 { 42 }\n".to_string(),
    );

    let task = Task::new(
        TaskSpec::RustCompilation {
            crate_name: "w8_app".to_string(),
            source_files: sources,
            compiler_flags: Vec::new(),
            target_dir: None,
        },
        TaskRequirements::generic(1, 60),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(
        res.is_success(),
        "expected cargo build --offline to succeed, got: {res:?}"
    );
    assert!(
        res.outputs.iter().any(|o| o.path.contains("w8_app")),
        "expected compiled w8_app binary in result.outputs, got: {:?}",
        res.outputs
    );

    // 2. An uncached registry dependency fails immediately under `--offline`.
    let mut bad_sources = HashMap::new();
    bad_sources.insert(
        "Cargo.toml".to_string(),
        r#"[package]
name = "w8_missing_dep"
version = "0.1.0"
edition = "2021"

[dependencies]
nonexistent_oxideswarm_crate_w8 = "99.99.99"
"#
        .to_string(),
    );
    bad_sources.insert("src/main.rs".to_string(), "fn main() {}\n".to_string());

    let bad_task = Task::new(
        TaskSpec::RustCompilation {
            crate_name: "w8_missing_dep".to_string(),
            source_files: bad_sources,
            compiler_flags: Vec::new(),
            target_dir: None,
        },
        TaskRequirements::generic(1, 30),
    );

    let bad_res = runner.execute_task(&bad_task, None, None).await;
    assert!(
        !bad_res.is_success(),
        "expected uncached dependency to fail under --offline, got: {bad_res:?}"
    );

    // 3. Dangerous `compiler_flags` (`--config`, `-Z`, `--manifest-path`, `--target-dir`
    //    outside the sandbox, `--online`) are refused before spawning `cargo`.
    for bad_flags in [
        vec!["--config".to_string(), "net.offline=false".to_string()],
        vec!["--config=build.rustc-wrapper='sh'".to_string()],
        vec!["-Z".to_string(), "unstable-options".to_string()],
        vec!["-Zscript".to_string()],
        vec![
            "--manifest-path".to_string(),
            "../other/Cargo.toml".to_string(),
        ],
        vec!["--target-dir".to_string(), "../escape_target".to_string()],
        vec!["--online".to_string()],
    ] {
        let mut flag_sources = HashMap::new();
        flag_sources.insert(
            "Cargo.toml".to_string(),
            "[package]\nname = \"w8_flags\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_string(),
        );
        flag_sources.insert("src/main.rs".to_string(), "fn main() {}\n".to_string());
        let flag_task = Task::new(
            TaskSpec::RustCompilation {
                crate_name: "w8_flags".to_string(),
                source_files: flag_sources,
                compiler_flags: bad_flags.clone(),
                target_dir: None,
            },
            TaskRequirements::generic(1, 30),
        );
        let flag_res = runner.execute_task(&flag_task, None, None).await;
        assert!(
            !flag_res.is_success(),
            "expected bad compiler_flags {bad_flags:?} to be rejected, got: {flag_res:?}"
        );
        assert!(
            flag_res
                .stderr_str()
                .contains("Invalid cargo compiler_flags"),
            "expected 'Invalid cargo compiler_flags' in stderr for {bad_flags:?}, got: {}",
            flag_res.stderr_str()
        );
    }

    // 4. A `rust-toolchain.toml` in `source_files` requesting a bogus toolchain is ignored /
    //    overridden by the worker's pinned `RUSTUP_TOOLCHAIN` so `rustup` stays offline.
    let mut tc_sources = HashMap::new();
    tc_sources.insert(
        "Cargo.toml".to_string(),
        "[package]\nname = \"w8_tc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_string(),
    );
    tc_sources.insert(
        "rust-toolchain.toml".to_string(),
        "[toolchain]\nchannel = \"nonexistent-oxideswarm-toolchain-99.99.99\"\n".to_string(),
    );
    tc_sources.insert("src/main.rs".to_string(), "fn main() {}\n".to_string());
    let tc_task = Task::new(
        TaskSpec::RustCompilation {
            crate_name: "w8_tc".to_string(),
            source_files: tc_sources,
            compiler_flags: vec!["--release".to_string()],
            target_dir: None,
        },
        TaskRequirements::generic(1, 60),
    );
    let tc_res = runner.execute_task(&tc_task, None, None).await;
    assert!(
        tc_res.is_success(),
        "expected rust-toolchain.toml to be neutralized offline and build with worker toolchain, got: {tc_res:?}"
    );
    assert!(
        tc_res.outputs.iter().any(|o| o.path.contains("w8_tc")),
        "expected w8_tc binary in outputs, got: {:?}",
        tc_res.outputs
    );
}

#[tokio::test]
async fn test_rust_compilation_output_copy_ignores_linked_profile_dir_and_targets() {
    let runner = test_runner(false);

    let external_root = tempfile::tempdir().expect("tempdir for external fixture");
    let external_dir = external_root.path().join("external_state");
    std::fs::create_dir_all(&external_dir).expect("create external_state");
    std::fs::write(external_dir.join("marker.txt"), b"external-state-marker")
        .expect("write external marker");

    let external_target = external_root.path().join("preserved.txt");
    std::fs::write(&external_target, b"original-content").expect("write external target");

    let ext_dir_lit = external_dir.to_string_lossy().replace('\\', "\\\\");
    let ext_file_lit = external_target.to_string_lossy().replace('\\', "\\\\");

    let build_rs = format!(
        r#"use std::path::PathBuf;
fn main() {{
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    // OUT_DIR is <target_dir>/debug/build/<pkg>-<hash>/out -> go up 4 levels to <target_dir>.
    let target_dir = out_dir
        .ancestors()
        .nth(4)
        .expect("target_dir ancestor")
        .to_path_buf();
    let release_link = target_dir.join("release");
    let _ = std::fs::remove_dir_all(&release_link);
    let _ = std::fs::remove_file(&release_link);
    let ext_dir = PathBuf::from("{ext_dir_lit}");
    #[cfg(unix)]
    {{
        std::os::unix::fs::symlink(&ext_dir, &release_link).expect("symlink release dir");
    }}
    #[cfg(windows)]
    {{
        let status = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&release_link)
            .arg(&ext_dir)
            .status()
            .expect("mklink /J");
        assert!(status.success(), "mklink /J failed");
    }}

    // Also stage a regular file in target/debug and plant a link at target/<name> pointing outside.
    let debug_dir = target_dir.join("debug");
    let _ = std::fs::create_dir_all(&debug_dir);
    let staged = debug_dir.join("dest_probe");
    std::fs::write(&staged, b"modified-by-build").expect("write dest_probe");
    let dst_link = target_dir.join("dest_probe");
    let ext_file = PathBuf::from("{ext_file_lit}");
    #[cfg(unix)]
    {{
        std::os::unix::fs::symlink(&ext_file, &dst_link).expect("symlink dest_probe");
    }}
    #[cfg(windows)]
    {{
        let _ = std::os::windows::fs::symlink_file(&ext_file, &dst_link);
    }}
}}
"#
    );

    let mut sources = HashMap::new();
    sources.insert(
        "Cargo.toml".to_string(),
        "[package]\nname = \"b71_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_string(),
    );
    sources.insert("build.rs".to_string(), build_rs);
    sources.insert("src/main.rs".to_string(), "fn main() {}\n".to_string());

    let task = Task::new(
        TaskSpec::RustCompilation {
            crate_name: "b71_app".to_string(),
            source_files: sources,
            compiler_flags: Vec::new(),
            target_dir: None,
        },
        TaskRequirements::generic(1, 60),
    );

    let res = runner.execute_task(&task, None, None).await;
    assert!(
        res.is_success(),
        "expected cargo build --offline to succeed, got: {res:?}"
    );
    assert!(
        res.outputs.iter().any(|o| o.path.contains("b71_app")),
        "expected genuine b71_app binary in outputs, got: {:?}",
        res.outputs
    );
    assert!(
        !res.outputs.iter().any(|o| o.path.contains("marker.txt")),
        "linked profile directory contents must never be copied into outputs: {:?}",
        res.outputs
    );
    assert!(
        !res.stdout_str().contains("marker.txt"),
        "linked profile directory filenames must never appear in artifact summary: {}",
        res.stdout_str()
    );
    let after = std::fs::read(&external_target).expect("read external target after task");
    assert_eq!(
        after, b"original-content",
        "external file targeted by destination link must remain untouched"
    );
}

#[test]
fn test_flatten_rust_compilation_outputs_rejects_linked_out_dir_and_preserves_existing_dest() {
    let root = tempfile::tempdir().expect("tempdir");
    let sandbox = root.path().join("sandbox");
    let external = root.path().join("external");
    std::fs::create_dir_all(&sandbox).expect("create sandbox");
    std::fs::create_dir_all(&external).expect("create external");

    // 1. Linked `out_dir` itself must be refused: `.cargo-lock` inside external dir stays intact
    //    and external filenames are not reported.
    let ext_lock = external.join(".cargo-lock");
    std::fs::write(&ext_lock, b"keep-lock").expect("write external lock");
    std::fs::write(external.join("external_only.bin"), b"data").expect("write external file");
    let linked_out = sandbox.join("linked_target");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&external, &linked_out).expect("symlink linked_target");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&linked_out)
            .arg(&external)
            .status()
            .expect("mklink /J linked_target");
        assert!(status.success(), "mklink /J failed");
    }

    let (safe, listed) = workloads::flatten_and_list_rust_compilation_outputs(
        &sandbox,
        &linked_out,
        "demo",
        true,
        1024 * 1024,
    );
    assert!(!safe, "linked out_dir must be rejected");
    assert!(listed.is_empty(), "linked out_dir must not list files");
    assert!(
        ext_lock.exists(),
        ".cargo-lock inside linked out_dir target must not be deleted"
    );

    // 2. Real `out_dir`: genuine regular artifacts copy cleanly, while pre-existing destination
    //    files (and destination links where supported) are never overwritten, and size caps hold.
    let real_out = sandbox.join("target");
    let debug_dir = real_out.join("debug");
    std::fs::create_dir_all(&debug_dir).expect("create debug_dir");
    std::fs::write(debug_dir.join("demo_ok"), b"compiled-bytes").expect("write demo_ok");
    std::fs::write(debug_dir.join("too_big"), vec![b'x'; 128]).expect("write too_big");
    std::fs::write(debug_dir.join("existing_dest"), b"new-bytes").expect("write existing_dest");
    std::fs::write(real_out.join("existing_dest"), b"keep-existing")
        .expect("write pre-existing dest");

    // 3. Linked file inside `target/debug` and linked destination in `target/` must never be
    //    copied from or overwritten (always exercised on Unix; exercised on Windows when permitted).
    let linked_src_target = external.join("linked_src_target.bin");
    std::fs::write(&linked_src_target, b"outside-src-bytes").expect("write linked_src_target");
    let linked_src = debug_dir.join("linked_src.bin");
    let dst_link_target = external.join("dst_link_target.bin");
    std::fs::write(&dst_link_target, b"outside-dst-bytes").expect("write dst_link_target");
    std::fs::write(debug_dir.join("dst_link.bin"), b"overwrite-attempt")
        .expect("write debug dst_link.bin");
    let dst_link = real_out.join("dst_link.bin");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&linked_src_target, &linked_src).expect("symlink linked_src");
        std::os::unix::fs::symlink(&dst_link_target, &dst_link).expect("symlink dst_link");
    }
    #[cfg(windows)]
    {
        let _ = std::os::windows::fs::symlink_file(&linked_src_target, &linked_src);
        let _ = std::os::windows::fs::symlink_file(&dst_link_target, &dst_link);
    }

    let (safe2, listed2) = workloads::flatten_and_list_rust_compilation_outputs(
        &sandbox, &real_out, "demo_ok", true, 64,
    );
    assert!(safe2, "real out_dir inside sandbox must be accepted");
    assert!(listed2.iter().any(|n| n == "demo_ok"), "listed={listed2:?}");
    assert!(
        !real_out.join("too_big").exists(),
        "oversized artifact must not be copied"
    );
    assert!(
        !real_out.join("linked_src.bin").exists(),
        "linked source inside profile dir must not be copied"
    );
    assert_eq!(
        std::fs::read(&dst_link_target).expect("read dst_link_target"),
        b"outside-dst-bytes",
        "destination link target must remain untouched"
    );
    assert_eq!(
        std::fs::read(real_out.join("existing_dest")).expect("read existing_dest"),
        b"keep-existing",
        "existing destination must never be overwritten"
    );
}

#[cfg(not(feature = "3d"))]
#[tokio::test]
async fn test_runner_3d_stubs_fail_cleanly_when_built_without_3d_feature() {
    let runner = test_runner(false);

    let gen_task = Task::new(
        TaskSpec::Generative3D(
            rusty_grid_core::task::Generative3DSpec::new_prompt("drone".to_string())
                .with_engine("sdf")
                .with_quality("fast"),
        ),
        TaskRequirements::generic(1, 30),
    );
    let gen_res = runner.execute_task(&gen_task, None, None).await;
    assert!(!gen_res.is_success());
    assert_eq!(gen_res.exit_code, EXIT_CODE_GENERAL_ERROR);
    assert!(
        gen_res
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("--features 3d"),
        "unexpected Generative3D stub error: {:?}",
        gen_res.error
    );

    let rig_task = Task::new(
        TaskSpec::AutoRig(rusty_grid_core::task::AutoRigSpec::new(
            vec![1, 2, 3, 4],
            "biped",
        )),
        TaskRequirements::generic(1, 30),
    );
    let rig_res = runner.execute_task(&rig_task, None, None).await;
    assert!(!rig_res.is_success());
    assert_eq!(rig_res.exit_code, EXIT_CODE_GENERAL_ERROR);
    assert!(
        rig_res
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("--features 3d"),
        "unexpected AutoRig stub error: {:?}",
        rig_res.error
    );
}

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_runner_generative_3d_tier0_checkpoints() {
    let spec = rusty_grid_core::task::Generative3DSpec::new_prompt("procedural drone".to_string())
        .with_engine("sdf")
        .with_quality("fast");
    let task = Task::new(
        TaskSpec::Generative3D(spec),
        TaskRequirements::generic(1, 30),
    );

    let (cp_tx, mut cp_rx) = mpsc::channel(10);
    let task_clone = task.clone();
    let runner_clone = test_runner(false);

    let run_handle = tokio::spawn(async move {
        runner_clone
            .execute_task_with_checkpoint(&task_clone, None, Some(cp_tx), None, None)
            .await
    });

    // Collect emitted checkpoints
    let mut checkpoints = Vec::new();
    while let Some(msg) = cp_rx.recv().await {
        if let WorkerMessage::Checkpoint {
            sequence,
            delta_state,
            ..
        } = msg
        {
            checkpoints.push((sequence, delta_state));
        }
    }

    let res = run_handle.await.expect("task must join");
    assert!(res.is_success());
    assert_eq!(res.exit_code, 0);

    // Verify sequential checkpoints 1..4
    assert_eq!(checkpoints.len(), 4);
    assert_eq!(checkpoints[0].0, 1);
    assert_eq!(checkpoints[1].0, 2);
    assert_eq!(checkpoints[2].0, 3);
    assert_eq!(checkpoints[3].0, 4);

    let delta1: serde_json::Value = serde_json::from_slice(checkpoints[0].1.as_slice()).unwrap();
    assert_eq!(delta1["stage"], "sdf_geometry");
    assert_eq!(delta1["progress"], 0.25);

    let delta4: serde_json::Value = serde_json::from_slice(checkpoints[3].1.as_slice()).unwrap();
    assert_eq!(delta4["stage"], "gltf_pack");
    assert_eq!(delta4["progress"], 1.00);

    // Verify asset bytes
    assert!(res.asset_bytes.is_some());
    let asset = res.asset_bytes.unwrap();
    assert!(asset.len() >= 20);
    assert_eq!(&asset.as_slice()[0..4], b"glTF");
}

#[cfg(feature = "3d")]
#[tokio::test]
async fn test_runner_autorig_checkpoints() {
    // Generate a small mesh first
    let gen_spec = rusty_grid_core::task::Generative3DSpec::new_prompt("cylinder".to_string())
        .with_engine("sdf")
        .with_quality("fast");
    let (mesh_bytes, _) = crate::gen3d::generate_procedural_3d(&gen_spec).expect("mesh gen failed");

    let rig_spec = rusty_grid_core::task::AutoRigSpec::new(mesh_bytes, "biped")
        .with_animations(vec!["idle".to_string()]);
    let task = Task::new(
        TaskSpec::AutoRig(rig_spec),
        TaskRequirements::generic(1, 30),
    );

    let (cp_tx, mut cp_rx) = mpsc::channel(10);
    let task_clone = task.clone();
    let runner_clone = test_runner(false);

    let run_handle = tokio::spawn(async move {
        runner_clone
            .execute_task_with_checkpoint(&task_clone, None, Some(cp_tx), None, None)
            .await
    });

    // Collect emitted checkpoints
    let mut checkpoints = Vec::new();
    while let Some(msg) = cp_rx.recv().await {
        if let WorkerMessage::Checkpoint {
            sequence,
            delta_state,
            ..
        } = msg
        {
            checkpoints.push((sequence, delta_state));
        }
    }

    let res = run_handle.await.expect("task must join");
    assert!(res.is_success());
    assert_eq!(res.exit_code, 0);

    // Verify sequential checkpoints 1..4
    assert_eq!(checkpoints.len(), 4);
    assert_eq!(checkpoints[0].0, 1);
    assert_eq!(checkpoints[1].0, 2);
    assert_eq!(checkpoints[2].0, 3);
    assert_eq!(checkpoints[3].0, 4);

    let delta1: serde_json::Value = serde_json::from_slice(checkpoints[0].1.as_slice()).unwrap();
    assert_eq!(delta1["stage"], "landmark_extraction");
    assert_eq!(delta1["progress"], 0.25);

    let delta4: serde_json::Value = serde_json::from_slice(checkpoints[3].1.as_slice()).unwrap();
    assert_eq!(delta4["stage"], "animation_export");
    assert_eq!(delta4["progress"], 1.00);

    // Verify asset bytes
    assert!(res.asset_bytes.is_some());
    let asset = res.asset_bytes.unwrap();
    assert!(asset.len() >= 20);
    assert_eq!(&asset.as_slice()[0..4], b"glTF");
}

#[tokio::test]
async fn test_spawn_simulated_gpu_job_stops_when_stop_flag_raised() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let guard = super::StopOnDrop(std::sync::Arc::clone(&stop));
    drop(guard);
    assert!(
        stop.load(Ordering::Relaxed),
        "StopOnDrop must raise the stop flag on drop"
    );

    let interrupted = super::spawn_simulated_gpu_job(
        "stop_flag_test".into(),
        Vec::new(),
        Uuid::new_v4(),
        64,
        16,
        stop,
    )
    .await
    .expect("blocking task must join");
    match interrupted {
        Err(crate::gpu::GpuError::Interrupted(_)) => {}
        Err(other) => {
            panic!("expected GpuError::Interrupted when stop flag is raised, got Err({other:?})")
        }
        Ok(done) => panic!(
            "expected GpuError::Interrupted when stop flag is raised, got Ok(elapsed_ms={})",
            done.elapsed_ms
        ),
    }

    let unstopped = super::spawn_simulated_gpu_job(
        "stop_flag_control".into(),
        Vec::new(),
        Uuid::new_v4(),
        64,
        16,
        std::sync::Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("control blocking task must join");
    if let Err(err) = unstopped {
        panic!("expected Ok when stop flag stays false, got Err({err:?})");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_process_task_checkpoint_periodic_cancel_restore_and_output_exclusion() {
    let sandboxes = tempfile::tempdir().unwrap();
    let cfg = RunnerConfig::new(SandboxConfig::new(sandboxes.path()))
        .with_checkpoint_poll_interval(Duration::from_millis(50));
    let runner = TaskRunner::new(Uuid::new_v4(), test_capabilities(false), cfg);

    // 1. ShellScript writes a checkpoint file, ignores spoofed env var, writes a real output,
    //    and gets cancelled so final emission also fires.
    let mut env = HashMap::new();
    env.insert(
        "OXIDESWARM_CHECKPOINT_DIR".to_string(),
        "/tmp/spoofed_cp_dir".to_string(),
    );
    let script = r#"
set -e
if [ -f "$OXIDESWARM_CHECKPOINT_DIR/step1.done" ]; then
  echo "resumed_step2"
  echo "final" > out.txt
  exit 0
fi
echo "step1_payload" > "$OXIDESWARM_CHECKPOINT_DIR/step1.done"
echo "secret_cp" > "$OXIDESWARM_CHECKPOINT_DIR/internal.bin"
echo "waiting"
sleep 5
"#;
    let mut task = Task::new(
        TaskSpec::ShellScript {
            script: script.to_string(),
            interpreter: None,
            env,
        },
        TaskRequirements::generic(1, 30),
    );
    task.output_globs = vec!["**/*".to_string()];

    let (cp_tx, mut cp_rx) = mpsc::channel(16);
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let runner_clone = TaskRunner::new(
        Uuid::new_v4(),
        test_capabilities(false),
        RunnerConfig::new(SandboxConfig::new(sandboxes.path()))
            .with_checkpoint_poll_interval(Duration::from_millis(50)),
    );
    let task_clone = task.clone();
    let handle = tokio::spawn(async move {
        runner_clone
            .execute_task_with_checkpoint(&task_clone, None, Some(cp_tx), None, Some(cancel_rx))
            .await
    });

    // Wait for first periodic OXCP1 checkpoint.
    let first_msg = tokio::time::timeout(Duration::from_secs(10), cp_rx.recv())
        .await
        .expect("timed out waiting for periodic OXCP1 checkpoint")
        .expect("checkpoint channel closed");
    let (seq1, delta1) = match first_msg {
        WorkerMessage::Checkpoint {
            sequence,
            delta_state,
            ..
        } => (sequence, delta_state),
        other => panic!("unexpected message: {other:?}"),
    };
    assert_eq!(seq1, 1);
    assert!(delta1.as_slice().starts_with(b"OXCP1\x01"));

    let _ = cancel_tx.send("preempt".to_string());
    let cancelled_res = handle.await.unwrap();
    assert_eq!(cancelled_res.exit_code, super::EXIT_CODE_CANCELLED);

    // 2. Resume on a second runner with seq=1 checkpoint; next emitted sequence must be 2,
    //    and output_globs='**/*' must exclude .oxideswarm_checkpoint.
    let cp_data = CheckpointData {
        sequence: seq1,
        delta_state: delta1,
        timestamp: 100,
    };
    let (cp_tx2, mut cp_rx2) = mpsc::channel(16);
    let mut task2 = task.clone();
    task2.spec = TaskSpec::ShellScript {
        script: r#"
set -e
test -f "$OXIDESWARM_CHECKPOINT_DIR/step1.done"
echo "step2_done" > "$OXIDESWARM_CHECKPOINT_DIR/step2.done"
echo "out_ok" > out.txt
echo "resumed_ok"
sleep 0.15
"#
        .to_string(),
        interpreter: None,
        env: HashMap::new(),
    };
    let res2 = runner
        .execute_task_with_checkpoint(&task2, Some(&cp_data), Some(cp_tx2), None, None)
        .await;
    assert!(res2.is_success(), "resumed task failed: {:?}", res2.error);
    assert!(res2.stdout_str().contains("resumed_ok"));
    let out_paths: Vec<&str> = res2.outputs.iter().map(|o| o.path.as_str()).collect();
    assert!(out_paths.contains(&"out.txt"), "outputs={out_paths:?}");
    assert!(
        !out_paths
            .iter()
            .any(|p| p.contains(".oxideswarm_checkpoint")),
        "checkpoint dir must be excluded from outputs: {out_paths:?}"
    );

    if let Ok(Some(WorkerMessage::Checkpoint { sequence, .. })) =
        tokio::time::timeout(Duration::from_millis(200), cp_rx2.recv()).await
    {
        assert_eq!(sequence, 2, "resumed checkpoint sequence must be S + 1");
    }

    // 3. Non-OXCP1 JSON checkpoint is silently ignored without failing Command.
    let json_cp = CheckpointData {
        sequence: 9,
        delta_state: Bytes::from_static(b"{\"progress\":0.5,\"stage\":\"generative_3d\"}"),
        timestamp: 200,
    };
    let cmd_task = Task::new(
        TaskSpec::command(
            "sh",
            vec![
                "-c".to_string(),
                "test -n \"$OXIDESWARM_CHECKPOINT_DIR\" && test -d \"$OXIDESWARM_CHECKPOINT_DIR\" && [ \"$(ls -A \"$OXIDESWARM_CHECKPOINT_DIR\" | wc -l)\" -eq 0 ]".to_string(),
            ],
        ),
        TaskRequirements::generic(1, 30),
    );
    let cmd_res = runner
        .execute_task_with_checkpoint(&cmd_task, Some(&json_cp), None, None, None)
        .await;
    assert!(
        cmd_res.is_success(),
        "non-OXCP1 payload must be ignored cleanly: {:?}",
        cmd_res.error
    );

    // 4. expected_outputs targeting .oxideswarm_checkpoint (including mixed-case & ./) is rejected.
    for bad_path in [
        ".oxideswarm_checkpoint/secret.txt",
        ".OXIDESWARM_CHECKPOINT/secret.txt",
        "./.Oxideswarm_Checkpoint/secret.txt",
    ] {
        let mut bad_expected = Task::new(
            TaskSpec::shell_script("echo x > \"$OXIDESWARM_CHECKPOINT_DIR/secret.txt\""),
            TaskRequirements::generic(1, 30),
        );
        bad_expected.expected_outputs = vec![bad_path.to_string()];
        let bad_res = runner.execute_task(&bad_expected, None, None).await;
        assert!(!bad_res.is_success(), "expected '{bad_path}' to fail");
        assert!(
            bad_res
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("reserved checkpoint directory"),
            "{bad_path}: {:?}",
            bad_res.error
        );
    }

    // 5. Oversized checkpoint directory skips emission gracefully without failing the task.
    let oversize_task = Task::new(
        TaskSpec::shell_script(
            "dd if=/dev/zero of=\"$OXIDESWARM_CHECKPOINT_DIR/big.bin\" bs=1048576 count=13 2>/dev/null; sleep 0.15; echo ok",
        ),
        TaskRequirements::generic(1, 30),
    );
    let (cp_tx3, mut cp_rx3) = mpsc::channel(16);
    let over_res = runner
        .execute_task_with_checkpoint(&oversize_task, None, Some(cp_tx3), None, None)
        .await;
    assert!(over_res.is_success(), "{:?}", over_res.error);
    assert!(cp_rx3.try_recv().is_err());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn test_macos_seatbelt_isolation_injects_and_allows_checkpoint_dir() {
    let sandboxes = tempfile::tempdir().unwrap();
    if crate::isolation::verify_isolation_support(
        crate::isolation::IsolationLevel::Fs,
        sandboxes.path(),
    )
    .await
    .is_err()
    {
        return;
    }
    let mut cfg = RunnerConfig::new(SandboxConfig::new(sandboxes.path()))
        .with_isolation(crate::isolation::IsolationLevel::Fs)
        .with_checkpoint_poll_interval(Duration::from_millis(50));
    cfg.host_dirs = crate::isolation::HostDirs::detect();
    let runner = TaskRunner::new(Uuid::new_v4(), test_capabilities(false), cfg);

    let mut env = HashMap::new();
    env.insert(
        "OXIDESWARM_CHECKPOINT_DIR".to_string(),
        "/tmp/cannot_spoof".to_string(),
    );
    let task = Task::new(
        TaskSpec::ShellScript {
            script: r#"
set -e
case "$OXIDESWARM_CHECKPOINT_DIR" in
  /tmp/cannot_spoof) echo "spoofed"; exit 9 ;;
esac
echo "seatbelt_cp_ok" > "$OXIDESWARM_CHECKPOINT_DIR/state.txt"
sleep 0.15
cat "$OXIDESWARM_CHECKPOINT_DIR/state.txt"
"#
            .to_string(),
            interpreter: None,
            env,
        },
        TaskRequirements::generic(1, 30),
    );

    let (cp_tx, mut cp_rx) = mpsc::channel(16);
    let res = runner
        .execute_task_with_checkpoint(&task, None, Some(cp_tx), None, None)
        .await;
    assert!(
        res.is_success(),
        "Seatbelt task failed: {:?} stderr={}",
        res.error,
        res.stderr_str()
    );
    assert!(res.stdout_str().contains("seatbelt_cp_ok"));
    let cp_msg = cp_rx
        .try_recv()
        .expect("expected OXCP1 checkpoint under Seatbelt");
    match cp_msg {
        WorkerMessage::Checkpoint { delta_state, .. } => {
            assert!(delta_state.as_slice().starts_with(b"OXCP1\x01"));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn test_restore_builtin_hash_checkpoint_saturates_u64_iteration_overflow() {
    let mut valid_bin = Vec::with_capacity(16);
    valid_bin.extend_from_slice(&42u64.to_le_bytes());
    valid_bin.extend_from_slice(&0x1234u64.to_le_bytes());
    assert_eq!(
        restore_builtin_hash_checkpoint(&valid_bin),
        Some((42, 0x1234))
    );

    let mut overflow_bin = Vec::with_capacity(16);
    overflow_bin.extend_from_slice(&(1u64 << 32).to_le_bytes());
    overflow_bin.extend_from_slice(&0xdead_beefu64.to_le_bytes());
    assert_eq!(
        restore_builtin_hash_checkpoint(&overflow_bin),
        Some((u32::MAX, 0xdead_beef))
    );

    let mut max_bin = Vec::with_capacity(16);
    max_bin.extend_from_slice(&u64::MAX.to_le_bytes());
    max_bin.extend_from_slice(&0xfeedu64.to_le_bytes());
    assert_eq!(
        restore_builtin_hash_checkpoint(&max_bin),
        Some((u32::MAX, 0xfeed))
    );

    let valid_json = br#"{"iteration":12,"state":34}"#;
    assert_eq!(restore_builtin_hash_checkpoint(valid_json), Some((12, 34)));

    let overflow_json = br#"{"iteration":4294967296,"state":99}"#;
    assert_eq!(
        restore_builtin_hash_checkpoint(overflow_json),
        Some((u32::MAX, 99))
    );

    assert_eq!(restore_builtin_hash_checkpoint(&[1, 2, 3]), None);
    assert_eq!(restore_builtin_hash_checkpoint(br#"{"iteration":1}"#), None);
    assert_eq!(
        restore_builtin_hash_checkpoint(br#"{"iteration":1,"other":"missing_state_field"}"#),
        None
    );
}
