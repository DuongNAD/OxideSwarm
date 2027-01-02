use super::*;
use rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE;
use rusty_grid_core::task::TaskRequirements;

/// Generous condition-wait bound for async client tests under parallel CPU load (`TEST-60`).
const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

#[test]
fn test_worker_config_builder() {
    let id = Uuid::new_v4();
    let config = WorkerConfig::new("127.0.0.1:8088")
        .with_worker_id(id)
        .with_name("test-node")
        .with_cores(16)
        .with_simulate_gpu(true)
        .with_handshake_timeout(Duration::from_secs(10))
        .with_sandbox_base_dir(PathBuf::from("/tmp/custom_sb"))
        .with_keep_sandboxes(true)
        .with_max_output_bytes(5 * 1024 * 1024)
        .with_tags(vec!["fast".into(), "gpu".into()]);

    assert_eq!(config.master_addr, "127.0.0.1:8088");
    assert_eq!(config.worker_id, Some(id));
    assert_eq!(config.name.as_deref(), Some("test-node"));
    assert_eq!(config.cores, Some(16));
    assert!(config.simulate_gpu);
    assert_eq!(
        config.sandbox_base_dir,
        Some(PathBuf::from("/tmp/custom_sb"))
    );
    assert!(config.keep_sandboxes);
    assert_eq!(config.max_output_bytes, 5 * 1024 * 1024);
    assert_eq!(config.tags.len(), 2);
}

// ---- GPU advertising: `--gpu` is a request, only an engine that works is a claim ----------
// (These read `RUSTY_GRID_ENABLE_PHYSICAL_GPU` through the policy; run them without it set.)

fn gpu_test_client(config: WorkerConfig) -> WorkerClient {
    WorkerClient::new(
        config
            .with_name("gpu-policy-test")
            .with_cores(2)
            .with_no_battery(true),
    )
}

#[test]
fn plain_worker_advertises_no_gpu_and_does_not_look_for_one() {
    // The library default: a test cluster on a laptop must not grow GPU workers, even in a
    // build that has the wgpu engine and a GPU in the machine.
    let client = gpu_test_client(WorkerConfig::new("127.0.0.1:9999"));
    assert!(!client.capabilities().can_execute_gpu());
    assert!(client.capabilities().gpu_device_name.is_none());
    assert!(client.gpu_notices().is_empty());
}

#[test]
fn gpu_flag_advertises_a_gpu_only_if_this_binary_can_use_one() {
    let client = gpu_test_client(WorkerConfig::new("127.0.0.1:9999").with_gpu(true));
    let caps = client.capabilities();
    assert!(!caps.is_simulated_gpu, "--gpu never means the simulator");
    assert_eq!(caps.has_gpu, caps.can_execute_gpu());
    if !crate::gpu::WGPU_COMPILED {
        // Used to be: has_gpu = true, name "Physical GPU (Manual Override)", tasks run on the CPU.
        assert!(!caps.has_gpu);
        assert!(caps.gpu_device_name.is_none());
        let notices = client.gpu_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].level, NoticeLevel::Warn);
        assert!(
            notices[0].message.contains("--features gpu-wgpu"),
            "{}",
            notices[0].message
        );
    } else if caps.has_gpu {
        let name = caps.gpu_device_name.as_deref().expect("the adapter's name");
        assert_ne!(name, "Physical GPU (Manual Override)");
        assert!(client.gpu_notices()[0].message.contains(name));
    } else {
        assert_eq!(client.gpu_notices()[0].level, NoticeLevel::Warn);
    }
}

#[test]
fn gpu_autodetect_follows_the_same_rule_and_is_quiet_when_nothing_was_insisted_on() {
    let client = gpu_test_client(WorkerConfig::new("127.0.0.1:9999").with_gpu_autodetect(true));
    let caps = client.capabilities();
    assert!(!caps.is_simulated_gpu);
    assert_eq!(caps.has_gpu, caps.can_execute_gpu());
    if !crate::gpu::WGPU_COMPILED {
        assert!(!caps.has_gpu);
    }
    // Without --gpu nothing is a warning: it just says what happened.
    assert!(client
        .gpu_notices()
        .iter()
        .all(|n| n.level == NoticeLevel::Info));
    assert_eq!(client.gpu_notices().len(), 1);
}

#[test]
fn no_gpu_and_simulate_gpu_are_unaffected_by_the_engine() {
    let none = gpu_test_client(
        WorkerConfig::new("127.0.0.1:9999")
            .with_gpu(true)
            .with_gpu_autodetect(true)
            .with_no_gpu(true),
    );
    assert!(!none.capabilities().can_execute_gpu());

    let simulated = gpu_test_client(
        WorkerConfig::new("127.0.0.1:9999")
            .with_simulate_gpu(true)
            .with_gpu_autodetect(true),
    );
    let caps = simulated.capabilities();
    assert!(caps.has_gpu && caps.is_simulated_gpu);
    assert_eq!(
        caps.gpu_device_name.as_deref(),
        Some("Simulated Virtual GPU (Matrix Engine)")
    );
    assert!(simulated.gpu_notices()[0].message.contains("SIMULATED"));
}

#[test]
fn test_worker_config_cluster_secret_and_connect_timeout() {
    let default = WorkerConfig::new("127.0.0.1:8088");
    assert!(default.cluster_secret.is_none());
    assert_eq!(default.connect_timeout, DEFAULT_CONNECT_TIMEOUT);

    let secret = ClusterSecret::from_bytes(&[7u8; 32]).unwrap();
    let config = WorkerConfig::new("127.0.0.1:8088")
        .with_cluster_secret(secret.clone())
        .with_connect_timeout(Duration::from_secs(2));
    assert_eq!(config.cluster_secret.as_ref(), Some(&secret));
    assert_eq!(config.connect_timeout, Duration::from_secs(2));
    // Debug output (e.g. in logs) never reveals the secret.
    assert!(!format!("{config:?}").contains(&secret.to_hex()));
}

#[tokio::test]
async fn test_shutdown_requested_resolves_on_flag_or_dropped_sender_only() {
    // Pending while the flag is false and the sender is alive.
    let (tx, mut rx) = watch::channel(false);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), shutdown_requested(&mut rx))
            .await
            .is_err()
    );

    // Resolves when the flag flips ...
    let waiter = tokio::spawn(async move {
        shutdown_requested(&mut rx).await;
    });
    tx.send(true).unwrap();
    tokio::time::timeout(TEST_WAIT_TIMEOUT, waiter)
        .await
        .expect("waited up to 60s for shutdown_requested waiter to wake after flag flip")
        .unwrap();

    // ... when it was already set before waiting, and when the sender is gone.
    let (tx, mut rx) = watch::channel(true);
    shutdown_requested(&mut rx).await;
    drop(tx);
    let (tx, mut rx) = watch::channel(false);
    drop(tx);
    shutdown_requested(&mut rx).await;
}

#[test]
fn test_worker_client_initialization_preserves_id_and_capabilities() {
    let id = Uuid::new_v4();
    let config = WorkerConfig::new("127.0.0.1:9999")
        .with_worker_id(id)
        .with_name("gpu-worker")
        .with_cores(8)
        .with_simulate_gpu(true)
        .with_no_battery(true);

    let client = WorkerClient::new(config);
    assert_eq!(client.worker_id(), id);
    assert_eq!(client.capabilities().cpu_cores, 8);
    assert!(client.capabilities().can_execute_gpu());
    assert!(client.capabilities().is_simulated_gpu);
    assert!(client.capabilities().mobile.is_none());
    assert_eq!(client.concurrency_semaphore().available_permits(), 8);
}

#[test]
fn test_worker_config_no_battery_disables_host_battery_probe() {
    #[derive(Default)]
    struct WarnVisitor(String);
    impl tracing::field::Visit for WarnVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.0.push_str(value);
            }
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                use std::fmt::Write;
                let _ = write!(&mut self.0, "{value:?}");
            }
        }
    }
    struct WarnCollector {
        warnings: Arc<std::sync::Mutex<Vec<String>>>,
        thread_id: std::thread::ThreadId,
    }
    impl tracing::Subscriber for WarnCollector {
        fn register_callsite(
            &self,
            metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if *metadata.level() <= tracing::Level::WARN {
                tracing::subscriber::Interest::always()
            } else {
                tracing::subscriber::Interest::never()
            }
        }
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }
        fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
            Some(tracing::metadata::LevelFilter::WARN)
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN
                && std::thread::current().id() == self.thread_id
            {
                let mut v = WarnVisitor::default();
                event.record(&mut v);
                self.warnings.lock().unwrap().push(v.0);
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    let warnings: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let thread_id = std::thread::current().id();
    let dispatch = tracing::Dispatch::new(WarnCollector {
        warnings: warnings.clone(),
        thread_id,
    });
    // Keep a second `Dispatch` alive in `tracing_core`'s global `LOCKED_DISPATCHERS` registry so
    // `DISPATCHERS.has_just_one` is `false`. Otherwise, in `tracing-core 0.1.x`, if another test
    // thread hits the `no_battery` callsite for the first time while only one scoped `Dispatch`
    // exists, `DefaultCallsite::register` uses `Rebuilder::JustOne` (`dispatcher::get_default` on
    // that other thread, which is `NoSubscriber`) and caches `Interest::never()`.
    let _second_dispatch = tracing::Dispatch::new(WarnCollector {
        warnings: warnings.clone(),
        thread_id,
    });

    tracing::dispatcher::with_default(&dispatch, || {
        rusty_grid_core::capabilities::with_test_battery_probe((Some(10), Some(false)), || {
            tracing::callsite::rebuild_interest_cache();
            let default_cfg = WorkerConfig::new("127.0.0.1:9999");
            assert!(!default_cfg.no_battery);
            let default_client = WorkerClient::new(default_cfg);
            assert!(
                    !warnings
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|w| w.contains("Host battery and thermal protection is disabled (no_battery=true)")),
                    "without with_no_battery(true), WorkerClient::new must not emit the no_battery warning"
                );
            assert_eq!(
                    default_client
                        .capabilities()
                        .mobile
                        .as_ref()
                        .and_then(|m| m.battery_pct),
                    Some(10),
                    "without with_no_battery(true), WorkerClient::new must observe the 10 % battery probe"
                );
            assert_eq!(
                    default_client
                        .mobile_telemetry()
                        .snapshot()
                        .and_then(|s| s.battery_pct),
                    Some(10),
                    "without with_no_battery(true), a 10 % discharging battery probe must populate mobile_telemetry()"
                );

            let from_opts_client =
                WorkerClient::from_options("127.0.0.1:9999", Some("opts".into()), Some(2), false);
            assert_eq!(
                from_opts_client
                    .capabilities()
                    .mobile
                    .as_ref()
                    .and_then(|m| m.battery_pct),
                Some(10),
                "WorkerClient::from_options must keep host battery protection enabled"
            );

            warnings.lock().unwrap().clear();
            tracing::callsite::rebuild_interest_cache();
            let no_bat_cfg = WorkerConfig::new("127.0.0.1:9999").with_no_battery(true);
            assert!(no_bat_cfg.no_battery);
            let client = WorkerClient::new(no_bat_cfg);
            assert!(
                    warnings
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|w| w.contains("Host battery and thermal protection is disabled (no_battery=true)")),
                    "with_no_battery(true) must emit a tracing::warn! when WorkerClient::new initializes, got: {:?}",
                    *warnings.lock().unwrap()
                );
            assert!(
                    client.capabilities().mobile.is_none(),
                    "with_no_battery(true) must suppress host battery detection even when the battery probe reports 10 %"
                );
            assert!(
                    client.mobile_telemetry().snapshot().is_none(),
                    "with_no_battery(true) must leave mobile telemetry handle empty unless fed externally"
                );

            let testing_client =
                WorkerClient::for_testing("127.0.0.1:9999", Some("test".into()), Some(2), false);
            assert!(
                testing_client.capabilities().mobile.is_none(),
                "WorkerClient::for_testing must suppress host battery detection"
            );

            warnings.lock().unwrap().clear();
            tracing::callsite::rebuild_interest_cache();
            let _ = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
            assert!(
                    !warnings
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|w| w.contains("P2P minimal preset is enabled (p2p_minimal_preset=true)")),
                    "without with_p2p_minimal_preset(true), WorkerClient::new must not emit the p2p_minimal_preset warning"
                );

            warnings.lock().unwrap().clear();
            tracing::callsite::rebuild_interest_cache();
            let min_cfg = WorkerConfig::new("127.0.0.1:9999")
                .with_no_battery(true)
                .with_p2p_minimal_preset(true);
            assert!(min_cfg.p2p_minimal_preset);
            let _ = WorkerClient::new(min_cfg);
            assert!(
                    warnings
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|w| w.contains("P2P minimal preset is enabled (p2p_minimal_preset=true)")),
                    "with_p2p_minimal_preset(true) must emit a tracing::warn! when WorkerClient::new initializes, got: {:?}",
                    *warnings.lock().unwrap()
                );
        });
    });

    let client_source = include_str!("../client.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(
            !client_source
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .any(|l| l.contains("RUSTY_GRID_P2P_MINIMAL")),
            "crates/worker/src/client.rs library code must not read RUSTY_GRID_P2P_MINIMAL from the environment"
        );
}

/// Design 0021: a task is refused before anything touches the sandbox base when its private
/// root was replaced (a link stands in for another user's directory), so the reclaim of a
/// leftover sandbox never runs behind the link.
#[cfg(unix)]
#[tokio::test]
async fn test_assign_refuses_a_task_before_touching_a_replaced_sandbox_root() {
    let temp = tempfile::tempdir().unwrap();
    let temp_str = temp.path().to_str().unwrap().to_string();
    let sandbox_cfg = crate::sandbox::SandboxConfig::from_env(
        |name| (name == "TMPDIR").then(|| temp_str.clone()),
        PathBuf::from("/unused/platform/tmp"),
    );
    let root = sandbox_cfg.base_dir.parent().unwrap().to_path_buf();
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &root).unwrap();

    let mut client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_cores(2)
            .with_no_battery(true),
    );
    client.sandbox_base_dir = sandbox_cfg.base_dir.clone();
    client.runner = Arc::new(TaskRunner::new(
        client.worker_id(),
        client.capabilities().clone(),
        crate::runner::RunnerConfig::new(sandbox_cfg),
    ));

    let task = Task::new(
        rusty_grid_core::task::TaskSpec::command("echo", vec!["x".into()]),
        TaskRequirements::generic(1, 10),
    );
    // A leftover sandbox of this task id, reached through the link.
    let leftover = elsewhere.join("sandboxes").join(task.id.to_string());
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("keep"), b"x").unwrap();

    let (tx, mut rx) = mpsc::channel(16);
    client.handle_assign_task(task.clone(), tx).await;
    match rx.recv().await.expect("a result for the refused task") {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            error,
            ..
        } => {
            assert_eq!(task_id, task.id);
            assert_eq!(exit_code, EXIT_CODE_GENERAL_ERROR);
            let error = error.unwrap_or_default();
            assert!(error.contains("symbolic link"), "{error}");
        }
        other => panic!("expected the refusal as a TaskResult, got {other:?}"),
    }
    assert!(
        leftover.join("keep").exists(),
        "the reclaim must not run behind a replaced root"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn test_assign_refuses_a_task_before_touching_a_replaced_sandbox_base_on_windows() {
    let temp = tempfile::tempdir().unwrap();
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let base_junction = temp.path().join("sandboxes_junction");
    use std::os::windows::process::CommandExt;
    let mk = std::process::Command::new("cmd")
        .creation_flags(rusty_grid_core::capabilities::WINDOWS_CREATE_NO_WINDOW)
        .args(["/C", "mklink", "/J"])
        .arg(&base_junction)
        .arg(&elsewhere)
        .output()
        .expect("mklink /J");
    assert!(mk.status.success());

    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_cores(2)
            .with_no_battery(true)
            .with_sandbox_base_dir(&base_junction),
    );
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::command("cmd", vec!["/C".into(), "echo".into()]),
        TaskRequirements::generic(1, 10),
    );
    let leftover = elsewhere.join(task.id.to_string());
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("keep"), b"x").unwrap();

    let (tx, mut rx) = mpsc::channel(16);
    client.handle_assign_task(task.clone(), tx).await;
    match rx.recv().await.expect("a result for the refused task") {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            error,
            ..
        } => {
            assert_eq!(task_id, task.id);
            assert_eq!(exit_code, EXIT_CODE_GENERAL_ERROR);
            let error = error.unwrap_or_default();
            assert!(error.contains("reparse point"), "{error}");
        }
        other => panic!("expected the refusal as a TaskResult, got {other:?}"),
    }
    assert!(
        leftover.join("keep").exists(),
        "the reclaim must not run behind a junction base"
    );
}

#[tokio::test]
async fn test_worker_client_handle_assign_and_cancel_task() {
    let config = WorkerConfig::new("127.0.0.1:9999")
        .with_cores(4)
        .with_no_battery(true);
    let client = WorkerClient::new(config);
    let (tx, mut rx) = mpsc::channel(16);

    // Sleep for 60s
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::command("sleep", vec!["60".into()]),
        TaskRequirements::generic(1, 30),
    );
    let task_id = task.id;

    client.handle_assign_task(task, tx).await;

    // Verify task progress message emitted
    let progress = rx.recv().await.expect("progress message");
    match progress {
        WorkerMessage::TaskProgress {
            task_id: pid,
            status,
            ..
        } => {
            assert_eq!(pid, task_id);
            assert_eq!(status, TaskStatus::Running);
        }
        other => panic!("Expected TaskProgress, got {other:?}"),
    }

    // Cancel the task
    client
        .handle_cancel_task(task_id, Some("test cancellation".into()))
        .await;

    // Verify task result emitted with cancelled exit code
    let result = rx.recv().await.expect("result message");
    match result {
        WorkerMessage::TaskResult {
            task_id: rid,
            exit_code,
            error,
            ..
        } => {
            assert_eq!(rid, task_id);
            assert_eq!(exit_code, crate::runner::EXIT_CODE_CANCELLED);
            assert_eq!(exit_code, 130);
            assert!(error.unwrap().contains("test cancellation"));
        }
        other => panic!("Expected TaskResult, got {other:?}"),
    }
}

#[tokio::test]
async fn test_assign_task_that_was_cancelled_before_it_arrived_is_refused_not_run() {
    let config = WorkerConfig::new("127.0.0.1:9999")
        .with_cores(4)
        .with_no_battery(true);
    let client = WorkerClient::new(config);
    let (tx, mut rx) = mpsc::channel(16);
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::command("sleep", vec!["60".into()]),
        TaskRequirements::generic(1, 30),
    );
    let task_id = task.id;

    // The Master's CancelTask overtakes the task's AssignTask.
    client
        .handle_cancel_task(task_id, Some("client cancelled".into()))
        .await;
    client.handle_assign_task(task, tx.clone()).await;

    match rx.recv().await.expect("a cancelled result, not progress") {
        WorkerMessage::TaskResult {
            task_id: rid,
            exit_code,
            ..
        } => {
            assert_eq!(rid, task_id);
            assert_eq!(exit_code, crate::runner::EXIT_CODE_CANCELLED);
        }
        other => panic!("Expected a cancelled TaskResult, got {other:?}"),
    }
    assert!(
        client.active_task_table.read().await.is_empty(),
        "the cancelled task must not have been started"
    );

    // The memory is per cancel: a later, legitimate assignment of the same id runs.
    let again = Task::new(
        rusty_grid_core::task::TaskSpec::command("true", vec![]),
        TaskRequirements::generic(1, 30),
    );
    let mut again = again;
    again.id = task_id;
    client.handle_assign_task(again, tx).await;
    match rx.recv().await.expect("progress of the second run") {
        WorkerMessage::TaskProgress { task_id: pid, .. } => assert_eq!(pid, task_id),
        other => panic!("Expected TaskProgress, got {other:?}"),
    }
}

/// design 0082: a worker advertises one `ext:<id>` tag for each extension it understands (the
/// test registry here; none in a release build), and a user cannot set one.
#[test]
fn test_worker_advertises_ext_tags_for_the_extensions_it_understands() {
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9")
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    let tags = client.capabilities().tags.clone();
    for id in [0x8001u16, 0x8002, 0x8004] {
        assert!(tags.contains(&format!("ext:{id}")), "{tags:?}");
    }
    assert!(
        !tags.contains(&"ext:32771".to_string()),
        "the master-scope entry is not a worker need: {tags:?}"
    );
    // A user tag with the reserved prefix does not reach the advertised set.
    let spoofed = advertised_tags(&["ext:777".to_string()], 4, IsolationLevel::Off, &[], false);
    assert!(!spoofed.contains(&"ext:777".to_string()), "{spoofed:?}");
}

/// design 0082 D2.3: a worker refuses a task with a critical extension it does not know, or a
/// malformed list, with a failed result naming the id; it runs one with an unknown non-critical
/// extension.
#[tokio::test]
async fn test_assign_refuses_unknown_critical_extension_and_runs_unknown_non_critical() {
    use rusty_grid_core::task::Extension;
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_cores(4)
            .with_no_battery(true),
    );
    let (tx, mut rx) = mpsc::channel(16);
    let make = |ext: Extension| {
        let mut task = Task::new(
            rusty_grid_core::task::TaskSpec::command("true", vec![]),
            TaskRequirements::generic(1, 30),
        );
        task.extensions = vec![ext];
        task
    };

    let task = make(Extension {
        id: 0x1234,
        critical: true,
        bytes: vec![1],
    });
    let task_id = task.id;
    client.handle_assign_task(task, tx.clone()).await;
    match rx.recv().await.expect("a refusal") {
        WorkerMessage::TaskResult {
            task_id: rid,
            exit_code,
            error,
            ..
        } => {
            assert_eq!(rid, task_id);
            assert_ne!(exit_code, 0);
            let error = error.unwrap();
            assert!(
                error.contains("needs extension 4660, which this worker does not support"),
                "{error}"
            );
        }
        other => panic!("Expected a failed TaskResult, got {other:?}"),
    }
    assert!(client.active_task_table.read().await.is_empty());

    // Over a limit: refused the same way.
    let oversized = make(Extension {
        id: 0x1234,
        critical: false,
        bytes: vec![0; rusty_grid_core::task::MAX_EXTENSION_BYTES + 1],
    });
    client.handle_assign_task(oversized, tx.clone()).await;
    match rx.recv().await.expect("a refusal") {
        WorkerMessage::TaskResult { error, .. } => {
            assert!(error.unwrap().contains("limit is 65536"));
        }
        other => panic!("Expected a failed TaskResult, got {other:?}"),
    }

    // Unknown but not critical: ignored, the task runs.
    let task = make(Extension {
        id: 0x1234,
        critical: false,
        bytes: vec![1],
    });
    let task_id = task.id;
    client.handle_assign_task(task, tx).await;
    match rx.recv().await.expect("progress of the run") {
        WorkerMessage::TaskProgress { task_id: pid, .. } => assert_eq!(pid, task_id),
        other => panic!("Expected TaskProgress, got {other:?}"),
    }
}

#[tokio::test]
async fn test_worker_client_concurrency_bounded_by_cores() {
    let config = WorkerConfig::new("127.0.0.1:9999")
        .with_cores(2)
        .with_no_battery(true);
    let client = WorkerClient::new(config);
    assert_eq!(client.concurrency_semaphore().available_permits(), 2);
    assert_eq!(client.heartbeat_tracker().active_tasks(), 0);

    let (tx, mut rx) = mpsc::channel(16);

    // Spawn 2 tasks that take permits
    let t1 = Task::new(
        rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
        TaskRequirements::generic(1, 10),
    );
    let t2 = Task::new(
        rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
        TaskRequirements::generic(1, 10),
    );

    client.handle_assign_task(t1, tx.clone()).await;
    client.handle_assign_task(t2, tx.clone()).await;

    // Drain messages
    let mut progress_count = 0;
    let mut result_count = 0;

    for _ in 0..4 {
        match rx.recv().await.expect("message") {
            WorkerMessage::TaskProgress { .. } => progress_count += 1,
            WorkerMessage::TaskResult { .. } => result_count += 1,
            _ => {}
        }
    }

    assert_eq!(progress_count, 2);
    assert_eq!(result_count, 2);

    // Give a moment for ActiveTaskGuard drop tasks to execute
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(client.concurrency_semaphore().available_permits(), 2);
    assert_eq!(client.heartbeat_tracker().active_tasks(), 0);
}

#[tokio::test]
async fn test_worker_client_mobile_battery_rejection() {
    let client = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
    // Inject low battery mobile capabilities. The gate reads the live handle, not the
    // snapshot detected at startup, so that is where a platform app (or the poller) writes.
    client
        .mobile_telemetry()
        .set(Some(rusty_grid_core::capabilities::MobileCapabilities {
            os_version: "Android 14".into(),
            soc_model: "Snapdragon 8 Gen 3".into(),
            battery_pct: Some(10),    // Under 15%
            is_charging: Some(false), // Discharging
            thermal_throttled: false,
        }));

    let (tx, mut rx) = mpsc::channel(16);
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
        TaskRequirements::generic(1, 10),
    );
    let task_id = task.id;

    client.handle_assign_task(task, tx).await;

    let msg = rx.recv().await.expect("result message");
    match msg {
        WorkerMessage::TaskResult {
            task_id: rid,
            exit_code,
            error,
            ..
        } => {
            assert_eq!(rid, task_id);
            assert_eq!(exit_code, 1);
            assert!(error.unwrap().to_lowercase().contains("battery"));
        }
        other => panic!("Expected TaskResult, got {other:?}"),
    }
}

#[tokio::test]
async fn test_worker_client_backoff_reset_on_register_ack() {
    let (client_io, master_io) = tokio::io::duplex(4096);
    let config = WorkerConfig::new("127.0.0.1:9999").with_no_battery(true);
    let client = WorkerClient::new(config);
    let worker_id = client.worker_id();

    // Simulate master receiving Register and responding with RegisterAck(accepted: true)
    tokio::spawn(async move {
        let mut master_transport = MessageTransport::new(master_io);
        let msg = master_transport
            .recv_msg::<WorkerMessage>()
            .await
            .unwrap()
            .unwrap();
        match msg {
            WorkerMessage::Register { worker_id: wid, .. } => {
                assert_eq!(wid, worker_id);
                master_transport
                    .send_msg(&MasterMessage::RegisterAck {
                        accepted: true,
                        worker_id,
                        heartbeat_interval_secs: 3,
                        message: None,
                        protocol_version: PROTOCOL_VERSION_CURRENT,
                        features: ProtocolCapabilities::all_supported(),
                    })
                    .await
                    .unwrap();
            }
            other => panic!("Expected Register, got {other:?}"),
        }
    });

    let mut client_transport = MessageTransport::new(client_io);
    let mut backoff = ExponentialBackoff::new(BackoffConfig::default());
    // Simulate previous reconnection failures incrementing backoff attempt
    backoff.next_delay();
    backoff.next_delay();
    assert_eq!(backoff.attempt(), 2);

    let res = client.perform_handshake(&mut client_transport).await;
    assert!(res.is_ok());
    backoff.reset();
    assert_eq!(backoff.attempt(), 0);
}

#[tokio::test]
async fn test_worker_refuses_register_ack_with_protocol_version_1() {
    let (client_io, master_io) = tokio::io::duplex(4096);
    let client = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
    let worker_id = client.worker_id();

    tokio::spawn(async move {
        let mut master_transport = MessageTransport::new(master_io);
        let _ = master_transport
            .recv_msg::<WorkerMessage>()
            .await
            .unwrap()
            .unwrap();
        master_transport
            .send_msg(&MasterMessage::RegisterAck {
                accepted: true,
                worker_id,
                heartbeat_interval_secs: 3,
                message: None,
                protocol_version: 1,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
    });

    let mut client_transport = MessageTransport::new(client_io);
    let err = client
        .perform_handshake(&mut client_transport)
        .await
        .expect_err("worker must refuse a version 1 RegisterAck");
    let msg = err.to_string();
    assert!(
        msg.contains("1") && msg.contains(&PROTOCOL_VERSION_MIN_COMPATIBLE.to_string()),
        "{msg}"
    );

    // Also verify that a future Master protocol version (> PROTOCOL_VERSION_CURRENT) is refused.
    let (client_io2, server_io2) = tokio::io::duplex(4096);
    let future_ver = PROTOCOL_VERSION_CURRENT + 5;
    tokio::spawn(async move {
        let mut server_transport = MessageTransport::new(server_io2);
        let _ = server_transport
            .recv_msg::<WorkerMessage>()
            .await
            .unwrap()
            .unwrap();
        server_transport
            .send_msg(&MasterMessage::RegisterAck {
                accepted: true,
                worker_id,
                heartbeat_interval_secs: 3,
                message: None,
                protocol_version: future_ver,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
    });
    let mut client_transport2 = MessageTransport::new(client_io2);
    let err2 = client
        .perform_handshake(&mut client_transport2)
        .await
        .expect_err("worker must refuse a higher incompatible RegisterAck version");
    let msg2 = err2.to_string();
    assert!(
        msg2.contains(&future_ver.to_string())
            && msg2.contains(&PROTOCOL_VERSION_CURRENT.to_string()),
        "{msg2}"
    );
}

#[tokio::test]
async fn test_register_ack_feature_bits_gate_worker_capabilities() {
    use rusty_grid_core::blob::{BlobId, InputSource, TaskInput};
    use rusty_grid_core::task::{StagedFile, TaskRequirements, TaskSpec};

    let config = WorkerConfig::new("127.0.0.1:9999").with_no_battery(true);
    let client = WorkerClient::new(config);
    let worker_id = client.worker_id();

    // Master accepts registration and announces mobile-telemetry and blobs in `message`,
    // but clears FILE_STAGING, BLOB_TRANSFER, MOBILE_TELEMETRY, and CHECKPOINT_DELTA in `features`.
    let ack_features = ProtocolCapabilities::AEAD_ENCRYPTION;
    let (client_io, server_io) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let mut server_transport = MessageTransport::new(server_io);
        let _ = server_transport
            .recv_msg::<WorkerMessage>()
            .await
            .unwrap()
            .unwrap();
        server_transport
            .send_msg(&MasterMessage::RegisterAck {
                accepted: true,
                worker_id,
                heartbeat_interval_secs: 3,
                message: Some("features=mobile-telemetry,blobs".into()),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ack_features,
            })
            .await
            .unwrap();
    });

    let mut client_transport = MessageTransport::new(client_io);
    client
        .perform_handshake(&mut client_transport)
        .await
        .expect("handshake should succeed");

    assert_eq!(client.negotiated_features(), ack_features);
    assert!(
        !client.master_takes_mobile_telemetry.load(Ordering::Acquire),
        "MOBILE_TELEMETRY must stay disabled when RegisterAck.features omits it"
    );
    assert!(
        !client.master_has_blobs.load(Ordering::Acquire),
        "BLOB_TRANSFER must stay disabled when RegisterAck.features omits it"
    );

    let (outbound_tx, mut outbound_rx) = mpsc::channel(16);

    // 1. A task with staged_files must be refused when FILE_STAGING is not in negotiated_features.
    let mut staged_task = Task::new(
        TaskSpec::command("echo", vec!["hi".into()]),
        TaskRequirements::generic(1, 10),
    );
    staged_task.staged_files.push(StagedFile {
        path: "input.txt".into(),
        size: 2,
        sha256: [0u8; 32],
        executable: false,
        data: rusty_grid_core::task::Bytes::from_static(b"hi"),
    });
    client
        .handle_assign_task(staged_task.clone(), outbound_tx.clone())
        .await;
    match outbound_rx
        .recv()
        .await
        .expect("TaskResult for staged_task")
    {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            stderr,
            ..
        } => {
            assert_eq!(task_id, staged_task.id);
            assert_ne!(exit_code, 0);
            let stderr_str = String::from_utf8_lossy(stderr.as_ref());
            assert!(
                stderr_str.contains("FILE_STAGING"),
                "expected FILE_STAGING refusal, got: {stderr_str}"
            );
        }
        other => panic!("expected TaskResult, got {other:?}"),
    }

    // 2. A task with blob inputs must be refused when BLOB_TRANSFER is not in negotiated_features.
    let mut blob_task = Task::new(
        TaskSpec::command("echo", vec!["hi".into()]),
        TaskRequirements::generic(1, 10),
    );
    blob_task.inputs.push(TaskInput {
        path: "blob.bin".into(),
        source: InputSource::File {
            id: BlobId([1u8; 32]),
            size: 4,
            executable: false,
        },
    });
    client
        .handle_assign_task(blob_task.clone(), outbound_tx)
        .await;
    match outbound_rx.recv().await.expect("TaskResult for blob_task") {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            stderr,
            ..
        } => {
            assert_eq!(task_id, blob_task.id);
            assert_ne!(exit_code, 0);
            let stderr_str = String::from_utf8_lossy(stderr.as_ref());
            assert!(
                stderr_str.contains("BLOB_TRANSFER"),
                "expected BLOB_TRANSFER refusal, got: {stderr_str}"
            );
        }
        other => panic!("expected TaskResult, got {other:?}"),
    }
}

#[tokio::test]
async fn test_worker_redirection_portal() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Hold port 18080 (if not already held by another process) so the test proves it never
    // depends on a fixed port being free.
    let _occupied_18080 = tokio::net::TcpListener::bind("127.0.0.1:18080").await.ok();

    let (addr, shutdown_tx) = portal_fixture(
        PortalTarget::from("192.0.2.20:8088"),
        PORTAL_MAX_CONNECTIONS,
    )
    .await;

    // 1. Test browser navigation / redirect
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = stream.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.contains("307 Temporary Redirect"));
    assert!(resp.contains("Location: http://192.0.2.20:8080"));

    // 2. Test /api/status probe
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /api/status HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = stream.read(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.contains("200 OK"));
    assert!(resp.contains("\"role\":\"WORKER_PORTAL\""));
    assert!(resp.contains("http://192.0.2.20:8080"));

    let _ = shutdown_tx.send(true);
}

// ------------------------------------------------------------------------------------------
// Session lifecycle: task cleanup, duplicate ids, stale sandboxes
// ------------------------------------------------------------------------------------------

/// True while a process with `pid` exists (signal 0 only probes).
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Waits for the `Running` progress message of every task in `task_ids`, regardless of arrival
/// order.
async fn wait_all_running(rx: &mut mpsc::Receiver<WorkerMessage>, task_ids: &[TaskId]) {
    let mut remaining: std::collections::HashSet<TaskId> = task_ids.iter().copied().collect();
    let deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    let mut seen = Vec::new();
    while !remaining.is_empty() {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(WorkerMessage::TaskProgress {
                task_id: id,
                status: TaskStatus::Running,
                ..
            })) if remaining.remove(&id) => {}
            Ok(Some(msg)) => seen.push(msg.variant_name()),
            Ok(None) => panic!(
                "worker channel closed while waiting for tasks {remaining:?} Running progress (seen: {seen:?})"
            ),
            Err(_) => panic!(
                "waited up to {TEST_WAIT_TIMEOUT:?} for tasks {remaining:?} to report Running (seen: {seen:?})"
            ),
        }
    }
}

/// Waits for the `Running` progress message of `task_id`.
async fn wait_running(rx: &mut mpsc::Receiver<WorkerMessage>, task_id: TaskId) {
    wait_all_running(rx, &[task_id]).await;
}

fn test_client(dir: &std::path::Path, cores: usize) -> WorkerClient {
    WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_cores(cores)
            .with_sandbox_base_dir(dir)
            .with_no_battery(true),
    )
}

#[tokio::test]
async fn test_reassigned_task_id_stops_the_old_run_silently_and_the_new_run_owns_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let client = test_client(dir.path(), 2);
    let (tx, mut rx) = mpsc::channel(32);

    let mut task = Task::new(
        rusty_grid_core::task::TaskSpec::command("sleep", vec!["30".into()]),
        TaskRequirements::generic(1, 60),
    );
    let task_id = task.id;
    client.handle_assign_task(task.clone(), tx.clone()).await;
    wait_running(&mut rx, task_id).await;

    // The same id again (a re-dispatch): the old run must be gone before the new one starts,
    // otherwise both fight over `<sandbox>/<task id>`.
    task.spec = rusty_grid_core::task::TaskSpec::command("echo", vec!["second".into()]);
    client.handle_assign_task(task.clone(), tx.clone()).await;

    // Wait for the new run's result by condition (generous bound, never a short window), then for
    // the table to drain, then take whatever else was queued: the superseded run is already gone
    // by then, so a second result would be sitting in the channel (TEST-38).
    let mut results = Vec::new();
    let collect = |msg: WorkerMessage, results: &mut Vec<(i32, String, Option<String>)>| {
        if let WorkerMessage::TaskResult {
            exit_code,
            stdout,
            error,
            ..
        } = msg
        {
            results.push((
                exit_code,
                String::from_utf8_lossy(&stdout.0).to_string(),
                error,
            ));
        }
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while results.is_empty() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(msg)) => collect(msg, &mut results),
            other => panic!("no task result within 60 s: {other:?}"),
        }
    }
    while !client.active_task_table().read().await.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "active task table never drained"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    while let Ok(msg) = rx.try_recv() {
        collect(msg, &mut results);
    }
    assert_eq!(
            results.len(),
            1,
            "exactly one result: the new run's. The superseded run must not report a cancellation (the Master would record the task as cancelled): {results:?}"
        );
    assert_eq!(
        results[0].0, 0,
        "the re-dispatch must run, not fail: {results:?}"
    );
    assert!(results[0].1.contains("second"));

    // The old run's cleanup cannot have removed anything of the new run, and both are gone now.
    assert!(client.active_task_table().read().await.is_empty());
    let permits_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while client.concurrency_semaphore().available_permits() != 2 {
        assert!(
            tokio::time::Instant::now() < permits_deadline,
            "slots never came back"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn test_cleanup_of_an_old_run_never_removes_the_entry_of_a_newer_one() {
    let table: ActiveTaskTable = Arc::new(RwLock::new(HashMap::new()));
    let task_id = TaskId::new();
    let parked = tokio::spawn(std::future::pending::<()>());
    table.write().await.insert(
        task_id,
        TaskExecutionHandle {
            task_id,
            cancel_tx: None,
            abort_handle: parked.abort_handle(),
            child_pid: Arc::new(AtomicU32::new(0)),
            started_at_epoch_sec: 0,
            attempt: 2,
            suppress_result: Arc::new(AtomicBool::new(false)),
            join: None,
        },
    );

    // The first run of the id (attempt 1) finally ends and its guard cleans up after it.
    let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
    drop(ActiveTaskGuard {
        task_id,
        attempt: 1,
        heartbeat_tracker: Arc::new(HeartbeatTracker::new(Arc::new(AtomicUsize::new(1)))),
        keep_awake: Arc::new(crate::power::KeepAwakeController::noop(true)),
        active_task_table: Arc::clone(&table),
        runner: None,
        _permit: permit,
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
            table.read().await.get(&task_id).map(|h| h.attempt),
            Some(2),
            "the old run's cleanup removed the new run's entry (which would also drop its cancel handle)"
        );

    // The run that owns the entry does remove it.
    remove_active(&table, task_id, 2).await;
    assert!(table.read().await.is_empty());
    parked.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn test_cancel_all_active_tasks_kills_processes_and_sends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let client = test_client(dir.path(), 2);
    let (tx, mut rx) = mpsc::channel(32);

    let mut ids = Vec::new();
    let mut pids = Vec::new();
    for _ in 0..2 {
        let task = Task::new(
            rusty_grid_core::task::TaskSpec::command("sleep", vec!["30".into()]),
            TaskRequirements::generic(1, 60),
        );
        ids.push(task.id);
        client.handle_assign_task(task, tx.clone()).await;
    }
    wait_all_running(&mut rx, &ids).await;
    for id in &ids {
        // The `Running` report precedes the spawn of the child by a moment.
        let mut pid = 0;
        for _ in 0..100 {
            pid = client.active_task_table().read().await[id]
                .child_pid
                .load(Ordering::Acquire);
            if pid != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_ne!(pid, 0, "child process never started");
        assert!(process_alive(pid));
        pids.push(pid);
    }

    let cancelled = client
        .cancel_all_active_tasks("test: connection lost")
        .await;
    assert_eq!(cancelled, 2);
    assert!(client.active_task_table().read().await.is_empty());
    assert_eq!(
        client.concurrency_semaphore().available_permits(),
        2,
        "permits released"
    );
    assert_eq!(client.heartbeat_tracker().active_tasks(), 0);
    for pid in pids {
        assert!(
            !process_alive(pid),
            "child {pid} of a cancelled task must be dead, not orphaned"
        );
    }
    // Their results could only go to the dead session: nothing is sent.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), rx.recv())
            .await
            .is_err(),
        "no result may be sent for a task the worker cancelled itself"
    );
    // And with nothing running the call is a cheap no-op.
    assert_eq!(client.cancel_all_active_tasks("again").await, 0);
}

#[tokio::test]
async fn test_cancel_all_active_tasks_also_stops_tasks_still_queued_for_a_permit() {
    let dir = tempfile::tempdir().unwrap();
    let client = test_client(dir.path(), 1);
    let (tx, mut rx) = mpsc::channel(32);
    let running = Task::new(
        rusty_grid_core::task::TaskSpec::command("sleep", vec!["30".into()]),
        TaskRequirements::generic(1, 60),
    );
    let queued = Task::new(
        rusty_grid_core::task::TaskSpec::command("sleep", vec!["30".into()]),
        TaskRequirements::generic(1, 60),
    );
    let running_id = running.id;
    client.handle_assign_task(running, tx.clone()).await;
    wait_running(&mut rx, running_id).await;
    client.handle_assign_task(queued, tx.clone()).await;
    assert_eq!(client.active_task_table().read().await.len(), 2);

    assert_eq!(client.cancel_all_active_tasks("test").await, 2);
    assert!(client.active_task_table().read().await.is_empty());
    assert_eq!(client.concurrency_semaphore().available_permits(), 1);
    assert!(tokio::time::timeout(Duration::from_millis(300), rx.recv())
        .await
        .is_err());
}

#[tokio::test]
async fn test_handle_cancel_task_stops_task_waiting_for_a_permit_and_reports_130() {
    let dir = tempfile::tempdir().unwrap();
    let client = test_client(dir.path(), 1);
    let (tx, mut rx) = mpsc::channel(32);

    let running = Task::new(
        rusty_grid_core::task::TaskSpec::command("sleep", vec!["0.5".into()]),
        TaskRequirements::generic(1, 60),
    );
    let queued = Task::new(
        rusty_grid_core::task::TaskSpec::command("sleep", vec!["30".into()]),
        TaskRequirements::generic(1, 60),
    );
    let running_id = running.id;
    let queued_id = queued.id;

    client.handle_assign_task(running, tx.clone()).await;
    wait_running(&mut rx, running_id).await;

    // Assign second task while the single permit is held by `running`.
    client.handle_assign_task(queued, tx.clone()).await;
    assert_eq!(client.active_task_table().read().await.len(), 2);

    // Cancel the permit-waiting task via `handle_cancel_task`.
    client
        .handle_cancel_task(queued_id, Some("cancelled while waiting for permit".into()))
        .await;

    let msg = tokio::time::timeout(TEST_WAIT_TIMEOUT, rx.recv())
        .await
        .unwrap_or_else(|_| {
            panic!("waited up to {TEST_WAIT_TIMEOUT:?} for cancelled permit-waiting task {queued_id} TaskResult")
        })
        .expect("channel open");
    match msg {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            error,
            ..
        } => {
            assert_eq!(task_id, queued_id);
            assert_eq!(exit_code, EXIT_CODE_CANCELLED);
            assert!(
                error.as_deref().unwrap_or("").contains("Cancelled"),
                "expected Cancelled error message, got: {error:?}"
            );
        }
        other => panic!("expected TaskResult for cancelled queued task, got {other:?}"),
    }

    // Wait for `running` to complete naturally, then verify permit is released and a third task runs.
    let running_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    let mut running_seen = Vec::new();
    loop {
        match tokio::time::timeout_at(running_deadline, rx.recv()).await {
            Ok(Some(WorkerMessage::TaskResult {
                task_id, exit_code, ..
            })) if task_id == running_id => {
                assert_eq!(exit_code, 0);
                break;
            }
            Ok(Some(msg)) => running_seen.push(msg.variant_name()),
            Ok(None) => panic!(
                "worker channel closed while waiting for running task {running_id} TaskResult (seen: {running_seen:?})"
            ),
            Err(_) => panic!(
                "waited up to {TEST_WAIT_TIMEOUT:?} for running task {running_id} to finish (seen: {running_seen:?})"
            ),
        }
    }

    let follow_up = Task::new(
        rusty_grid_core::task::TaskSpec::command("echo", vec!["permit_ok".into()]),
        TaskRequirements::generic(1, 60),
    );
    let follow_id = follow_up.id;
    client.handle_assign_task(follow_up, tx).await;
    let follow_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    let mut follow_seen = Vec::new();
    loop {
        match tokio::time::timeout_at(follow_deadline, rx.recv()).await {
            Ok(Some(WorkerMessage::TaskResult {
                task_id,
                exit_code,
                stdout,
                ..
            })) if task_id == follow_id => {
                assert_eq!(exit_code, 0);
                assert!(String::from_utf8_lossy(&stdout.0).contains("permit_ok"));
                break;
            }
            Ok(Some(msg)) => follow_seen.push(msg.variant_name()),
            Ok(None) => panic!(
                "worker channel closed while waiting for follow_up task {follow_id} TaskResult (seen: {follow_seen:?})"
            ),
            Err(_) => panic!(
                "waited up to {TEST_WAIT_TIMEOUT:?} for follow_up task {follow_id} to finish (seen: {follow_seen:?})"
            ),
        }
    }
    assert_eq!(client.concurrency_semaphore().available_permits(), 1);
}

#[tokio::test]
async fn test_a_leftover_sandbox_directory_does_not_fail_the_assignment() {
    let dir = tempfile::tempdir().unwrap();
    let client = test_client(dir.path(), 2);
    let (tx, mut rx) = mpsc::channel(16);
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::command("echo", vec!["fresh".into()]),
        TaskRequirements::generic(1, 60),
    );
    // What a worker killed mid-task (power loss, Android low-memory kill) leaves behind.
    let leftover = dir.path().join(task.id.to_string());
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("half_written.txt"), "stale").unwrap();

    let task_id = task.id;
    client.handle_assign_task(task, tx).await;
    let deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    let mut seen = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(WorkerMessage::TaskResult {
                exit_code,
                stdout,
                error,
                ..
            })) => {
                assert_eq!(
                        exit_code, 0,
                        "a stale sandbox directory must not turn into a terminal task failure: {error:?}"
                    );
                assert!(String::from_utf8_lossy(&stdout.0).contains("fresh"));
                break;
            }
            Ok(Some(msg)) => seen.push(msg.variant_name()),
            Ok(None) => panic!(
                "worker channel closed before task {task_id} reported TaskResult (seen: {seen:?})"
            ),
            Err(_) => panic!(
                "waited up to {TEST_WAIT_TIMEOUT:?} for leftover-sandbox task {task_id} TaskResult (seen: {seen:?})"
            ),
        }
    }
    assert!(!leftover.join("half_written.txt").exists());
}

#[tokio::test]
async fn test_with_keep_sandboxes_a_leftover_directory_is_moved_aside_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_cores(1)
            .with_sandbox_base_dir(dir.path())
            .with_keep_sandboxes(true)
            .with_no_battery(true),
    );
    let (tx, mut rx) = mpsc::channel(16);
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::command("echo", vec!["again".into()]),
        TaskRequirements::generic(1, 60),
    );
    let leftover = dir.path().join(task.id.to_string());
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("kept.txt"), "debug data").unwrap();

    let task_id = task.id;
    client.handle_assign_task(task, tx).await;
    let deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    let mut seen = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(WorkerMessage::TaskResult {
                exit_code, error, ..
            })) => {
                assert_eq!(exit_code, 0, "task failed: {error:?}");
                break;
            }
            Ok(Some(msg)) => seen.push(msg.variant_name()),
            Ok(None) => panic!(
                "worker channel closed before keep_sandboxes task {task_id} reported TaskResult (seen: {seen:?})"
            ),
            Err(_) => panic!(
                "waited up to {TEST_WAIT_TIMEOUT:?} for keep_sandboxes task {task_id} TaskResult (seen: {seen:?})"
            ),
        }
    }
    let moved: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".stale-"))
        .collect();
    assert_eq!(moved.len(), 1, "the earlier attempt's data is preserved");
    assert!(moved[0].path().join("kept.txt").exists());
}

// ------------------------------------------------------------------------------------------
// Lane writer: control traffic is never queued behind task data
// ------------------------------------------------------------------------------------------

fn big_result(worker_id: Uuid, bytes: usize) -> WorkerMessage {
    WorkerMessage::from(TaskResult::success(
        worker_id,
        TaskId::new(),
        "x".repeat(bytes),
        1,
        false,
    ))
}

struct LaneHarness {
    control_tx: mpsc::Sender<WorkerMessage>,
    data_tx: mpsc::Sender<WorkerMessage>,
    #[allow(dead_code)]
    blob_tx: mpsc::Sender<WorkerMessage>,
    live_tx: mpsc::Sender<WorkerMessage>,
    closing_tx: watch::Sender<bool>,
    events_rx: mpsc::Receiver<Inbound>,
    peer: MessageReader<tokio::io::DuplexStream>,
    task: JoinHandle<()>,
}

fn spawn_lane(pipe_capacity: usize) -> LaneHarness {
    let (a, b) = tokio::io::duplex(pipe_capacity);
    let (control_tx, control_rx) = mpsc::channel(8);
    let (data_tx, data_rx) = mpsc::channel(8);
    let (blob_tx, blob_rx) = mpsc::channel(32);
    let (live_tx, live_rx) = mpsc::channel(8);
    let (events_tx, events_rx) = mpsc::channel(8);
    let (closing_tx, closing_rx) = watch::channel(false);
    let task = tokio::spawn(lane_writer(
        MessageWriter::new(a),
        control_rx,
        data_rx,
        blob_rx,
        live_rx,
        "test",
        closing_rx,
        events_tx,
    ));
    LaneHarness {
        control_tx,
        data_tx,
        blob_tx,
        live_tx,
        closing_tx,
        events_rx,
        peer: MessageReader::new(b),
        task,
    }
}

/// Deterministic write gate used to hold `lane_writer` mid-write without timers or sleeps.
struct HoldGate {
    held: std::sync::atomic::AtomicBool,
    parked_tx: watch::Sender<bool>,
    waker: std::sync::Mutex<Option<std::task::Waker>>,
}

impl HoldGate {
    fn new(held: bool) -> Arc<Self> {
        let (parked_tx, _) = watch::channel(false);
        Arc::new(Self {
            held: std::sync::atomic::AtomicBool::new(held),
            parked_tx,
            waker: std::sync::Mutex::new(None),
        })
    }

    fn release(&self) {
        self.held.store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = self.parked_tx.send(false);
        if let Some(w) = self.waker.lock().unwrap().take() {
            w.wake();
        }
    }

    async fn wait_parked(&self) {
        let mut rx = self.parked_tx.subscribe();
        let _ = rx.wait_for(|&p| p).await;
    }
}

struct HoldableWriter<W> {
    inner: W,
    gate: Arc<HoldGate>,
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for HoldableWriter<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.gate.held.load(std::sync::atomic::Ordering::SeqCst) {
            *self.gate.waker.lock().unwrap() = Some(cx.waker().clone());
            if self.gate.held.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = self.gate.parked_tx.send(true);
                return std::task::Poll::Pending;
            }
        }
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn test_net11_lane_writer_sends_checkpoint_and_result_ahead_of_16_blob_requests() {
    use rusty_grid_core::blob::BlobId;
    use rusty_grid_core::blob_transfer::BlobRequest;
    use rusty_grid_core::protocol::OutputStream;

    let (a, b) = tokio::io::duplex(256 * 1024);
    let gate = HoldGate::new(true);
    let writer = MessageWriter::new(HoldableWriter {
        inner: a,
        gate: Arc::clone(&gate),
    });
    let (_control_tx, control_rx) = mpsc::channel(8);
    let (data_tx, data_rx) = mpsc::channel(16);
    let (blob_tx, blob_rx) = mpsc::channel(32);
    let (live_tx, live_rx) = mpsc::channel(8);
    let (events_tx, _events_rx) = mpsc::channel(8);
    let (closing_tx, closing_rx) = watch::channel(false);
    let task = tokio::spawn(lane_writer(
        writer, control_rx, data_rx, blob_rx, live_rx, "net11-d2", closing_rx, events_tx,
    ));
    let mut peer = MessageReader::new(b);

    let worker_id = Uuid::new_v4();
    let task_id = TaskId::new();
    let other_task_id = TaskId::new();
    let blob_id = BlobId::of(b"net11-upload-chunk");
    let make_blob = |req_id: u64| WorkerMessage::BlobRequest {
        request_id: req_id,
        request: BlobRequest::Write {
            id: blob_id,
            offset: req_id * 1024,
            total_size: 17 * 1024,
            data: rusty_grid_core::task::Bytes::from(vec![0xABu8; 1024]),
        },
    };

    // Frame 0 enters `poll_write` and parks behind the gate (models an in-flight 4 MiB upload).
    blob_tx.send(make_blob(0)).await.unwrap();
    gate.wait_parked().await;

    // Queue 16 more BlobRequest chunks behind it, plus an unrelated live output chunk.
    for req_id in 1..=16_u64 {
        blob_tx.send(make_blob(req_id)).await.unwrap();
    }
    live_tx
        .send(WorkerMessage::TaskOutputChunk {
            worker_id,
            task_id: other_task_id,
            stream: OutputStream::Stdout,
            seq: 77,
            bytes: rusty_grid_core::task::Bytes::from_static(b"other-live\n"),
        })
        .await
        .unwrap();
    live_tx
        .send(WorkerMessage::TaskOutputChunk {
            worker_id,
            task_id,
            stream: OutputStream::Stdout,
            seq: 1,
            bytes: rusty_grid_core::task::Bytes::from_static(b"task-tail\n"),
        })
        .await
        .unwrap();

    // Now enqueue Checkpoint followed by TaskResult on `data_tx`: both must jump ahead of all
    // 16 queued BlobRequests while preserving Checkpoint -> same-task live -> TaskResult order,
    // and unrelated live output must stay behind the BlobRequests.
    data_tx
        .send(WorkerMessage::Checkpoint {
            task_id,
            sequence: 1,
            delta_state: rusty_grid_core::task::Bytes::from_static(b"cp1"),
        })
        .await
        .unwrap();
    data_tx
        .send(WorkerMessage::from(TaskResult::success(
            worker_id, task_id, "done\n", 1, false,
        )))
        .await
        .unwrap();

    gate.release();

    let mut labels = Vec::new();
    for step in 0..21 {
        let msg = tokio::time::timeout(TEST_WAIT_TIMEOUT, peer.recv_msg::<WorkerMessage>())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for worker frame {step}"))
            .unwrap()
            .expect("frame");
        labels.push(match msg {
            WorkerMessage::BlobRequest { request_id, .. } => format!("blob:{request_id}"),
            WorkerMessage::Checkpoint { sequence, .. } => format!("cp:{sequence}"),
            WorkerMessage::TaskResult { .. } => "result".to_string(),
            WorkerMessage::TaskOutputChunk { seq, .. } => format!("live:{seq}"),
            other => panic!("unexpected frame: {other:?}"),
        });
    }

    let mut expected = vec![
        "blob:0".to_string(),
        "cp:1".to_string(),
        "live:1".to_string(),
        "result".to_string(),
    ];
    for req_id in 1..=16_u64 {
        expected.push(format!("blob:{req_id}"));
    }
    expected.push("live:77".to_string());
    assert_eq!(labels, expected);

    let _ = closing_tx.send(true);
    let _ = task.await;
}

#[tokio::test]
async fn test_lane_writer_sends_data_ahead_of_queued_live_output() {
    use rusty_grid_core::protocol::OutputStream;
    let mut lane = spawn_lane(1024);
    let worker_id = Uuid::new_v4();
    let task_id = TaskId::new();
    // Flood live_tx with a large first chunk blocking the tiny pipe plus queued live chunks.
    let big_live = WorkerMessage::TaskOutputChunk {
        worker_id,
        task_id,
        stream: OutputStream::Stdout,
        seq: 1,
        bytes: rusty_grid_core::task::Bytes::from(vec![b'L'; 16 * 1024]),
    };
    let queued_live = WorkerMessage::TaskOutputChunk {
        worker_id,
        task_id,
        stream: OutputStream::Stdout,
        seq: 2,
        bytes: rusty_grid_core::task::Bytes::from_static(b"second\n"),
    };
    lane.live_tx.send(big_live).await.unwrap();
    lane.live_tx.send(queued_live).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // A TaskResult arriving on data_tx must preempt the second queued live chunk.
    lane.data_tx.send(big_result(worker_id, 10)).await.unwrap();

    let mut order = Vec::new();
    for step in 0..3 {
        let msg = tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.peer.recv_msg::<WorkerMessage>())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for frame {step}"))
            .unwrap()
            .expect("frame");
        order.push(match msg {
            WorkerMessage::TaskOutputChunk { seq, .. } => format!("live:{seq}"),
            WorkerMessage::TaskResult { stdout, .. } => format!("result:{}", stdout.0.len()),
            other => format!("other:{}", other.variant_name()),
        });
    }
    assert_eq!(order, vec!["live:1", "result:10", "live:2"]);
    let _ = lane.closing_tx.send(true);
    let _ = lane.task.await;
}

#[tokio::test]
async fn test_lane_writer_flushes_same_task_live_chunks_before_its_task_result() {
    use rusty_grid_core::protocol::OutputStream;
    let mut lane = spawn_lane(1024);
    let worker_id = Uuid::new_v4();
    let task_id = TaskId::new();
    let other_task_id = TaskId::new();
    // Flood live_tx: chunk 1 blocks the tiny pipe; chunk 2 (same task) and chunk 3 (other task) wait.
    lane.live_tx
        .send(WorkerMessage::TaskOutputChunk {
            worker_id,
            task_id,
            stream: OutputStream::Stdout,
            seq: 1,
            bytes: rusty_grid_core::task::Bytes::from(vec![b'L'; 16 * 1024]),
        })
        .await
        .unwrap();
    lane.live_tx
        .send(WorkerMessage::TaskOutputChunk {
            worker_id,
            task_id: other_task_id,
            stream: OutputStream::Stdout,
            seq: 99,
            bytes: rusty_grid_core::task::Bytes::from_static(b"other-task\n"),
        })
        .await
        .unwrap();
    lane.live_tx
        .send(WorkerMessage::TaskOutputChunk {
            worker_id,
            task_id,
            stream: OutputStream::Stdout,
            seq: 2,
            bytes: rusty_grid_core::task::Bytes::from_static(b"LIVE_LINE_TWO\n"),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // TaskResult for `task_id` must NOT overtake `task_id`'s own already-queued chunk 2,
    // while still preempting `other_task_id`'s queued live output.
    lane.data_tx
        .send(WorkerMessage::from(TaskResult::success(
            worker_id, task_id, "ok\n", 1, false,
        )))
        .await
        .unwrap();

    let mut order = Vec::new();
    for step in 0..4 {
        let msg = tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.peer.recv_msg::<WorkerMessage>())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for frame {step}"))
            .unwrap()
            .expect("frame");
        order.push(match msg {
            WorkerMessage::TaskOutputChunk { seq, .. } => format!("live:{seq}"),
            WorkerMessage::TaskResult { .. } => "result".to_string(),
            other => format!("other:{}", other.variant_name()),
        });
    }
    assert_eq!(order, vec!["live:1", "live:2", "result", "live:99"]);
    let _ = lane.closing_tx.send(true);
    let _ = lane.task.await;
}

#[tokio::test]
async fn test_lane_writer_sends_control_messages_ahead_of_queued_data() {
    let mut lane = spawn_lane(1024);
    let worker_id = Uuid::new_v4();
    // `big` blocks mid-write on the tiny pipe (nobody reads yet); `small` waits behind it.
    lane.data_tx
        .send(big_result(worker_id, 200_000))
        .await
        .unwrap();
    lane.data_tx.send(big_result(worker_id, 10)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    // A heartbeat that arrives while `big` is on the wire ...
    lane.control_tx
        .send(WorkerMessage::Heartbeat {
            worker_id,
            timestamp: 1,
            active_tasks: 0,
            cpu_usage_pct: 0.0,
            ram_available_mb: 1,
        })
        .await
        .unwrap();

    // ... goes out right after it, ahead of the data message that was queued earlier.
    let mut order = Vec::new();
    for step in 0..3 {
        let msg = tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.peer.recv_msg::<WorkerMessage>())
            .await
            .unwrap_or_else(|_| panic!("waited up to 60s for lane writer frame {step}"))
            .unwrap()
            .expect("frame");
        order.push(match msg {
            WorkerMessage::Heartbeat { .. } => "heartbeat".to_string(),
            WorkerMessage::TaskResult { stdout, .. } => format!("result:{}", stdout.0.len()),
            other => panic!("unexpected {other:?}"),
        });
    }
    assert_eq!(order, ["result:200000", "heartbeat", "result:10"]);
    lane.task.abort();
}

#[tokio::test]
async fn test_lane_writer_reports_a_write_failure() {
    let mut lane = spawn_lane(1024);
    // The peer vanished: the next write must surface as an event, not be silently dropped.
    drop(std::mem::replace(
        &mut lane.peer,
        MessageReader::new(tokio::io::duplex(1).1),
    ));
    lane.control_tx
        .send(WorkerMessage::Disconnecting {
            worker_id: Uuid::new_v4(),
            reason: "x".into(),
        })
        .await
        .unwrap();
    match tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.events_rx.recv()).await {
        Ok(Some(Inbound::Failed("test", _))) => {}
        other => panic!(
            "waited up to 60s for a write failure event, got {:?}",
            other.map(|o| o.is_some())
        ),
    }
    lane.task.await.unwrap();
}

#[tokio::test]
async fn test_lane_writer_flushes_pending_control_messages_before_closing() {
    let mut lane = spawn_lane(64 * 1024);
    let worker_id = Uuid::new_v4();
    lane.control_tx
        .send(WorkerMessage::Disconnecting {
            worker_id,
            reason: "farewell".into(),
        })
        .await
        .unwrap();
    lane.closing_tx.send(true).unwrap();
    // Data queued after the close request is not started.
    let _ = lane.data_tx.try_send(big_result(worker_id, 10));

    let msg = lane
        .peer
        .recv_msg::<WorkerMessage>()
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(msg, WorkerMessage::Disconnecting { .. }));
    tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.task)
        .await
        .expect("waited up to 60s for the writer to exit once the control queue is flushed")
        .unwrap();
}

#[tokio::test]
async fn test_lane_writer_fails_only_oversized_task_result_and_keeps_session_alive() {
    let mut lane = spawn_lane(64 * 1024);
    let worker_id = Uuid::new_v4();
    let oversized_id = TaskId::new();
    let normal_id = TaskId::new();

    lane.data_tx
        .send(WorkerMessage::from(TaskResult::success(
            worker_id,
            oversized_id,
            "x".repeat(rusty_grid_core::protocol::MAX_FRAME_SIZE),
            12,
            false,
        )))
        .await
        .unwrap();
    lane.data_tx
        .send(WorkerMessage::from(TaskResult::success(
            worker_id, normal_id, "ok", 5, false,
        )))
        .await
        .unwrap();

    let first = tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.peer.recv_msg::<WorkerMessage>())
        .await
        .expect("waited up to 60s for oversized fallback frame")
        .unwrap()
        .expect("first frame");
    match first {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            stdout,
            stderr,
            error,
            ..
        } => {
            assert_eq!(task_id, oversized_id);
            assert_ne!(exit_code, 0);
            assert!(stdout.0.is_empty());
            let err_text = error.as_deref().unwrap_or_default();
            let stderr_text = String::from_utf8_lossy(&stderr.0);
            assert!(
                err_text.contains("exceeds") && err_text.contains("dropped stdout"),
                "unexpected error: {error:?}"
            );
            assert!(
                stderr_text.contains("exceeds") && stderr_text.contains("dropped stdout"),
                "unexpected stderr: {stderr_text}"
            );
        }
        other => panic!("expected failed TaskResult for oversized task, got {other:?}"),
    }

    let second = tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.peer.recv_msg::<WorkerMessage>())
        .await
        .expect("waited up to 60s for subsequent frame")
        .unwrap()
        .expect("second frame");
    match second {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            stdout,
            ..
        } => {
            assert_eq!(task_id, normal_id);
            assert_eq!(exit_code, 0);
            assert_eq!(stdout.0.as_ref(), b"ok");
        }
        other => panic!("expected normal TaskResult for second task, got {other:?}"),
    }
    assert!(
        lane.events_rx.try_recv().is_err(),
        "oversized TaskResult must not report a lane failure"
    );
    lane.task.abort();
}

#[tokio::test]
async fn test_lane_writer_oversized_checkpoint_is_dropped_and_keeps_lane_alive() {
    let mut lane = spawn_lane(1024 * 1024);
    let worker_id = Uuid::new_v4();
    let cp_task_id = TaskId::new();
    let normal_id = TaskId::new();

    lane.data_tx
        .send(WorkerMessage::Checkpoint {
            task_id: cp_task_id,
            sequence: 7,
            delta_state: rusty_grid_core::task::Bytes::from(vec![
                    b'c';
                    rusty_grid_core::protocol::MAX_FRAME_SIZE
                ]),
        })
        .await
        .unwrap();
    lane.data_tx
        .send(WorkerMessage::from(TaskResult::success(
            worker_id, normal_id, "after-cp", 3, false,
        )))
        .await
        .unwrap();

    let next = tokio::time::timeout(TEST_WAIT_TIMEOUT, lane.peer.recv_msg::<WorkerMessage>())
        .await
        .expect("waited up to 60s for subsequent frame after oversized checkpoint")
        .unwrap()
        .expect("frame after dropped checkpoint");
    match next {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            stdout,
            ..
        } => {
            assert_eq!(task_id, normal_id);
            assert_eq!(exit_code, 0);
            assert_eq!(stdout.0.as_ref(), b"after-cp");
        }
        other => panic!("expected normal TaskResult after dropped checkpoint, got {other:?}"),
    }
    assert!(
        lane.events_rx.try_recv().is_err(),
        "oversized Checkpoint must not report a lane failure"
    );
    lane.task.abort();
}

#[test]
fn test_rewrite_oversized_task_result_drops_in_order_and_keeps_what_fits() {
    let worker_id = Uuid::new_v4();
    let task_id = TaskId::new();
    let max = rusty_grid_core::protocol::MAX_FRAME_SIZE;
    let sample_output = rusty_grid_core::blob::BlobFile {
        path: "out/report.json".into(),
        id: rusty_grid_core::blob::BlobId::of(b"report"),
        size: 6,
        executable: false,
    };
    let sample_artifact =
        rusty_grid_core::task::OutputArtifact::new("inline.txt", b"small-artifact".to_vec());

    // 1. 70 MiB asset_bytes: drops only asset_bytes, keeping artifacts, stdout, stderr,
    //    outputs, device_name, non-zero exit_code, and original error text.
    let mut r1 = TaskResult::failure(
        worker_id,
        task_id,
        7,
        "engine stdout",
        "engine stderr",
        42,
        Some("ORIGINAL ENGINE ERROR".to_string()),
    );
    r1.device_name = Some("long-device-".repeat(30));
    r1.asset_bytes = Some(rusty_grid_core::task::Bytes::from(vec![
        0u8;
        70 * 1024 * 1024
    ]));
    r1.artifacts = vec![sample_artifact.clone()];
    r1.outputs = vec![sample_output.clone()];

    match rewrite_oversized_task_result(
        r1.clone(),
        70 * 1024 * 1024 + 500,
        max,
        WireCodec::Bincode,
        false,
    ) {
        WorkerMessage::TaskResult {
            exit_code,
            stdout,
            stderr,
            device_name,
            error,
            asset_bytes,
            artifacts,
            outputs,
            ..
        } => {
            assert_eq!(exit_code, 7, "non-zero exit code must be kept");
            assert!(asset_bytes.is_none());
            assert_eq!(artifacts, vec![sample_artifact]);
            assert_eq!(outputs, vec![sample_output.clone()]);
            assert_eq!(device_name, r1.device_name);
            assert_eq!(stdout.0.as_ref(), b"engine stdout");
            let stderr_str = String::from_utf8_lossy(&stderr.0);
            assert!(stderr_str.contains("engine stderr"), "{stderr_str}");
            assert!(stderr_str.contains("dropped asset_bytes"), "{stderr_str}");
            let err_str = error.unwrap();
            assert!(
                err_str.contains("ORIGINAL ENGINE ERROR"),
                "original error text must be preserved: {err_str}"
            );
            assert!(err_str.contains("dropped asset_bytes"), "{err_str}");
            assert!(!err_str.contains("artifacts"), "{err_str}");
        }
        other => panic!("unexpected {other:?}"),
    }

    // 2. Oversized artifacts (no asset_bytes): drops artifacts, keeping stdout, stderr, outputs.
    let mut r2 = TaskResult::success(worker_id, task_id, "stdout kept", 10, false);
    r2.stderr = rusty_grid_core::task::Bytes::from_static(b"stderr kept");
    r2.artifacts = vec![rusty_grid_core::task::OutputArtifact::new(
        "huge.bin",
        vec![0u8; 70 * 1024 * 1024],
    )];
    r2.outputs = vec![sample_output];

    match rewrite_oversized_task_result(r2, 70 * 1024 * 1024 + 500, max, WireCodec::Bincode, false)
    {
        WorkerMessage::TaskResult {
            exit_code,
            stdout,
            stderr,
            error,
            artifacts,
            outputs,
            ..
        } => {
            assert_eq!(exit_code, EXIT_CODE_GENERAL_ERROR);
            assert!(artifacts.is_empty());
            assert_eq!(outputs.len(), 1);
            assert_eq!(stdout.0.as_ref(), b"stdout kept");
            let stderr_str = String::from_utf8_lossy(&stderr.0);
            assert!(stderr_str.contains("stderr kept"), "{stderr_str}");
            assert!(stderr_str.contains("dropped artifacts"), "{stderr_str}");
            assert!(error.unwrap().contains("dropped artifacts"));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn test_encrypted_lane_writer_accounts_for_full_25_byte_aead_overhead() {
    use rusty_grid_core::protocol::{
        serialize_message, AeadReaderSession, AeadWriterSession, AEAD_RECORD_OVERHEAD,
        MAX_FRAME_SIZE,
    };

    let key = [0x42u8; 32];
    let (a, b) = tokio::io::duplex(256 * 1024);
    let mut writer = MessageWriter::new(a);
    writer.enable_encryption(AeadWriterSession::new(&key));
    let mut peer = MessageReader::new(b);
    peer.enable_encryption(AeadReaderSession::new(&key));

    let (_control_tx, control_rx) = mpsc::channel(8);
    let (data_tx, data_rx) = mpsc::channel(8);
    let (_blob_tx, blob_rx) = mpsc::channel(8);
    let (_live_tx, live_rx) = mpsc::channel(8);
    let (events_tx, mut events_rx) = mpsc::channel(8);
    let (_closing_tx, closing_rx) = watch::channel(false);
    let lane_task = tokio::spawn(lane_writer(
        writer, control_rx, data_rx, blob_rx, live_rx, "enc-test", closing_rx, events_tx,
    ));

    let worker_id = Uuid::new_v4();
    let oversized_id = TaskId::new();
    let normal_id = TaskId::new();

    // Measure the base serialized size of `build(true, true)` with empty stdout and an
    // 8-digit `size` (matching the ~67_110_000-byte oversized frame) so we can size `stdout`
    // to place the `build(true, true)` plaintext frame at `MAX_FRAME_SIZE - 20` bytes
    // (inside the 8-byte window `MAX_FRAME_SIZE - 25 < len <= MAX_FRAME_SIZE - 17`).
    let mut probe = TaskResult::success(worker_id, oversized_id, "", 5, false);
    probe.asset_bytes = Some(rusty_grid_core::task::Bytes::from(vec![0u8; 1024]));
    let base_rewritten =
        rewrite_oversized_task_result(probe, 67_110_000, MAX_FRAME_SIZE, WireCodec::Bincode, false);
    let base_len = serialize_message(&base_rewritten, WireCodec::Bincode)
        .unwrap()
        .len();
    let target_plaintext_len = MAX_FRAME_SIZE - 20;
    assert!(
        target_plaintext_len + AEAD_RECORD_OVERHEAD > MAX_FRAME_SIZE
            && target_plaintext_len + 17 <= MAX_FRAME_SIZE
    );
    let stdout_len = target_plaintext_len - base_len;

    let mut window_result = TaskResult::success(
        worker_id,
        oversized_id,
        String::from_utf8(vec![b's'; stdout_len]).unwrap(),
        5,
        false,
    );
    window_result.asset_bytes = Some(rusty_grid_core::task::Bytes::from(vec![0u8; 1024]));

    data_tx
        .send(WorkerMessage::from(window_result))
        .await
        .unwrap();
    data_tx
        .send(WorkerMessage::from(TaskResult::success(
            worker_id,
            normal_id,
            "still-alive",
            2,
            false,
        )))
        .await
        .unwrap();

    let first = tokio::time::timeout(TEST_WAIT_TIMEOUT, peer.recv_msg::<WorkerMessage>())
        .await
        .expect("waited up to 60s for rewritten frame on encrypted lane")
        .expect("encrypted frame must not fail AEAD limit")
        .expect("first message");
    match first {
        WorkerMessage::TaskResult {
            task_id,
            exit_code,
            stdout,
            error,
            ..
        } => {
            assert_eq!(task_id, oversized_id);
            assert_ne!(exit_code, 0);
            assert!(
                stdout.0.is_empty(),
                "frame at MAX_FRAME_SIZE - 20 must drop stdout on an encrypted lane"
            );
            let err_str = error.unwrap_or_default();
            assert!(err_str.contains("dropped asset_bytes, stdout"), "{err_str}");
        }
        other => panic!("expected rewritten TaskResult, got {other:?}"),
    }

    let second = tokio::time::timeout(TEST_WAIT_TIMEOUT, peer.recv_msg::<WorkerMessage>())
        .await
        .expect("waited up to 60s for second frame on encrypted lane")
        .unwrap()
        .expect("second message");
    match second {
        WorkerMessage::TaskResult {
            task_id, stdout, ..
        } => {
            assert_eq!(task_id, normal_id);
            assert_eq!(stdout.0.as_ref(), b"still-alive");
        }
        other => panic!("expected normal second TaskResult, got {other:?}"),
    }
    assert!(
        events_rx.try_recv().is_err(),
        "encrypted lane must not emit Inbound::Failed"
    );
    lane_task.abort();
}

#[tokio::test]
async fn test_oversized_task_result_fails_only_its_task_while_other_tasks_on_worker_finish() {
    // Every wait below ends as soon as its condition holds; `WAIT` only turns a hang into a
    // failure, so it is generous for a starved runner (TEST-53: a 5 s window for both results
    // ran out under a full `cargo test --workspace --lib`; in the `test` profile the worker
    // spends about 1.3 s of CPU on this runtime thread hashing the 70 MiB result with BLAKE3 for
    // `result_ack_token`). The test master is silent after the assignments, so the worker's
    // dead-peer watchdog (4 heartbeat intervals, 20 s here) and the tasks' own timeouts are set
    // past `WAIT`: a slow run must not fail through them either.
    const WAIT: Duration = Duration::from_secs(60);
    let past_wait = WAIT * 5;
    let test_started = std::time::Instant::now();
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut client = WorkerClient::new(
        WorkerConfig::new(addr.to_string())
            .with_cores(2)
            .with_sandbox_base_dir(dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_dead_peer_timeout(past_wait),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let worker = tokio::spawn(async move { client.run(stop_rx).await });

    let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .unwrap_or_else(|_| panic!("the worker did not connect within {WAIT:?}"))
        .unwrap();
    let mut master = MessageTransport::new(stream);
    let Some(WorkerMessage::Register { worker_id, .. }) =
        tokio::time::timeout(WAIT, master.recv_msg::<WorkerMessage>())
            .await
            .unwrap_or_else(|_| panic!("no Register within {WAIT:?} of the connection"))
            .unwrap()
    else {
        panic!("expected Register");
    };
    println!("registered after {:?}", test_started.elapsed());
    master
        .send_msg(&MasterMessage::RegisterAck {
            accepted: true,
            worker_id,
            heartbeat_interval_secs: 5,
            message: None,
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported(),
        })
        .await
        .unwrap();

    let oversized_task = Task::new(
        rusty_grid_core::task::TaskSpec::BuiltinTest {
            test_name: "oversized_asset".into(),
            iterations: 1,
            duration_ms: 20,
            should_fail: false,
            require_gpu: false,
        },
        TaskRequirements::generic(1, past_wait.as_secs()),
    );
    let oversized_id = oversized_task.id;

    let sibling_task = Task::new(
        rusty_grid_core::task::TaskSpec::BuiltinTest {
            test_name: "sleep".into(),
            iterations: 1,
            duration_ms: 200,
            should_fail: false,
            require_gpu: false,
        },
        TaskRequirements::generic(1, past_wait.as_secs()),
    );
    let sibling_id = sibling_task.id;

    master
        .send_msg(&MasterMessage::AssignTask {
            task: oversized_task,
        })
        .await
        .unwrap();
    master
        .send_msg(&MasterMessage::AssignTask { task: sibling_task })
        .await
        .unwrap();

    // The order does not depend on the clock: the session loop handles the two assignments one
    // after the other, so the oversized task's 20 ms timer is set before the sibling's 200 ms one
    // and its result enters the data lane first.
    let mut arrival_order = Vec::new();
    let mut arrivals = Vec::new();
    let mut other_messages = Vec::new();
    let mut oversized_outcome = None;
    let mut sibling_outcome = None;
    let waiting_since = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + WAIT;
    while oversized_outcome.is_none() || sibling_outcome.is_none() {
        let stopped =
            match tokio::time::timeout_at(deadline, master.recv_msg::<WorkerMessage>()).await {
                Ok(Ok(Some(WorkerMessage::TaskResult {
                    task_id,
                    exit_code,
                    stdout,
                    stderr,
                    error,
                    asset_bytes,
                    ..
                }))) => {
                    let which = if task_id == oversized_id {
                        "oversized"
                    } else if task_id == sibling_id {
                        "sibling"
                    } else {
                        "unknown"
                    };
                    arrivals.push(format!(
                        "{which} task {task_id} after {:?}: exit code {exit_code}, error {error:?}",
                        waiting_since.elapsed()
                    ));
                    arrival_order.push(task_id);
                    if task_id == oversized_id {
                        oversized_outcome = Some((exit_code, stdout, stderr, error, asset_bytes));
                    } else if task_id == sibling_id {
                        sibling_outcome = Some((exit_code, error));
                    }
                    continue;
                }
                Ok(Ok(Some(other))) => {
                    other_messages.push(other.variant_name());
                    continue;
                }
                Ok(Ok(None)) => {
                    "the worker disconnected instead of keeping the session alive".to_string()
                }
                Ok(Err(e)) => format!("the stream failed with a protocol error ({e})"),
                Err(_) => format!("the bound of {WAIT:?} ran out"),
            };
        panic!(
            "waited for the results of the oversized task {oversized_id} and the sibling task \
             {sibling_id} on one session, but {stopped} after {:?}; results so far: {arrivals:?}; \
             other messages: {other_messages:?}",
            waiting_since.elapsed()
        );
    }
    println!(
        "both results after {:?} ({:?} since the test started): {arrivals:?}",
        waiting_since.elapsed(),
        test_started.elapsed()
    );

    assert_eq!(
        arrival_order,
        vec![oversized_id, sibling_id],
        "oversized result must arrive first before the slower sibling task finishes: {arrivals:?}"
    );

    let (oversized_code, oversized_stdout, oversized_stderr, oversized_err, oversized_asset) =
        oversized_outcome.unwrap();
    assert_ne!(oversized_code, 0, "oversized task must fail");
    assert!(oversized_asset.is_none(), "70 MiB asset must be dropped");
    assert_eq!(
        String::from_utf8_lossy(&oversized_stdout.0),
        "engine stdout line\n",
        "engine stdout must be preserved when only asset_bytes is dropped"
    );
    let stderr_str = String::from_utf8_lossy(&oversized_stderr.0);
    assert!(
        stderr_str.contains("engine stderr line") && stderr_str.contains("dropped asset_bytes"),
        "stderr must contain engine stderr and the drop reason: {stderr_str}"
    );
    let err_str = oversized_err.as_deref().unwrap_or_default();
    assert!(
        err_str.contains("exceeds") && err_str.contains("dropped asset_bytes"),
        "unexpected oversized error: {oversized_err:?}"
    );

    let (sibling_code, sibling_err) = sibling_outcome.unwrap();
    assert_eq!(
        sibling_code, 0,
        "sibling task on the same worker must finish successfully (err: {sibling_err:?})"
    );

    // The sandbox base (`dir`) stays alive until the worker has stopped (TEST-33).
    let _ = stop_tx.send(true);
    let stopped = tokio::time::timeout(WAIT, worker).await.is_ok();
    println!(
        "worker stopped: {stopped}, {:?} after the test started",
        test_started.elapsed()
    );
}

// ------------------------------------------------------------------------------------------
// Registration, identity, timeouts
// ------------------------------------------------------------------------------------------

#[tokio::test]
async fn test_register_carries_the_live_mobile_state_not_the_startup_snapshot() {
    let (client_io, master_io) = tokio::io::duplex(4096);
    let client = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
    let worker_id = client.worker_id();
    // The phone has drained since the worker started.
    client
        .mobile_telemetry()
        .set(Some(rusty_grid_core::capabilities::MobileCapabilities {
            os_version: "Android 14".into(),
            soc_model: "Tensor".into(),
            battery_pct: Some(6),
            is_charging: Some(false),
            thermal_throttled: true,
        }));

    let master = tokio::spawn(async move {
        let mut master_transport = MessageTransport::new(master_io);
        let msg = master_transport
            .recv_msg::<WorkerMessage>()
            .await
            .unwrap()
            .unwrap();
        master_transport
            .send_msg(&MasterMessage::RegisterAck {
                accepted: true,
                worker_id,
                heartbeat_interval_secs: 3,
                message: None,
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        msg
    });

    let mut transport = MessageTransport::new(client_io);
    client
        .perform_handshake(&mut transport)
        .await
        .expect("handshake");
    match master.await.unwrap() {
        WorkerMessage::Register { capabilities, .. } => {
            let mobile = capabilities.mobile.expect("mobile state in Register");
            assert_eq!(mobile.battery_pct, Some(6));
            assert_eq!(mobile.is_charging, Some(false));
            assert!(mobile.thermal_throttled);
        }
        other => panic!("expected Register, got {other:?}"),
    }
}

/// Runs the worker against a protocol-level Master that accepts it with `ack_message`, changes
/// the device's battery reading, and returns the names of the non-heartbeat messages the
/// Master receives while the worker has time to report it.
async fn messages_after_a_battery_change(ack_message: Option<String>) -> Vec<&'static str> {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // A fixed starting reading: an empty handle would take this host's own battery (or none),
    // and with it the outcome of the test.
    let handle =
        MobileTelemetryHandle::new(Some(rusty_grid_core::capabilities::MobileCapabilities {
            os_version: "Android 14".into(),
            soc_model: "Snapdragon 8 Gen 3".into(),
            battery_pct: Some(80),
            is_charging: Some(true),
            thermal_throttled: false,
        }));
    let mut client = WorkerClient::new(
        WorkerConfig::new(addr.to_string())
            .with_cores(1)
            .with_mobile_telemetry(handle.clone())
            .with_sandbox_base_dir(dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let worker = tokio::spawn(async move { client.run(stop_rx).await });

    let (stream, _) = tokio::time::timeout(TEST_WAIT_TIMEOUT, listener.accept())
        .await
        .expect("waited up to 60s for the worker to connect")
        .unwrap();
    let mut master = MessageTransport::new(stream);
    let Some(WorkerMessage::Register { worker_id, .. }) =
        master.recv_msg::<WorkerMessage>().await.unwrap()
    else {
        panic!("expected Register");
    };
    master
        .send_msg(&MasterMessage::RegisterAck {
            accepted: true,
            worker_id,
            heartbeat_interval_secs: 1,
            message: ack_message,
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported(),
        })
        .await
        .unwrap();
    // A mobile worker heartbeats on its adaptive keepalive (a minute on Wi-Fi), so a heartbeat
    // cannot pace this test. The answer to a task it cannot take proves the session loop is
    // running, and so has read the battery already: what follows is a change.
    let probe = Task::new(
        rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
        TaskRequirements::generic(64, 60),
    );
    let probe_id = probe.id;
    master
        .send_msg(&MasterMessage::AssignTask { task: probe })
        .await
        .unwrap();
    let probe_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    let mut probe_seen = Vec::new();
    loop {
        match tokio::time::timeout_at(probe_deadline, master.recv_msg::<WorkerMessage>()).await {
            Ok(Ok(Some(WorkerMessage::TaskResult { task_id, .. }))) if task_id == probe_id => {
                break;
            }
            Ok(Ok(Some(msg))) => probe_seen.push(msg.variant_name()),
            Ok(other) => {
                panic!("worker went away before answering probe task {probe_id}: {other:?}")
            }
            Err(_) => panic!(
                "waited up to {TEST_WAIT_TIMEOUT:?} for an answer to probe task {probe_id} (seen: {probe_seen:?})"
            ),
        }
    }
    handle.update(MobileLiveStatus {
        battery_pct: Some(42),
        is_charging: Some(false),
        thermal_throttled: false,
        ..Default::default()
    });

    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + MOBILE_TELEMETRY_CHECK_INTERVAL * 2;
    while let Ok(Ok(Some(msg))) =
        tokio::time::timeout_at(deadline, master.recv_msg::<WorkerMessage>()).await
    {
        if !matches!(msg, WorkerMessage::Heartbeat { .. }) {
            seen.push(msg.variant_name());
        }
    }
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(TEST_WAIT_TIMEOUT, worker).await;
    seen
}

#[tokio::test]
async fn test_battery_changes_are_reported_to_a_master_that_announced_it_reads_them() {
    let announcement = master_features::announcement(master_features::SUPPORTED);
    let seen = messages_after_a_battery_change(Some(announcement)).await;
    assert!(seen.contains(&"MobileTelemetry"), "{seen:?}");
}

#[tokio::test]
async fn test_battery_changes_are_not_sent_to_a_master_that_did_not_announce_it_reads_them() {
    // A Master built before WorkerMessage::MobileTelemetry cannot decode it and would drop
    // the worker (and fail its tasks over) on every battery tick; it sends no announcement.
    let seen = messages_after_a_battery_change(None).await;
    assert!(!seen.contains(&"MobileTelemetry"), "{seen:?}");
}

#[test]
fn test_external_telemetry_handle_is_shared_with_the_client() {
    let handle = MobileTelemetryHandle::default();
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_mobile_telemetry(handle.clone())
            .with_no_battery(true),
    );
    handle.update(MobileLiveStatus {
        battery_pct: Some(33),
        is_charging: Some(true),
        thermal_throttled: false,
        ..Default::default()
    });
    assert_eq!(
        client.mobile_telemetry().live_status().unwrap().battery_pct,
        Some(33)
    );
    assert!(client.mobile_fed_externally);
}

#[test]
fn test_worker_id_is_persisted_only_when_asked_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker_id");

    // Default: a fresh id every time, and nothing is written.
    let a =
        WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true)).worker_id();
    let b =
        WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true)).worker_id();
    assert_ne!(a, b);

    // With a file: the same id across "restarts".
    let first = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_worker_id_file(&path)
            .with_no_battery(true),
    );
    let second = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_worker_id_file(&path)
            .with_no_battery(true),
    );
    assert_eq!(first.worker_id(), second.worker_id());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().trim(),
        first.worker_id().to_string()
    );

    // An explicit id still wins over the file, and leaves it alone.
    let explicit = Uuid::new_v4();
    let third = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_worker_id_file(&path)
            .with_worker_id(explicit)
            .with_no_battery(true),
    );
    assert_eq!(third.worker_id(), explicit);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().trim(),
        first.worker_id().to_string()
    );
}

#[test]
fn test_unusable_worker_id_file_falls_back_to_a_fresh_id() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "a file, not a directory").unwrap();
    let path = blocker.join("worker_id");
    let a = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_worker_id_file(&path)
            .with_no_battery(true),
    );
    let b = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_worker_id_file(&path)
            .with_no_battery(true),
    );
    assert_ne!(
        a.worker_id(),
        b.worker_id(),
        "no persistence, but the worker still starts"
    );
}

#[test]
fn test_dead_peer_timeout_scales_with_the_heartbeat_interval() {
    let client = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
    assert_eq!(
        client.dead_peer_timeout(Duration::from_secs(3)),
        Duration::from_secs(12)
    );
    assert_eq!(
        client.dead_peer_timeout(Duration::from_millis(100)),
        MIN_DEAD_PEER_TIMEOUT,
        "never twitchier than the floor"
    );
    let tuned = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_dead_peer_timeout(Duration::from_millis(700))
            .with_no_battery(true),
    );
    assert_eq!(
        tuned.dead_peer_timeout(Duration::from_secs(3)),
        Duration::from_millis(700)
    );
}

#[cfg(feature = "p2p")]
#[tokio::test]
async fn test_run_refuses_an_unparsable_p2p_ticket_instead_of_retrying_forever() {
    let mut client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9")
            .with_p2p_ticket("this is not a ticket")
            .with_p2p_minimal_preset(true)
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    let (_tx, rx) = watch::channel(false);
    let result = tokio::time::timeout(TEST_WAIT_TIMEOUT, client.run(rx))
        .await
        .expect("waited up to 60s for configuration error to end run() instead of looping");
    assert!(matches!(result, Err(GridError::Config(_))), "{result:?}");
}

#[tokio::test]
async fn test_run_refuses_to_start_when_task_sandboxes_cannot_be_created() {
    let dir = tempfile::tempdir().unwrap();
    // A regular file where the base directory should be: not creatable, whoever runs the test.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    let mut client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9")
            .with_sandbox_base_dir(blocker.join("sandboxes"))
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    let (_tx, rx) = watch::channel(false);
    let result = tokio::time::timeout(TEST_WAIT_TIMEOUT, client.run(rx))
        .await
        .expect("waited up to 60s for unusable sandbox directory error to end run()");
    match result {
        Err(GridError::Config(msg)) => {
            assert!(
                msg.contains("not writable") && msg.contains("blocker"),
                "{msg}"
            );
            assert!(
                msg.contains("--sandbox-base-dir"),
                "the fix must be in the message: {msg}"
            );
        }
        other => panic!("expected a Config error, got {other:?}"),
    }
}

#[test]
fn test_worker_advertises_its_isolation_level_and_refuses_a_spoofed_tag() {
    for level in [
        IsolationLevel::Off,
        IsolationLevel::Fs,
        IsolationLevel::FsNet,
    ] {
        let client = WorkerClient::new(
            WorkerConfig::new("127.0.0.1:9")
                .with_isolation(level)
                .with_redirection_portal(false)
                .with_no_battery(true),
        );
        let tags = client.capabilities().tags.clone();
        assert!(tags.contains(&format!("iso:{level}")), "{tags:?}");
        assert_eq!(tags.iter().filter(|t| t.starts_with("iso:")).count(), 1);
        assert_eq!(client.runner().config().isolation, level);
    }
    assert!(rusty_grid_core::placement::validate_user_tag("iso:fs+net").is_err());
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
#[tokio::test]
async fn test_run_refuses_isolation_this_platform_cannot_enforce() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9")
            .with_sandbox_base_dir(dir.path().join("sandboxes"))
            .with_isolation(IsolationLevel::Fs)
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    let (_tx, rx) = watch::channel(false);
    let result = tokio::time::timeout(TEST_WAIT_TIMEOUT, client.run(rx))
        .await
        .expect("waited up to 60s for unsupported isolation error to end run()");
    match result {
        Err(GridError::Config(msg)) => {
            assert!(
                msg.contains("not implemented yet on this platform"),
                "{msg}"
            )
        }
        other => panic!("expected a Config error, got {other:?}"),
    }
}

#[test]
fn test_worker_advertises_system_tags_then_user_tags() {
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9")
            .with_max_concurrency(3)
            .with_tags(vec![
                "laptop".into(),
                format!("os:{}", std::env::consts::OS),
                "slots:99".into(),
                "tool:spoofed".into(),
            ])
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    let mut expected = vec![
        format!("os:{}", std::env::consts::OS),
        format!("arch:{}", std::env::consts::ARCH),
        "slots:3".to_string(),
        "iso:off".to_string(),
    ];
    expected.extend(rusty_grid_core::capabilities::detect_host_tools());
    expected.extend(rusty_grid_core::task::worker_extension_tags());
    expected.push("laptop".to_string());
    assert_eq!(
            client.capabilities().tags,
            expected,
            "system tags, slots:<n>, iso:<level> and probed tool:<name> first, a user tag equal to one of them or starting with slots:/tool: is not repeated"
        );
}

#[tokio::test]
async fn test_run_refuses_a_reserved_or_malformed_user_tag() {
    for bad in ["os:windows", "link:fake", "tool:cargo", "two words"] {
        let mut client = WorkerClient::new(
            WorkerConfig::new("127.0.0.1:9")
                .with_tags(vec![bad.into()])
                .with_redirection_portal(false)
                .with_no_battery(true),
        );
        let (_tx, rx) = watch::channel(false);
        let result = tokio::time::timeout(TEST_WAIT_TIMEOUT, client.run(rx))
            .await
            .expect("waited up to 60s for invalid tag error to end run()");
        match result {
            Err(GridError::Config(msg)) => {
                assert!(
                    msg.contains("Invalid worker tag") && msg.contains(bad),
                    "{msg}"
                )
            }
            other => panic!("{bad}: expected a Config error, got {other:?}"),
        }
    }
}

#[test]
fn test_default_max_concurrency_leaves_a_core_free() {
    assert_eq!(default_max_concurrency(0), 1);
    assert_eq!(default_max_concurrency(1), 1);
    assert_eq!(default_max_concurrency(2), 1);
    assert_eq!(default_max_concurrency(8), 7);
    assert_eq!(default_max_concurrency(16), 15);
}

#[test]
fn test_concurrency_permits_default_to_cores_minus_one_unless_configured() {
    // Detected cores: headroom.
    let detected = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
    assert_eq!(
        detected.concurrency_semaphore().available_permits(),
        default_max_concurrency(detected.capabilities().cpu_cores)
    );
    // Cores the owner named are offered in full; an explicit limit always wins.
    let named = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_cores(6)
            .with_no_battery(true),
    );
    assert_eq!(named.concurrency_semaphore().available_permits(), 6);
    let limited = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_cores(6)
            .with_max_concurrency(2)
            .with_no_battery(true),
    );
    assert_eq!(limited.concurrency_semaphore().available_permits(), 2);
    let all = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_max_concurrency(64)
            .with_no_battery(true),
    );
    assert_eq!(all.concurrency_semaphore().available_permits(), 64);
}

#[test]
fn test_process_priority_reaches_the_runner() {
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_process_priority(ProcessPriority::Idle)
            .with_no_battery(true),
    );
    assert_eq!(
        client.runner().config().process_priority,
        ProcessPriority::Idle
    );
}

// ------------------------------------------------------------------------------------------
// Standby portal: validated URLs only, no hard-coded hosts, bounded requests
// ------------------------------------------------------------------------------------------

fn beacon(cluster: &str, ui: &str) -> rusty_grid_core::discovery::MasterBeacon {
    rusty_grid_core::discovery::MasterBeacon::new(cluster, ui, "h", 0)
}

fn remote_visitor() -> IpAddr {
    "192.168.50.7".parse().unwrap()
}

#[test]
fn test_portal_resolution_never_invents_a_host() {
    // Master on this very machine (loopback) and a visitor from the LAN: nowhere useful to
    // send them. (This used to fall back to two hard-coded 192.168.1.x addresses.)
    let b = beacon("127.0.0.1:8088", "http://127.0.0.1:8080");
    assert_eq!(portal_master_from_beacon(&b, remote_visitor()), None);
    // A loopback visitor may be sent to loopback.
    assert_eq!(
        portal_master_from_beacon(&b, "127.0.0.1".parse().unwrap()),
        Some(("http://127.0.0.1:8080".into(), "127.0.0.1:8088".into()))
    );
    // Dashboard on loopback but the cluster address on the LAN: use the cluster host.
    let b = beacon("10.1.2.3:8088", "http://127.0.0.1:8080");
    assert_eq!(
        portal_master_from_beacon(&b, remote_visitor()),
        Some(("http://10.1.2.3:8080".into(), "10.1.2.3:8088".into()))
    );
    // A proper LAN dashboard URL is kept as advertised.
    let b = beacon("10.1.2.3:8088", "http://10.1.2.3:9090");
    assert_eq!(
        portal_master_from_beacon(&b, remote_visitor()),
        Some(("http://10.1.2.3:9090".into(), "10.1.2.3:8088".into()))
    );
    // IPv6 hosts are bracketed.
    let b = beacon("[fd00::5]:8088", "http://127.0.0.1:8080");
    assert_eq!(
        portal_master_from_beacon(&b, remote_visitor()),
        Some(("http://[fd00::5]:8080".into(), "[fd00::5]:8088".into()))
    );
}

#[test]
fn bug64_portal_canonicalizes_ipv4_mapped_ipv6_hosts_and_clients() {
    // IPv4-mapped loopback/unspecified cluster & dashboard hosts must not leak to remote visitors.
    for addr in ["[::ffff:127.0.0.1]:8088", "[::ffff:0.0.0.0]:8088"] {
        let b = beacon(addr, "http://[::ffff:127.0.0.1]:8080");
        assert_eq!(
            portal_master_from_beacon(&b, remote_visitor()),
            None,
            "{addr}"
        );
        let b_empty = beacon(addr, "");
        assert_eq!(
            portal_master_from_beacon(&b_empty, remote_visitor()),
            None,
            "empty ui {addr}"
        );
    }
    // Mapped-loopback dashboard URL with a LAN cluster host falls back to the LAN cluster host.
    let b = beacon("10.1.2.3:8088", "http://[::ffff:127.0.0.1]:8080");
    assert_eq!(
        portal_master_from_beacon(&b, remote_visitor()),
        Some(("http://10.1.2.3:8080".into(), "10.1.2.3:8088".into()))
    );
    // A dual-stack local visitor (`::ffff:127.0.0.1`) is recognized as loopback.
    let mapped_local: std::net::IpAddr = "::ffff:127.0.0.1".parse().unwrap();
    let local_b = beacon("127.0.0.1:8088", "http://127.0.0.1:8080");
    assert_eq!(
        portal_master_from_beacon(&local_b, mapped_local),
        Some(("http://127.0.0.1:8080".into(), "127.0.0.1:8088".into()))
    );
}

#[test]
fn test_portal_rejects_hostile_beacon_fields() {
    let visitor = remote_visitor();
    // An invalid dashboard URL is replaced by one derived from a valid cluster address...
    for ui in [
        "javascript:alert(1)",
        "http://10.1.2.3:8080\r\nSet-Cookie: pwn=1",
        "http://10.1.2.3\"><script>alert(1)</script>",
        "//evil.example",
        "http://user@10.1.2.3",
    ] {
        let b = beacon("10.1.2.3:8088", ui);
        assert_eq!(
            portal_master_from_beacon(&b, visitor),
            Some(("http://10.1.2.3:8080".into(), "10.1.2.3:8088".into())),
            "ui {ui:?}"
        );
    }
    // An *empty* dashboard URL is not a malformed one: the Master has no dashboard to offer,
    // so the visitor stays on the standby page instead of being sent to a guessed address.
    // (This used to be derived from the cluster host like the cases above.)
    let b = beacon("10.1.2.3:8088", "");
    assert_eq!(
        portal_master_from_beacon(&b, visitor),
        Some((String::new(), "10.1.2.3:8088".into()))
    );
    // (and a master on loopback tells a visitor from another machine nothing useful)
    let b = beacon("127.0.0.1:8088", "");
    assert_eq!(portal_master_from_beacon(&b, visitor), None);
    // ...and a hostile cluster address drops the beacon altogether.
    for cluster in [
        "10.1.2.3:8088\r\nX-Evil: 1",
        "evil\"host:8088",
        "<script>:8088",
        "10.1.2.3",
        "auto",
    ] {
        let b = beacon(cluster, "http://10.1.2.3:8080");
        assert_eq!(
            portal_master_from_beacon(&b, visitor),
            None,
            "cluster {cluster:?}"
        );
    }
}

#[test]
fn test_portal_responses_never_reflect_unvalidated_text() {
    for hostile in [
        "http://10.0.0.5:8080\r\nSet-Cookie: pwn=1",
        "javascript:alert(document.cookie)",
        "http://10.0.0.5\"><script>alert(1)</script>",
        "http://10.0.0.5';alert(1);//",
    ] {
        let response = portal_redirect_response(hostile, "10.0.0.5:8088\r\nX-Evil: 1");
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "falls back to the standby page: {hostile:?}"
        );
        assert!(!response.contains("Set-Cookie"));
        assert!(!response.contains("X-Evil"));
        assert!(!response.contains("alert(document.cookie)"));
        assert!(!response.contains("Location:"));
    }
    // A valid origin with a hostile cluster address: still redirected, header omitted.
    let response = portal_redirect_response("http://10.0.0.5:8080", "10.0.0.5:8088\r\nX-Evil: 1");
    assert!(response.starts_with("HTTP/1.1 307 Temporary Redirect"));
    assert!(response.contains("Location: http://10.0.0.5:8080\r\n"));
    assert!(!response.contains("X-Evil"));
    assert!(!response.contains("X-OxideSwarm-Master"));
    // Only the response head can carry headers: exactly one blank line ends it.
    let head = response.split("\r\n\r\n").next().unwrap();
    assert!(!head.contains("<script>"));
}

#[test]
fn test_portal_has_no_hard_coded_hosts_and_no_cors_wildcard() {
    let standby = portal_standby_response();
    assert!(
        !standby.contains("192.168."),
        "the standby page must not probe fixed hosts"
    );
    assert!(
        standby.contains("fetch('/api/status'"),
        "it asks its own origin instead"
    );
    assert!(standby.contains("probeCluster()"));
    assert!(!standby
        .to_ascii_lowercase()
        .contains("access-control-allow-origin"));

    let status = portal_status_response(None);
    assert!(!status.contains("192.168."));
    assert!(!status.contains("candidate_nodes"));
    assert!(status.contains("\"status\":\"searching_master\""));
    let status = portal_status_response(Some(&(
        "http://10.1.2.3:8080".into(),
        "10.1.2.3:8088".into(),
    )));
    assert!(status.contains("\"redirect_url\":\"http://10.1.2.3:8080\""));

    // The source of the portal itself carries no site-specific address either.
    let source = include_str!("../client.rs");
    let code = source.split("#[cfg(test)]").next().unwrap();
    assert!(
        !code
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .any(|l| l.contains("192.168.1.")),
        "client.rs must not hard-code LAN hosts"
    );
}

#[test]
fn test_status_request_detection_is_exact() {
    assert!(is_status_request("GET /api/status HTTP/1.1"));
    assert!(is_status_request("GET /api/status?x=1 HTTP/1.1"));
    assert!(!is_status_request("GET /api/statusfoo HTTP/1.1"));
    assert!(!is_status_request("GET / HTTP/1.1"));
    assert!(!is_status_request("GET"));
    assert!(!is_status_request(""));
}

async fn portal_fixture(
    target: PortalTarget,
    max_connections: usize,
) -> (std::net::SocketAddr, watch::Sender<bool>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(run_portal(
        listener,
        target,
        None,
        shutdown_rx,
        max_connections,
    ));
    (addr, shutdown_tx)
}

async fn portal_get(addr: std::net::SocketAddr, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(TEST_WAIT_TIMEOUT, stream.read_to_end(&mut response))
        .await
        .expect("waited up to 60s for portal response")
        .expect("portal closed the connection cleanly (no reset)");
    String::from_utf8_lossy(&response).to_string()
}

#[tokio::test]
async fn test_portal_serves_the_validated_redirect_end_to_end() {
    let state = Arc::new(RwLock::new(Some(beacon(
        "10.1.2.3:8088\r\nX-Evil: 1",
        "http://10.1.2.3:8080",
    ))));
    let (addr, shutdown) = portal_fixture(PortalTarget::Dynamic(Arc::clone(&state)), 8).await;

    // Hostile cluster address: no redirect, a standby page, and nothing injected.
    let response = portal_get(addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(!response.contains("X-Evil"));

    *state.write().await = Some(beacon("10.1.2.3:8088", "http://10.1.2.3:8080"));
    let response = portal_get(addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 307 Temporary Redirect"));
    assert!(response.contains("Location: http://10.1.2.3:8080\r\n"));
    assert!(response.contains("X-OxideSwarm-Master: 10.1.2.3:8088\r\n"));

    let _ = shutdown.send(true);
}

#[tokio::test]
async fn test_portal_shows_the_standby_page_for_a_master_that_has_no_reachable_dashboard() {
    // A master whose dashboard listens on loopback advertises no dashboard URL.
    let state = Arc::new(RwLock::new(Some(beacon("10.1.2.3:8088", ""))));
    let (addr, shutdown) = portal_fixture(PortalTarget::Dynamic(Arc::clone(&state)), 8).await;
    let response = portal_get(addr, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(
        response.starts_with("HTTP/1.1 200 OK"),
        "{}",
        &response[..response.len().min(60)]
    );
    assert!(
        !response.contains("Location:"),
        "no redirect to a guessed address"
    );
    // The status API still names the master that is being followed.
    let status = portal_get(addr, b"GET /api/status HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(
        status.contains("\"status\":\"connected_to_master\""),
        "{status}"
    );
    assert!(
        status.contains("\"master_cluster_addr\":\"10.1.2.3:8088\""),
        "{status}"
    );
    assert!(status.contains("\"redirect_url\":null"), "{status}");
    let _ = shutdown.send(true);
}

#[tokio::test]
async fn test_portal_answers_requests_with_large_headers_without_a_reset() {
    let (addr, shutdown) = portal_fixture(PortalTarget::from("10.1.2.3:8088"), 8).await;
    // A browser with a big cookie jar sends far more than the first 1 KiB read of the old code.
    let mut request = b"GET / HTTP/1.1\r\nHost: x\r\nCookie: ".to_vec();
    request.extend_from_slice(&[b'a'; 6000]);
    request.extend_from_slice(b"\r\n\r\n");
    let response = portal_get(addr, &request).await;
    assert!(
        response.starts_with("HTTP/1.1 307 Temporary Redirect"),
        "{}",
        &response[..response.len().min(80)]
    );
    assert!(response.contains("Location: http://10.1.2.3:8080"));
    let _ = shutdown.send(true);
}

#[tokio::test]
async fn test_portal_request_reader_gives_up_on_a_silent_client() {
    let (mut client, mut server) = tokio::io::duplex(64);
    // A client that connects and sends nothing must not hold a task and a socket forever.
    let line = tokio::time::timeout(
        TEST_WAIT_TIMEOUT,
        read_portal_request_line_with(&mut server, Duration::from_millis(150)),
    )
    .await
    .expect("waited up to 60s for silent-client request reader to give up");
    assert!(line.is_none());
    // Headers that arrive in pieces are still assembled.
    use tokio::io::AsyncWriteExt;
    let reader =
        tokio::spawn(
            async move { read_portal_request_line_with(&mut server, TEST_WAIT_TIMEOUT).await },
        );
    client.write_all(b"GET /api/sta").await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    client
        .write_all(b"tus HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(
        reader.await.unwrap().as_deref(),
        Some("GET /api/status HTTP/1.1")
    );
}

#[tokio::test]
async fn test_portal_caps_concurrent_connections() {
    use tokio::io::AsyncReadExt;
    let (addr, shutdown) = portal_fixture(PortalTarget::from("10.1.2.3:8088"), 2).await;
    // Two clients that connect and say nothing occupy both slots...
    let _hold1 = TcpStream::connect(addr).await.unwrap();
    let _hold2 = TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // ...so a third is dropped at once instead of becoming another idle task.
    let mut third = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(TEST_WAIT_TIMEOUT, third.read(&mut buf))
        .await
        .expect("waited up to 60s for surplus portal connection to close");
    assert!(matches!(n, Ok(0) | Err(_)));
    let _ = shutdown.send(true);
}

#[tokio::test]
async fn test_cancel_during_output_upload_reports_result_and_decrements_master_active_tasks() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};

    let master_dir = tempfile::tempdir().unwrap();
    let worker_dir = tempfile::tempdir().unwrap();
    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_blob_store(master_dir.path(), 16 * 1024 * 1024)
            .with_heartbeat_interval(30),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master");

    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let master_addr = master.server_addr();

    let (upload_started_tx, upload_started_rx) = oneshot::channel::<()>();
    let (release_upload_tx, release_upload_rx) = oneshot::channel::<()>();
    let observed_results: Arc<std::sync::Mutex<Vec<i32>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_clone = Arc::clone(&observed_results);

    let proxy_task = tokio::spawn(async move {
        let (worker_stream, _) = proxy_listener.accept().await.unwrap();
        let master_stream = TcpStream::connect(master_addr).await.unwrap();
        let (mut w_writer, mut w_reader) = MessageTransport::new(worker_stream).split();
        let (mut m_writer, mut m_reader) = MessageTransport::new(master_stream).split();

        let m_to_w = tokio::spawn(async move {
            while let Ok(Some(msg)) = m_reader.recv_msg::<MasterMessage>().await {
                if w_writer.send_msg(&msg).await.is_err() {
                    break;
                }
            }
        });

        let mut upload_started_tx = Some(upload_started_tx);
        let mut release_upload_rx = Some(release_upload_rx);
        while let Ok(Some(msg)) = w_reader.recv_msg::<WorkerMessage>().await {
            if matches!(msg, WorkerMessage::BlobRequest { .. }) {
                if let Some(tx) = upload_started_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_upload_rx.take() {
                    // Hold the BlobRequest until the test sees the cancelled TaskResult,
                    // proving that `upload_task_outputs` was interrupted by `tokio::select!`
                    // rather than finishing first.
                    let delayed = msg;
                    let mut rx = rx;
                    loop {
                        tokio::select! {
                            _ = &mut rx => {
                                let _ = m_writer.send_msg(&delayed).await;
                                break;
                            }
                            next_opt = w_reader.recv_msg::<WorkerMessage>() => {
                                if let Ok(Some(next_msg)) = next_opt {
                                    let is_result = if let WorkerMessage::TaskResult { exit_code, .. } = &next_msg {
                                        observed_clone.lock().unwrap().push(*exit_code);
                                        true
                                    } else {
                                        false
                                    };
                                    if m_writer.send_msg(&next_msg).await.is_err() {
                                        break;
                                    }
                                    if is_result {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                    continue;
                }
            }
            if let WorkerMessage::TaskResult { exit_code, .. } = &msg {
                observed_clone.lock().unwrap().push(*exit_code);
            }
            if m_writer.send_msg(&msg).await.is_err() {
                break;
            }
        }
        m_to_w.abort();
    });

    let mut client = WorkerClient::new(
        WorkerConfig::new(proxy_addr.to_string())
            .with_cores(1)
            .with_sandbox_base_dir(worker_dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let worker_task = tokio::spawn(async move { client.run(stop_rx).await });

    let reg_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    loop {
        let workers = master.list_workers().await.unwrap_or_default();
        if workers.len() == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < reg_deadline,
            "waited up to {TEST_WAIT_TIMEOUT:?} for worker to register with master (workers: {})",
            workers.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Case 1: Cancel arrives while `upload_task_outputs` is blocked on `BlobRequest`.
    // The proxy holds `BlobRequest` until the worker sends `TaskResult`, so no fixed sleep is
    // needed and removing the upload `tokio::select!` makes `upload_task_outputs` hang.
    let mut task = Task::new(
        rusty_grid_core::task::TaskSpec::shell_script("echo upload-payload > out.txt"),
        TaskRequirements::generic(1, 60),
    );
    task.output_globs = vec!["out.txt".into()];
    let task_id = master.submit_task(task).await.expect("submit task");

    tokio::time::timeout(TEST_WAIT_TIMEOUT, upload_started_rx)
        .await
        .unwrap_or_else(|_| {
            panic!("waited up to {TEST_WAIT_TIMEOUT:?} for task {task_id} to reach upload_task_outputs and send BlobRequest")
        })
        .unwrap();

    assert_eq!(
        master.list_workers().await.unwrap()[0].active_tasks,
        1,
        "worker active_tasks on master must be 1 while uploading outputs"
    );

    master.cancel_task(task_id).await.expect("cancel task");

    let finish_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while tokio::time::Instant::now() < finish_deadline {
        let got_result = !observed_results.lock().unwrap().is_empty();
        let active_zero = master
            .list_workers()
            .await
            .is_ok_and(|w| w.first().is_some_and(|info| info.active_tasks == 0));
        if got_result && active_zero {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = release_upload_tx.send(());

    let results = observed_results.lock().unwrap().clone();
    assert_eq!(
        results,
        vec![EXIT_CODE_CANCELLED],
        "master must receive exactly one cancelled TaskResult when cancelled during output upload"
    );
    let workers = master.list_workers().await.unwrap();
    assert_eq!(
            workers[0].active_tasks, 0,
            "worker active_tasks on the master must return to 0 after cancellation during output upload"
        );

    // Case 2: Cancel arrives after the child process has exited (exit 0) while
    // `execute_process_supervised` is draining pipes held open by a background child.
    // `exec_cancel_tx.send` succeeds because `exec_cancel_rx` is still in scope, so keeping
    // `cancelled_reason` across `exec_fut` is what turns the post-exit run into 130.
    let marker_path = worker_dir.path().join("child_exited.marker");
    #[cfg(unix)]
    let task2 = Task::new(
        rusty_grid_core::task::TaskSpec::shell_script(format!(
            "sleep 30 &\necho done > '{}'\nexit 0",
            marker_path.display()
        )),
        TaskRequirements::generic(1, 60),
    );
    #[cfg(windows)]
    let task2 = {
        let mut env = std::collections::HashMap::new();
        env.insert(
            "MARKER_PATH".into(),
            marker_path.to_string_lossy().to_string(),
        );
        // `.\drain.cmd`, not the bare name: with `NoDefaultCurrentDirectoryInExePath=1` in the
        // worker's environment (set by hardened shells and by Claude Code) `cmd.exe` does not
        // search the current directory for a bare command name, so `drain.cmd` would never run.
        let mut t = Task::new(
            rusty_grid_core::task::TaskSpec::Command {
                program: "cmd.exe".into(),
                args: vec!["/C".into(), r".\drain.cmd".into()],
                env,
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 60),
        );
        t.staged_files
                .push(rusty_grid_core::task::StagedFile::new(
                    "drain.cmd",
                    rusty_grid_core::task::Bytes::from_static(
                        b"@echo off\r\nstart /B ping -n 31 127.0.0.1\r\necho done > \"%MARKER_PATH%\"\r\nexit /B 0\r\n",
                    ),
                    true,
                ));
        t
    };
    let task2_id = master.submit_task(task2).await.expect("submit task 2");

    let marker_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !marker_path.exists() {
        assert!(
            tokio::time::Instant::now() < marker_deadline,
            "waited up to {TEST_WAIT_TIMEOUT:?} for task 2 to write exit marker {}",
            marker_path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    master.cancel_task(task2_id).await.expect("cancel task 2");

    let finish2_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while tokio::time::Instant::now() < finish2_deadline {
        let got_two = observed_results.lock().unwrap().len() >= 2;
        let active_zero = master
            .list_workers()
            .await
            .is_ok_and(|w| w.first().is_some_and(|info| info.active_tasks == 0));
        if got_two && active_zero {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let results2 = observed_results.lock().unwrap().clone();
    assert_eq!(
        results2,
        vec![EXIT_CODE_CANCELLED, EXIT_CODE_CANCELLED],
        "worker must report 130 when cancelled while draining pipes after child exit"
    );
    let workers2 = master.list_workers().await.unwrap();
    assert_eq!(
        workers2[0].active_tasks, 0,
        "worker active_tasks on the master must return to 0 after second cancellation"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(TEST_WAIT_TIMEOUT, worker_task).await;
    proxy_task.abort();
    let _ = master.shutdown();
}

#[cfg(unix)]
#[test]
fn test_worker_client_with_hung_blender_path_reports_no_blender_within_timeout() {
    use std::os::unix::fs::PermissionsExt;

    let dir =
        std::env::temp_dir().join(format!("oxideswarm_worker_hung_blender_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("hung.pid");
    let script = dir.join("blender");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&script).unwrap();
        file.write_all(
            format!(
                "#!/bin/sh\nsleep 60 &\necho $! > '{}'\nwait\n",
                pid_file.display()
            )
            .as_bytes(),
        )
        .unwrap();
        file.sync_all().unwrap();
    }
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let started = std::time::Instant::now();
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_name("hung-blender-worker")
            .with_cores(2)
            .with_no_gpu(true)
            .with_no_cuda(true)
            .with_no_battery(true)
            .with_blender_path(script.to_string_lossy().to_string()),
    );
    let elapsed = started.elapsed();
    if let Ok(raw) = std::fs::read_to_string(&pid_file) {
        let pid: u32 = raw.trim().parse().expect("valid hung grandchild pid");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while process_alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !process_alive(pid),
            "hung Blender probe grandchild {pid} survived WorkerClient::new"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);

    assert!(!client.capabilities().has_blender);
    assert!(client.capabilities().blender_version.is_none());
    assert!(
        elapsed < Duration::from_secs(30),
        "WorkerClient::new took too long ({elapsed:?}) when blender_path hung"
    );
}

#[tokio::test]
async fn test_worker_client_with_blender_path_plumbs_override_to_runner() {
    let dir = std::env::temp_dir().join(format!(
        "oxideswarm_worker_blender_plumbing_{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let marker_file = dir.join("runner_invoked_blender.marker");
    #[cfg(windows)]
    let script = dir.join("fake_blender.cmd");
    #[cfg(not(windows))]
    let script = dir.join("fake_blender.sh");

    {
        use std::io::Write;
        let mut file = std::fs::File::create(&script).unwrap();
        #[cfg(windows)]
            let body = format!(
                "@echo off\r\necho %* | findstr /C:\"--version\" >nul\r\nif not errorlevel 1 (\r\n    echo Blender 4.5.4 LTS\r\n    exit /b 0\r\n)\r\necho invoked > \"{}\"\r\nexit /b 42\r\n",
                marker_file.display()
            );
        #[cfg(not(windows))]
            let body = format!(
                "#!/bin/sh\ncase \"$*\" in\n  *--version*)\n    echo \"Blender 4.5.4 LTS\"\n    exit 0\n    ;;\nesac\necho invoked > '{}'\nexit 42\n",
                marker_file.display()
            );
        file.write_all(body.as_bytes()).unwrap();
        file.sync_all().unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let script_str = script.to_string_lossy().to_string();
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_name("blender-plumbing-worker")
            .with_cores(2)
            .with_no_gpu(true)
            .with_no_cuda(true)
            .with_no_battery(true)
            .with_sandbox_base_dir(dir.join("sandboxes"))
            .with_blender_path(script_str.clone()),
    );

    assert!(client.capabilities().has_blender);
    assert_eq!(
        client.capabilities().blender_version.as_deref(),
        Some("Blender 4.5.4 LTS")
    );
    assert_eq!(
        client.runner.config().blender_path.as_deref(),
        Some(script_str.as_str()),
        "WorkerClient::new must forward WorkerConfig::blender_path to RunnerConfig"
    );

    #[cfg(feature = "3d")]
    {
        let (glb_bytes, _) = crate::gen3d::generate_procedural_3d(
            &rusty_grid_core::task::Generative3DSpec::new_prompt("test biped")
                .with_quality("fast")
                .with_engine("sdf"),
        )
        .expect("procedural 3d mesh");
        let spec = rusty_grid_core::task::AutoRigSpec::new(
            rusty_grid_core::task::Bytes::from(glb_bytes.clone()),
            "biped",
        )
        .with_provider("blender");
        let task = Task::new(
            rusty_grid_core::task::TaskSpec::AutoRig(spec),
            rusty_grid_core::task::TaskRequirements::generic(1, 30),
        );
        let result = client
            .runner
            .execute_task_with_checkpoint(&task, None, None, None, None)
            .await;
        assert!(
            marker_file.exists(),
            "TaskRunner constructed by WorkerClient must invoke the configured blender_path override"
        );
        assert!(
            !result.is_success(),
            "Explicit preferred_provider='blender' must fail when fake Blender exits 42"
        );
        assert_ne!(result.exit_code, 0);
        let err_str = result.error.as_deref().unwrap_or("");
        assert!(
            err_str.contains("42"),
            "Expected exit code 42 diagnostic in error, got: {err_str}"
        );

        // Explicit "auto" provider falls back cleanly to Builtin on Blender failure
        let _ = std::fs::remove_file(&marker_file);
        let auto_spec = rusty_grid_core::task::AutoRigSpec::new(
            rusty_grid_core::task::Bytes::from(glb_bytes),
            "biped",
        )
        .with_provider("auto");
        let auto_task = Task::new(
            rusty_grid_core::task::TaskSpec::AutoRig(auto_spec),
            rusty_grid_core::task::TaskRequirements::generic(1, 30),
        );
        let auto_result = client
            .runner
            .execute_task_with_checkpoint(&auto_task, None, None, None, None)
            .await;
        assert!(
            marker_file.exists(),
            "AutoRig 'auto' must attempt configured blender_path before falling back"
        );
        assert!(
            auto_result.is_success(),
            "AutoRig 'auto' should fall back cleanly after fake Blender exits 42: {:?}",
            auto_result.error
        );
        assert_eq!(
            auto_result.device_name.as_deref(),
            Some("OxideSwarm-AutoRig-Builtin")
        );
    }
    #[cfg(not(feature = "3d"))]
    let _ = &marker_file;

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_compute_effective_resume_grace_and_capability_toggle() {
    let dead_peer = Duration::from_secs(12);
    // None or <= dead_peer + 3s (15s) hold -> zero grace.
    assert_eq!(
        compute_effective_resume_grace(None, dead_peer, None),
        Duration::ZERO
    );
    assert_eq!(
        compute_effective_resume_grace(Some(Duration::from_secs(15)), dead_peer, None),
        Duration::ZERO
    );
    // 30s hold, 12s dead_peer, 3s margin -> 30 - 12 - 3 = 15s.
    assert_eq!(
        compute_effective_resume_grace(Some(Duration::from_secs(30)), dead_peer, None),
        Duration::from_secs(15)
    );
    // Operator cap may only shorten (clamp downward) the computed grace budget.
    assert_eq!(
        compute_effective_resume_grace(
            Some(Duration::from_secs(30)),
            dead_peer,
            Some(Duration::from_secs(25)),
        ),
        Duration::from_secs(15)
    );
    assert_eq!(
        compute_effective_resume_grace(
            Some(Duration::from_secs(30)),
            dead_peer,
            Some(Duration::from_secs(10)),
        ),
        Duration::from_secs(10)
    );
    assert_eq!(
        compute_effective_resume_grace(
            Some(Duration::from_secs(30)),
            dead_peer,
            Some(Duration::ZERO),
        ),
        Duration::ZERO
    );
    // Sub-second computed grace (< 1s) is treated as zero.
    assert_eq!(
        compute_effective_resume_grace(Some(Duration::from_millis(15_500)), dead_peer, None,),
        Duration::ZERO
    );

    let default_client = WorkerClient::for_testing("127.0.0.1:9999", None, Some(1), false);
    assert!(default_client
        .advertised_features()
        .contains(ProtocolCapabilities::SESSION_RESUME));

    // L2: when ADAPTIVE_KEEPALIVE is negotiated on a mobile worker whose live keepalive is
    // 30s (dead_peer = 120s), a 30s master hold yields 0s grace instead of 15s.
    default_client
        .last_negotiated_hold_secs
        .store(30, Ordering::Release);
    default_client
        .last_heartbeat_interval_ms
        .store(3_000, Ordering::Release);
    default_client.negotiated_features.store(
        ProtocolCapabilities::all_supported().bits(),
        Ordering::Release,
    );
    assert_eq!(
        default_client.effective_resume_grace(),
        Duration::from_secs(15)
    );
    default_client.mobile_telemetry().update(MobileLiveStatus {
        battery_pct: Some(80),
        is_charging: Some(true),
        thermal_throttled: false,
        network_type: Some("cellular".into()),
        ..Default::default()
    });
    assert_eq!(default_client.effective_resume_grace(), Duration::ZERO);

    let disabled_client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_session_resume_grace_cap(Some(Duration::ZERO)),
    );
    assert!(!disabled_client
        .advertised_features()
        .contains(ProtocolCapabilities::SESSION_RESUME));
}

#[tokio::test]
async fn test_outbox_retains_result_across_aborted_flush_until_result_ack() {
    let client = WorkerClient::for_testing("127.0.0.1:9999", None, Some(1), false);
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
        TaskRequirements::generic(1, 32),
    );
    let task_id = task.id;
    let res = TaskResult::success(client.worker_id(), task_id, "ok", 5, false);
    let token = master_features::result_ack_token(&res);
    {
        let mut outbox = client.pending_resume_outbox.lock().unwrap();
        outbox.push_result(BufferedTaskResult::new(task, res, token, None, false));
    }
    assert_eq!(client.resumable_task_ids().await, vec![task_id]);

    // Simulating `run_session`'s non-destructive clone of `outbox.results` followed by an
    // aborted `_outbox_flush_guard`: the buffered result remains in the outbox for the next
    // reconnect until `RESULT_ACK_REASON` arrives.
    let cloned = client.pending_resume_outbox.lock().unwrap().results.clone();
    assert_eq!(cloned.len(), 1);
    assert_eq!(client.resumable_task_ids().await, vec![task_id]);

    client
        .handle_cancel_task(
            task_id,
            Some(master_features::format_result_ack_reason(token)),
        )
        .await;
    assert!(client.resumable_task_ids().await.is_empty());
    assert!(
        !client.cancelled_unseen.lock().unwrap().contains(&task_id),
        "RESULT_ACK_REASON must not record task_id in cancelled_unseen"
    );
}

#[tokio::test]
async fn test_stale_attempt_result_ack_preserves_retry_outbox_and_output_pins() {
    let client = WorkerClient::for_testing("127.0.0.1:9999", None, Some(1), false);
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
        TaskRequirements::generic(1, 32),
    );
    let task_id = task.id;
    let attempt1_res = TaskResult::failure(
        client.worker_id(),
        task_id,
        1,
        "",
        "boom",
        5,
        Some("boom".into()),
    );
    let token1 = master_features::result_ack_token(&attempt1_res);
    let attempt2_res = TaskResult::success(client.worker_id(), task_id, "ok-2", 7, false);
    let token2 = master_features::result_ack_token(&attempt2_res);
    assert_ne!(token1, token2);

    // Attempt 2 has buffered its result in the outbox AND holds an active output pin in the
    // runner's BlobCache when attempt 1's delayed acknowledgement arrives.
    {
        let mut outbox = client.pending_resume_outbox.lock().unwrap();
        outbox.push_result(BufferedTaskResult::new(
            task.clone(),
            attempt2_res,
            token2,
            None,
            true,
        ));
    }
    let cache = client.runner.blob_cache().unwrap();
    let fake_blob_id = rusty_grid_core::blob::BlobId::of(b"retry-attempt-2-output");
    cache.keep_task_outputs(task_id, cache.pin([fake_blob_id]));

    // Master's delayed ack for attempt 1 arrives: must NOT evict attempt 2's buffered result
    // and must NOT release attempt 2's output pin in `BlobCache`.
    client
        .handle_cancel_task(
            task_id,
            Some(master_features::format_result_ack_reason(token1)),
        )
        .await;
    assert_eq!(client.resumable_task_ids().await, vec![task_id]);
    assert!(
        cache.take_task_outputs(task_id).is_some(),
        "attempt 1 result-ack must not release attempt 2's task_outputs pin"
    );

    // Now attempt 2's ack arrives and clears the buffered result.
    client
        .handle_cancel_task(
            task_id,
            Some(master_features::format_result_ack_reason(token2)),
        )
        .await;
    assert!(client.resumable_task_ids().await.is_empty());
}

#[test]
fn test_pending_resume_outbox_enforces_byte_budget() {
    let mut outbox = PendingResumeOutbox::with_capacity(16);
    outbox.max_bytes = 2_048;

    let worker_id = Uuid::new_v4();
    let mut ids = Vec::new();
    for i in 0..5 {
        let task = Task::new(
            rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
            TaskRequirements::generic(1, 32),
        );
        ids.push(task.id);
        let payload = format!("chunk-{i}-{}", "x".repeat(600));
        let res = TaskResult::success(worker_id, task.id, payload, 1, false);
        let token = master_features::result_ack_token(&res);
        outbox.push_result(BufferedTaskResult::new(task, res, token, None, false));
    }

    assert!(
        outbox.total_bytes <= outbox.max_bytes,
        "total_bytes {} exceeded max_bytes {}",
        outbox.total_bytes,
        outbox.max_bytes
    );
    assert!(outbox.results.len() < 5);
    assert_eq!(outbox.results.last().unwrap().result.task_id, ids[4]);
}

/// BUG-27: the result acknowledgement token hashes the whole result, `asset_bytes` included,
/// and only keys the resume outbox. A session without a resume window must not compute it; a
/// session with one gets exactly `master_features::result_ack_token`, computed once.
#[test]
fn test_result_ack_token_is_computed_only_when_resume_is_on() {
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::builtin_test("sleep", 0),
        TaskRequirements::generic(1, 32),
    );
    let mut res = TaskResult::success(Uuid::new_v4(), task.id, "ok", 1, false);
    res.asset_bytes = Some(rusty_grid_core::task::Bytes::from(vec![7u8; 64 * 1024]));
    let calls = std::cell::Cell::new(0u32);
    let counting_token = |r: &TaskResult| {
        calls.set(calls.get() + 1);
        master_features::result_ack_token(r)
    };

    assert_eq!(resume_ack_token(false, &res, counting_token), None);
    assert_eq!(calls.get(), 0, "resume off: the token must not be computed");

    assert_eq!(
        resume_ack_token(true, &res, counting_token),
        Some(master_features::result_ack_token(&res)),
        "resume on: the same token as before"
    );
    assert_eq!(calls.get(), 1, "resume on: the token is computed once");
}

#[tokio::test]
async fn test_workspaces_capability_advertised_only_when_enabled() {
    assert!(!ProtocolCapabilities::all_supported().contains(ProtocolCapabilities::WORKSPACES));
    assert!(!advertised_protocol_capabilities().contains(ProtocolCapabilities::WORKSPACES));
    assert!(advertised_protocol_capabilities().contains(ProtocolCapabilities::TREE_V2));

    let default_client = WorkerClient::for_testing("127.0.0.1:9999", None, Some(1), false);
    assert!(!default_client
        .advertised_features()
        .contains(ProtocolCapabilities::WORKSPACES));

    let ws_client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_workspaces(true),
    );
    assert!(ws_client
        .advertised_features()
        .contains(ProtocolCapabilities::WORKSPACES));

    // Verify Register wire message with and without --workspaces over an in-memory duplex stream.
    for (enable_ws, client) in [(false, &default_client), (true, &ws_client)] {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut client_tx = MessageTransport::new(client_io);
        let mut server_tx = MessageTransport::new(server_io);
        let wid = client.worker_id();
        let server_task = tokio::spawn(async move {
            let msg = server_tx
                .recv_msg::<WorkerMessage>()
                .await
                .unwrap()
                .unwrap();
            let features = match msg {
                WorkerMessage::Register { features, .. } => features,
                other => panic!("expected Register, got {other:?}"),
            };
            server_tx
                .send_msg(&MasterMessage::RegisterAck {
                    accepted: true,
                    worker_id: wid,
                    heartbeat_interval_secs: 3,
                    message: None,
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features,
                })
                .await
                .unwrap();
            features
        });
        client.perform_handshake(&mut client_tx).await.unwrap();
        let sent_features = server_task.await.unwrap();
        assert_eq!(
            sent_features.contains(ProtocolCapabilities::WORKSPACES),
            enable_ws,
            "enable_ws={enable_ws}"
        );
        assert_eq!(
            client
                .negotiated_features()
                .contains(ProtocolCapabilities::WORKSPACES),
            enable_ws,
            "enable_ws={enable_ws}"
        );
    }
}

#[tokio::test]
async fn test_worker_client_workspace_startup_validation_and_blob_fetch_execution() {
    use rusty_grid_core::blob::{BlobFile, BlobId, TreeManifest};
    use rusty_grid_core::blob_transfer::{BlobReply, BlobRequest};
    use rusty_grid_core::task::{TaskRequirements, TaskSpec, WorkspaceRef};

    let tmp = tempfile::tempdir().expect("tempdir");
    let sandbox_dir = tmp.path().join("sandboxes");
    let ws_root = tmp.path().join("workspaces");

    // 1. If workspace_root is a symlink, `WorkerClient::run` refuses to start at startup.
    #[cfg(unix)]
    {
        let real_target = tmp.path().join("real_ws_target");
        std::fs::create_dir_all(&real_target).unwrap();
        let symlink_root = tmp.path().join("symlink_ws_root");
        std::os::unix::fs::symlink(&real_target, &symlink_root).unwrap();

        let mut bad_client = WorkerClient::new(
            WorkerConfig::new("127.0.0.1:9999")
                .with_no_battery(true)
                .with_no_gpu(true)
                .with_no_blender(true)
                .with_no_cuda(true)
                .with_redirection_portal(false)
                .with_sandbox_base_dir(&sandbox_dir)
                .with_workspaces(true)
                .with_workspace_root(Some(symlink_root)),
        );
        let (_tx, rx) = watch::channel(false);
        let err = bad_client
            .run(rx)
            .await
            .expect_err("must reject symlink workspace root");
        match err {
            GridError::Config(msg) => {
                assert!(msg.contains("Workspace store cannot be opened"), "{msg}");
            }
            other => panic!("expected GridError::Config, got {other:?}"),
        }
    }

    // 2. Worker without `--workspaces` refuses an assigned workspace task.
    let disabled_client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_sandbox_base_dir(&sandbox_dir),
    );
    let (tx_dis, mut rx_dis) = mpsc::channel(16);
    let ws_task_dis = Task::new(
        TaskSpec::shell_script("echo should-not-run"),
        TaskRequirements::generic(1, 30),
    )
    .with_workspace(WorkspaceRef::new("ws1"));
    disabled_client
        .handle_assign_task(ws_task_dis, tx_dis)
        .await;
    match rx_dis.recv().await.expect("rejection frame") {
        WorkerMessage::TaskResult {
            exit_code, stderr, ..
        } => {
            assert_eq!(exit_code, EXIT_CODE_GENERAL_ERROR);
            let stderr_str = String::from_utf8_lossy(stderr.as_bytes());
            assert!(stderr_str.contains("WORKSPACES"), "{stderr_str}");
        }
        other => panic!("expected TaskResult failure, got {other:?}"),
    }

    // 3. Worker with `--workspaces` fetches missing manifest + file blobs via BlobClient,
    // syncs the workspace, runs task 1, and preserves build output for task 2.
    let ws_client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_sandbox_base_dir(&sandbox_dir)
            .with_workspaces(true)
            .with_workspace_root(Some(ws_root.clone())),
    );

    let file_bytes = b"hello-from-remote-blob".to_vec();
    let file_id = BlobId::of(&file_bytes);
    let manifest = TreeManifest::new(vec![BlobFile {
        path: "input.txt".into(),
        id: file_id,
        size: file_bytes.len() as u64,
        executable: false,
    }])
    .unwrap();
    let manifest_bytes = manifest.encode();
    let manifest_id = BlobId::of(&manifest_bytes);
    let blobs: HashMap<BlobId, Vec<u8>> =
        HashMap::from([(file_id, file_bytes), (manifest_id, manifest_bytes.clone())]);

    let (out_tx, out_rx) = mpsc::channel::<WorkerMessage>(32);
    let blob_client = BlobClient::new(out_tx.clone());
    *ws_client.blob_client.write().unwrap() = Some(Arc::clone(&blob_client));

    let responder_blobs = blobs.clone();
    let responder_bc = Arc::clone(&blob_client);
    let collect_result = |mut rx: mpsc::Receiver<WorkerMessage>| async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                WorkerMessage::BlobRequest {
                    request_id,
                    request:
                        BlobRequest::Read {
                            id,
                            offset,
                            max_len,
                        },
                } => {
                    let bytes = responder_blobs.get(&id).expect("known blob");
                    let start = offset as usize;
                    let end = (start + max_len as usize).min(bytes.len());
                    responder_bc.deliver(
                        request_id,
                        BlobReply::Chunk {
                            id,
                            total_size: bytes.len() as u64,
                            offset,
                            data: rusty_grid_core::task::Bytes::from(bytes[start..end].to_vec()),
                        },
                    );
                }
                WorkerMessage::TaskResult {
                    exit_code,
                    stdout,
                    stderr,
                    error,
                    ..
                } => {
                    return (exit_code, stdout, stderr, error);
                }
                _ => {}
            }
        }
        panic!("channel closed before TaskResult");
    };

    let task1 = Task::new(
        TaskSpec::shell_script("cat input.txt && printf ':built-1' >> build.out && cat build.out"),
        TaskRequirements::generic(1, 30),
    )
    .with_workspace(WorkspaceRef::new("ws1").with_tree(manifest_id, manifest_bytes.len() as u64));
    let assign_fut = ws_client.handle_assign_task(task1, out_tx.clone());
    let ((), (exit1, stdout1, stderr1, err1)) = tokio::join!(assign_fut, collect_result(out_rx));
    assert_eq!(
        exit1,
        0,
        "task 1 failed: {err1:?} / {}",
        String::from_utf8_lossy(stderr1.as_bytes())
    );
    assert!(String::from_utf8_lossy(stdout1.as_bytes()).contains("hello-from-remote-blob:built-1"));

    let (out_tx2, mut out_rx2) = mpsc::channel::<WorkerMessage>(32);
    let task2 = Task::new(
        TaskSpec::shell_script("cat build.out"),
        TaskRequirements::generic(1, 30),
    )
    .with_workspace(WorkspaceRef::new("ws1"));
    ws_client.handle_assign_task(task2, out_tx2).await;
    let mut res2 = None;
    while let Some(msg) = out_rx2.recv().await {
        if let WorkerMessage::TaskResult {
            exit_code,
            stdout,
            stderr,
            error,
            ..
        } = msg
        {
            res2 = Some((exit_code, stdout, stderr, error));
            break;
        }
    }
    let (exit2, stdout2, stderr2, err2) = res2.expect("task 2 result");
    assert_eq!(
        exit2,
        0,
        "task 2 failed: {err2:?} / {}",
        String::from_utf8_lossy(stderr2.as_bytes())
    );
    assert_eq!(
        String::from_utf8_lossy(stdout2.as_bytes()).trim(),
        ":built-1"
    );
}

#[tokio::test]
async fn test_perform_handshake_master_public_key_without_node_key_returns_config_error() {
    let master_kp = NodeKeypair::generate().unwrap();
    let mut config =
        WorkerConfig::new("127.0.0.1:8088").with_master_public_key(*master_kp.public_key());
    config.node_key = None;
    let client = WorkerClient::new(config);
    let (a, _b) = tokio::io::duplex(4096);
    let mut transport = MessageTransport::new(a);
    let err = client
        .perform_handshake(&mut transport)
        .await
        .expect_err("master_public_key without node_key must return GridError::Config");
    assert!(matches!(err, GridError::Config(_)), "got: {err:?}");
    assert!(
        err.to_string().contains("with_v3_auth"),
        "unexpected error message: {err}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_worker_task_running_junk_exe_fails_fast_without_error_dialog() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetErrorMode() -> u32;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_name("win-error-mode-worker")
            .with_cores(2)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_no_battery(true)
            .with_redirection_portal(false)
            .with_sandbox_base_dir(dir.path().join("sandboxes")),
    );

    // SAFETY: `GetErrorMode` takes no argument and only reads the process error mode; the
    // declaration above matches `UINT GetErrorMode(void)` in kernel32.
    let mode = unsafe { GetErrorMode() };
    let expected_bits = rusty_grid_core::capabilities::WINDOWS_SUPPRESS_ERROR_DIALOGS_MODE;
    assert_eq!(
            mode & expected_bits,
            expected_bits,
            "WorkerClient::new must set SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX (0x8003), got 0x{mode:04x}"
        );

    let junk_non_pe = dir.path().join("fake_blender_file.exe");
    std::fs::write(&junk_non_pe, b"not-a-real-blender").expect("write junk non-PE exe");
    let junk_non_pe_str = junk_non_pe.to_string_lossy().to_string();

    let junk_mz = dir.path().join("fake_16bit_stub.exe");
    std::fs::write(&junk_mz, b"MZ\x00\x00not-a-valid-64bit-pe-executable")
        .expect("write junk MZ exe");
    let junk_mz_str = junk_mz.to_string_lossy().to_string();

    // 1. Direct task execution of junk-byte .exe files (with --isolation off).
    for exe_path in [&junk_non_pe_str, &junk_mz_str] {
        let task = Task::new(
            rusty_grid_core::task::TaskSpec::command(exe_path.clone(), vec![]),
            TaskRequirements::generic(1, 30),
        );
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            client.runner.execute_task(&task, None, None),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "waited up to 30s for junk .exe ({exe_path}) to fail fast without hanging on a modal dialog"
            )
        });
        assert!(
            !res.is_success() && res.exit_code != 0,
            "junk .exe ({exe_path}) must fail with non-zero exit code, got: {res:?}"
        );
    }

    // 2. Child process (`cmd.exe /C <junk.exe>`) inherits the worker's error mode and fails
    //    fast with a non-zero exit code instead of blocking on a 16-bit/64-bit modal dialog.
    for exe_path in [&junk_non_pe_str, &junk_mz_str] {
        let child_task = Task::new(
            rusty_grid_core::task::TaskSpec::command(
                "cmd.exe",
                vec!["/C".to_string(), exe_path.clone()],
            ),
            TaskRequirements::generic(1, 30),
        );
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            client.runner.execute_task(&child_task, None, None),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "waited up to 30s for child process running junk .exe ({exe_path}) to fail fast without hanging"
            )
        });
        assert!(
            !res.is_success() && res.exit_code != 0,
            "child running junk .exe ({exe_path}) must fail with non-zero exit code, got: {res:?}"
        );
    }
}

#[tokio::test]
async fn test_loopback_targeting_worker_portal_binds_loopback_not_all_interfaces() {
    use std::net::{IpAddr, Ipv4Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().expect("tempdir");
    let make_worker = |master_addr: &str| {
        WorkerClient::new(
            WorkerConfig::new(master_addr)
                .with_no_gpu(true)
                .with_no_blender(true)
                .with_no_cuda(true)
                .with_no_battery(true)
                .with_sandbox_base_dir(dir.path().join("sandboxes")),
        )
    };

    // 1. Loopback master addresses resolve to 127.0.0.1:<port>, not 0.0.0.0:<port>.
    for loopback_master in ["127.0.0.1:8088", "[::1]:8088", "localhost:8088"] {
        let worker = make_worker(loopback_master);
        let bind_addr =
            portal_bind_addr_for_target(8080, &PortalTarget::from(worker.master_beacon.clone()))
                .await;
        assert_eq!(
                bind_addr.ip(),
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                "worker targeting loopback master {loopback_master} must bind portal to 127.0.0.1, got {bind_addr}"
            );
        let static_bind =
            portal_bind_addr_for_target(8080, &PortalTarget::from(loopback_master)).await;
        assert_eq!(static_bind.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    // 2. Non-loopback and auto-discovery targets keep binding 0.0.0.0:<port>.
    for lan_master in ["192.0.2.10:8088", "auto", "auto:8089"] {
        let worker = make_worker(lan_master);
        let bind_addr =
            portal_bind_addr_for_target(8080, &PortalTarget::from(worker.master_beacon.clone()))
                .await;
        assert_eq!(
                bind_addr.ip(),
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                "worker targeting non-loopback master {lan_master} must keep binding 0.0.0.0, got {bind_addr}"
            );
    }

    // 3. Spawn a live portal for a loopback-targeting worker and prove it listens on 127.0.0.1
    //    and does not occupy the port on non-loopback interfaces. The portal binds the address
    //    `spawn_worker_redirection_portal_with_secret` would bind, with port 0, and the test reads
    //    the port back (TEST-52): a port the test bound, dropped and then handed to the portal
    //    could be taken by another test in between.
    let worker = make_worker("127.0.0.1:18088");
    let target = PortalTarget::from(worker.master_beacon.clone());
    let listener = tokio::net::TcpListener::bind(portal_bind_addr_for_target(0, &target).await)
        .await
        .expect("bind the portal on an ephemeral port");
    let portal_addr = listener.local_addr().expect("portal local_addr");
    assert_eq!(
        portal_addr.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "loopback-targeting worker portal must listen on 127.0.0.1, got {portal_addr}"
    );
    let portal_port = portal_addr.port();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let portal_handle = tokio::spawn(run_portal(
        listener,
        target,
        None,
        shutdown_rx,
        PORTAL_MAX_CONNECTIONS,
    ));

    // The listener is bound before the portal runs, so the connection waits in its backlog.
    let mut stream = TcpStream::connect(("127.0.0.1", portal_port))
        .await
        .expect("portal should listen on 127.0.0.1");
    stream
        .write_all(b"GET /api/status HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("write status request");
    let mut buf = vec![0u8; 2048];
    let n = stream.read(&mut buf).await.expect("read status response");
    let resp = String::from_utf8_lossy(&buf[..n]);
    assert!(resp.contains("200 OK"), "{resp}");
    assert!(
        resp.contains("\"master_cluster_addr\":\"127.0.0.1:18088\""),
        "{resp}"
    );

    let lan_ip = rusty_grid_core::discovery::get_local_ip_or_loopback();
    if !lan_ip.is_loopback() {
        assert_portal_not_listening_on_lan(lan_ip, portal_port)
            .await
            .expect("loopback-targeting worker portal must not listen on LAN");
    }

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(TEST_WAIT_TIMEOUT, portal_handle).await;
}

fn is_worker_portal_status_response(resp: &str) -> bool {
    let Some((head, body)) = resp
        .split_once("\r\n\r\n")
        .or_else(|| resp.split_once("\n\n"))
    else {
        return false;
    };
    if !head
        .lines()
        .next()
        .is_some_and(|line| line.contains("200 OK"))
    {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(body.trim()).is_ok_and(|val| {
        val.get("role").and_then(|v| v.as_str()) == Some("WORKER_PORTAL")
            && val.get("master_cluster_addr").is_some()
    })
}

async fn assert_portal_not_listening_on_lan(
    lan_ip: std::net::IpAddr,
    portal_port: u16,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    match std::net::TcpListener::bind((lan_ip, portal_port)) {
        Ok(_listener) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            let Ok(Ok(mut stream)) = tokio::time::timeout(
                TEST_WAIT_TIMEOUT,
                tokio::net::TcpStream::connect((lan_ip, portal_port)),
            )
            .await
            else {
                return Ok(());
            };
            if stream
                .write_all(b"GET /api/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .is_err()
            {
                return Ok(());
            }
            let mut resp = Vec::new();
            let mut chunk = [0u8; 1024];
            let read_res = tokio::time::timeout(TEST_WAIT_TIMEOUT, async {
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(n) => {
                            let remaining = 4096usize.saturating_sub(resp.len());
                            let take = n.min(remaining);
                            resp.extend_from_slice(&chunk[..take]);
                            if resp.len() >= 4096 {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .await;
            if read_res.is_err() {
                return Ok(());
            }
            let resp_text = String::from_utf8_lossy(&resp);
            if is_worker_portal_status_response(&resp_text) {
                Err(format!(
                    "loopback-targeting worker portal answered /api/status on {lan_ip}:{portal_port}: {resp_text}"
                ))
            } else {
                Ok(())
            }
        }
        Err(err) => Err(format!(
            "loopback-targeting worker portal must not bind 0.0.0.0:{portal_port} (binding {lan_ip}:{portal_port} failed: {err:?})"
        )),
    }
}

#[tokio::test]
async fn test_portal_lan_bind_check_tolerates_non_portal_socket_on_addr_in_use() {
    use std::net::{IpAddr, Ipv4Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let probe_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    // Case 1: unrelated HTTP listener answering a non-portal body on the port.
    let unrelated_listener = tokio::net::TcpListener::bind((probe_ip, 0))
        .await
        .expect("bind unrelated listener");
    let occupied_port = unrelated_listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = unrelated_listener.accept().await {
            let mut req = [0u8; 256];
            let _ = stream.read(&mut req).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nother",
                )
                .await;
        }
    });
    assert_portal_not_listening_on_lan(probe_ip, occupied_port)
        .await
        .expect("unrelated HTTP socket holding the port must not fail the portal bind check");
    let _ = tokio::time::timeout(TEST_WAIT_TIMEOUT, server).await;

    // Case 2: unrelated listener closing immediately with an empty response.
    let silent_listener = tokio::net::TcpListener::bind((probe_ip, 0))
        .await
        .expect("bind silent listener");
    let silent_port = silent_listener.local_addr().unwrap().port();
    let silent_server = tokio::spawn(async move {
        let _ = silent_listener.accept().await;
    });
    assert_portal_not_listening_on_lan(probe_ip, silent_port)
        .await
        .expect("listener closing without portal body must not fail the portal bind check");
    let _ = tokio::time::timeout(TEST_WAIT_TIMEOUT, silent_server).await;

    // Case 3: bound non-listening socket (connection refused if AddrInUse triggers).
    let unbound_sock = tokio::net::TcpSocket::new_v4().expect("create v4 socket");
    unbound_sock
        .bind(std::net::SocketAddr::new(probe_ip, 0))
        .expect("bind non-listening socket");
    let bound_port = unbound_sock.local_addr().unwrap().port();
    assert_portal_not_listening_on_lan(probe_ip, bound_port)
        .await
        .expect("non-listening socket occupying the port must not fail the portal bind check");
    drop(unbound_sock);
}

#[tokio::test]
async fn test_portal_lan_bind_check_rejects_real_portal_on_addr_in_use() {
    use std::net::{IpAddr, Ipv4Addr};

    let probe_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let listener = tokio::net::TcpListener::bind((probe_ip, 0))
        .await
        .expect("bind portal");
    let portal_port = listener.local_addr().unwrap().port();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let portal_handle = tokio::spawn(run_portal(
        listener,
        PortalTarget::from("127.0.0.1:18088"),
        None,
        shutdown_rx,
        PORTAL_MAX_CONNECTIONS,
    ));

    let err = assert_portal_not_listening_on_lan(probe_ip, portal_port)
        .await
        .expect_err("a live worker portal on the probed address must still fail the check");
    assert!(err.contains("answered /api/status"), "{err}");

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(TEST_WAIT_TIMEOUT, portal_handle).await;
}

#[test]
fn test_advertised_tags_drops_tool_cargo_on_elevated_windows_worker_with_isolation() {
    let tool_tags = vec![
        "tool:cargo".to_string(),
        "tool:rustc".to_string(),
        "tool:git".to_string(),
    ];
    let user_tags = vec!["custom-tag".to_string()];

    // Non-elevated with isolation Fs or FsNet keeps tool:cargo.
    for level in [
        IsolationLevel::Off,
        IsolationLevel::Fs,
        IsolationLevel::FsNet,
    ] {
        let tags = advertised_tags(&user_tags, 4, level, &tool_tags, false);
        assert!(
            tags.iter().any(|t| t == "tool:cargo"),
            "non-elevated worker with isolation {level} must keep tool:cargo: {tags:?}"
        );
        assert!(tags.iter().any(|t| t == "tool:rustc"));
        assert!(tags.iter().any(|t| t == "tool:git"));
    }

    // Elevated with IsolationLevel::Off keeps tool:cargo.
    let off_elevated = advertised_tags(&user_tags, 4, IsolationLevel::Off, &tool_tags, true);
    assert!(
        off_elevated.iter().any(|t| t == "tool:cargo"),
        "elevated worker with --isolation off must keep tool:cargo: {off_elevated:?}"
    );

    // Elevated with IsolationLevel::Fs or IsolationLevel::FsNet drops tool:cargo while keeping
    // tool:rustc, tool:git, iso:<level>, slots:4, and custom user tags.
    for level in [IsolationLevel::Fs, IsolationLevel::FsNet] {
        let tags = advertised_tags(&user_tags, 4, level, &tool_tags, true);
        assert!(
            !tags.iter().any(|t| t == "tool:cargo"),
            "elevated worker with --isolation {level} must drop tool:cargo: {tags:?}"
        );
        assert!(
            tags.iter().any(|t| t == "tool:rustc"),
            "elevated worker with --isolation {level} must retain tool:rustc: {tags:?}"
        );
        assert!(
            tags.iter().any(|t| t == "tool:git"),
            "elevated worker with --isolation {level} must retain tool:git: {tags:?}"
        );
        assert!(tags.iter().any(|t| t == &level.tag()));
        assert!(tags.iter().any(|t| t == "slots:4"));
        assert!(tags.iter().any(|t| t == "custom-tag"));
    }
}

#[test]
fn test_worker_client_plumbs_and_validates_isolation_read_dirs() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox_base = temp.path().join("sandboxes");
    let workspace_root = temp.path().join("workspaces");
    let runtime_dir = temp.path().join("cuda_runtime");
    std::fs::create_dir_all(&sandbox_base).unwrap();
    std::fs::create_dir_all(&workspace_root).unwrap();
    std::fs::create_dir_all(&runtime_dir).unwrap();

    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_sandbox_base_dir(&sandbox_base)
            .with_workspace_root(Some(workspace_root.clone()))
            .with_isolation(IsolationLevel::Fs)
            .with_isolation_read_dirs(vec![runtime_dir.clone()])
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    assert_eq!(
        client.runner().config().host_dirs.extra_read_only_dirs,
        vec![runtime_dir]
    );
    client
        .validate_isolation_config()
        .expect("narrow runtime directory must pass validation");

    let overlapping_sandbox = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_sandbox_base_dir(&sandbox_base)
            .with_isolation(IsolationLevel::Fs)
            .with_isolation_read_dirs(vec![sandbox_base])
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    match overlapping_sandbox.validate_isolation_config() {
        Err(GridError::Config(msg)) => assert!(msg.contains("sandbox_base"), "{msg}"),
        other => panic!("expected Config error, got {other:?}"),
    }

    let overlapping_workspace = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:9999")
            .with_sandbox_base_dir(temp.path().join("sb2"))
            .with_workspace_root(Some(workspace_root.clone()))
            .with_isolation(IsolationLevel::Fs)
            .with_isolation_read_dirs(vec![workspace_root])
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    match overlapping_workspace.validate_isolation_config() {
        Err(GridError::Config(msg)) => assert!(msg.contains("workspace_root"), "{msg}"),
        other => panic!("expected Config error, got {other:?}"),
    }
}

/// Design 0083 D5: with the compatibility window open the generic range check also lets the
/// previous version through, but a worker takes only an echo of its own version from the master.
/// A master that answers at the previous version is refused, so the upgrade order stays "master
/// first".
#[tokio::test]
async fn test_worker_refuses_a_register_ack_stamped_with_the_previous_version() {
    let (client_io, master_io) = tokio::io::duplex(4096);
    let client = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
    let worker_id = client.worker_id();

    tokio::spawn(async move {
        let mut master_transport = MessageTransport::new(master_io);
        let _ = master_transport
            .recv_msg::<WorkerMessage>()
            .await
            .unwrap()
            .unwrap();
        // A master of the previous version answers at its own version.
        master_transport
            .send_msg(&MasterMessage::RegisterAck {
                accepted: true,
                worker_id,
                heartbeat_interval_secs: 3,
                message: None,
                protocol_version: PROTOCOL_VERSION_CURRENT - 1,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
    });

    let mut client_transport = MessageTransport::new(client_io);
    let err = client
        .perform_handshake(&mut client_transport)
        .await
        .expect_err("worker must refuse a RegisterAck stamped with the previous version");
    assert!(
        err.to_string().contains(&format!(
            "Incompatible protocol version {}",
            PROTOCOL_VERSION_CURRENT - 1
        )),
        "{err}"
    );
}

/// A master of the previous version refuses this worker's `Register` (version 10 is above its
/// range); the worker reports the refusal text rather than a version mismatch of its own.
#[tokio::test]
async fn test_worker_reports_a_previous_version_master_refusing_its_register() {
    let (client_io, master_io) = tokio::io::duplex(4096);
    let client = WorkerClient::new(WorkerConfig::new("127.0.0.1:9999").with_no_battery(true));
    let worker_id = client.worker_id();

    tokio::spawn(async move {
        let mut master_transport = MessageTransport::new(master_io);
        let _ = master_transport
            .recv_msg::<WorkerMessage>()
            .await
            .unwrap()
            .unwrap();
        let reason = format!(
            "Incompatible protocol version {PROTOCOL_VERSION_CURRENT} from worker \
             (supported: {0}..={0}; upgrade both master and worker to matching builds)",
            PROTOCOL_VERSION_CURRENT - 1
        );
        master_transport
            .send_msg(&MasterMessage::RegisterAck {
                accepted: false,
                worker_id,
                heartbeat_interval_secs: 0,
                message: Some(reason),
                protocol_version: PROTOCOL_VERSION_CURRENT - 1,
                features: ProtocolCapabilities::empty(),
            })
            .await
            .unwrap();
    });

    let mut client_transport = MessageTransport::new(client_io);
    let err = client
        .perform_handshake(&mut client_transport)
        .await
        .expect_err("a refused registration is an error");
    assert!(
        matches!(&err, GridError::RegistrationRejected(m) if m.contains("Incompatible protocol version")),
        "{err:?}"
    );
}

#[cfg(feature = "p2p")]
fn capture_client_warn_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    #[derive(Default)]
    struct FieldAndMsgVisitor(Vec<String>);
    impl tracing::field::Visit for FieldAndMsgVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.push(format!("{}={value}", field.name()));
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }
    struct Collector {
        events: Arc<std::sync::Mutex<Vec<String>>>,
        thread_id: std::thread::ThreadId,
    }
    impl tracing::Subscriber for Collector {
        fn register_callsite(
            &self,
            metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if *metadata.level() <= tracing::Level::WARN {
                tracing::subscriber::Interest::always()
            } else {
                tracing::subscriber::Interest::never()
            }
        }
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }
        fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
            Some(tracing::metadata::LevelFilter::WARN)
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() <= tracing::Level::WARN
                && std::thread::current().id() == self.thread_id
            {
                let mut v = FieldAndMsgVisitor::default();
                event.record(&mut v);
                self.events.lock().unwrap().push(v.0.join(" "));
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    let events: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let thread_id = std::thread::current().id();
    let dispatch = tracing::Dispatch::new(Collector {
        events: Arc::clone(&events),
        thread_id,
    });
    let _second = tracing::Dispatch::new(Collector {
        events: Arc::clone(&events),
        thread_id,
    });
    let result = tracing::dispatcher::with_default(&dispatch, || {
        tracing::callsite::rebuild_interest_cache();
        f()
    });
    let collected = events.lock().unwrap().clone();
    (result, collected)
}

#[cfg(feature = "p2p")]
#[test]
fn test_bug40_ticket_only_has_no_tcp_fallback_and_logs_node_id() {
    let secret_key = rusty_grid_core::transport::iroh::SecretKey::generate();
    let addr = rusty_grid_core::transport::iroh::EndpointAddr::from(secret_key.public());
    let expected_p2p = format!("iroh://{}", addr.id);
    let ticket =
        rusty_grid_core::transport::serialize_p2p_ticket(&addr).expect("serialize p2p ticket");

    let client = WorkerClient::new(
        WorkerConfig::new("")
            .with_p2p_ticket(ticket.clone())
            .with_p2p_minimal_preset(true)
            .with_connect_timeout(Duration::from_millis(500))
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    assert!(!client.has_tcp_fallback());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    let (res, logs) = capture_client_warn_logs(|| rt.block_on(client.establish_stream()));
    assert!(res.is_err(), "ticket-only dial to closed node must fail");

    let joined = logs.join("\n");
    assert!(
        joined.contains(&expected_p2p),
        "failed P2P dial log must name {expected_p2p}, got:\n{joined}"
    );
    assert!(
        !joined.contains("127.0.0.1:8088") && !joined.contains("falling back to the Master's TCP"),
        "ticket-only failure must not mention 127.0.0.1:8088 or TCP fallback, got:\n{joined}"
    );
    assert!(
        !joined.contains(&ticket),
        "log must not echo raw ticket JSON, got:\n{joined}"
    );
}

#[cfg(feature = "p2p")]
#[test]
fn test_bug40_ticket_plus_explicit_address_falls_back_to_tcp_and_logs_p2p_target() {
    let secret_key = rusty_grid_core::transport::iroh::SecretKey::generate();
    let addr = rusty_grid_core::transport::iroh::EndpointAddr::from(secret_key.public());
    let expected_p2p = format!("iroh://{}", addr.id);
    let ticket =
        rusty_grid_core::transport::serialize_p2p_ticket(&addr).expect("serialize p2p ticket");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    let (tcp_addr, accept_task) = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { listener.accept().await });
        (addr, task)
    });

    let client = WorkerClient::new(
        WorkerConfig::new(tcp_addr.to_string())
            .with_p2p_ticket(ticket)
            .with_p2p_minimal_preset(true)
            .with_connect_timeout(Duration::from_millis(500))
            .with_redirection_portal(false)
            .with_no_battery(true),
    );
    assert!(client.has_tcp_fallback());

    let (res, logs) = capture_client_warn_logs(|| rt.block_on(client.establish_stream()));
    let (stream_mode, remote_desc) = res.expect("explicit TCP fallback must succeed");
    assert!(matches!(stream_mode, WorkerStreamMode::Single(_)));
    assert_eq!(remote_desc, tcp_addr.to_string());
    let _ = rt
        .block_on(accept_task)
        .expect("accept task")
        .expect("accepted");

    let joined = logs.join("\n");
    assert!(
        joined.contains(&format!("master={expected_p2p}"))
            && joined.contains(&format!("tcp_fallback={tcp_addr}")),
        "fallback warning must name master={expected_p2p} and tcp_fallback={tcp_addr}, got:\n{joined}"
    );
}

#[test]
fn invalid_initial_limits_reset_control_handle_to_defaults() {
    let invalid = crate::control::WorkerLimitsConfig {
        local_max_cpu_pct: Some(150),
        hours: Some("funday 10:00-12:00".to_string()),
        max_task_hours_per_day: Some(-1.0),
        no_tasks_on_battery: Some(true),
        no_tasks_on_metered: Some(true),
        no_gpu_tasks: true,
        hold_ends_tasks: true,
        keep_awake: false,
    };
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:0")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_initial_limits(invalid),
    );
    assert_eq!(
        client.control_handle().limits(),
        crate::control::WorkerLimitsConfig::default(),
        "ControlHandle limits must reset to defaults when LimitsEvaluator rejects invalid initial limits"
    );
}

/// Intended behaviour change (NET-9b review): the budget file is keyed by the worker name, or one
/// stable file for an unnamed worker, never by the per-process worker id.
#[test]
fn daily_budget_file_is_stable_across_restarts_of_an_unnamed_worker() {
    let dir = tempfile::tempdir().unwrap();
    let make = |name: Option<&str>| {
        let mut cfg = WorkerConfig::new("127.0.0.1:0")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_daily_budget_dir(Some(dir.path().to_path_buf()));
        if let Some(n) = name {
            cfg = cfg.with_name(n);
        }
        WorkerClient::new(cfg)
    };
    let a = make(None);
    let b = make(None);
    assert_ne!(
        a.worker_id(),
        b.worker_id(),
        "unnamed workers get a fresh id"
    );
    assert_eq!(
        a.resolved_daily_budget_path(),
        b.resolved_daily_budget_path(),
        "a restarted unnamed worker must reuse the same daily budget file"
    );
    assert_eq!(
        a.resolved_daily_budget_path()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str()),
        Some("daily-budget.json")
    );
    let named = make(Some("gpu node/1"));
    assert_eq!(
        named
            .resolved_daily_budget_path()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str()),
        Some("daily-budget.gpu_node_1.json")
    );
    assert_ne!(
        named.resolved_daily_budget_path(),
        a.resolved_daily_budget_path()
    );
}

#[test]
fn used_task_hours_survive_a_restart_of_an_unnamed_worker() {
    let dir = tempfile::tempdir().unwrap();
    let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
    let make = || {
        WorkerClient::new(
            WorkerConfig::new("127.0.0.1:0")
                .with_no_battery(true)
                .with_no_gpu(true)
                .with_no_blender(true)
                .with_no_cuda(true)
                .with_redirection_portal(false)
                .with_daily_budget_dir(Some(dir.path().to_path_buf())),
        )
    };
    let first = make();
    let path = first.resolved_daily_budget_path().unwrap().to_path_buf();
    let mut eval = crate::limits::LimitsEvaluator::with_budget_path(
        crate::limits::WorkerLimits::default(),
        day,
        Some(path),
    )
    .unwrap();
    eval.record_completed_task(day, Duration::from_secs(3600));
    eval.flush_budget();
    drop(eval);

    let second = make();
    assert_ne!(first.worker_id(), second.worker_id());
    let mut eval2 = crate::limits::LimitsEvaluator::with_budget_path(
        crate::limits::WorkerLimits::default(),
        day,
        Some(second.resolved_daily_budget_path().unwrap().to_path_buf()),
    )
    .unwrap();
    assert!(
        (eval2.used_task_hours_today(day) - 1.0).abs() < 0.01,
        "used hours must survive the restart, got {}",
        eval2.used_task_hours_today(day)
    );
}

#[tokio::test]
async fn invalid_initial_limits_refuse_to_start_instead_of_running_unlimited() {
    let invalid = crate::control::WorkerLimitsConfig {
        local_max_cpu_pct: Some(150),
        no_gpu_tasks: true,
        ..Default::default()
    };
    let mut client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:0")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_initial_limits(invalid),
    );
    let (_tx, rx) = tokio::sync::watch::channel(false);
    match client.run(rx).await {
        Err(GridError::Config(msg)) => {
            assert!(
                msg.contains("limit"),
                "message should name the limits: {msg}"
            )
        }
        other => panic!("expected GridError::Config, got {other:?}"),
    }
}

#[tokio::test]
async fn sync_and_evaluate_limits_consumes_cached_cpu_sample_once() {
    let lim = crate::control::WorkerLimitsConfig {
        local_max_cpu_pct: Some(50),
        ..Default::default()
    };
    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:0")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_initial_limits(lim),
    );
    // One 90% CPU poll followed by four non-CPU re-evaluation ticks must only push 90% once.
    client.cached_limit_probes.lock().unwrap().host_cpu_pct = Some(90.0);
    for _ in 0..5 {
        client.sync_and_evaluate_limits(false).await;
    }
    assert_eq!(
        client.cached_limit_probes.lock().unwrap().host_cpu_pct,
        None,
        "cached host_cpu_pct must be consumed via take() so non-CPU ticks do not re-push stale readings"
    );
    assert_eq!(
        client.limits_evaluator.lock().unwrap().cpu_sample_count(),
        1,
        "five re-evaluations with one CPU poll must record exactly one CPU sample"
    );
    // Two subsequent low readings add exactly two more samples (total 3, not 7).
    for _ in 0..2 {
        client.cached_limit_probes.lock().unwrap().host_cpu_pct = Some(10.0);
        client.sync_and_evaluate_limits(false).await;
    }
    assert_eq!(
        client.limits_evaluator.lock().unwrap().cpu_sample_count(),
        3,
        "each new CPU poll must be recorded once"
    );
}

#[tokio::test]
async fn bug53_cancel_then_immediate_reassign_waits_for_sandbox_lock_release() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sandbox_base = tmp.path().join("sandboxes");
    std::fs::create_dir_all(&sandbox_base).expect("create sandbox base");

    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:0")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_sandbox_base_dir(sandbox_base.clone()),
    );

    let task = Task::new(
        rusty_grid_core::task::TaskSpec::Command {
            program: if cfg!(windows) { "cmd" } else { "sh" }.into(),
            args: if cfg!(windows) {
                vec!["/C".into(), "echo BUG53_OK".into()]
            } else {
                vec!["-c".into(), "echo BUG53_OK".into()]
            },
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        rusty_grid_core::task::TaskRequirements::default(),
    );
    let task_id = task.id;

    // Simulate an active attempt holding a real Sandbox + OS lock file that takes ~120ms to
    // tear down its child process and drop the sandbox after receiving CancelTask.
    let sandbox = crate::sandbox::Sandbox::create(&client.runner.config().sandbox_config, task_id)
        .await
        .expect("initial sandbox create");
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<String>();
    let suppress_result = Arc::new(AtomicBool::new(false));
    let join = tokio::spawn(async move {
        let _sandbox = sandbox;
        let _ = cancel_rx.await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        // `_sandbox` drops here, releasing `.locks/<task_id>.lock` and removing `<task_id>`.
    });
    let abort_handle = join.abort_handle();
    client.active_task_table.write().await.insert(
        task_id,
        TaskExecutionHandle {
            task_id,
            cancel_tx: Some(cancel_tx),
            abort_handle,
            child_pid: Arc::new(AtomicU32::new(0)),
            started_at_epoch_sec: 0,
            attempt: 1,
            suppress_result,
            join: Some(join),
        },
    );

    // Master sends CancelTask("Task is no longer assigned to this worker") immediately followed
    // by re-assigning the same task_id (reproduces the 16:43 reconnect/sleep frame order).
    client
        .handle_cancel_task(
            task_id,
            Some("Task is no longer assigned to this worker".to_string()),
        )
        .await;

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    client.handle_assign_task(task, tx).await;

    let mut final_result = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(WorkerMessage::TaskResult {
                exit_code,
                stdout,
                stderr,
                error,
                ..
            })) => {
                final_result = Some((exit_code, stdout, stderr, error));
                break;
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let (exit_code, stdout, stderr, error) =
        final_result.expect("expected TaskResult for re-assigned task");
    let stdout_s = String::from_utf8_lossy(&stdout.0);
    let stderr_s = String::from_utf8_lossy(&stderr.0);
    assert_eq!(
        exit_code, 0,
        "BUG-53(a): re-assigned task must wait for cancelled run's sandbox teardown instead of failing with AlreadyExists; stderr={stderr_s:?} err={error:?}"
    );
    assert!(
        stdout_s.contains("BUG53_OK"),
        "expected BUG53_OK in stdout, got {stdout_s:?}"
    );
}

#[tokio::test]
async fn bug53_stale_assignment_cancel_for_finished_task_does_not_block_reassign() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sandbox_base = tmp.path().join("sandboxes");
    std::fs::create_dir_all(&sandbox_base).expect("create sandbox base");

    let client = WorkerClient::new(
        WorkerConfig::new("127.0.0.1:0")
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_sandbox_base_dir(sandbox_base),
    );

    let task = Task::new(
        rusty_grid_core::task::TaskSpec::Command {
            program: if cfg!(windows) { "cmd" } else { "sh" }.into(),
            args: if cfg!(windows) {
                vec!["/C".into(), "echo BUG53_STALE_OK".into()]
            } else {
                vec!["-c".into(), "echo BUG53_STALE_OK".into()]
            },
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        rusty_grid_core::task::TaskRequirements::default(),
    );
    let task_id = task.id;

    // A stale-assignment eviction arriving after the previous attempt already exited must NOT
    // poison `cancelled_unseen` and reject the master's subsequent re-assignment.
    client
        .handle_cancel_task(
            task_id,
            Some("Task is no longer assigned to this worker".to_string()),
        )
        .await;

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    client.handle_assign_task(task, tx).await;

    let mut final_result = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(WorkerMessage::TaskResult {
                exit_code,
                stdout,
                error,
                ..
            })) => {
                final_result = Some((exit_code, stdout, error));
                break;
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let (exit_code, stdout, error) =
        final_result.expect("expected TaskResult for re-assigned task");
    let stdout_s = String::from_utf8_lossy(&stdout.0);
    assert_eq!(
        exit_code, 0,
        "BUG-53(a): stale-assignment cancel must not block subsequent AssignTask; err={error:?}"
    );
    assert!(
        stdout_s.contains("BUG53_STALE_OK"),
        "expected BUG53_STALE_OK in stdout, got {stdout_s:?}"
    );
}

#[tokio::test]
async fn bug53_prestart_sandbox_already_exists_is_retryable_worker_refusal() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sandbox_base = tmp.path().join("sandboxes");
    std::fs::create_dir_all(&sandbox_base).expect("create sandbox base");

    let cfg = crate::runner::RunnerConfig {
        sandbox_config: crate::sandbox::SandboxConfig::new(sandbox_base.clone()),
        ..Default::default()
    };
    let runner = crate::runner::TaskRunner::new(
        Uuid::new_v4(),
        rusty_grid_core::capabilities::WorkerCapabilities::default(),
        cfg,
    );

    let task = Task::new(
        rusty_grid_core::task::TaskSpec::Command {
            program: if cfg!(windows) { "cmd" } else { "sh" }.into(),
            args: if cfg!(windows) {
                vec!["/C".into(), "echo NEVER_STARTED".into()]
            } else {
                vec!["-c".into(), "echo NEVER_STARTED".into()]
            },
            env: Default::default(),
            working_dir: None,
            stdin: None,
        },
        rusty_grid_core::task::TaskRequirements::default(),
    );

    // Hold the sandbox directory + lock so `Sandbox::create` returns `SandboxError::AlreadyExists`.
    let _held = crate::sandbox::Sandbox::create(&runner.config().sandbox_config, task.id)
        .await
        .expect("hold sandbox");

    let res = runner.execute_task(&task, None, None).await;
    assert_eq!(
        res.execution_time_ms, 0,
        "BUG-53(c): pre-start sandbox refusal must report execution_time_ms=0 so master classifies it as a worker refusal"
    );
    assert!(
        res.stdout.0.is_empty(),
        "pre-start refusal must have empty stdout"
    );
    let err_lower = res.error.as_deref().unwrap_or("").to_ascii_lowercase();
    assert!(
        err_lower.contains("rejected by worker"),
        "BUG-53(c): SandboxError::AlreadyExists must produce a retryable worker refusal, got {:?}",
        res.error
    );
    assert!(
        rusty_grid_master::is_worker_rejection(&res),
        "BUG-53(c): master classify_worker_rejection must classify SandboxError::AlreadyExists as retryable worker refusal"
    );
}

struct FakeWakeClock {
    inner: std::sync::Mutex<(std::time::SystemTime, std::time::Instant)>,
    reads: AtomicUsize,
    read_notify: tokio::sync::Notify,
}

impl FakeWakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: std::sync::Mutex::new((std::time::SystemTime::now(), std::time::Instant::now())),
            reads: AtomicUsize::new(0),
            read_notify: tokio::sync::Notify::new(),
        })
    }

    fn read_count(&self) -> usize {
        self.reads.load(Ordering::Acquire)
    }

    async fn wait_for_reads(&self, min_reads: usize) {
        while self.reads.load(Ordering::Acquire) < min_reads {
            let notified = self.read_notify.notified();
            if self.reads.load(Ordering::Acquire) >= min_reads {
                break;
            }
            notified.await;
        }
    }

    fn jump_wall(&self, delta: Duration) {
        let mut g = self.inner.lock().unwrap();
        g.0 += delta;
    }
}

impl crate::heartbeat::WakeClock for FakeWakeClock {
    fn now_wall(&self) -> std::time::SystemTime {
        self.reads.fetch_add(1, Ordering::AcqRel);
        self.read_notify.notify_waiters();
        self.inner.lock().unwrap().0
    }

    fn now_mono(&self) -> std::time::Instant {
        self.inner.lock().unwrap().1
    }
}

#[tokio::test]
async fn test_pwr2_wake_jump_drops_dead_session_reconnects_immediately_and_records_jump() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (conn1_reg_tx, conn1_reg_rx) = oneshot::channel::<Uuid>();
    let (conn2_reg_tx, conn2_reg_rx) = oneshot::channel::<Uuid>();
    let master_task = tokio::spawn(async move {
        // Connection 1: accept Register, send RegisterAck(hb=5s -> dead_after=20s), then keep
        // the TCP socket open and silent (no FIN/RST) like a dead post-sleep link.
        let (sock1, _) = listener.accept().await.unwrap();
        let mut t1 = MessageTransport::new(sock1);
        let wid1 = match t1.recv_msg::<WorkerMessage>().await.unwrap().unwrap() {
            WorkerMessage::Register { worker_id, .. } => worker_id,
            other => panic!("expected Register on conn1, got {other:?}"),
        };
        t1.send_msg(&MasterMessage::RegisterAck {
            accepted: true,
            worker_id: wid1,
            heartbeat_interval_secs: 5,
            message: None,
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported(),
        })
        .await
        .unwrap();
        let _ = conn1_reg_tx.send(wid1);

        // Connection 2: worker must drop the dead socket via PWR-2 WakeDetector and reconnect
        // immediately despite the 60 s initial backoff configured on the worker.
        let (sock2, _) = listener.accept().await.unwrap();
        let mut t2 = MessageTransport::new(sock2);
        let wid2 = match t2.recv_msg::<WorkerMessage>().await.unwrap().unwrap() {
            WorkerMessage::Register { worker_id, .. } => worker_id,
            other => panic!("expected Register on conn2, got {other:?}"),
        };
        t2.send_msg(&MasterMessage::RegisterAck {
            accepted: true,
            worker_id: wid2,
            heartbeat_interval_secs: 5,
            message: None,
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported(),
        })
        .await
        .unwrap();
        let _ = conn2_reg_tx.send(wid2);
        // Keep t1 & t2 alive until dropped at end of test.
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop((t1, t2));
    });

    let fake_clock = FakeWakeClock::new();
    let tmp = tempfile::tempdir().unwrap();
    let mut client = WorkerClient::new(
        WorkerConfig::new(addr.to_string())
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_redirection_portal(false)
            .with_sandbox_base_dir(tmp.path().join("sb"))
            .with_session_resume_grace_cap(Some(Duration::ZERO))
            .with_wake_clock(Some(
                Arc::clone(&fake_clock) as Arc<dyn crate::heartbeat::WakeClock>
            )),
    );
    // 60 s backoff proves wake reconnect bypassed exponential backoff structurally.
    client.set_backoff_config(BackoffConfig::new(
        Duration::from_secs(60),
        Duration::from_secs(60),
        2.0,
        0.0,
    ));
    let expected_wid = client.worker_id();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let worker_task = tokio::spawn(async move {
        let res = client.run(shutdown_rx).await;
        (res, client.last_wake_jump())
    });

    let wid1 = tokio::time::timeout(TEST_WAIT_TIMEOUT, conn1_reg_rx)
        .await
        .expect("conn1 Register")
        .unwrap();
    assert_eq!(wid1, expected_wid);
    tokio::time::timeout(TEST_WAIT_TIMEOUT, fake_clock.wait_for_reads(1))
        .await
        .expect("WakeDetector anchored on conn1");

    // Simulate 25 s system sleep (wall advances 25 s, monotonic stays frozen; > 2 * 5 s = 10 s).
    fake_clock.jump_wall(Duration::from_secs(25));

    // Must reconnect strictly before dead_after (20 s) and backoff (60 s).
    let wid2 = tokio::time::timeout(Duration::from_secs(15), conn2_reg_rx)
        .await
        .expect("PWR-2 must drop dead session and reconnect immediately without waiting for dead_after or 60 s backoff")
        .unwrap();
    assert_eq!(wid2, expected_wid);
    // Wait until conn2 finishes `perform_handshake` (recording the wake jump) and enters
    // `run_session` (which calls `WakeDetector::new` -> one more clock read).
    let reads_before_conn2_session = fake_clock.read_count();
    tokio::time::timeout(
        TEST_WAIT_TIMEOUT,
        fake_clock.wait_for_reads(reads_before_conn2_session + 1),
    )
    .await
    .expect("conn2 entered run_session after RegisterAck");

    let _ = shutdown_tx.send(true);
    let (run_res, last_jump) = tokio::time::timeout(TEST_WAIT_TIMEOUT, worker_task)
        .await
        .expect("worker shutdown")
        .unwrap();
    assert!(run_res.is_ok(), "worker run ended with error: {run_res:?}");
    assert_eq!(
        last_jump,
        Some(Duration::from_secs(25)),
        "next Register must record the detected 25 s wake jump"
    );
    master_task.abort();
}

#[tokio::test]
async fn test_pwr2_wake_jump_subtracts_sleep_from_session_resume_grace() {
    // Subcase A (short sleep = 6s < 19s grace): running task is preserved in ResumeSession.
    // Subcase B (long sleep = 120s > 19s grace): stale task is cancelled before ResumeSession.
    for (jump_secs, expect_task_preserved) in [(6u64, true), (120u64, false)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (conn1_ready_tx, conn1_ready_rx) = oneshot::channel::<()>();
        let (conn2_resume_tx, conn2_resume_rx) = oneshot::channel::<Vec<TaskId>>();
        let master_task = tokio::spawn(async move {
            // heartbeat=2s (dead_after=8s, 2*hb=4s); session-resume=30 -> grace = 30 - 8 - 3 = 19s.
            let sr = master_features::session_resume_feature(30);
            let ack_msg = Some(master_features::announcement(&[sr.as_str()]));
            let (sock1, _) = listener.accept().await.unwrap();
            let mut t1 = MessageTransport::new(sock1);
            let wid = match t1.recv_msg::<WorkerMessage>().await.unwrap().unwrap() {
                WorkerMessage::Register { worker_id, .. } => worker_id,
                other => panic!("expected Register on conn1, got {other:?}"),
            };
            t1.send_msg(&MasterMessage::RegisterAck {
                accepted: true,
                worker_id: wid,
                heartbeat_interval_secs: 2,
                message: ack_msg.clone(),
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
            match t1.recv_msg::<WorkerMessage>().await.unwrap().unwrap() {
                WorkerMessage::ResumeSession { .. } => {}
                other => panic!("expected ResumeSession on conn1, got {other:?}"),
            }
            let _ = conn1_ready_tx.send(());

            // Connection 2 after wake jump: read Register + ResumeSession.
            let (sock2, _) = listener.accept().await.unwrap();
            let mut t2 = MessageTransport::new(sock2);
            let _ = t2.recv_msg::<WorkerMessage>().await.unwrap().unwrap();
            t2.send_msg(&MasterMessage::RegisterAck {
                accepted: true,
                worker_id: wid,
                heartbeat_interval_secs: 2,
                message: ack_msg,
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
            let running = match t2.recv_msg::<WorkerMessage>().await.unwrap().unwrap() {
                WorkerMessage::ResumeSession { running, .. } => running,
                other => panic!("expected ResumeSession on conn2, got {other:?}"),
            };
            let _ = conn2_resume_tx.send(running);
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop((t1, t2));
        });

        let fake_clock = FakeWakeClock::new();
        let tmp = tempfile::tempdir().unwrap();
        let mut client = WorkerClient::new(
            WorkerConfig::new(addr.to_string())
                .with_no_battery(true)
                .with_no_gpu(true)
                .with_no_blender(true)
                .with_no_cuda(true)
                .with_redirection_portal(false)
                .with_sandbox_base_dir(tmp.path().join("sb"))
                .with_wake_clock(Some(
                    Arc::clone(&fake_clock) as Arc<dyn crate::heartbeat::WakeClock>
                )),
        );
        client.set_backoff_config(BackoffConfig::new(
            Duration::from_secs(60),
            Duration::from_secs(60),
            2.0,
            0.0,
        ));
        let active_table = Arc::clone(client.active_task_table());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let worker_task = tokio::spawn(async move { client.run(shutdown_rx).await });

        tokio::time::timeout(TEST_WAIT_TIMEOUT, conn1_ready_rx)
            .await
            .expect("conn1 ready")
            .unwrap();
        tokio::time::timeout(TEST_WAIT_TIMEOUT, fake_clock.wait_for_reads(1))
            .await
            .expect("WakeDetector anchored on conn1");

        // Register a mock running task before simulating sleep.
        let tid = TaskId::new();
        let (cancel_tx, cancel_rx) = oneshot::channel::<String>();
        let join = tokio::spawn(async move {
            let _ = cancel_rx.await;
        });
        let abort_handle = join.abort_handle();
        active_table.write().await.insert(
            tid,
            TaskExecutionHandle {
                task_id: tid,
                cancel_tx: Some(cancel_tx),
                abort_handle,
                child_pid: Arc::new(AtomicU32::new(0)),
                started_at_epoch_sec: 0,
                attempt: 1,
                suppress_result: Arc::new(AtomicBool::new(false)),
                join: Some(join),
            },
        );

        fake_clock.jump_wall(Duration::from_secs(jump_secs));

        let resumed = tokio::time::timeout(Duration::from_secs(15), conn2_resume_rx)
            .await
            .expect("conn2 ResumeSession")
            .unwrap();
        if expect_task_preserved {
            assert_eq!(
                resumed,
                vec![tid],
                "short sleep ({jump_secs}s < 19s grace) must keep running task for ResumeSession"
            );
        } else {
            assert!(
                resumed.is_empty(),
                "long sleep ({jump_secs}s > 19s grace) must cancel stale task before reconnect, got {resumed:?}"
            );
        }

        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(TEST_WAIT_TIMEOUT, worker_task).await;
        master_task.abort();
    }
}

/// Transparent TCP proxy that counts worker connections and records every
/// `WorkerMessage::Checkpoint` / `WorkerMessage::Disconnecting` frame sent by the worker
/// (`PWR-3` tests).
struct Pwr3SnoopProxy {
    addr: std::net::SocketAddr,
    accepts: Arc<std::sync::atomic::AtomicUsize>,
    disconnects: Arc<std::sync::Mutex<Vec<(Uuid, String)>>>,
    frame_order: Arc<std::sync::Mutex<Vec<&'static str>>>,
    task: JoinHandle<()>,
}

impl Pwr3SnoopProxy {
    async fn start(master_addr: std::net::SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let disconnects: Arc<std::sync::Mutex<Vec<(Uuid, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let frame_order: Arc<std::sync::Mutex<Vec<&'static str>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let accepts_bg = Arc::clone(&accepts);
        let disconnects_bg = Arc::clone(&disconnects);
        let frame_order_bg = Arc::clone(&frame_order);

        let task = tokio::spawn(async move {
            loop {
                let Ok((worker_stream, _)) = listener.accept().await else {
                    break;
                };
                accepts_bg.fetch_add(1, Ordering::AcqRel);
                let disconnects_conn = Arc::clone(&disconnects_bg);
                let frame_order_conn = Arc::clone(&frame_order_bg);
                tokio::spawn(async move {
                    let Ok(master_stream) = TcpStream::connect(master_addr).await else {
                        return;
                    };
                    let (mut w_writer, mut w_reader) = MessageTransport::new(worker_stream).split();
                    let (mut m_writer, mut m_reader) = MessageTransport::new(master_stream).split();

                    let m_to_w = tokio::spawn(async move {
                        while let Ok(Some(msg)) = m_reader.recv_msg::<MasterMessage>().await {
                            if w_writer.send_msg(&msg).await.is_err() {
                                break;
                            }
                        }
                    });

                    while let Ok(Some(msg)) = w_reader.recv_msg::<WorkerMessage>().await {
                        match &msg {
                            WorkerMessage::Checkpoint { .. } => {
                                frame_order_conn
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push("checkpoint");
                            }
                            WorkerMessage::Disconnecting { worker_id, reason } => {
                                disconnects_conn
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push((*worker_id, reason.clone()));
                                frame_order_conn
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push("disconnecting");
                            }
                            _ => {}
                        }
                        if m_writer.send_msg(&msg).await.is_err() {
                            break;
                        }
                    }
                    m_to_w.abort();
                });
            }
        });

        Self {
            addr,
            accepts,
            disconnects,
            frame_order,
            task,
        }
    }

    fn accept_count(&self) -> usize {
        self.accepts.load(Ordering::Acquire)
    }

    fn disconnects(&self) -> Vec<(Uuid, String)> {
        self.disconnects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn frame_order(&self) -> Vec<&'static str> {
        self.frame_order
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

fn pwr3_worker_is_online(workers: &[rusty_grid_master::WorkerInfo], id: Uuid) -> bool {
    workers.iter().any(|i| {
        i.worker_id == id && !matches!(i.status, rusty_grid_master::WorkerStatus::Disconnected)
    })
}

impl Drop for Pwr3SnoopProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn pwr3_will_sleep_drains_task_sends_disconnecting_requeues_and_reconnects_on_wake() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};

    // Long heartbeat (30 s) and reaper timeout (60 s) prove that immediate requeuing comes
    // from `WorkerMessage::Disconnecting { reason: "system sleep" }`, not heartbeat expiry.
    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(30),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig {
            scan_interval: Duration::from_secs(30),
            timeout: Duration::from_secs(60),
            stale_worker_timeout: Some(Duration::from_secs(60)),
            ..ReaperConfig::default()
        },
    )
    .await
    .expect("spawn master");

    let proxy_a = Pwr3SnoopProxy::start(master.server_addr()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();

    let (power_tx, power_rx) = mpsc::channel(8);
    let mut worker_a = WorkerClient::new(
        WorkerConfig::new(proxy_a.addr.to_string())
            .with_name("pwr3-worker-a")
            .with_cores(1)
            .with_sandbox_base_dir(dir_a.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false)
            .with_tags(vec!["role:sleep-target".into()]),
    )
    .with_test_sleep_multiplier(100)
    .with_power_events(power_rx);
    worker_a.set_backoff_config(BackoffConfig {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
        factor: 1.0,
        jitter_ratio: 0.0,
    });
    let worker_a_id = worker_a.worker_id();
    let worker_a_active = worker_a.active_tasks_counter();

    let (stop_a_tx, stop_a_rx) = watch::channel(false);
    let handle_a = tokio::spawn(async move { worker_a.run(stop_a_rx).await });

    // Wait for Worker A to register alone so the long task lands on Worker A first.
    let deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    loop {
        if master
            .list_workers()
            .await
            .is_ok_and(|w| pwr3_worker_is_online(&w, worker_a_id))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker A did not register"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 100 ms * 100 multiplier = 10 s on Worker A, 100 ms on Worker B.
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::BuiltinTest {
            test_name: "sleep".into(),
            iterations: 1,
            duration_ms: 100,
            should_fail: false,
            require_gpu: false,
        },
        TaskRequirements::generic(1, 30),
    );
    let task_id = master.submit_task(task).await.expect("submit task");

    // Wait until Worker A is actively executing the task.
    let start_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while worker_a_active.load(Ordering::Acquire) == 0 {
        assert!(
            tokio::time::Instant::now() < start_deadline,
            "worker A never started executing task"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Now bring Worker B online so the Master can immediately re-dispatch the evacuated task.
    let mut worker_b = WorkerClient::new(
        WorkerConfig::new(master.server_addr().to_string())
            .with_name("pwr3-worker-b")
            .with_cores(1)
            .with_sandbox_base_dir(dir_b.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false),
    );
    let worker_b_id = worker_b.worker_id();
    let (stop_b_tx, stop_b_rx) = watch::channel(false);
    let handle_b = tokio::spawn(async move { worker_b.run(stop_b_rx).await });

    let b_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    loop {
        if master
            .list_workers()
            .await
            .is_ok_and(|w| pwr3_worker_is_online(&w, worker_b_id))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < b_deadline,
            "worker B did not register"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Deliver synthetic pre-sleep notification to Worker A.
    let (ack, waiter) = crate::power::PowerAckGuard::pair();
    power_tx
        .send(crate::power::SystemPowerEvent::WillSleep { ack: Some(ack) })
        .await
        .unwrap();

    // `PowerAckGuard` must be dropped within `PRESLEEP_ACK_HARD_DEADLINE` (3 s).
    let ack_deadline = tokio::time::Instant::now() + crate::power::PRESLEEP_ACK_HARD_DEADLINE;
    while !waiter.is_acknowledged() {
        assert!(
            tokio::time::Instant::now() < ack_deadline,
            "WillSleep PowerAckGuard was not dropped within PRESLEEP_ACK_HARD_DEADLINE"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        worker_a_active.load(Ordering::Acquire),
        0,
        "Worker A must have drained active tasks before acknowledging sleep"
    );

    // Wire-level verification: `WorkerMessage::Disconnecting { reason: "system sleep" }` sent.
    assert_eq!(
        proxy_a.disconnects(),
        vec![(
            worker_a_id,
            crate::power::SYSTEM_SLEEP_DISCONNECT_REASON.to_string()
        )],
        "Worker A must send Disconnecting {{ reason: \"system sleep\" }} before closing"
    );

    // Master must requeue onto Worker B immediately (well before 30 s heartbeat / 60 s reaper).
    let result = master
        .wait_task(task_id, Some(Duration::from_secs(10)))
        .await
        .expect("requeued task should finish on Worker B immediately");
    assert_eq!(result.exit_code, 0, "requeued task failed: {result:?}");
    assert_eq!(
        result.worker_id, worker_b_id,
        "requeued task should have completed on Worker B"
    );

    // While host is asleep, Worker A must NOT spin reconnect attempts.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(
        proxy_a.accept_count(),
        1,
        "Worker A must pause reconnects while host_sleeping is true"
    );
    assert!(
        !pwr3_worker_is_online(&master.list_workers().await.unwrap(), worker_a_id),
        "Worker A should remain offline while host is asleep"
    );

    // Deliver `DidWake` -> Worker A must reconnect immediately (ignoring 30 s backoff) with same UUID.
    power_tx
        .send(crate::power::SystemPowerEvent::DidWake)
        .await
        .unwrap();

    let rejoin_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if master
            .list_workers()
            .await
            .is_ok_and(|w| pwr3_worker_is_online(&w, worker_a_id))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < rejoin_deadline,
            "Worker A did not reconnect promptly after DidWake (backoff reset failed?)"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(proxy_a.accept_count(), 2);

    // Shut down Worker B so the post-wake task can ONLY execute on reconnected Worker A.
    let _ = stop_b_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle_b).await;
    let b_down_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_b_id))
    {
        assert!(
            tokio::time::Instant::now() < b_down_deadline,
            "Worker B did not disconnect before post-wake task"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Verify Worker A executes a post-wake task with its preserved worker UUID.
    let post_task = Task::new(
        rusty_grid_core::task::TaskSpec::BuiltinTest {
            test_name: "sleep".into(),
            iterations: 1,
            duration_ms: 1,
            should_fail: false,
            require_gpu: false,
        },
        TaskRequirements::generic(1, 30),
    );
    let post_id = master.submit_task(post_task).await.unwrap();
    let post_res = master
        .wait_task(post_id, Some(Duration::from_secs(10)))
        .await
        .expect("post-wake task should finish on Worker A");
    assert_eq!(post_res.exit_code, 0);
    assert_eq!(post_res.worker_id, worker_a_id);

    let _ = stop_a_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle_a).await;
    let _ = master.shutdown();
}

#[tokio::test]
async fn pwr3_will_sleep_then_sleep_cancelled_reconnects_immediately() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};

    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(30),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master");

    let proxy = Pwr3SnoopProxy::start(master.server_addr()).await;
    let dir = tempfile::tempdir().unwrap();
    let (power_tx, power_rx) = mpsc::channel(8);

    let mut worker = WorkerClient::new(
        WorkerConfig::new(proxy.addr.to_string())
            .with_name("pwr3-cancel-worker")
            .with_cores(1)
            .with_sandbox_base_dir(dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false),
    )
    .with_power_events(power_rx);
    worker.set_backoff_config(BackoffConfig {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
        factor: 1.0,
        jitter_ratio: 0.0,
    });
    let worker_id = worker.worker_id();
    let control = worker.control_handle();
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = tokio::spawn(async move { worker.run(stop_rx).await });

    // Wait for BOTH master registration AND worker-side `set_connected(true)` (strictly after
    // `HandshakeSelect` exits) so `DidWake` is delivered to `run_session` rather than swallowed
    // during handshake (TEST-113 diagnosis by agent-mac-ag).
    let reg_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
        || control.snapshot().connected != Some(true)
    {
        assert!(tokio::time::Instant::now() < reg_deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (ack, waiter) = crate::power::PowerAckGuard::pair();
    power_tx
        .send(crate::power::SystemPowerEvent::WillSleep { ack: Some(ack) })
        .await
        .unwrap();

    let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !waiter.is_acknowledged() {
        assert!(tokio::time::Instant::now() < ack_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Cancel sleep -> worker must reconnect immediately without waiting for the 30 s backoff.
    power_tx
        .send(crate::power::SystemPowerEvent::SleepCancelled)
        .await
        .unwrap();

    let rejoin_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while proxy.accept_count() < 2
        || !master
            .list_workers()
            .await
            .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
    {
        assert!(
            tokio::time::Instant::now() < rejoin_deadline,
            "worker did not reconnect immediately on SleepCancelled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    let _ = master.shutdown();
}

#[tokio::test]
async fn pwr3_did_wake_while_connected_drops_stale_session_and_reconnects_immediately() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};

    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(30),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master");

    let proxy = Pwr3SnoopProxy::start(master.server_addr()).await;
    let dir = tempfile::tempdir().unwrap();
    let (power_tx, power_rx) = mpsc::channel(8);

    let mut worker = WorkerClient::new(
        WorkerConfig::new(proxy.addr.to_string())
            .with_name("pwr3-stale-wake-worker")
            .with_cores(1)
            .with_sandbox_base_dir(dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false),
    )
    .with_power_events(power_rx);
    worker.set_backoff_config(BackoffConfig {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
        factor: 1.0,
        jitter_ratio: 0.0,
    });
    let worker_id = worker.worker_id();
    let control = worker.control_handle();
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = tokio::spawn(async move { worker.run(stop_rx).await });

    // Wait for BOTH master registration AND worker-side `set_connected(true)` (strictly after
    // `HandshakeSelect` exits) so `DidWake` is delivered to `run_session` rather than swallowed
    // during handshake (TEST-113 diagnosis by agent-mac-ag).
    let reg_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
        || control.snapshot().connected != Some(true)
    {
        assert!(tokio::time::Instant::now() < reg_deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(proxy.accept_count(), 1);

    // Deliver `DidWake` without a preceding `WillSleep` -> drops stale session & reconnects immediately.
    power_tx
        .send(crate::power::SystemPowerEvent::DidWake)
        .await
        .unwrap();

    // 15 s stays well below the 30 s backoff (proving immediate wake reconnect) while absorbing
    // busy CI runner scheduling jitter.
    let rejoin_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while proxy.accept_count() < 2
        || !master
            .list_workers()
            .await
            .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
    {
        assert!(
            tokio::time::Instant::now() < rejoin_deadline,
            "worker did not drop stale session and reconnect immediately on DidWake"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    let _ = master.shutdown();
}

#[tokio::test]
async fn pwr3_will_sleep_safety_timeout_resumes_when_wake_notice_omitted() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};

    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(30),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master");

    let proxy = Pwr3SnoopProxy::start(master.server_addr()).await;
    let dir = tempfile::tempdir().unwrap();
    let (power_tx, power_rx) = mpsc::channel(8);

    let mut worker = WorkerClient::new(
        WorkerConfig::new(proxy.addr.to_string())
            .with_name("pwr3-safety-timeout-worker")
            .with_cores(1)
            .with_sandbox_base_dir(dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false),
    )
    .with_power_events(power_rx)
    .with_sleep_wait_safety_timeout(Duration::from_millis(250));
    worker.set_backoff_config(BackoffConfig {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
        factor: 1.0,
        jitter_ratio: 0.0,
    });
    let worker_id = worker.worker_id();
    let control = worker.control_handle();
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = tokio::spawn(async move { worker.run(stop_rx).await });

    // Wait for BOTH master registration AND worker-side `set_connected(true)` (strictly after
    // `HandshakeSelect` exits) so `DidWake` is delivered to `run_session` rather than swallowed
    // during handshake (TEST-113 diagnosis by agent-mac-ag).
    let reg_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
        || control.snapshot().connected != Some(true)
    {
        assert!(tokio::time::Instant::now() < reg_deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (ack, waiter) = crate::power::PowerAckGuard::pair();
    power_tx
        .send(crate::power::SystemPowerEvent::WillSleep { ack: Some(ack) })
        .await
        .unwrap();

    let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !waiter.is_acknowledged() {
        assert!(tokio::time::Instant::now() < ack_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Never send `DidWake`; safety timeout (250 ms) must resume reconnects automatically
    // (15 s stays well below the 30 s backoff while absorbing busy CI runner scheduling jitter).
    let rejoin_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while proxy.accept_count() < 2
        || !master
            .list_workers()
            .await
            .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
    {
        assert!(
            tokio::time::Instant::now() < rejoin_deadline,
            "worker did not resume after sleep_wait_safety_timeout elapsed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    let _ = master.shutdown();
}

/// Persistent loopback TCP gate for `TEST-115` (`PWR-3` backoff reconnect test).
///
/// Holds a single `127.0.0.1:0` `TcpListener` bound for the entire test so no parallel test or
/// process can steal the port between worker startup and master spawn. While `upstream` is `None`,
/// accepted connections are closed immediately (forcing the worker into its reconnect backoff);
/// once `set_upstream` points at a freshly spawned `MasterServer` on its own `127.0.0.1:0` port,
/// accepted connections are forwarded bidirectionally.
struct Pwr3GatedForwarder {
    addr: std::net::SocketAddr,
    upstream: Arc<std::sync::Mutex<Option<std::net::SocketAddr>>>,
    rejected_attempts: Arc<std::sync::atomic::AtomicUsize>,
    forwarded_attempts: Arc<std::sync::atomic::AtomicUsize>,
    task: JoinHandle<()>,
}

impl Pwr3GatedForwarder {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upstream: Arc<std::sync::Mutex<Option<std::net::SocketAddr>>> =
            Arc::new(std::sync::Mutex::new(None));
        let rejected_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let forwarded_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let upstream_bg = Arc::clone(&upstream);
        let rejected_bg = Arc::clone(&rejected_attempts);
        let forwarded_bg = Arc::clone(&forwarded_attempts);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut worker_stream, _)) = listener.accept().await else {
                    break;
                };
                let target = *upstream_bg.lock().unwrap_or_else(|e| e.into_inner());
                let Some(master_addr) = target else {
                    rejected_bg.fetch_add(1, Ordering::AcqRel);
                    drop(worker_stream);
                    continue;
                };
                forwarded_bg.fetch_add(1, Ordering::AcqRel);
                tokio::spawn(async move {
                    let Ok(mut master_stream) = TcpStream::connect(master_addr).await else {
                        return;
                    };
                    let _ =
                        tokio::io::copy_bidirectional(&mut worker_stream, &mut master_stream).await;
                });
            }
        });

        Self {
            addr,
            upstream,
            rejected_attempts,
            forwarded_attempts,
            task,
        }
    }

    fn set_upstream(&self, master_addr: std::net::SocketAddr) {
        *self.upstream.lock().unwrap_or_else(|e| e.into_inner()) = Some(master_addr);
    }

    fn rejected_attempts(&self) -> usize {
        self.rejected_attempts.load(Ordering::Acquire)
    }

    fn forwarded_attempts(&self) -> usize {
        self.forwarded_attempts.load(Ordering::Acquire)
    }
}

impl Drop for Pwr3GatedForwarder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn test_115_pwr3_gated_forwarder_holds_port_bound_with_zero_theft_window() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let gate = Pwr3GatedForwarder::start().await;

    // The gate keeps its loopback port bound continuously, so a competing bind cannot steal it.
    let competing = tokio::net::TcpListener::bind(gate.addr).await;
    assert!(
        competing.is_err(),
        "Pwr3GatedForwarder must keep its port bound across the offline-to-online transition"
    );

    // While closed (`upstream == None`), a client receives immediate EOF and increments rejected_attempts.
    let mut probe = TcpStream::connect(gate.addr).await.unwrap();
    let mut buf = [0u8; 8];
    let n = probe.read(&mut buf).await.unwrap();
    assert_eq!(n, 0, "closed gate must close connection immediately");
    assert!(gate.rejected_attempts() >= 1);

    // Once pointed at a freshly bound `127.0.0.1:0` upstream, traffic forwards cleanly.
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo.local_addr().unwrap();
    let echo_task = tokio::spawn(async move {
        let (mut s, _) = echo.accept().await.unwrap();
        let mut b = [0u8; 4];
        s.read_exact(&mut b).await.unwrap();
        s.write_all(&b).await.unwrap();
    });
    gate.set_upstream(echo_addr);

    let mut client = TcpStream::connect(gate.addr).await.unwrap();
    client.write_all(b"ping").await.unwrap();
    let mut reply = [0u8; 4];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ping");
    assert_eq!(gate.forwarded_attempts(), 1);
    echo_task.await.unwrap();
}

#[tokio::test]
async fn pwr3_will_sleep_and_did_wake_during_backoff_pauses_then_reconnects_immediately() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};

    // TEST-115: keep `gate.addr` bound for the entire test (zero port-theft window) so the first
    // connect fails into a 30 s backoff, then bind MasterServer on its own fresh `127.0.0.1:0`
    // port and open the gate while the worker is paused in sleep.
    let gate = Pwr3GatedForwarder::start().await;

    let dir = tempfile::tempdir().unwrap();
    let (power_tx, power_rx) = mpsc::channel(8);

    let mut worker = WorkerClient::new(
        WorkerConfig::new(gate.addr.to_string())
            .with_name("pwr3-backoff-worker")
            .with_cores(1)
            .with_sandbox_base_dir(dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false),
    )
    .with_power_events(power_rx);
    worker.set_backoff_config(BackoffConfig {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
        factor: 1.0,
        jitter_ratio: 0.0,
    });
    let worker_id = worker.worker_id();
    let control = worker.control_handle();
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = tokio::spawn(async move { worker.run(stop_rx).await });

    // Wait deterministically until the initial connect hits the closed gate, `connect_and_run`
    // exits with an error, and the supervisor records `connected == Some(false)` right before
    // entering the 30 s backoff sleep.
    let reject_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while gate.rejected_attempts() == 0 || control.snapshot().connected != Some(false) {
        if handle.is_finished() {
            panic!(
                "worker exited before initial connect to closed gate: {:?}",
                handle.await
            );
        }
        assert!(
            tokio::time::Instant::now() < reject_deadline,
            "worker did not attempt initial connect to closed gate and enter backoff"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Send `WillSleep` during backoff -> must acknowledge promptly and stay asleep.
    let (ack, waiter) = crate::power::PowerAckGuard::pair();
    power_tx
        .send(crate::power::SystemPowerEvent::WillSleep { ack: Some(ack) })
        .await
        .unwrap();

    let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !waiter.is_acknowledged() {
        assert!(tokio::time::Instant::now() < ack_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Bring Master up on its own fresh ephemeral port and open the gate while worker is asleep;
    // it must NOT connect yet.
    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(30),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master on ephemeral port");
    gate.set_upstream(master.server_addr());

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        master.list_workers().await.unwrap().is_empty() && gate.forwarded_attempts() == 0,
        "worker must stay disconnected while asleep even after Master starts"
    );

    // Send `DidWake` -> must connect immediately without waiting for the 30 s backoff
    // (15 s stays well below the 30 s backoff while absorbing busy CI runner scheduling jitter).
    power_tx
        .send(crate::power::SystemPowerEvent::DidWake)
        .await
        .unwrap();

    let reg_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
    {
        assert!(
            tokio::time::Instant::now() < reg_deadline,
            "worker did not connect immediately on DidWake after sleeping during backoff"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    drop(gate);
    let _ = master.shutdown();
}

#[tokio::test]
async fn pwr3_will_sleep_flushes_final_checkpoint_before_disconnecting_and_resumes_on_peer() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};

    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(30),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig {
            scan_interval: Duration::from_secs(30),
            timeout: Duration::from_secs(60),
            stale_worker_timeout: Some(Duration::from_secs(60)),
            ..ReaperConfig::default()
        },
    )
    .await
    .expect("spawn master");

    let proxy_a = Pwr3SnoopProxy::start(master.server_addr()).await;
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let marker_dir = tempfile::tempdir().unwrap();
    let ready_marker = marker_dir.path().join("cp_written.marker");

    let (power_tx, power_rx) = mpsc::channel(8);
    let mut worker_a = WorkerClient::new(
        WorkerConfig::new(proxy_a.addr.to_string())
            .with_name("pwr3-cp-worker-a")
            .with_cores(1)
            .with_sandbox_base_dir(dir_a.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false),
    )
    .with_power_events(power_rx);
    let worker_a_id = worker_a.worker_id();
    let (stop_a_tx, stop_a_rx) = watch::channel(false);
    let handle_a = tokio::spawn(async move { worker_a.run(stop_a_rx).await });

    let reg_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_a_id))
    {
        assert!(tokio::time::Instant::now() < reg_deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Cross-platform task: on first run writes `$OXIDESWARM_CHECKPOINT_DIR/step1.done`, signals
    // `ready_marker`, and waits 30 s; on resumed run sees `step1.done` and exits 0 immediately.
    #[cfg(unix)]
    let task = Task::new(
        rusty_grid_core::task::TaskSpec::shell_script(format!(
            "if [ -f \"$OXIDESWARM_CHECKPOINT_DIR/step1.done\" ]; then\n\
             echo RESUMED_FROM_PRESLEEP_CHECKPOINT\n\
             exit 0\n\
             fi\n\
             echo step1_ok > \"$OXIDESWARM_CHECKPOINT_DIR/step1.done\"\n\
             echo ready > '{}'\n\
             sleep 30\n",
            ready_marker.display()
        )),
        TaskRequirements::generic(1, 60),
    );
    #[cfg(windows)]
    let task = {
        let mut env = std::collections::HashMap::new();
        env.insert(
            "MARKER_PATH".into(),
            ready_marker.to_string_lossy().to_string(),
        );
        let mut t = Task::new(
            rusty_grid_core::task::TaskSpec::Command {
                program: "cmd.exe".into(),
                args: vec!["/C".into(), r".\pwr3_cp.cmd".into()],
                env,
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 60),
        );
        t.staged_files
            .push(rusty_grid_core::task::StagedFile::new(
                "pwr3_cp.cmd",
                rusty_grid_core::task::Bytes::from_static(
                    b"@echo off\r\nif exist \"%OXIDESWARM_CHECKPOINT_DIR%\\step1.done\" (\r\n  echo RESUMED_FROM_PRESLEEP_CHECKPOINT\r\n  exit /B 0\r\n)\r\necho step1_ok > \"%OXIDESWARM_CHECKPOINT_DIR%\\step1.done\"\r\necho ready > \"%MARKER_PATH%\"\r\nping -n 30 127.0.0.1 >nul\r\nexit /B 1\r\n",
                ),
                true,
            ));
        t
    };
    let task_id = master.submit_task(task).await.expect("submit cp task");

    // Wait until Worker A's process has written `step1.done` into `$OXIDESWARM_CHECKPOINT_DIR`.
    let marker_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !ready_marker.exists() {
        assert!(
            tokio::time::Instant::now() < marker_deadline,
            "task never wrote pre-sleep checkpoint file"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Bring Worker B online before suspending Worker A.
    let mut worker_b = WorkerClient::new(
        WorkerConfig::new(master.server_addr().to_string())
            .with_name("pwr3-cp-worker-b")
            .with_cores(1)
            .with_sandbox_base_dir(dir_b.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false),
    );
    let worker_b_id = worker_b.worker_id();
    let (stop_b_tx, stop_b_rx) = watch::channel(false);
    let handle_b = tokio::spawn(async move { worker_b.run(stop_b_rx).await });

    let b_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_b_id))
    {
        assert!(tokio::time::Instant::now() < b_deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Trigger pre-sleep on Worker A: must flush final checkpoint BEFORE `Disconnecting`.
    let (ack, waiter) = crate::power::PowerAckGuard::pair();
    power_tx
        .send(crate::power::SystemPowerEvent::WillSleep { ack: Some(ack) })
        .await
        .unwrap();

    let ack_deadline = tokio::time::Instant::now() + crate::power::PRESLEEP_ACK_HARD_DEADLINE;
    while !waiter.is_acknowledged() {
        assert!(
            tokio::time::Instant::now() < ack_deadline,
            "pre-sleep ack with checkpoint flush exceeded PRESLEEP_ACK_HARD_DEADLINE"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Verify wire ordering: at least one `Checkpoint` arrived strictly before `Disconnecting`.
    // Wait briefly for the async TCP proxy task to finish reading the `Disconnecting` frame
    // that Worker A flushed to its socket right before dropping `PowerAckGuard`.
    let proxy_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let order = loop {
        let snapshot = proxy_a.frame_order();
        if snapshot.contains(&"disconnecting") || tokio::time::Instant::now() >= proxy_deadline {
            break snapshot;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let cp_pos = order
        .iter()
        .position(|&k| k == "checkpoint")
        .expect("expected WorkerMessage::Checkpoint during pre-sleep drain");
    let disc_pos = order
        .iter()
        .position(|&k| k == "disconnecting")
        .expect("expected WorkerMessage::Disconnecting on pre-sleep");
    assert!(
        cp_pos < disc_pos,
        "Checkpoint must be flushed before Disconnecting; observed order={order:?}"
    );

    // Master requeues onto Worker B with the flushed checkpoint; Worker B resumes and exits 0.
    let res = master
        .wait_task(task_id, Some(Duration::from_secs(15)))
        .await
        .expect("checkpointed task should resume and finish on Worker B");
    let stdout = String::from_utf8_lossy(&res.stdout.0);
    assert_eq!(res.exit_code, 0, "resumed task failed: {res:?}");
    assert_eq!(res.worker_id, worker_b_id);
    assert!(
        stdout.contains("RESUMED_FROM_PRESLEEP_CHECKPOINT"),
        "Worker B should have restored pre-sleep checkpoint; stdout={stdout:?}"
    );

    let _ = stop_a_tx.send(true);
    let _ = stop_b_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle_a).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), handle_b).await;
    let _ = master.shutdown();
}

#[tokio::test]
async fn pwr4_keep_awake_holds_while_working_on_mains_and_releases_on_idle_battery_and_toggle() {
    use rusty_grid_master::reaper::ReaperConfig;
    use rusty_grid_master::scheduler::SchedulerConfig;
    use rusty_grid_master::server::{MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE};
    use std::sync::atomic::AtomicU8;

    struct RecordingBackend {
        events: std::sync::Mutex<Vec<bool>>,
    }
    impl RecordingBackend {
        fn new() -> Self {
            Self {
                events: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn snapshot(&self) -> Vec<bool> {
            self.events.lock().unwrap().clone()
        }
    }
    impl crate::power::KeepAwakeBackend for RecordingBackend {
        fn set_active(&self, active: bool) -> Result<(), String> {
            self.events.lock().unwrap().push(active);
            Ok(())
        }
    }

    struct SwitchableProbe {
        /// 0 = Mains, 1 = OnBattery
        mode: AtomicU8,
    }
    impl SwitchableProbe {
        fn new(src: crate::power::PowerSource) -> Self {
            Self {
                mode: AtomicU8::new(usize::from(src == crate::power::PowerSource::OnBattery) as u8),
            }
        }
        fn set(&self, src: crate::power::PowerSource) {
            self.mode.store(
                usize::from(src == crate::power::PowerSource::OnBattery) as u8,
                Ordering::Release,
            );
        }
    }
    impl crate::power::PowerSourceProbe for SwitchableProbe {
        fn probe_power_source(&self) -> crate::power::PowerSource {
            if self.mode.load(Ordering::Acquire) == 0 {
                crate::power::PowerSource::Mains
            } else {
                crate::power::PowerSource::OnBattery
            }
        }
    }

    let master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(5),
        SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master");

    let backend = Arc::new(RecordingBackend::new());
    let probe = Arc::new(SwitchableProbe::new(crate::power::PowerSource::Mains));
    let keep_awake = Arc::new(crate::power::KeepAwakeController::new(
        true,
        backend.clone(),
        probe.clone(),
    ));
    let dir = tempfile::tempdir().unwrap();

    let mut worker = WorkerClient::new(
        WorkerConfig::new(master.server_addr().to_string())
            .with_name("pwr4-keep-awake-worker")
            .with_cores(1)
            .with_sandbox_base_dir(dir.path())
            .with_redirection_portal(false)
            .with_no_battery(true)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_os_power_monitor(false)
            .with_os_keep_awake(false)
            .with_limit_eval_interval(Duration::from_millis(60))
            .with_keep_awake_controller(Arc::clone(&keep_awake))
            .with_fake_runner(crate::sim::FakeRunnerConfig {
                execution_delay: Duration::from_millis(350),
                ..Default::default()
            }),
    );
    let worker_id = worker.worker_id();
    let control = worker.control_handle();
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = tokio::spawn(async move { worker.run(stop_rx).await });

    let reg_deadline = tokio::time::Instant::now() + TEST_WAIT_TIMEOUT;
    while !master
        .list_workers()
        .await
        .is_ok_and(|w| pwr3_worker_is_online(&w, worker_id))
    {
        assert!(tokio::time::Instant::now() < reg_deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 1. Idle on mains -> must NOT hold assertion.
    assert!(!keep_awake.is_held());
    assert!(backend.snapshot().is_empty());

    // 2. Run a task on mains -> assertion acquired while active, released once idle.
    let make_sim_task = || {
        Task::new(
            rusty_grid_core::task::TaskSpec::BuiltinTest {
                test_name: "sleep".into(),
                iterations: 1,
                duration_ms: 10,
                require_gpu: false,
                should_fail: false,
            },
            rusty_grid_core::task::TaskRequirements::default(),
        )
    };
    let task1 = make_sim_task();
    let t1_id = master.submit_task(task1).await.expect("submit task1");
    let hold_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !keep_awake.is_held() {
        assert!(
            tokio::time::Instant::now() < hold_deadline,
            "keep-awake assertion was not acquired while task1 ran on mains"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let res1 = master
        .wait_task(t1_id, Some(Duration::from_secs(10)))
        .await
        .expect("task1 finished");
    assert_eq!(res1.exit_code, 0);
    let release_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while keep_awake.is_held() {
        assert!(
            tokio::time::Instant::now() < release_deadline,
            "keep-awake assertion was not released after task1 finished"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(backend.snapshot(), vec![true, false]);

    // 3. Switch to battery -> running a task must NEVER acquire assertion (Q115).
    probe.set(crate::power::PowerSource::OnBattery);
    let task2 = make_sim_task();
    let t2_id = master.submit_task(task2).await.expect("submit task2");
    let res2 = master
        .wait_task(t2_id, Some(Duration::from_secs(10)))
        .await
        .expect("task2 finished");
    assert_eq!(res2.exit_code, 0);
    assert!(!keep_awake.is_held());
    assert_eq!(
        backend.snapshot(),
        vec![true, false],
        "keep-awake must never acquire while on battery"
    );

    // 4. Back on mains, run task, toggle keep_awake=false live via ControlHandle -> releases mid-task.
    probe.set(crate::power::PowerSource::Mains);
    let task3 = make_sim_task();
    let t3_id = master.submit_task(task3).await.expect("submit task3");
    let hold3_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !keep_awake.is_held() {
        assert!(
            tokio::time::Instant::now() < hold3_deadline,
            "keep-awake assertion was not acquired for task3 on mains"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let resp = control.handle_request(crate::control::ControlRequest::LimitsSet {
        key: "keep_awake".into(),
        value: "false".into(),
    });
    assert!(matches!(
        resp,
        crate::control::ControlResponse::Ok { ref snapshot, .. } if !snapshot.limits.keep_awake
    ));
    let rel3_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while keep_awake.is_held() {
        assert!(
            tokio::time::Instant::now() < rel3_deadline,
            "keep-awake assertion was not released promptly after live limits set keep_awake=false"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let res3 = master
        .wait_task(t3_id, Some(Duration::from_secs(10)))
        .await
        .expect("task3 finished");
    assert_eq!(res3.exit_code, 0);
    assert_eq!(backend.snapshot(), vec![true, false, true, false]);

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    let _ = master.shutdown();
}

#[test]
fn sched6_reconnect_dial_delay_caps_at_one_second_while_resume_window_open() {
    // Design 0126 D2: while `resume_deadline` is set, the pre-jitter dial pause is capped at
    // `RESUME_DIAL_PAUSE_MAX` (1 s) with +/-20% jitter (so <= 1.2 s); once the window closes, the
    // ordinary exponential backoff series up to 10 s applies; `delay_hint` stays a floor in both.
    let mut backoff = ExponentialBackoff::new(BackoffConfig::default());
    let max_jittered_cap = Duration::from_millis(1_200);
    for attempt in 1..=20 {
        let delay = reconnect_dial_delay(&mut backoff, true, None);
        assert!(
            delay <= max_jittered_cap,
            "open resume window attempt {attempt}: delay {delay:?} exceeded {max_jittered_cap:?}"
        );
    }

    // `delay_hint` (e.g., AUTH_FAILURE_MIN_BACKOFF) remains a minimum even while resuming.
    let hinted = reconnect_dial_delay(&mut backoff, true, Some(AUTH_FAILURE_MIN_BACKOFF));
    assert_eq!(hinted, AUTH_FAILURE_MIN_BACKOFF);

    // Without an open resume window, the ordinary exponential series applies (default max 10 s,
    // +/-20% jitter => attempt 5+ is in [8 s, 12 s]).
    let mut idle_backoff = ExponentialBackoff::new(BackoffConfig::default());
    for _ in 0..4 {
        let _ = reconnect_dial_delay(&mut idle_backoff, false, None);
    }
    let fifth = reconnect_dial_delay(&mut idle_backoff, false, None);
    assert!(
        fifth >= Duration::from_secs(6),
        "closed resume window attempt 5 must keep ordinary exponential backoff, got {fifth:?}"
    );
    assert!(
        fifth <= Duration::from_secs(12),
        "closed resume window attempt 5 must stay within 10s + 20% jitter, got {fifth:?}"
    );
}

#[test]
fn p13f_prepare_takeover_uses_live_tcp_peer_for_second_move_and_master_auto() {
    use rusty_grid_core::noise_auth::RedactedBytes32;
    use rusty_grid_core::protocol::ProtocolCapabilities;
    use std::sync::{Arc, Mutex};

    let captured: Arc<Mutex<Vec<crate::TakeoverDirective>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured);
    let pinned_master_pk = *rusty_grid_core::noise_auth::NodeKeypair::generate()
        .unwrap()
        .public_key();
    let make_worker = |startup_master_addr: &str| {
        let cap = Arc::clone(&cap_clone);
        let cfg = WorkerConfig::new(startup_master_addr)
            .with_master_public_key(pinned_master_pk)
            .with_standby_master(true)
            .with_standby_takeover_callback(crate::StandbyTakeoverCallback(Arc::new(move |d| {
                cap.lock().unwrap().push(d);
            })));
        let worker = WorkerClient::new(cfg);
        worker.session_is_v3_member.store(true, Ordering::Release);
        worker.negotiated_features.store(
            (ProtocolCapabilities::all_supported() | ProtocolCapabilities::STANDBY_MASTER).bits(),
            Ordering::Release,
        );
        worker
    };

    // 1. `--master auto`: live TCP peer IP is used instead of the literal word "auto".
    let w_auto = make_worker("auto");
    *w_auto.live_master_tcp_peer.write().unwrap() = Some("127.0.0.1:18111".parse().unwrap());
    w_auto.handle_prepare_takeover(
        RedactedBytes32([0x11; 32]),
        19222,
        1,
        Some(":18111".into()),
        None,
    );
    {
        let items = captured.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].giver_data_addr, "127.0.0.1:19222");
        assert_eq!(
            items[0].old_master_probe_addr.as_deref(),
            Some("127.0.0.1:18111")
        );
        assert_eq!(items[0].expected_master_pubkey, Some(pinned_master_pk));
    }

    // 2. Second move while running: startup config still holds old master M (198.51.100.1:8088),
    //    but live TCP session is connected to master A (198.51.100.2:18222) -> must dial A.
    let w_second = make_worker("198.51.100.1:8088");
    *w_second.live_master_tcp_peer.write().unwrap() = Some("198.51.100.2:18222".parse().unwrap());
    w_second.handle_prepare_takeover(
        RedactedBytes32([0x22; 32]),
        19333,
        2,
        Some(":18222".into()),
        Some("198.51.100.1:19333".into()),
    );
    {
        let items = captured.lock().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].giver_data_addr, "198.51.100.2:19333");
        assert_eq!(
            items[1].old_master_probe_addr.as_deref(),
            Some("198.51.100.2:18222")
        );
    }

    // 3. P2P / no direct TCP peer: refused and callback not invoked.
    *w_second.live_master_tcp_peer.write().unwrap() = None;
    w_second.handle_prepare_takeover(
        RedactedBytes32([0x33; 32]),
        19444,
        3,
        Some(":18222".into()),
        None,
    );
    assert_eq!(captured.lock().unwrap().len(), 2);
}
