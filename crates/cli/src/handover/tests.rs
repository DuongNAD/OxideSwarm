//! Tests for `oxideswarm handover` (design 0127 D1–D5, D7, and the single table-driven Fault Table).

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use clap::Parser;
use rusty_grid_core::blob::{BlobFile, BlobId, TaskInput};
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::GridResult;
use rusty_grid_core::handover::{
    is_blocking_snapshot_header, moved_snapshot_filename, now_unix_secs, HandoverRole,
    HandoverState, HANDOVER_REQUEST_FILE,
};
use rusty_grid_core::noise_auth::{MemberEntry, MemberRole, NodeKeypair, PublicKey};
use rusty_grid_core::task::{Task, TaskId, TaskRequirements, TaskResult, TaskSpec};
use rusty_grid_master::action_cache::ACTION_CACHE_FILE;
use rusty_grid_master::cold_results::ColdResultSummary;
use rusty_grid_master::reaper::{
    consume_state_dir_request, ReaperConfig, MAX_STATE_DIR_REQUEST_BYTES,
};
use rusty_grid_master::server::members::{MembersFile, LOCAL_HOST_INVITE_TAG, MEMBERS_FILE_NAME};
use rusty_grid_master::store::{
    blob_object_path, fold_recovered_to_snapshot, write_handover_snapshot_and_empty_journal,
    JournalRecord, PersistedTaskEntry, SnapshotImage, TaskStore,
};
use rusty_grid_master::{MasterServer, SchedulerConfig, ServerConfig, TaskState};
use uuid::Uuid;

use crate::cli_app::Cli;
use crate::config::{ConfigFile, MasterFileConfig};
use crate::handover::give::GiveOutcome;
use crate::handover::take::TakeOutcome;
use crate::secret_cmd::SecretOpts;
use crate::wordlist::PairCode;

use super::bundle::{
    cold_result_path, format_step5_unreachable_message, prepare_members_for_taker,
    record_giver_state_dir_in_config, resolve_absolute_path_utf8, write_private_durable,
    GiverConfigPersistOutcome, HANDOVER_SEEN_FILE,
};
use super::channel::{
    accept_encrypted_data_channel, connect_encrypted_data_channel, create_private_dir,
};
use super::give::{resolve_old_master_listen, run_give_with_hooks, GiveOptions};
use super::protocol::{FaultInjection, FaultSide, HANDOVER_BURN_MESSAGE};
use super::take::{run_take_finish, run_take_with_hooks, TakeOptions};
use super::{cancel_handover_state_dir, inspect_handover_status, retire_moved_master};

struct ClusterFixture {
    _root: tempfile::TempDir,
    giver_state: PathBuf,
    giver_node_key: PathBuf,
    giver_secret_file: PathBuf,
    giver_p2p_key: PathBuf,
    giver_config: PathBuf,
    taker_state: PathBuf,
    taker_node_key: PathBuf,
    taker_secret_file: PathBuf,
    taker_p2p_key: PathBuf,
    taker_config: PathBuf,
    waiting_id: TaskId,
    running_id: TaskId,
    zero_retry_id: TaskId,
    completed_id: TaskId,
    cold_id: TaskId,
    input_blob_id: BlobId,
    input_blob_bytes: Vec<u8>,
    output_blob_id: BlobId,
    output_blob_bytes: Vec<u8>,
    cold_blob_id: BlobId,
    cold_blob_bytes: Vec<u8>,
    cold_file_bytes: Vec<u8>,
    cache_blob_id: BlobId,
    cache_blob_bytes: Vec<u8>,
    assigned_worker: Uuid,
    master_noise_pub_hex: String,
    cluster_secret_hex: String,
    p2p_key_bytes: Vec<u8>,
    config_file: ConfigFile,
}

fn write_blob_to_store(blob_dir: &Path, bytes: &[u8]) -> BlobId {
    let id = BlobId::of(bytes);
    let path = blob_object_path(blob_dir, &id);
    if let Some(parent) = path.parent() {
        create_private_dir(parent).unwrap();
    }
    fs::write(&path, bytes).unwrap();
    id
}

fn make_fixture() -> ClusterFixture {
    let root = tempfile::tempdir().unwrap();
    let giver_home = root.path().join("giver-home");
    let taker_home = root.path().join("taker-home");
    create_private_dir(&giver_home).unwrap();
    create_private_dir(&taker_home).unwrap();

    let giver_state = root.path().join("giver-state");
    let taker_state = root.path().join("taker-state");
    create_private_dir(&giver_state).unwrap();

    let blob_dir = giver_state.join("blobs");
    let input_blob_bytes = b"handover input payload bytes".to_vec();
    let input_blob_id = write_blob_to_store(&blob_dir, &input_blob_bytes);
    let output_blob_bytes = b"handover output artifact bytes".to_vec();
    let output_blob_id = write_blob_to_store(&blob_dir, &output_blob_bytes);
    let cold_blob_bytes = b"handover cold result blob bytes".to_vec();
    let cold_blob_id = write_blob_to_store(&blob_dir, &cold_blob_bytes);
    let cache_blob_bytes = b"handover action cache blob bytes".to_vec();
    let cache_blob_id = write_blob_to_store(&blob_dir, &cache_blob_bytes);

    let assigned_worker = Uuid::new_v4();

    // 1. Waiting task with blob input.
    let mut waiting_task = Task::new(
        TaskSpec::command("echo", vec!["waiting".into()]),
        TaskRequirements::generic(1, 10),
    );
    waiting_task.inputs.push(TaskInput::file(
        "in.txt",
        input_blob_id,
        input_blob_bytes.len() as u64,
        false,
    ));
    let waiting_id = waiting_task.id;

    // 2. Running task (retryable) assigned to `assigned_worker`.
    let running_task = Task::new(
        TaskSpec::command("echo", vec!["running".into()]),
        TaskRequirements::generic(1, 10),
    );
    let running_id = running_task.id;

    // 3. Running task with `max_retries = 0` (must never run twice / must not pre-fail).
    let mut zero_req = TaskRequirements::generic(1, 10);
    zero_req.max_retries = Some(0);
    let zero_retry_task = Task::new(
        TaskSpec::command("echo", vec!["once-only".into()]),
        zero_req,
    );
    let zero_retry_id = zero_retry_task.id;

    // 4. Completed task with hot output blob.
    let completed_task = Task::new(
        TaskSpec::command("echo", vec!["done".into()]),
        TaskRequirements::generic(1, 10),
    );
    let completed_id = completed_task.id;
    let mut completed_res = TaskResult::success(assigned_worker, completed_id, "ok", 42, false);
    completed_res.outputs.push(BlobFile {
        path: "out.txt".into(),
        id: output_blob_id,
        size: output_blob_bytes.len() as u64,
        executable: false,
    });

    // 5. Cold-spilled completed task with cold_results file + output blob.
    let cold_task = Task::new(
        TaskSpec::command("echo", vec!["cold".into()]),
        TaskRequirements::generic(1, 10),
    );
    let cold_id = cold_task.id;
    let cold_file_bytes = b"OXSWCLD1_TEST_PAYLOAD_BYTES".to_vec();
    let cold_path = cold_result_path(&giver_state, &cold_id);
    write_private_durable(&cold_path, &cold_file_bytes).unwrap();

    let base_snapshot = SnapshotImage {
        next_sequence: 10,
        tasks: vec![
            PersistedTaskEntry {
                task: completed_task,
                priority: 5,
                sequence: 1,
                state: TaskState::Completed,
                assigned_worker_id: Some(assigned_worker),
                submitted_at_utc: 1_700_000_001,
                retry_count: 0,
                failover_count: 0,
                evacuation_count: 0,
                rejection_count: 0,
                avoid_workers: Vec::new(),
                adoptable_by_worker: None,
                fail_if_not_adopted: false,
                retry_history: Vec::new(),
                result: Some(completed_res),
                error_message: None,
                cold_result: None,
                submitter_member_id: None,
            },
            PersistedTaskEntry {
                task: cold_task,
                priority: 5,
                sequence: 2,
                state: TaskState::Completed,
                assigned_worker_id: Some(assigned_worker),
                submitted_at_utc: 1_700_000_002,
                retry_count: 0,
                failover_count: 0,
                evacuation_count: 0,
                rejection_count: 0,
                avoid_workers: Vec::new(),
                adoptable_by_worker: None,
                fail_if_not_adopted: false,
                retry_history: Vec::new(),
                result: None,
                error_message: None,
                cold_result: Some(ColdResultSummary {
                    execution_time_ms: 17,
                    exit_code: 0,
                    result_bytes: 128,
                    error: None,
                    output_blob_ids: vec![cold_blob_id],
                }),
                submitter_member_id: None,
            },
        ],
        terminal_order: vec![completed_id, cold_id],
    };
    write_handover_snapshot_and_empty_journal(&giver_state, &base_snapshot).unwrap();

    // Append active waiting/running/zero-retry tasks into the journal so compaction is exercised!
    // Run on a scoped OS thread so `append_durable_blocking` works inside `#[tokio::test]` too.
    std::thread::scope(|s| {
        s.spawn(|| {
            let (store, _) = TaskStore::open(&giver_state).unwrap();
            store
                .append_durable_blocking(&JournalRecord::TaskSubmitted {
                    task: Box::new(waiting_task),
                    priority: 5,
                    sequence: 3,
                    submitted_at_utc: 1_700_000_003,
                })
                .unwrap();
            store
                .append_durable_blocking(&JournalRecord::TaskSubmitted {
                    task: Box::new(running_task),
                    priority: 5,
                    sequence: 4,
                    submitted_at_utc: 1_700_000_004,
                })
                .unwrap();
            store
                .append_durable_blocking(&JournalRecord::TaskRunning {
                    task_id: running_id,
                    worker_id: assigned_worker,
                    timestamp_utc: 1_700_000_005,
                })
                .unwrap();
            store
                .append_durable_blocking(&JournalRecord::TaskSubmitted {
                    task: Box::new(zero_retry_task),
                    priority: 5,
                    sequence: 5,
                    submitted_at_utc: 1_700_000_006,
                })
                .unwrap();
            store
                .append_durable_blocking(&JournalRecord::TaskRunning {
                    task_id: zero_retry_id,
                    worker_id: assigned_worker,
                    timestamp_utc: 1_700_000_007,
                })
                .unwrap();
        })
        .join()
        .unwrap();
    });

    // Write `action_cache.json` referencing `cache_blob_id`.
    let mut cached_res =
        TaskResult::success(assigned_worker, TaskId(Uuid::new_v4()), "cached", 5, false);
    cached_res.outputs.push(BlobFile {
        path: "cached.bin".into(),
        id: cache_blob_id,
        size: cache_blob_bytes.len() as u64,
        executable: false,
    });
    let cache_json = serde_json::json!({
        "version": 1,
        "entries": [{
            "key_hex": "00".repeat(32),
            "last_used_unix_secs": 1_700_000_008u64,
            "result": cached_res,
        }]
    });
    write_private_durable(
        &giver_state.join(ACTION_CACHE_FILE),
        &serde_json::to_vec_pretty(&cache_json).unwrap(),
    )
    .unwrap();

    // Cluster identity files: master_noise.key, members.json, cluster.secret, master_key.bin.
    let master_kp = NodeKeypair::generate().unwrap();
    let master_noise_pub_hex = master_kp.public_key().to_hex();
    master_kp
        .save_file(&giver_state.join("master_noise.key"), true)
        .unwrap();

    let giver_node_key = giver_home.join("node.key");
    let taker_node_key = taker_home.join("node.key");
    let (giver_node_kp, _) = NodeKeypair::load_or_generate_file(&giver_node_key).unwrap();
    let (taker_node_kp, _) = NodeKeypair::load_or_generate_file(&taker_node_key).unwrap();
    let revoked_kp = NodeKeypair::generate().unwrap();

    let members_file = MembersFile {
        members: vec![
            MemberEntry {
                id: giver_node_kp.public_key().member_id(),
                name: LOCAL_HOST_INVITE_TAG.to_string(),
                public_key: *giver_node_kp.public_key(),
                roles: vec![MemberRole::Admin],
                enrolled_at: Some(1_700_000_000),
                last_seen: Some(1_700_000_000),
                via_invite: Some(LOCAL_HOST_INVITE_TAG.to_string()),
            },
            MemberEntry {
                id: taker_node_kp.public_key().member_id(),
                name: "peer-taker".to_string(),
                public_key: *taker_node_kp.public_key(),
                roles: vec![MemberRole::Worker, MemberRole::Client],
                enrolled_at: Some(1_700_000_000),
                last_seen: Some(1_700_000_000),
                via_invite: Some("inv-1".to_string()),
            },
        ],
        revoked_keys: vec![*revoked_kp.public_key()],
        ..MembersFile::default()
    };
    write_private_durable(
        &giver_state.join(MEMBERS_FILE_NAME),
        &serde_json::to_vec_pretty(&members_file).unwrap(),
    )
    .unwrap();

    let secret = ClusterSecret::generate().unwrap();
    let cluster_secret_hex = secret.to_hex();
    let giver_secret_file = giver_home.join("cluster.secret");
    secret.save_file(&giver_secret_file, true).unwrap();

    let giver_p2p_key = giver_home.join("master_key.bin");
    let p2p_key_bytes = vec![0x42u8; 32];
    write_private_durable(&giver_p2p_key, &p2p_key_bytes).unwrap();

    let config_file = ConfigFile {
        master: Some(MasterFileConfig {
            listen: Some("0.0.0.0:18888".into()),
            state_dir: Some("/old/machine/path/must/not/transfer".into()),
            blob_dir: Some("/old/machine/blobs/must/not/transfer".into()),
            session_resume_hold_secs: Some(45),
            max_queue_size: Some(250),
            p2p: Some(true),
            auth: Some("both".into()),
            ..MasterFileConfig::default()
        }),
        ..ConfigFile::default()
    };

    ClusterFixture {
        _root: root,
        giver_state,
        giver_node_key,
        giver_secret_file,
        giver_p2p_key,
        giver_config: giver_home.join("rusty-grid.toml"),
        taker_state,
        taker_node_key,
        taker_secret_file: taker_home.join("cluster.secret"),
        taker_p2p_key: taker_home.join("master_key.bin"),
        taker_config: taker_home.join("rusty-grid.toml"),
        waiting_id,
        running_id,
        zero_retry_id,
        completed_id,
        cold_id,
        input_blob_id,
        input_blob_bytes,
        output_blob_id,
        output_blob_bytes,
        cold_blob_id,
        cold_blob_bytes,
        cold_file_bytes,
        cache_blob_id,
        cache_blob_bytes,
        assigned_worker,
        master_noise_pub_hex,
        cluster_secret_hex,
        p2p_key_bytes,
        config_file,
    }
}

/// Asserts that `active_dir` opens cleanly as a `TaskStore` and holds every single task, running
/// state, `max_retries=0` task, result, cold result, and referenced blob of `fx`.
fn assert_full_cluster_intact(active_dir: &Path, fx: &ClusterFixture, label: &str) {
    let (store, recovered) = TaskStore::open(active_dir)
        .unwrap_or_else(|e| panic!("[{label}] expected active store to open: {e}"));
    let image = fold_recovered_to_snapshot(recovered);
    drop(store);

    let find = |id: TaskId| {
        image
            .tasks
            .iter()
            .find(|t| t.task.id == id)
            .unwrap_or_else(|| panic!("[{label}] missing task {id}"))
    };

    assert_eq!(find(fx.waiting_id).state, TaskState::Queued, "[{label}]");
    let running_entry = find(fx.running_id);
    let running_ok = (running_entry.state == TaskState::Running
        && running_entry.assigned_worker_id == Some(fx.assigned_worker))
        || (running_entry.state == TaskState::Queued
            && running_entry.adoptable_by_worker == Some(fx.assigned_worker));
    assert!(
        running_ok,
        "[{label}] running task lost execution/adoption ownership: state={:?}, assigned={:?}, adoptable={:?}",
        running_entry.state,
        running_entry.assigned_worker_id,
        running_entry.adoptable_by_worker
    );
    let zero_entry = find(fx.zero_retry_id);
    let zero_ok = zero_entry.state == TaskState::Running
        || (zero_entry.state == TaskState::Queued
            && zero_entry.adoptable_by_worker == Some(fx.assigned_worker)
            && zero_entry.fail_if_not_adopted);
    assert!(
        zero_ok,
        "[{label}] zero-retry running task must remain adoptable, never pre-failed: state={:?}, adoptable={:?}, fail_if_not_adopted={}",
        zero_entry.state,
        zero_entry.adoptable_by_worker,
        zero_entry.fail_if_not_adopted
    );
    assert_eq!(
        zero_entry.task.requirements.max_retries,
        Some(0),
        "[{label}]"
    );
    assert_eq!(
        find(fx.completed_id).state,
        TaskState::Completed,
        "[{label}]"
    );
    assert!(
        find(fx.completed_id).result.is_some(),
        "[{label}] completed result lost"
    );
    assert_eq!(find(fx.cold_id).state, TaskState::Completed, "[{label}]");
    assert!(
        find(fx.cold_id).cold_result.is_some(),
        "[{label}] cold result summary lost"
    );
    assert_eq!(
        fs::read(cold_result_path(active_dir, &fx.cold_id)).unwrap(),
        fx.cold_file_bytes,
        "[{label}] cold result file lost"
    );

    let bdir = active_dir.join("blobs");
    for (id, expected, kind) in [
        (fx.input_blob_id, &fx.input_blob_bytes, "input"),
        (fx.output_blob_id, &fx.output_blob_bytes, "output"),
        (fx.cold_blob_id, &fx.cold_blob_bytes, "cold"),
        (fx.cache_blob_id, &fx.cache_blob_bytes, "cache"),
    ] {
        let got = fs::read(blob_object_path(&bdir, &id))
            .unwrap_or_else(|e| panic!("[{label}] missing {kind} blob {id}: {e}"));
        assert_eq!(&got, expected, "[{label}] {kind} blob bytes mismatch");
    }

    assert!(
        active_dir.join(ACTION_CACHE_FILE).is_file(),
        "[{label}] action_cache.json missing"
    );
    let mk = NodeKeypair::load_file(&active_dir.join("master_noise.key")).unwrap();
    assert_eq!(
        mk.public_key().to_hex(),
        fx.master_noise_pub_hex,
        "[{label}]"
    );
}

async fn run_pair_for_test(
    fx: &ClusterFixture,
    fault: Option<FaultInjection>,
    old_master_listen: Option<SocketAddr>,
    post_commit_grace: Duration,
) -> (
    rusty_grid_core::GridResult<super::give::GiveOutcome>,
    rusty_grid_core::GridResult<super::take::TakeOutcome>,
) {
    let code = PairCode::generate().unwrap();
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    let addr_tx = Mutex::new(Some(addr_tx));

    let give_opts = GiveOptions {
        state_dir: fx.giver_state.clone(),
        blob_dir: Some(fx.giver_state.join("blobs")),
        p2p_key_file: Some(fx.giver_p2p_key.clone()),
        node_key_path: Some(fx.giver_node_key.clone()),
        secret_file_path: Some(fx.giver_secret_file.clone()),
        config_path: Some(fx.giver_config.clone()),
        old_master_listen,
        default_old_master_listen: None,
        stop_timeout: Duration::from_secs(5),
        control_accept_timeout: Duration::from_millis(800),
        data_step_timeout: Duration::from_secs(5),
        code_override: Some(code),
        bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        udp_port_override: Some(0),
        post_commit_grace,
        fault,
    };
    let secret_opts = SecretOpts {
        value: None,
        file: Some(fx.giver_secret_file.clone()),
    };
    let cfg = fx.config_file.clone();

    let giver_fut = run_give_with_hooks(
        give_opts,
        Some(&cfg),
        &secret_opts,
        move |_c, ctrl_addr| {
            if let Some(tx) = addr_tx.lock().unwrap().take() {
                let _ = tx.send(ctrl_addr);
            }
        },
        |_prompt| Ok(true),
        || {},
    );

    let taker_fut = async {
        let ctrl_addr = addr_rx.await.expect("giver ctrl addr");
        let take_opts = TakeOptions {
            state_dir: fx.taker_state.clone(),
            p2p_key_path: Some(fx.taker_p2p_key.clone()),
            secret_file_path: Some(fx.taker_secret_file.clone()),
            node_key_path: Some(fx.taker_node_key.clone()),
            config_path: Some(fx.taker_config.clone()),
            host: Some(ctrl_addr.to_string()),
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            advertise_addr: None,
            replace: false,
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            free_disk_override: None,
            commit_poll_timeout: Duration::from_millis(600),
            commit_poll_interval: Duration::from_millis(100),
            fault,
        };
        run_take_with_hooks(&code, take_opts, |_digits| {}).await
    };

    tokio::join!(giver_fut, taker_fut)
}

/// Design 0127 Test Plan — Fault Table:
/// "Faults: the giver, the taker, or the connection ends at each of the steps 1 to 7. After each:
/// exactly one machine can start as a master, and the queue has every task and result. This is a
/// table in one test, not eight tests."
#[tokio::test]
async fn handover_fault_table_steps_1_to_7() {
    #[derive(Clone, Copy)]
    struct Row {
        step: u8,
        side: FaultSide,
        expect_committed: bool,
        /// When post-commit `"committed"` did not reach taker and old port is down, operator runs
        /// `handover take --finish` (D3).
        needs_finish: bool,
        /// Whether to bind the old master port during steps 4-7 so step 7 fallback polling can
        /// observe `[oxs-moved v1 epoch=1 ...]`.
        bind_old_port: bool,
    }

    let table = [
        // Step 1: SPAKE2 handshake
        Row {
            step: 1,
            side: FaultSide::Giver,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 1,
            side: FaultSide::Taker,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 1,
            side: FaultSide::Connection,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        // Step 2: compatibility / disk / confirmation
        Row {
            step: 2,
            side: FaultSide::Giver,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 2,
            side: FaultSide::Taker,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 2,
            side: FaultSide::Connection,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        // Step 3: pre-copy blobs while old master runs
        Row {
            step: 3,
            side: FaultSide::Giver,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 3,
            side: FaultSide::Taker,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 3,
            side: FaultSide::Connection,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        // Step 4: compact + bundle transfer
        Row {
            step: 4,
            side: FaultSide::Giver,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 4,
            side: FaultSide::Taker,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 4,
            side: FaultSide::Connection,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        // Step 5: giver verifies taker identity on new port
        Row {
            step: 5,
            side: FaultSide::Giver,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 5,
            side: FaultSide::Taker,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 5,
            side: FaultSide::Connection,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        // Step 6: commit boundary (giver dies pre-commit => rollback; taker dies right after
        // step-5 verify => giver commits and taker finishes via --finish; connection dies right
        // after commit => taker confirms via old port poll!)
        Row {
            step: 6,
            side: FaultSide::Giver,
            expect_committed: false,
            needs_finish: false,
            bind_old_port: false,
        },
        Row {
            step: 6,
            side: FaultSide::Taker,
            expect_committed: true,
            needs_finish: true,
            bind_old_port: false,
        },
        Row {
            step: 6,
            side: FaultSide::Connection,
            expect_committed: true,
            needs_finish: false,
            bind_old_port: true,
        },
        // Step 7: post-commit ("committed" lost on giver crash -> --finish; taker crash -> --finish;
        // connection cut while old port answers "moved" -> automatic poll recovery!)
        Row {
            step: 7,
            side: FaultSide::Giver,
            expect_committed: true,
            needs_finish: true,
            bind_old_port: false,
        },
        Row {
            step: 7,
            side: FaultSide::Taker,
            expect_committed: true,
            needs_finish: true,
            bind_old_port: false,
        },
        Row {
            step: 7,
            side: FaultSide::Connection,
            expect_committed: true,
            needs_finish: false,
            bind_old_port: true,
        },
    ];

    for row in table {
        let label = format!("step={} side={:?}", row.step, row.side);
        let fx = make_fixture();
        // Reserve an unused loopback port when testing old-port `"moved"` fallback polling.
        let old_port = if row.bind_old_port {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = probe.local_addr().unwrap();
            drop(probe);
            Some(addr)
        } else {
            None
        };
        let grace = if row.bind_old_port {
            Duration::from_millis(800)
        } else {
            Duration::ZERO
        };

        let (give_res, take_res) = run_pair_for_test(
            &fx,
            Some(FaultInjection {
                step: row.step,
                side: row.side,
            }),
            old_port,
            grace,
        )
        .await;

        if row.expect_committed {
            assert!(
                give_res.as_ref().is_ok_and(|o| o.committed),
                "[{label}] giver should have committed: {give_res:?}"
            );
            // Giver MUST be permanently blocked from starting as active master!
            assert!(
                TaskStore::open(&fx.giver_state).is_err(),
                "[{label}] moved giver must refuse to start as active master"
            );
            if row.needs_finish {
                // Taker did not guess; it kept incoming staged and cannot open active until `--finish`.
                assert!(
                    take_res.is_err(),
                    "[{label}] taker must not guess without proof"
                );
                assert!(
                    !fx.taker_state.exists(),
                    "[{label}] taker state dir must not exist before --finish"
                );
                let finished = run_take_finish(
                    &fx.taker_state,
                    false,
                    Some(&fx.taker_p2p_key),
                    Some(&fx.taker_secret_file),
                    Some(&fx.taker_node_key),
                    Some(&fx.taker_config),
                    None,
                    |_| Ok(true),
                )
                .await
                .unwrap_or_else(|e| panic!("[{label}] --finish failed: {e}"));
                assert_eq!(finished.epoch, 1, "[{label}]");
            } else {
                let take_ok = take_res.unwrap_or_else(|e| {
                    panic!("[{label}] taker should have recovered via old-port moved poll: {e}")
                });
                assert!(
                    take_ok.recovered_via_old_port_poll,
                    "[{label}] expected recovery via old-port moved poll"
                );
            }
            // Exactly ONE machine (taker) can start as master, with 100% of state intact!
            assert_full_cluster_intact(&fx.taker_state, &fx, &label);
        } else {
            // Pre-commit fault: giver MUST NOT have committed; taker MUST NOT have an active state dir.
            assert!(
                !give_res.as_ref().is_ok_and(|o| o.committed),
                "[{label}] pre-commit fault must not commit giver"
            );
            assert!(
                !fx.taker_state.exists(),
                "[{label}] pre-commit fault must not create active taker state"
            );
            // Exactly ONE machine (giver) can start as master, with 100% of state intact!
            assert_full_cluster_intact(&fx.giver_state, &fx, &label);
        }
    }
}

#[tokio::test]
async fn handover_happy_path_live_master_stop_settings_and_round_trip() {
    let fx = make_fixture();

    // Start a real MasterServer holding `store.lock` on `giver_state`, proving D4 (`handover.request`
    // stops the live master cleanly on its reaper tick and releases `store.lock`).
    let secret = ClusterSecret::from_hex(&fx.cluster_secret_hex).unwrap();
    let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
        .with_state_dir(&fx.giver_state)
        .with_cluster_secret(secret)
        .with_discovery(false)
        .with_web_ui(false);
    let reaper_cfg = ReaperConfig::new(Duration::from_millis(50), Duration::from_secs(10));
    let master = MasterServer::spawn_with_config(cfg, SchedulerConfig::default(), reaper_cfg)
        .await
        .unwrap();
    let old_addr = master.server_addr();

    // Spawn a watcher matching `cli_app/master.rs::await_master_shutdown`.
    let master_for_stop = master.clone();
    let stop_watcher = tokio::spawn(async move {
        master_for_stop.wait_for_shutdown_request().await;
        master_for_stop
            .shutdown_and_wait(Duration::from_secs(5))
            .await
    });

    let (give_res, take_res) = run_pair_for_test(&fx, None, Some(old_addr), Duration::ZERO).await;
    if give_res.is_err() || take_res.is_err() {
        panic!("give_res={give_res:?}\ntake_res={take_res:?}");
    }
    let give_ok = give_res.expect("give succeeds");
    let take_ok = take_res.expect("take succeeds");
    let clean_stopped = stop_watcher.await.unwrap();
    assert!(
        clean_stopped,
        "live master should shut down cleanly on handover.request"
    );
    assert!(give_ok.committed);
    assert_eq!(give_ok.epoch, 1);
    assert_eq!(take_ok.epoch, 1);
    eprintln!(
        "[HAND-2 measurement] live master stop -> commit pause = {} ms",
        give_ok.master_pause.map_or(0, |d| d.as_millis())
    );

    // Giver is now permanently moved with backup snapshot and 0xFFFF_FFFF blocking header (D5).
    assert!(fx.giver_state.join(moved_snapshot_filename(1)).is_file());
    let snap_head = fs::read(fx.giver_state.join("snapshot.bin")).unwrap();
    assert!(is_blocking_snapshot_header(&snap_head));
    assert!(TaskStore::open(&fx.giver_state).is_err());

    // Taker has full state, identity files, renamed `local-host`, and non-path `[master]` settings.
    assert_full_cluster_intact(&fx.taker_state, &fx, "happy-epoch-1");
    assert_eq!(fs::read(&fx.taker_p2p_key).unwrap(), fx.p2p_key_bytes);
    assert_eq!(
        ClusterSecret::load_file(&fx.taker_secret_file)
            .unwrap()
            .to_hex(),
        fx.cluster_secret_hex
    );

    // Verify D1 + BUG-184: non-path `[master]` settings transferred, old machine's paths excluded,
    // and taker's own absolute `state_dir` + proved `listen` persisted for the next plain start.
    let toml_text = fs::read_to_string(&fx.taker_config).unwrap();
    assert!(
        toml_text.contains("session_resume_hold_secs = 45"),
        "toml={toml_text}"
    );
    assert!(
        toml_text.contains("max_queue_size = 250"),
        "toml={toml_text}"
    );
    assert!(
        !toml_text.contains("/old/machine/path"),
        "path must not transfer: {toml_text}"
    );
    assert!(
        !toml_text.contains("blob_dir"),
        "blob_dir must not transfer: {toml_text}"
    );
    let taker_doc: toml_edit::DocumentMut = toml_text.parse().unwrap();
    assert_eq!(
        taker_doc["master"]["state_dir"].as_str(),
        Some(
            resolve_absolute_path_utf8(&fx.taker_state)
                .unwrap()
                .as_str()
        ),
        "taker config must persist its own absolute state_dir: {toml_text}"
    );
    assert_eq!(
        taker_doc["master"]["listen"].as_str(),
        Some(take_ok.proved_listen_addr.to_string().as_str()),
        "taker config must persist the concrete listen it actually uses: {toml_text}"
    );
    // Giver also recorded its own absolute `state_dir` and `listen` because its config had none.
    let giver_toml_text = fs::read_to_string(&fx.giver_config).unwrap();
    let giver_doc: toml_edit::DocumentMut = giver_toml_text.parse().unwrap();
    assert_eq!(
        giver_doc["master"]["state_dir"].as_str(),
        Some(
            resolve_absolute_path_utf8(&fx.giver_state)
                .unwrap()
                .as_str()
        ),
        "giver config must persist old machine's state_dir when absent: {giver_toml_text}"
    );
    assert_eq!(
        giver_doc["master"]["listen"].as_str(),
        Some(old_addr.to_string().as_str()),
        "giver config must persist old master listen when absent: {giver_toml_text}"
    );

    // Verify D1: old `local-host` was renamed so no duplicate `local-host` exists.
    let taker_members: MembersFile =
        serde_json::from_slice(&fs::read(fx.taker_state.join(MEMBERS_FILE_NAME)).unwrap()).unwrap();
    assert!(
        !taker_members
            .members
            .iter()
            .any(|m| m.name == LOCAL_HOST_INVITE_TAG),
        "old local-host must be renamed on taker"
    );

    // Verify D7 `status` on moved machine reads `handover_seen.json` (HAND-3 exact schema).
    let seen_json = serde_json::json!({
        "version": 1,
        "seen_workers": { "00000000-0000-0000-0000-000000000123": 1798900111u64 }
    });
    write_private_durable(
        &fx.giver_state.join(HANDOVER_SEEN_FILE),
        &serde_json::to_vec(&seen_json).unwrap(),
    )
    .unwrap();
    let giver_status = inspect_handover_status(&fx.giver_state).unwrap();
    assert_eq!(giver_status.role, "moved");
    assert_eq!(giver_status.epoch, 1);
    assert_eq!(giver_status.seen_workers.len(), 1);
    assert_eq!(
        giver_status.seen_workers[0].worker_id,
        "00000000-0000-0000-0000-000000000123"
    );
    assert_eq!(giver_status.seen_workers[0].last_seen, Some(1798900111));

    let taker_status = inspect_handover_status(&fx.taker_state).unwrap();
    assert_eq!(taker_status.role, "active");
    assert_eq!(taker_status.epoch, 1);

    // Verify D7: move BACK (epoch 1 -> epoch 2) to a fresh third state directory.
    let third_state = fx._root.path().join("third-state");
    let third_home = fx._root.path().join("third-home");
    create_private_dir(&third_home).unwrap();
    let code2 = PairCode::generate().unwrap();
    let (a2_tx, a2_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    let a2_tx = Mutex::new(Some(a2_tx));
    let secret_opts2 = SecretOpts {
        value: None,
        file: Some(fx.taker_secret_file.clone()),
    };
    let g2 = run_give_with_hooks(
        GiveOptions {
            state_dir: fx.taker_state.clone(),
            blob_dir: Some(fx.taker_state.join("blobs")),
            p2p_key_file: Some(fx.taker_p2p_key.clone()),
            node_key_path: Some(fx.taker_node_key.clone()),
            secret_file_path: Some(fx.taker_secret_file.clone()),
            config_path: None,
            default_old_master_listen: None,
            old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(5),
            data_step_timeout: Duration::from_secs(5),
            code_override: Some(code2),
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        None,
        &secret_opts2,
        move |_, addr| {
            if let Some(tx) = a2_tx.lock().unwrap().take() {
                let _ = tx.send(addr);
            }
        },
        |_| Ok(true),
        || {},
    );
    let t2 = async {
        let addr = a2_rx.await.unwrap();
        run_take_with_hooks(
            &code2,
            TakeOptions {
                state_dir: third_state.clone(),
                p2p_key_path: Some(third_home.join("master_key.bin")),
                secret_file_path: Some(third_home.join("cluster.secret")),
                node_key_path: Some(third_home.join("node.key")),
                config_path: None,
                host: Some(addr.to_string()),
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_secs(1),
                commit_poll_interval: Duration::from_millis(100),
                fault: None,
            },
            |_| {},
        )
        .await
    };
    let (r_g2, r_t2) = tokio::join!(g2, t2);
    assert_eq!(r_g2.unwrap().epoch, 2);
    assert_eq!(r_t2.unwrap().epoch, 2);
    assert_full_cluster_intact(&third_state, &fx, "round-trip-epoch-2");
}

#[test]
fn handover_d5_crash_between_commit_steps_2_and_3_repairs_blocking_header() {
    let dir = tempfile::tempdir().unwrap();
    write_handover_snapshot_and_empty_journal(dir.path(), &SnapshotImage::default()).unwrap();
    assert!(!is_blocking_snapshot_header(
        &fs::read(dir.path().join("snapshot.bin")).unwrap()
    ));

    // Crash right after step (2): `handover.json` says `moved`, `snapshot.bin` still old snapshot.
    HandoverState::moved(2, vec!["192.0.2.10:8088".into()], now_unix_secs())
        .unwrap()
        .save(dir.path())
        .unwrap();

    let err = TaskStore::open(dir.path()).unwrap_err();
    assert!(err.to_string().contains("was moved"), "err={err}");

    // `TaskStore::open` must have repaired `snapshot.bin` to the `0xFFFF_FFFF` blocking header.
    let head = fs::read(dir.path().join("snapshot.bin")).unwrap();
    assert!(is_blocking_snapshot_header(&head));
}

#[test]
fn handover_d5_revoked_taker_node_key_and_d1_local_host_collision() {
    let old_kp = NodeKeypair::generate().unwrap();
    let existing_named_kp = NodeKeypair::generate().unwrap();
    let taker_kp = NodeKeypair::generate().unwrap();
    let revoked_kp = NodeKeypair::generate().unwrap();

    let mf = MembersFile {
        members: vec![
            MemberEntry {
                id: old_kp.public_key().member_id(),
                name: LOCAL_HOST_INVITE_TAG.to_string(),
                public_key: *old_kp.public_key(),
                roles: vec![MemberRole::Admin],
                enrolled_at: Some(1),
                last_seen: Some(1),
                via_invite: Some(LOCAL_HOST_INVITE_TAG.to_string()),
            },
            MemberEntry {
                id: existing_named_kp.public_key().member_id(),
                name: "Workstation".to_string(),
                public_key: *existing_named_kp.public_key(),
                roles: vec![MemberRole::Worker],
                enrolled_at: Some(1),
                last_seen: Some(1),
                via_invite: None,
            },
        ],
        revoked_keys: vec![*revoked_kp.public_key()],
        ..MembersFile::default()
    };
    let raw = serde_json::to_vec(&mf).unwrap();

    // D5: revoked taker key MUST be refused before commit.
    let err =
        prepare_members_for_taker(&raw, "Workstation", Some(revoked_kp.public_key())).unwrap_err();
    assert!(err.to_string().contains("revoked_keys"), "err={err}");

    // D1: colliding hostname gets `-old-master` suffix.
    let updated_raw =
        prepare_members_for_taker(&raw, "Workstation", Some(taker_kp.public_key())).unwrap();
    let updated: MembersFile = serde_json::from_slice(&updated_raw).unwrap();
    let renamed = updated
        .members
        .iter()
        .find(|m| m.public_key == *old_kp.public_key())
        .unwrap();
    assert_eq!(renamed.name, "Workstation-old-master");
}

#[tokio::test]
async fn handover_non_goals_replace_renames_old_dir_and_never_deletes() {
    let fx = make_fixture();
    // Pre-populate taker_state as an existing unrelated master.
    create_private_dir(&fx.taker_state).unwrap();
    write_handover_snapshot_and_empty_journal(&fx.taker_state, &SnapshotImage::default()).unwrap();
    fs::write(fx.taker_state.join("sentinel.txt"), b"keep-me").unwrap();

    // Without `--replace`, taker MUST refuse immediately.
    let code = PairCode::generate().unwrap();
    let err = run_take_with_hooks(
        &code,
        TakeOptions {
            state_dir: fx.taker_state.clone(),
            p2p_key_path: None,
            secret_file_path: None,
            node_key_path: Some(fx.taker_node_key.clone()),
            config_path: None,
            host: Some("127.0.0.1:9".into()),
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            advertise_addr: None,
            replace: false,
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            free_disk_override: None,
            commit_poll_timeout: Duration::from_millis(200),
            commit_poll_interval: Duration::from_millis(50),
            fault: None,
        },
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("--replace"), "err={err}");

    // With `--replace`, transfer succeeds and old directory is renamed (never deleted).
    let (a_tx, a_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    let a_tx = Mutex::new(Some(a_tx));
    let secret_opts = SecretOpts {
        value: None,
        file: Some(fx.giver_secret_file.clone()),
    };
    let g = run_give_with_hooks(
        GiveOptions {
            state_dir: fx.giver_state.clone(),
            blob_dir: Some(fx.giver_state.join("blobs")),
            p2p_key_file: Some(fx.giver_p2p_key.clone()),
            node_key_path: Some(fx.giver_node_key.clone()),
            secret_file_path: Some(fx.giver_secret_file.clone()),
            config_path: None,
            default_old_master_listen: None,
            old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(5),
            data_step_timeout: Duration::from_secs(5),
            code_override: Some(code),
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        Some(&fx.config_file),
        &secret_opts,
        move |_, addr| {
            if let Some(tx) = a_tx.lock().unwrap().take() {
                let _ = tx.send(addr);
            }
        },
        |_| Ok(true),
        || {},
    );
    let t = async {
        let addr = a_rx.await.unwrap();
        run_take_with_hooks(
            &code,
            TakeOptions {
                state_dir: fx.taker_state.clone(),
                p2p_key_path: Some(fx.taker_p2p_key.clone()),
                secret_file_path: Some(fx.taker_secret_file.clone()),
                node_key_path: Some(fx.taker_node_key.clone()),
                config_path: Some(fx.taker_config.clone()),
                host: Some(addr.to_string()),
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: true,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
            |_| {},
        )
        .await
    };
    let (rg, rt) = tokio::join!(g, t);
    assert!(rg.unwrap().committed);
    let backup = rt.unwrap().replaced_backup.expect("backup path");
    assert_eq!(fs::read(backup.join("sentinel.txt")).unwrap(), b"keep-me");
}

#[test]
fn handover_d7_cancel_retire_and_no_yes_flag_and_reaper_request_reader() {
    // D2: `handover give` has NO `--yes` flag.
    assert!(
        Cli::try_parse_from(["oxideswarm", "handover", "give", "--yes"]).is_err(),
        "handover give must not accept --yes"
    );

    let fx = make_fixture();
    // Pre-commit cancel deletes `handover.request` and `.incoming-*`.
    let req = fx.giver_state.join(HANDOVER_REQUEST_FILE);
    write_private_durable(&req, b"handover\n").unwrap();
    let incoming = fx._root.path().join("giver-state.incoming-1");
    create_private_dir(&incoming).unwrap();
    HandoverState::incoming(1, now_unix_secs())
        .save(&incoming)
        .unwrap();
    let removed = cancel_handover_state_dir(&fx.giver_state).unwrap();
    assert_eq!(removed.len(), 2);
    assert!(!req.exists());
    assert!(!incoming.exists());

    // Retire refuses active directory.
    let secret_opts = SecretOpts {
        value: None,
        file: Some(fx.giver_secret_file.clone()),
    };
    assert!(retire_moved_master(
        &fx.giver_state,
        Some(fx.giver_p2p_key.clone()),
        None,
        &secret_opts,
        |_| Ok(true),
    )
    .is_err());

    // Commit moved state: cancel MUST refuse, retire MUST delete cluster keys/state and KEEP node.key!
    let (store, _) = TaskStore::open(&fx.giver_state).unwrap();
    let moved = HandoverState::moved(1, vec!["192.0.2.10:8088".into()], now_unix_secs()).unwrap();
    store.commit_handover_moved(1, &moved).unwrap();

    assert!(cancel_handover_state_dir(&fx.giver_state).is_err());

    let retired = retire_moved_master(
        &fx.giver_state,
        Some(fx.giver_p2p_key.clone()),
        None,
        &secret_opts,
        |_| Ok(true),
    )
    .unwrap();
    assert!(!retired.is_empty());
    assert!(!fx.giver_state.join("master_noise.key").exists());
    assert!(!fx.giver_state.join(MEMBERS_FILE_NAME).exists());
    assert!(!fx.giver_state.join("snapshot.bin").exists());
    assert!(!fx.giver_state.join(moved_snapshot_filename(1)).exists());
    assert!(!fx.giver_p2p_key.exists());
    assert!(!fx.giver_secret_file.exists());
    // Crucially, `node.key` MUST survive retire (D7)!
    assert!(fx.giver_node_key.is_file());

    // Shared reaper state-dir request reader (HAND-2 `handover.request` + CT1 `owner.request`).
    let req_dir = tempfile::tempdir().unwrap();
    assert_eq!(
        consume_state_dir_request(req_dir.path(), "owner.request", MAX_STATE_DIR_REQUEST_BYTES)
            .unwrap(),
        None
    );
    fs::write(req_dir.path().join("owner.request"), b"member-1\n").unwrap();
    assert_eq!(
        consume_state_dir_request(req_dir.path(), "owner.request", MAX_STATE_DIR_REQUEST_BYTES)
            .unwrap(),
        Some(b"member-1\n".to_vec())
    );
    assert_eq!(
        consume_state_dir_request(req_dir.path(), "owner.request", MAX_STATE_DIR_REQUEST_BYTES)
            .unwrap(),
        None
    );
    // Oversized request file is refused.
    fs::write(
        req_dir.path().join("owner.request"),
        vec![b'x'; (MAX_STATE_DIR_REQUEST_BYTES + 1) as usize],
    )
    .unwrap();
    assert!(consume_state_dir_request(
        req_dir.path(),
        "owner.request",
        MAX_STATE_DIR_REQUEST_BYTES
    )
    .is_err());
}

#[tokio::test]
async fn handover_d2_wrong_code_burns_on_first_guess() {
    let fx = make_fixture();
    let real_code = PairCode::generate().unwrap();
    let mut wrong_code = PairCode::generate().unwrap();
    while wrong_code == real_code {
        wrong_code = PairCode::generate().unwrap();
    }
    let wrong_same_nameplate = PairCode {
        nameplate: real_code.nameplate,
        word1: wrong_code.word1,
        word2: if wrong_code.word2 == real_code.word2 && wrong_code.word1 == real_code.word1 {
            "abandon"
        } else {
            wrong_code.word2
        },
    };
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    let addr_tx = Mutex::new(Some(addr_tx));
    let secret_opts = SecretOpts {
        value: None,
        file: Some(fx.giver_secret_file.clone()),
    };
    let giver_fut = run_give_with_hooks(
        GiveOptions {
            state_dir: fx.giver_state.clone(),
            blob_dir: Some(fx.giver_state.join("blobs")),
            p2p_key_file: Some(fx.giver_p2p_key.clone()),
            node_key_path: Some(fx.giver_node_key.clone()),
            secret_file_path: Some(fx.giver_secret_file.clone()),
            config_path: None,
            default_old_master_listen: None,
            old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(5),
            data_step_timeout: Duration::from_secs(5),
            code_override: Some(real_code),
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        None,
        &secret_opts,
        move |_, addr| {
            if let Some(tx) = addr_tx.lock().unwrap().take() {
                let _ = tx.send(addr);
            }
        },
        |_| Ok(true),
        || {},
    );
    let taker_fut = async {
        let addr = addr_rx.await.unwrap();
        run_take_with_hooks(
            &wrong_same_nameplate,
            TakeOptions {
                state_dir: fx.taker_state.clone(),
                p2p_key_path: None,
                secret_file_path: None,
                node_key_path: Some(fx.taker_node_key.clone()),
                config_path: None,
                host: Some(addr.to_string()),
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
            |_| {},
        )
        .await
    };
    let (rg, rt) = tokio::join!(giver_fut, taker_fut);
    let err = rg.unwrap_err();
    assert!(
        err.to_string().contains(HANDOVER_BURN_MESSAGE),
        "expected burn message, got: {err}"
    );
    assert!(rt.is_err());
    // Nothing changed on giver or taker.
    assert_full_cluster_intact(&fx.giver_state, &fx, "burned-code");
    assert!(!fx.taker_state.exists());
}

/// CT0 finding: another `admin` (or a client with the cluster secret) can revoke the master
/// machine's own `local-host` key from `members.json`. `handover give` and `take` must still
/// succeed without requiring the old machine's `node.key` to be an enrolled member.
#[tokio::test]
async fn handover_succeeds_when_old_master_local_host_key_is_revoked() {
    let fx = make_fixture();
    let giver_node_kp = NodeKeypair::load_file(&fx.giver_node_key).unwrap();
    let mem_path = fx.giver_state.join(MEMBERS_FILE_NAME);
    let mut mf: MembersFile = serde_json::from_slice(&fs::read(&mem_path).unwrap()).unwrap();
    // Remove `local-host` from enrolled members and put its key in `revoked_keys`!
    mf.members
        .retain(|m| m.public_key != *giver_node_kp.public_key());
    mf.revoked_keys.push(*giver_node_kp.public_key());
    // Also test a brand-new taker not yet in `members.json` (members-only cluster, no secret).
    mf.members.clear();
    write_private_durable(&mem_path, &serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
    // Remove cluster.secret on giver so step 5 MUST succeed purely via OXS-AUTH v3!
    fs::remove_file(&fx.giver_secret_file).unwrap();

    let (give_res, take_res) = run_pair_for_test(&fx, None, None, Duration::ZERO).await;
    assert!(
        give_res.unwrap().committed,
        "give must succeed even when giver local-host is revoked"
    );
    assert_eq!(take_res.unwrap().epoch, 1);
    assert_full_cluster_intact(&fx.taker_state, &fx, "revoked-local-host");
}

#[tokio::test]
async fn handover_refuses_foreign_taker_secret_when_giver_has_no_secret_and_renames_on_replace() {
    // 1. Giver has NO cluster.secret (members-only), taker HAS a foreign cluster.secret -> MUST
    //    be refused in step 2 without `--replace`, leaving foreign secret untouched!
    {
        let fx = make_fixture();
        fs::remove_file(&fx.giver_secret_file).unwrap();
        let foreign_secret = ClusterSecret::generate().unwrap();
        let foreign_hex = foreign_secret.to_hex();
        foreign_secret
            .save_file(&fx.taker_secret_file, true)
            .unwrap();

        let (rg, rt) = run_pair_for_test(&fx, None, None, Duration::ZERO).await;
        let g_err = rg.unwrap_err().to_string();
        assert!(
            g_err.contains("no cluster.secret"),
            "expected step-2 refusal for foreign secret when giver has none, got: {g_err}"
        );
        assert!(rt.is_err());
        assert_eq!(
            ClusterSecret::load_file(&fx.taker_secret_file)
                .unwrap()
                .to_hex(),
            foreign_hex
        );
        assert!(!fx.taker_state.exists());
    }

    // 2. With `--replace`, handover succeeds, foreign secret is renamed aside (never overwritten
    //    or deleted), and taker_secret_file is absent so the new master cannot adopt it!
    {
        let fx = make_fixture();
        fs::remove_file(&fx.giver_secret_file).unwrap();
        let foreign_secret = ClusterSecret::generate().unwrap();
        let foreign_hex = foreign_secret.to_hex();
        foreign_secret
            .save_file(&fx.taker_secret_file, true)
            .unwrap();

        let code = PairCode::generate().unwrap();
        let (a_tx, a_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
        let a_tx = Mutex::new(Some(a_tx));
        let secret_opts = SecretOpts {
            value: None,
            file: Some(fx.giver_secret_file.clone()),
        };
        let g = run_give_with_hooks(
            GiveOptions {
                state_dir: fx.giver_state.clone(),
                blob_dir: Some(fx.giver_state.join("blobs")),
                p2p_key_file: Some(fx.giver_p2p_key.clone()),
                node_key_path: Some(fx.giver_node_key.clone()),
                secret_file_path: Some(fx.giver_secret_file.clone()),
                config_path: None,
                default_old_master_listen: None,
                old_master_listen: None,
                stop_timeout: Duration::from_secs(5),
                control_accept_timeout: Duration::from_secs(5),
                data_step_timeout: Duration::from_secs(5),
                code_override: Some(code),
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                post_commit_grace: Duration::ZERO,
                fault: None,
            },
            Some(&fx.config_file),
            &secret_opts,
            move |_, addr| {
                if let Some(tx) = a_tx.lock().unwrap().take() {
                    let _ = tx.send(addr);
                }
            },
            |_| Ok(true),
            || {},
        );
        let t = async {
            let addr = a_rx.await.unwrap();
            run_take_with_hooks(
                &code,
                TakeOptions {
                    state_dir: fx.taker_state.clone(),
                    p2p_key_path: Some(fx.taker_p2p_key.clone()),
                    secret_file_path: Some(fx.taker_secret_file.clone()),
                    node_key_path: Some(fx.taker_node_key.clone()),
                    config_path: Some(fx.taker_config.clone()),
                    host: Some(addr.to_string()),
                    listen_addr: "127.0.0.1:0".parse().unwrap(),
                    advertise_addr: None,
                    replace: true,
                    bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    udp_port_override: Some(0),
                    free_disk_override: None,
                    commit_poll_timeout: Duration::from_millis(200),
                    commit_poll_interval: Duration::from_millis(50),
                    fault: None,
                },
                |_| {},
            )
            .await
        };
        let (rg, rt) = tokio::join!(g, t);
        assert!(rg.unwrap().committed);
        let take_ok = rt.unwrap();
        let backup = take_ok
            .replaced_key_backups
            .iter()
            .find(|p| p.to_string_lossy().contains("cluster.secret.replaced-"))
            .expect("foreign cluster.secret must be renamed aside");
        assert_eq!(
            ClusterSecret::load_file(backup).unwrap().to_hex(),
            foreign_hex
        );
        assert!(
            !fx.taker_secret_file.exists(),
            "foreign cluster.secret must not remain at active secret path when giver has no secret"
        );
    }
}

#[tokio::test]
async fn handover_never_overwrites_other_cluster_keys_without_replace_and_allows_same_cluster() {
    // 1. Different cluster.secret on taker MUST be refused in step 2 without `--replace`.
    {
        let fx = make_fixture();
        let other_secret = ClusterSecret::generate().unwrap();
        let other_hex = other_secret.to_hex();
        other_secret.save_file(&fx.taker_secret_file, true).unwrap();

        let (rg, rt) = run_pair_for_test(&fx, None, None, Duration::ZERO).await;
        let g_err = rg.unwrap_err().to_string();
        assert!(
            g_err.contains("different cluster.secret"),
            "expected step-2 secret refusal, got: {g_err}"
        );
        assert!(rt.is_err());
        // Other cluster's secret must be untouched!
        assert_eq!(
            ClusterSecret::load_file(&fx.taker_secret_file)
                .unwrap()
                .to_hex(),
            other_hex
        );
        assert!(!fx.taker_state.exists());
        assert_full_cluster_intact(&fx.giver_state, &fx, "refused-diff-secret");
    }

    // 2. Identical cluster.secret + master_key.bin (existing worker/peer of SAME cluster) MUST
    //    succeed WITHOUT `--replace` and produce no backup files!
    {
        let fx = make_fixture();
        let same_secret = ClusterSecret::from_hex(&fx.cluster_secret_hex).unwrap();
        same_secret.save_file(&fx.taker_secret_file, true).unwrap();
        write_private_durable(&fx.taker_p2p_key, &fx.p2p_key_bytes).unwrap();

        let (rg, rt) = run_pair_for_test(&fx, None, None, Duration::ZERO).await;
        assert!(rg.unwrap().committed);
        let take_ok = rt.unwrap();
        assert!(take_ok.replaced_key_backups.is_empty());
        assert_full_cluster_intact(&fx.taker_state, &fx, "same-cluster-keys");
    }

    // 3. Different cluster.secret AND master_key.bin WITH `--replace` renames both aside (never
    //    overwrites or deletes them) and installs the moved cluster's keys.
    {
        let fx = make_fixture();
        let other_secret = ClusterSecret::generate().unwrap();
        let other_hex = other_secret.to_hex();
        other_secret.save_file(&fx.taker_secret_file, true).unwrap();
        let other_p2p = vec![0x99u8; 32];
        write_private_durable(&fx.taker_p2p_key, &other_p2p).unwrap();

        let code = PairCode::generate().unwrap();
        let (a_tx, a_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
        let a_tx = Mutex::new(Some(a_tx));
        let secret_opts = SecretOpts {
            value: None,
            file: Some(fx.giver_secret_file.clone()),
        };
        let g = run_give_with_hooks(
            GiveOptions {
                state_dir: fx.giver_state.clone(),
                blob_dir: Some(fx.giver_state.join("blobs")),
                p2p_key_file: Some(fx.giver_p2p_key.clone()),
                node_key_path: Some(fx.giver_node_key.clone()),
                secret_file_path: Some(fx.giver_secret_file.clone()),
                config_path: None,
                default_old_master_listen: None,
                old_master_listen: None,
                stop_timeout: Duration::from_secs(5),
                control_accept_timeout: Duration::from_secs(5),
                data_step_timeout: Duration::from_secs(5),
                code_override: Some(code),
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                post_commit_grace: Duration::ZERO,
                fault: None,
            },
            Some(&fx.config_file),
            &secret_opts,
            move |_, addr| {
                if let Some(tx) = a_tx.lock().unwrap().take() {
                    let _ = tx.send(addr);
                }
            },
            |_| Ok(true),
            || {},
        );
        let t = async {
            let addr = a_rx.await.unwrap();
            run_take_with_hooks(
                &code,
                TakeOptions {
                    state_dir: fx.taker_state.clone(),
                    p2p_key_path: Some(fx.taker_p2p_key.clone()),
                    secret_file_path: Some(fx.taker_secret_file.clone()),
                    node_key_path: Some(fx.taker_node_key.clone()),
                    config_path: Some(fx.taker_config.clone()),
                    host: Some(addr.to_string()),
                    listen_addr: "127.0.0.1:0".parse().unwrap(),
                    advertise_addr: None,
                    replace: true,
                    bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    udp_port_override: Some(0),
                    free_disk_override: None,
                    commit_poll_timeout: Duration::from_millis(200),
                    commit_poll_interval: Duration::from_millis(50),
                    fault: None,
                },
                |_| {},
            )
            .await
        };
        let (rg, rt) = tokio::join!(g, t);
        assert!(rg.unwrap().committed);
        let take_ok = rt.unwrap();
        assert_eq!(take_ok.replaced_key_backups.len(), 2);
        let backed_up_p2p = take_ok
            .replaced_key_backups
            .iter()
            .find(|p| p.to_string_lossy().contains("master_key.bin.replaced-"))
            .expect("master_key backup");
        let backed_up_secret = take_ok
            .replaced_key_backups
            .iter()
            .find(|p| p.to_string_lossy().contains("cluster.secret.replaced-"))
            .expect("cluster.secret backup");
        assert_eq!(fs::read(backed_up_p2p).unwrap(), other_p2p);
        assert_eq!(
            ClusterSecret::load_file(backed_up_secret).unwrap().to_hex(),
            other_hex
        );
        assert_eq!(fs::read(&fx.taker_p2p_key).unwrap(), fx.p2p_key_bytes);
        assert_eq!(
            ClusterSecret::load_file(&fx.taker_secret_file)
                .unwrap()
                .to_hex(),
            fx.cluster_secret_hex
        );
    }
}

#[tokio::test]
async fn handover_take_finish_probes_old_port_first_and_keeps_corrupt_staged_meta() {
    use rusty_grid_master::{SignpostConfig, SignpostMode, SignpostServer};

    let fx = make_fixture();
    // Create an interrupted staged handover at step 7 (taker died after giver committed), WITH
    // `old_master_probe_addr` pointing at a loopback port we control.
    let old_probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let old_addr = old_probe.local_addr().unwrap();
    drop(old_probe);

    let (rg, rt) = run_pair_for_test(
        &fx,
        Some(FaultInjection {
            step: 7,
            side: FaultSide::Taker,
        }),
        Some(old_addr),
        Duration::ZERO,
    )
    .await;
    assert!(rg.unwrap().committed);
    assert!(rt.is_err());

    let incoming_dir = rusty_grid_core::handover::incoming_state_dir_path(&fx.taker_state, 1)
        .expect("incoming dir");
    let meta_path = incoming_dir.join("handover.staged_meta.json");
    assert!(meta_path.is_file());

    // 1. Corrupt `handover.staged_meta.json` MUST return Err and leave the file intact!
    let orig_meta = fs::read(&meta_path).unwrap();
    fs::write(&meta_path, b"{not-valid-json").unwrap();
    let corrupt_err = run_take_finish(
        &fx.taker_state,
        false,
        Some(&fx.taker_p2p_key),
        Some(&fx.taker_secret_file),
        Some(&fx.taker_node_key),
        Some(&fx.taker_config),
        None,
        |_| Ok(true),
    )
    .await
    .unwrap_err();
    assert!(
        corrupt_err
            .to_string()
            .contains("cannot parse staged handover metadata"),
        "err={corrupt_err}"
    );
    assert!(
        meta_path.is_file(),
        "corrupt staged_meta.json must be kept intact"
    );
    assert!(!fx.taker_state.exists());
    // Restore valid metadata.
    fs::write(&meta_path, &orig_meta).unwrap();

    // 2a. When old port is STILL running an active master, `--finish` MUST refuse without asking!
    {
        let active_dir = fx._root.path().join("still-active-master");
        create_private_dir(&active_dir).unwrap();
        let active_secret = ClusterSecret::from_hex(&fx.cluster_secret_hex).unwrap();
        let active_master = MasterServer::spawn_with_config(
            ServerConfig::new(old_addr)
                .with_state_dir(&active_dir)
                .with_cluster_secret(active_secret)
                .with_auth_mode(rusty_grid_master::server::AuthMode::Secret)
                .with_discovery(false)
                .with_web_ui(false),
            SchedulerConfig::default(),
            ReaperConfig::default(),
        )
        .await
        .unwrap();
        let active_err = run_take_finish(
            &fx.taker_state,
            false,
            Some(&fx.taker_p2p_key),
            Some(&fx.taker_secret_file),
            Some(&fx.taker_node_key),
            Some(&fx.taker_config),
            None,
            |_| panic!("confirm must not be called when old master is still running"),
        )
        .await
        .unwrap_err();
        active_master
            .shutdown_and_wait(Duration::from_secs(5))
            .await;
        assert!(
            active_err.to_string().contains("still running"),
            "err={active_err}"
        );
        assert!(!fx.taker_state.exists());
    }

    // 2b. When old port answers `[oxs-moving v1]`, `--finish` MUST refuse without asking!
    let secret = ClusterSecret::from_hex(&fx.cluster_secret_hex).unwrap();
    let master_kp = NodeKeypair::load_file(&fx.giver_state.join("master_noise.key")).unwrap();
    let moving_signpost = SignpostServer::spawn(
        SignpostConfig::new(old_addr, SignpostMode::Moving)
            .with_cluster_secret(secret.clone())
            .with_master_noise_key(master_kp.clone())
            .with_members(std::sync::Arc::new(
                rusty_grid_master::server::MemberStore::load_from_dir(Some(&fx.giver_state))
                    .unwrap(),
            )),
    )
    .await
    .unwrap();
    let moving_err = run_take_finish(
        &fx.taker_state,
        false,
        Some(&fx.taker_p2p_key),
        Some(&fx.taker_secret_file),
        Some(&fx.taker_node_key),
        Some(&fx.taker_config),
        None,
        |_| panic!("confirm must not be called when old master answers moving"),
    )
    .await
    .unwrap_err();
    assert!(
        moving_err.to_string().contains("moving"),
        "err={moving_err}"
    );
    assert!(!fx.taker_state.exists());

    // 3. When old port answers `[oxs-moved v1 epoch=1 ...]`, `--finish` proceeds WITHOUT asking!
    moving_signpost
        .set_mode(SignpostMode::Moved {
            epoch: 1,
            moved_to: vec!["127.0.0.1:18088".into()],
        })
        .unwrap();
    let finished = run_take_finish(
        &fx.taker_state,
        false,
        Some(&fx.taker_p2p_key),
        Some(&fx.taker_secret_file),
        Some(&fx.taker_node_key),
        Some(&fx.taker_config),
        None,
        |_| panic!("confirm must NOT be asked when old port proves moved at epoch 1"),
    )
    .await
    .unwrap();
    moving_signpost.stop().await;
    assert_eq!(finished.epoch, 1);
    assert!(finished.recovered_via_old_port_poll);
    assert_full_cluster_intact(&fx.taker_state, &fx, "finish-proved-by-signpost");
}

#[tokio::test]
async fn handover_data_channel_survives_stray_port_scan_before_real_taker() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secret = ClusterSecret::generate().unwrap();

    let server_sec = secret.clone();
    let server_task = tokio::spawn(async move {
        accept_encrypted_data_channel(&listener, &server_sec, Duration::from_secs(5)).await
    });

    // Stray port-scan #1: connects and sends garbage bytes, then closes.
    let mut junk = tokio::net::TcpStream::connect(addr).await.unwrap();
    let _ = junk.write_all(b"GET / HTTP/1.1\r\n\r\n").await;
    drop(junk);

    // Stray port-scan #2: connects and immediately EOFs.
    let eof_conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    drop(eof_conn);

    // Real taker connects right afterward with the valid handover secret.
    let (client_tx, _) = connect_encrypted_data_channel(addr, &secret, Duration::from_secs(5))
        .await
        .expect("real taker connects cleanly after stray scans");
    let server_tx = server_task
        .await
        .unwrap()
        .expect("giver accepts real taker after ignoring stray scans");
    drop(client_tx);
    drop(server_tx);
}

/// BUG-184: if the taker's config already sets `[master].state_dir` to another directory, `take`
/// MUST refuse before the commit unless `--replace` is passed; with `--replace` it updates
/// `state_dir` and `listen` while keeping unrelated sections intact.
#[tokio::test]
async fn bug184_take_refuses_different_config_state_dir_before_commit_and_replaces_with_flag() {
    // 1. Different `[master].state_dir` in taker config without `--replace` -> refused before
    //    commit; giver stays active and untouched; taker config stays unchanged.
    {
        let fx = make_fixture();
        let other_dir = fx._root.path().join("other-cluster-state");
        create_private_dir(&other_dir).unwrap();
        let initial_cfg = format!(
            "# keep comment\n[worker]\nmaster = \"127.0.0.1:18001\"\n\n[master]\nstate_dir = {}\n",
            serde_json::to_string(&other_dir.display().to_string()).unwrap()
        );
        fs::write(&fx.taker_config, &initial_cfg).unwrap();

        let (rg, rt) = run_pair_for_test(&fx, None, None, Duration::ZERO).await;
        let t_err = rt.unwrap_err().to_string();
        assert!(
            t_err.contains("state_dir") && t_err.contains("--replace"),
            "expected pre-commit config state_dir refusal naming --replace, got: {t_err}"
        );
        assert!(
            !rg.as_ref().is_ok_and(|o| o.committed),
            "giver must not commit when taker refuses conflicting config state_dir"
        );
        assert!(!fx.taker_state.exists());
        assert_eq!(fs::read_to_string(&fx.taker_config).unwrap(), initial_cfg);
        assert_full_cluster_intact(&fx.giver_state, &fx, "bug184-refused-precommit");
    }

    // 2. Existing `[master].state_dir` pointing to the SAME directory succeeds without `--replace`.
    {
        let fx = make_fixture();
        let same_dir_cfg = format!(
            "[master]\nstate_dir = {}\n",
            serde_json::to_string(&fx.taker_state.display().to_string()).unwrap()
        );
        fs::write(&fx.taker_config, &same_dir_cfg).unwrap();

        let (rg, rt) = run_pair_for_test(&fx, None, None, Duration::ZERO).await;
        assert!(rg.unwrap().committed);
        let take_ok = rt.unwrap();
        let doc: toml_edit::DocumentMut = fs::read_to_string(&fx.taker_config)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            doc["master"]["state_dir"].as_str(),
            Some(
                resolve_absolute_path_utf8(&fx.taker_state)
                    .unwrap()
                    .as_str()
            )
        );
        assert_eq!(
            doc["master"]["listen"].as_str(),
            Some(take_ok.proved_listen_addr.to_string().as_str())
        );
    }

    // 3. Different `[master].state_dir` WITH `--replace` succeeds, updates `state_dir` and
    //    `listen`, and preserves unrelated `[worker]` section and comments.
    {
        let fx = make_fixture();
        let other_dir = fx._root.path().join("other-cluster-state");
        create_private_dir(&other_dir).unwrap();
        let initial_cfg = format!(
            "# keep comment\n[worker]\nmaster = \"127.0.0.1:18001\"\n\n[master]\nstate_dir = {}\n",
            serde_json::to_string(&other_dir.display().to_string()).unwrap()
        );
        fs::write(&fx.taker_config, &initial_cfg).unwrap();

        let code = PairCode::generate().unwrap();
        let (a_tx, a_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
        let a_tx = Mutex::new(Some(a_tx));
        let secret_opts = SecretOpts {
            value: None,
            file: Some(fx.giver_secret_file.clone()),
        };
        let g = run_give_with_hooks(
            GiveOptions {
                state_dir: fx.giver_state.clone(),
                blob_dir: Some(fx.giver_state.join("blobs")),
                p2p_key_file: Some(fx.giver_p2p_key.clone()),
                node_key_path: Some(fx.giver_node_key.clone()),
                secret_file_path: Some(fx.giver_secret_file.clone()),
                config_path: Some(fx.giver_config.clone()),
                default_old_master_listen: None,
                old_master_listen: None,
                stop_timeout: Duration::from_secs(5),
                control_accept_timeout: Duration::from_secs(5),
                data_step_timeout: Duration::from_secs(5),
                code_override: Some(code),
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                post_commit_grace: Duration::ZERO,
                fault: None,
            },
            None,
            &secret_opts,
            move |_, addr| {
                if let Some(tx) = a_tx.lock().unwrap().take() {
                    let _ = tx.send(addr);
                }
            },
            |_| Ok(true),
            || {},
        );
        let t = async {
            let addr = a_rx.await.unwrap();
            run_take_with_hooks(
                &code,
                TakeOptions {
                    state_dir: fx.taker_state.clone(),
                    p2p_key_path: Some(fx.taker_p2p_key.clone()),
                    secret_file_path: Some(fx.taker_secret_file.clone()),
                    node_key_path: Some(fx.taker_node_key.clone()),
                    config_path: Some(fx.taker_config.clone()),
                    host: Some(addr.to_string()),
                    listen_addr: "127.0.0.1:0".parse().unwrap(),
                    advertise_addr: None,
                    replace: true,
                    bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    udp_port_override: Some(0),
                    free_disk_override: None,
                    commit_poll_timeout: Duration::from_millis(200),
                    commit_poll_interval: Duration::from_millis(50),
                    fault: None,
                },
                |_| {},
            )
            .await
        };
        let (rg, rt) = tokio::join!(g, t);
        assert!(rg.unwrap().committed);
        let take_ok = rt.unwrap();
        let updated_text = fs::read_to_string(&fx.taker_config).unwrap();
        assert!(
            updated_text.contains("# keep comment"),
            "cfg={updated_text}"
        );
        let doc: toml_edit::DocumentMut = updated_text.parse().unwrap();
        assert_eq!(doc["worker"]["master"].as_str(), Some("127.0.0.1:18001"));
        assert_eq!(
            doc["master"]["state_dir"].as_str(),
            Some(
                resolve_absolute_path_utf8(&fx.taker_state)
                    .unwrap()
                    .as_str()
            )
        );
        assert_eq!(
            doc["master"]["listen"].as_str(),
            Some(take_ok.proved_listen_addr.to_string().as_str())
        );
    }
}

/// BUG-184: `give` writes the old machine's `state_dir` when it is absent from its config file,
/// keeps it untouched when it already points to the same dir, and refuses to overwrite a
/// different cluster's `state_dir`. Also proves offline flags-only `take` (with no transferred
/// `master_settings`) still writes `state_dir` and `listen`.
#[test]
fn bug184_giver_config_persist_rules() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("rusty-grid.toml");
    let state_a = dir.path().join("state-a");
    let state_b = dir.path().join("state-b");
    create_private_dir(&state_a).unwrap();
    create_private_dir(&state_b).unwrap();
    let abs_a = resolve_absolute_path_utf8(&state_a).unwrap();
    let listen: SocketAddr = "127.0.0.1:18444".parse().unwrap();

    // 1. Missing config file -> creates it with `state_dir`, `listen`, and `auth`.
    let out1 =
        record_giver_state_dir_in_config(Some(&cfg), &state_a, Some(listen), Some("members"))
            .unwrap();
    assert_eq!(
        out1,
        GiverConfigPersistOutcome::Written { path: cfg.clone() }
    );
    let doc1: toml_edit::DocumentMut = fs::read_to_string(&cfg).unwrap().parse().unwrap();
    assert_eq!(doc1["master"]["state_dir"].as_str(), Some(abs_a.as_str()));
    assert_eq!(doc1["master"]["listen"].as_str(), Some("127.0.0.1:18444"));
    assert_eq!(doc1["master"]["auth"].as_str(), Some("members"));

    // 2. Calling again with same state_dir -> AlreadyConfigured, file untouched.
    let before = fs::read_to_string(&cfg).unwrap();
    let out2 = record_giver_state_dir_in_config(Some(&cfg), &state_a, None, None).unwrap();
    assert_eq!(
        out2,
        GiverConfigPersistOutcome::AlreadyConfigured { path: cfg.clone() }
    );
    assert_eq!(fs::read_to_string(&cfg).unwrap(), before);

    // 3. Calling for a different state_dir -> KeptOtherStateDir, file untouched.
    let out3 = record_giver_state_dir_in_config(Some(&cfg), &state_b, None, None).unwrap();
    assert_eq!(
        out3,
        GiverConfigPersistOutcome::KeptOtherStateDir {
            path: cfg.clone(),
            existing: abs_a.clone(),
        }
    );
    assert_eq!(fs::read_to_string(&cfg).unwrap(), before);

    // 4. Existing matching state_dir without listen gets listen filled in without changing state_dir.
    let state_only_cfg = dir.path().join("state-only.toml");
    fs::write(
        &state_only_cfg,
        format!(
            "[master]\nstate_dir = {}\n",
            serde_json::to_string(&abs_a).unwrap()
        ),
    )
    .unwrap();
    let out4 = record_giver_state_dir_in_config(
        Some(&state_only_cfg),
        &state_a,
        Some("0.0.0.0:18555".parse().unwrap()),
        None,
    )
    .unwrap();
    assert_eq!(
        out4,
        GiverConfigPersistOutcome::Written {
            path: state_only_cfg.clone()
        }
    );
    let doc4: toml_edit::DocumentMut = fs::read_to_string(&state_only_cfg)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(doc4["master"]["state_dir"].as_str(), Some(abs_a.as_str()));
    assert_eq!(doc4["master"]["listen"].as_str(), Some("0.0.0.0:18555"));

    // 5. Precedence order for old master listen: flag/env > running master > config > default.
    let explicit: SocketAddr = "0.0.0.0:19001".parse().unwrap();
    let live: SocketAddr = "0.0.0.0:19002".parse().unwrap();
    let cfg_addr: SocketAddr = "0.0.0.0:19003".parse().unwrap();
    let default: SocketAddr = "127.0.0.1:8088".parse().unwrap();
    let cfg_with_listen = ConfigFile {
        master: Some(MasterFileConfig {
            listen: Some(cfg_addr.to_string()),
            ..MasterFileConfig::default()
        }),
        ..ConfigFile::default()
    };
    assert_eq!(
        resolve_old_master_listen(
            Some(explicit),
            Some(live),
            Some(&cfg_with_listen),
            Some(default)
        ),
        Some(explicit)
    );
    assert_eq!(
        resolve_old_master_listen(None, Some(live), Some(&cfg_with_listen), Some(default)),
        Some(live)
    );
    assert_eq!(
        resolve_old_master_listen(None, None, Some(&cfg_with_listen), Some(default)),
        Some(cfg_addr)
    );
    assert_eq!(
        resolve_old_master_listen(None, None, None, Some(default)),
        Some(default)
    );
}

/// BUG-184: step-5 firewall / unreachable-port message names the port, states nothing was moved,
/// instructs allowing `oxideswarm` for private networks in the firewall (naming Windows Defender
/// Firewall on a Windows taker), and is surfaced cleanly on BOTH machines without
/// `"Configuration error"`.
#[tokio::test]
async fn bug184_step5_unreachable_message_names_port_and_firewall_on_both_sides() {
    let unix_msg = format_step5_unreachable_message(&["192.0.2.20:18288".into()], false);
    assert_eq!(
        unix_msg,
        "The new machine does not answer on port 18288, so nothing was moved. \
         Allow oxideswarm for private networks in its firewall, then run both commands again."
    );
    let win_msg = format_step5_unreachable_message(&["192.0.2.20:18288".into()], true);
    assert_eq!(
        win_msg,
        "The new machine does not answer on port 18288, so nothing was moved. \
         Allow oxideswarm for private networks in Windows Defender Firewall, then run both commands again."
    );

    // End-to-end check across giver + taker when taker advertises an unreachable closed port.
    let fx = make_fixture();
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_addr = unused.local_addr().unwrap();
    drop(unused);
    let port_str = closed_addr.port().to_string();

    let code = PairCode::generate().unwrap();
    let (a_tx, a_rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    let a_tx = Mutex::new(Some(a_tx));
    let secret_opts = SecretOpts {
        value: None,
        file: Some(fx.giver_secret_file.clone()),
    };
    let g = run_give_with_hooks(
        GiveOptions {
            state_dir: fx.giver_state.clone(),
            blob_dir: Some(fx.giver_state.join("blobs")),
            p2p_key_file: Some(fx.giver_p2p_key.clone()),
            node_key_path: Some(fx.giver_node_key.clone()),
            secret_file_path: Some(fx.giver_secret_file.clone()),
            config_path: Some(fx.giver_config.clone()),
            default_old_master_listen: None,
            old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(5),
            data_step_timeout: Duration::from_secs(5),
            code_override: Some(code),
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        None,
        &secret_opts,
        move |_, addr| {
            if let Some(tx) = a_tx.lock().unwrap().take() {
                let _ = tx.send(addr);
            }
        },
        |_| Ok(true),
        || {},
    );
    let t = async {
        let addr = a_rx.await.unwrap();
        run_take_with_hooks(
            &code,
            TakeOptions {
                state_dir: fx.taker_state.clone(),
                p2p_key_path: Some(fx.taker_p2p_key.clone()),
                secret_file_path: Some(fx.taker_secret_file.clone()),
                node_key_path: Some(fx.taker_node_key.clone()),
                config_path: Some(fx.taker_config.clone()),
                host: Some(addr.to_string()),
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: Some(closed_addr.to_string()),
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
            |_| {},
        )
        .await
    };
    let (rg, rt) = tokio::join!(g, t);
    let g_err = rg.unwrap_err().to_string();
    let t_err = rt.unwrap_err().to_string();
    let expected_firewall = if cfg!(windows) {
        "Windows Defender Firewall"
    } else {
        "its firewall"
    };
    for (side, msg) in [("giver", &g_err), ("taker", &t_err)] {
        assert!(
            !msg.contains("Configuration error"),
            "[{side}] step-5 unreachable error must not be a Configuration error: {msg}"
        );
        assert!(
            msg.contains(&format!("does not answer on port {port_str}")),
            "[{side}] missing port guidance: {msg}"
        );
        assert!(
            msg.contains("so nothing was moved"),
            "[{side}] missing rollback reassurance: {msg}"
        );
        assert!(
            msg.contains(expected_firewall),
            "[{side}] missing expected firewall wording ({expected_firewall}): {msg}"
        );
        assert!(
            msg.contains("private networks"),
            "[{side}] missing private networks wording: {msg}"
        );
    }
    assert!(!fx.taker_state.exists());
    assert_full_cluster_intact(&fx.giver_state, &fx, "bug184-step5-unreachable");
}

#[tokio::test]
async fn p13f_remote_handover_fault_table_steps_1_to_7_and_wrong_pubkey_refusal() {
    use super::give::run_give_with_preshared_secret;
    use super::take::run_take_with_preshared_secret;

    async fn run_remote_pair(
        fx: &ClusterFixture,
        expected_taker_pk: PublicKey,
        fault: Option<FaultInjection>,
        old_master_listen: Option<SocketAddr>,
        post_commit_grace: Duration,
    ) -> (GridResult<GiveOutcome>, GridResult<TakeOutcome>) {
        let secret = ClusterSecret::generate().unwrap();
        let (p_tx, p_rx) = tokio::sync::oneshot::channel::<u16>();
        let mut p_tx = Some(p_tx);
        let give_secret = secret.clone();
        let taker_secret = secret;
        let old_probe = old_master_listen.map(|sa| sa.to_string());

        let secret_opts = SecretOpts::default();
        let g = run_give_with_preshared_secret(
            GiveOptions {
                state_dir: fx.giver_state.clone(),
                blob_dir: None,
                p2p_key_file: Some(fx.giver_p2p_key.clone()),
                node_key_path: Some(fx.giver_node_key.clone()),
                secret_file_path: Some(fx.giver_secret_file.clone()),
                config_path: None,
                old_master_listen,
                default_old_master_listen: None,
                stop_timeout: Duration::from_secs(5),
                control_accept_timeout: Duration::from_secs(10),
                data_step_timeout: Duration::from_secs(10),
                code_override: None,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                post_commit_grace,
                fault,
            },
            give_secret,
            expected_taker_pk,
            None,
            &secret_opts,
            |port| {
                if let Some(tx) = p_tx.take() {
                    let _ = tx.send(port);
                }
            },
            |_| {},
            || {},
        );

        let t = async {
            let port = p_rx.await.unwrap();
            let giver_addr = format!("127.0.0.1:{port}");
            run_take_with_preshared_secret(
                &giver_addr,
                &taker_secret,
                1,
                old_probe.as_deref(),
                None,
                TakeOptions {
                    state_dir: fx.taker_state.clone(),
                    p2p_key_path: Some(fx.taker_p2p_key.clone()),
                    secret_file_path: Some(fx.taker_secret_file.clone()),
                    node_key_path: Some(fx.taker_node_key.clone()),
                    config_path: Some(fx.taker_config.clone()),
                    host: None,
                    listen_addr: "127.0.0.1:0".parse().unwrap(),
                    advertise_addr: None,
                    replace: false,
                    bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    udp_port_override: Some(0),
                    free_disk_override: None,
                    commit_poll_timeout: Duration::from_millis(600),
                    commit_poll_interval: Duration::from_millis(50),
                    fault,
                },
            )
            .await
        };
        tokio::join!(g, t)
    }

    // 1. Happy path via pre-shared secret (design 0131 D6 reusing design 0127 steps 2-7).
    {
        let fx = make_fixture();
        let expected_pk = *NodeKeypair::load_file(&fx.taker_node_key)
            .unwrap()
            .public_key();
        let (rg, rt) = run_remote_pair(&fx, expected_pk, None, None, Duration::ZERO).await;
        assert!(rg.unwrap().committed);
        let take_ok = rt.unwrap();
        assert_eq!(take_ok.epoch, 1);
        assert_eq!(
            HandoverState::load(&fx.giver_state).unwrap().role,
            HandoverRole::Moved
        );
        assert_eq!(
            HandoverState::load(&fx.taker_state).unwrap().role,
            HandoverRole::Active
        );
        assert_full_cluster_intact(&fx.taker_state, &fx, "p13f-happy");
    }

    // 2. Wrong taker public key rejected before step 3; old master untouched.
    {
        let fx = make_fixture();
        let wrong_pk = *NodeKeypair::generate().unwrap().public_key();
        let (rg, rt) = run_remote_pair(&fx, wrong_pk, None, None, Duration::ZERO).await;
        assert!(rg.unwrap_err().to_string().contains("does not match"));
        assert!(rt.is_err());
        assert!(!fx.taker_state.exists());
        assert_full_cluster_intact(&fx.giver_state, &fx, "p13f-wrong-pk");
    }

    // 3. Pre-commit fault table (steps 1..=6 before commit): old master stays Active & intact,
    //    taker cleans up staging dir (except step 5/6 connection loss which preserves incoming
    //    for `--finish`, exact same rule as design 0127).
    let pre_commit_cases = [
        (1, FaultSide::Giver),
        (1, FaultSide::Taker),
        (2, FaultSide::Giver),
        (2, FaultSide::Taker),
        (3, FaultSide::Giver),
        (3, FaultSide::Taker),
        (3, FaultSide::Connection),
        (4, FaultSide::Giver),
        (4, FaultSide::Taker),
        (4, FaultSide::Connection),
        (5, FaultSide::Giver),
        (5, FaultSide::Taker),
        (6, FaultSide::Giver),
    ];
    for (step, side) in pre_commit_cases {
        let fx = make_fixture();
        let expected_pk = *NodeKeypair::load_file(&fx.taker_node_key)
            .unwrap()
            .public_key();
        let (rg, rt) = run_remote_pair(
            &fx,
            expected_pk,
            Some(FaultInjection { step, side }),
            None,
            Duration::ZERO,
        )
        .await;
        assert!(
            rg.is_err() || rt.is_err(),
            "remote fault step={step} side={side:?} should fail"
        );
        assert!(
            !fx.taker_state.exists(),
            "pre-commit remote fault step={step} side={side:?} must not promote taker"
        );
        assert_eq!(
            HandoverState::load(&fx.giver_state).unwrap().role,
            HandoverRole::Active,
            "pre-commit remote fault step={step} side={side:?} must leave giver active"
        );
        assert_full_cluster_intact(&fx.giver_state, &fx, &format!("p13f-fault-{step}-{side:?}"));
    }

    // 4. Post-commit step-7 connection drop: taker recovers automatically by polling the old port!
    {
        let fx = make_fixture();
        let expected_pk = *NodeKeypair::load_file(&fx.taker_node_key)
            .unwrap()
            .public_key();
        let probe_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let old_addr = probe_sock.local_addr().unwrap();
        drop(probe_sock);
        let (rg, rt) = run_remote_pair(
            &fx,
            expected_pk,
            Some(FaultInjection {
                step: 7,
                side: FaultSide::Connection,
            }),
            Some(old_addr),
            Duration::from_millis(800),
        )
        .await;
        assert!(rg.unwrap().committed);
        let recovered = rt.expect("taker must recover via old-port poll on step-7 drop");
        assert!(recovered.recovered_via_old_port_poll);
        assert_full_cluster_intact(&fx.taker_state, &fx, "p13f-step7-poll-recovery");
    }
}

#[test]
fn p13f_standby_reboot_recovery_guards_role_and_store_lock() {
    use super::remote::maybe_start_active_standby_master;
    use rusty_grid_master::store::TaskStore;

    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("standby-state");
    create_private_dir(&state_dir).unwrap();

    // 1. No handover.json -> does not start a master.
    assert!(!maybe_start_active_standby_master(&state_dir, None).unwrap());

    // 2. Moved handover.json -> does not start a master.
    let moved = HandoverState::moved(1, vec!["127.0.0.1:18088".into()], 1_700_000_000).unwrap();
    moved.save(&state_dir).unwrap();
    assert!(!maybe_start_active_standby_master(&state_dir, None).unwrap());

    // 3. Active handover.json while store.lock is HELD by a live TaskStore -> does not spawn duplicate!
    let active = HandoverState::active(1, 1_700_000_000);
    active.save(&state_dir).unwrap();
    let _held_store = TaskStore::open(&state_dir).unwrap();
    assert!(
        !maybe_start_active_standby_master(&state_dir, None).unwrap(),
        "must not start a second master while store.lock is held"
    );
}

#[tokio::test]
async fn p13f_remote_taker_sends_abort_immediately_on_non_empty_state_dir() {
    use super::give::run_give_with_preshared_secret;
    use super::take::run_take_with_preshared_secret;

    let fx = make_fixture();
    // Pre-populate taker_state so local pre-flight check refuses without --replace.
    create_private_dir(&fx.taker_state).unwrap();
    fs::write(fx.taker_state.join("existing-file.txt"), b"occupying-dir").unwrap();

    let expected_pk = *NodeKeypair::load_file(&fx.taker_node_key)
        .unwrap()
        .public_key();
    let secret = ClusterSecret::generate().unwrap();
    let (p_tx, p_rx) = tokio::sync::oneshot::channel::<u16>();
    let mut p_tx = Some(p_tx);
    let give_secret = secret.clone();
    let secret_opts = SecretOpts::default();

    let g = run_give_with_preshared_secret(
        GiveOptions {
            state_dir: fx.giver_state.clone(),
            blob_dir: None,
            p2p_key_file: Some(fx.giver_p2p_key.clone()),
            node_key_path: Some(fx.giver_node_key.clone()),
            secret_file_path: Some(fx.giver_secret_file.clone()),
            config_path: None,
            old_master_listen: None,
            default_old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(10),
            data_step_timeout: Duration::from_secs(30),
            code_override: None,
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        give_secret,
        expected_pk,
        None,
        &secret_opts,
        |port| {
            if let Some(tx) = p_tx.take() {
                let _ = tx.send(port);
            }
        },
        |_| {},
        || {},
    );
    let t = async {
        let port = p_rx.await.unwrap();
        let giver_addr = format!("127.0.0.1:{port}");
        run_take_with_preshared_secret(
            &giver_addr,
            &secret,
            1,
            None,
            None,
            TakeOptions {
                state_dir: fx.taker_state.clone(),
                p2p_key_path: Some(fx.taker_p2p_key.clone()),
                secret_file_path: Some(fx.taker_secret_file.clone()),
                node_key_path: Some(fx.taker_node_key.clone()),
                config_path: Some(fx.taker_config.clone()),
                host: None,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
        )
        .await
    };

    let (rg, rt) = tokio::join!(g, t);
    let give_err = rg.unwrap_err().to_string();
    assert!(
        give_err.contains("the folder for the master on this machine is not empty:"),
        "giver must receive actionable remote refusal reason via DataMessage::Abort, got: {give_err}"
    );
    assert!(
        !give_err.contains("--replace"),
        "remote refusal shown on owner device must never suggest --replace: {give_err}"
    );
    assert!(
        !give_err.to_lowercase().contains("timed out"),
        "giver must not time out waiting for refused target: {give_err}"
    );
    assert!(rt.is_err());
    assert_eq!(
        HandoverState::load(&fx.giver_state).unwrap().role,
        HandoverRole::Active
    );

    // Also verify role: moved target gives the retire guidance (never --replace).
    HandoverState::moved(1, vec!["127.0.0.1:18088".into()], 1_700_000_000)
        .unwrap()
        .save(&fx.taker_state)
        .unwrap();
    let secret2 = ClusterSecret::generate().unwrap();
    let (p2_tx, p2_rx) = tokio::sync::oneshot::channel::<u16>();
    let mut p2_tx = Some(p2_tx);
    let g2 = run_give_with_preshared_secret(
        GiveOptions {
            state_dir: fx.giver_state.clone(),
            blob_dir: None,
            p2p_key_file: Some(fx.giver_p2p_key.clone()),
            node_key_path: Some(fx.giver_node_key.clone()),
            secret_file_path: Some(fx.giver_secret_file.clone()),
            config_path: None,
            old_master_listen: None,
            default_old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(10),
            data_step_timeout: Duration::from_secs(30),
            code_override: None,
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        secret2.clone(),
        expected_pk,
        None,
        &secret_opts,
        |port| {
            if let Some(tx) = p2_tx.take() {
                let _ = tx.send(port);
            }
        },
        |_| {},
        || {},
    );
    let t2 = async {
        let port = p2_rx.await.unwrap();
        let giver_addr = format!("127.0.0.1:{port}");
        run_take_with_preshared_secret(
            &giver_addr,
            &secret2,
            2,
            None,
            None,
            TakeOptions {
                state_dir: fx.taker_state.clone(),
                p2p_key_path: Some(fx.taker_p2p_key.clone()),
                secret_file_path: Some(fx.taker_secret_file.clone()),
                node_key_path: Some(fx.taker_node_key.clone()),
                config_path: Some(fx.taker_config.clone()),
                host: None,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
        )
        .await
    };
    let (rg2, rt2) = tokio::join!(g2, t2);
    let moved_err = rg2.unwrap_err().to_string();
    assert!(
        moved_err.contains(
            "this machine still holds the state of an earlier move; run `oxideswarm handover retire` there"
        ),
        "role:moved remote refusal must name handover retire, got: {moved_err}"
    );
    assert!(!moved_err.contains("--replace"), "{moved_err}");
    assert!(rt2.is_err());
}

#[test]
fn p13i_evaluate_remote_target_state_dir_enforces_all_d6a_rule1_conditions() {
    use super::take::evaluate_remote_target_state_dir;

    let tmp = tempfile::tempdir().unwrap();
    let cluster_kp = NodeKeypair::generate().unwrap();
    let cluster_pk = *cluster_kp.public_key();
    let other_kp = NodeKeypair::generate().unwrap();

    // 1. Fresh non-existent dir -> Ok(false) (no auto-replace needed).
    let fresh = tmp.path().join("fresh");
    assert!(!evaluate_remote_target_state_dir(&fresh, 2, Some(cluster_pk), false).unwrap());

    // 2. Empty existing dir -> Ok(false).
    let empty = tmp.path().join("empty");
    create_private_dir(&empty).unwrap();
    assert!(!evaluate_remote_target_state_dir(&empty, 2, Some(cluster_pk), false).unwrap());

    // 3. Non-empty dir with arbitrary file and no handover.json -> refused without --replace.
    let foreign_file_dir = tmp.path().join("arbitrary");
    create_private_dir(&foreign_file_dir).unwrap();
    fs::write(foreign_file_dir.join("notes.txt"), b"hello").unwrap();
    let err = evaluate_remote_target_state_dir(&foreign_file_dir, 2, Some(cluster_pk), false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("the folder for the master on this machine is not empty:"),
        "{err}"
    );
    assert!(!err.contains("--replace"), "{err}");

    // 4. role: active -> refused without --replace.
    let active_dir = tmp.path().join("active");
    create_private_dir(&active_dir).unwrap();
    cluster_kp
        .save_file(&active_dir.join("master_noise.key"), false)
        .unwrap();
    HandoverState::active(1, 1_700_000_000)
        .save(&active_dir)
        .unwrap();
    let err = evaluate_remote_target_state_dir(&active_dir, 2, Some(cluster_pk), false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already holds an active master"), "{err}");
    assert!(!err.contains("--replace"), "{err}");

    // 5. role: incoming -> refused naming handover cancel (never --replace).
    let incoming_dir = tmp.path().join("incoming");
    create_private_dir(&incoming_dir).unwrap();
    cluster_kp
        .save_file(&incoming_dir.join("master_noise.key"), false)
        .unwrap();
    HandoverState::incoming(1, 1_700_000_000)
        .save(&incoming_dir)
        .unwrap();
    let err = evaluate_remote_target_state_dir(&incoming_dir, 2, Some(cluster_pk), false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("handover cancel"), "{err}");
    assert!(!err.contains("--replace"), "{err}");

    // 6. role: moved, epoch >= next_epoch -> refused without --replace.
    let moved_dir = tmp.path().join("moved-ok");
    create_private_dir(&moved_dir).unwrap();
    cluster_kp
        .save_file(&moved_dir.join("master_noise.key"), false)
        .unwrap();
    HandoverState::moved(2, vec!["127.0.0.1:18088".into()], 1_700_000_000)
        .unwrap()
        .save(&moved_dir)
        .unwrap();
    for bad_next in [1, 2] {
        let err = evaluate_remote_target_state_dir(&moved_dir, bad_next, Some(cluster_pk), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("equal or newer move"), "{err}");
        assert!(!err.contains("--replace"), "{err}");
    }

    // 7. role: moved, epoch < next_epoch, wrong pinned master key -> refused ("another cluster").
    let err = evaluate_remote_target_state_dir(&moved_dir, 3, Some(*other_kp.public_key()), false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("another cluster"), "{err}");
    assert!(!err.contains("--replace"), "{err}");

    // 8. role: moved, epoch < next_epoch, missing expected_master_pubkey -> refused.
    let err = evaluate_remote_target_state_dir(&moved_dir, 3, None, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("handover retire"), "{err}");
    assert!(!err.contains("--replace"), "{err}");

    // 9. role: moved, epoch < next_epoch, missing master_noise.key -> refused.
    let moved_no_key = tmp.path().join("moved-no-key");
    create_private_dir(&moved_no_key).unwrap();
    HandoverState::moved(1, vec!["127.0.0.1:18088".into()], 1_700_000_000)
        .unwrap()
        .save(&moved_no_key)
        .unwrap();
    let err = evaluate_remote_target_state_dir(&moved_no_key, 2, Some(cluster_pk), false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("another cluster"), "{err}");
    assert!(!err.contains("--replace"), "{err}");

    // 10. ALL conditions hold (moved, epoch 2 < 3, master_noise.key matches cluster_pk) -> Ok(true)!
    assert!(evaluate_remote_target_state_dir(&moved_dir, 3, Some(cluster_pk), false).unwrap());
}

#[tokio::test]
async fn p13i_remote_move_back_auto_replaces_moved_dir_renames_aside_and_refuses_foreign_cluster() {
    use super::give::run_give_with_preshared_secret;
    use super::take::run_take_with_preshared_secret;

    let fx = make_fixture();
    let cluster_master_pk = *NodeKeypair::load_file(&fx.giver_state.join("master_noise.key"))
        .unwrap()
        .public_key();
    let taker_b_pk = *NodeKeypair::load_file(&fx.taker_node_key)
        .unwrap()
        .public_key();
    let giver_a_pk = *NodeKeypair::load_file(&fx.giver_node_key)
        .unwrap()
        .public_key();
    let secret_opts = SecretOpts::default();

    // Move 1: A -> B (epoch 1).
    let sec1 = ClusterSecret::generate().unwrap();
    let (p1_tx, p1_rx) = tokio::sync::oneshot::channel::<u16>();
    let mut p1_tx = Some(p1_tx);
    let g1 = run_give_with_preshared_secret(
        GiveOptions {
            state_dir: fx.giver_state.clone(),
            blob_dir: None,
            p2p_key_file: Some(fx.giver_p2p_key.clone()),
            node_key_path: Some(fx.giver_node_key.clone()),
            secret_file_path: Some(fx.giver_secret_file.clone()),
            config_path: Some(fx.giver_config.clone()),
            old_master_listen: None,
            default_old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(10),
            data_step_timeout: Duration::from_secs(30),
            code_override: None,
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        sec1.clone(),
        taker_b_pk,
        None,
        &secret_opts,
        |port| {
            if let Some(tx) = p1_tx.take() {
                let _ = tx.send(port);
            }
        },
        |_| {},
        || {},
    );
    let t1 = async {
        let port = p1_rx.await.unwrap();
        run_take_with_preshared_secret(
            &format!("127.0.0.1:{port}"),
            &sec1,
            1,
            None,
            Some(cluster_master_pk),
            TakeOptions {
                state_dir: fx.taker_state.clone(),
                p2p_key_path: Some(fx.taker_p2p_key.clone()),
                secret_file_path: Some(fx.taker_secret_file.clone()),
                node_key_path: Some(fx.taker_node_key.clone()),
                config_path: Some(fx.taker_config.clone()),
                host: None,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
        )
        .await
    };
    let (rg1, rt1) = tokio::join!(g1, t1);
    assert!(rg1.unwrap().committed);
    assert_eq!(rt1.unwrap().epoch, 1);
    assert_eq!(
        HandoverState::load(&fx.giver_state).unwrap().role,
        HandoverRole::Moved
    );

    // Move 2 (negative): B -> A with WRONG pinned master key MUST be refused without --replace.
    let foreign_pk = *NodeKeypair::generate().unwrap().public_key();
    let sec_bad = ClusterSecret::generate().unwrap();
    let (pb_tx, pb_rx) = tokio::sync::oneshot::channel::<u16>();
    let mut pb_tx = Some(pb_tx);
    let gb = run_give_with_preshared_secret(
        GiveOptions {
            state_dir: fx.taker_state.clone(),
            blob_dir: None,
            p2p_key_file: Some(fx.taker_p2p_key.clone()),
            node_key_path: Some(fx.taker_node_key.clone()),
            secret_file_path: Some(fx.taker_secret_file.clone()),
            config_path: Some(fx.taker_config.clone()),
            old_master_listen: None,
            default_old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(10),
            data_step_timeout: Duration::from_secs(30),
            code_override: None,
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        sec_bad.clone(),
        giver_a_pk,
        None,
        &secret_opts,
        |port| {
            if let Some(tx) = pb_tx.take() {
                let _ = tx.send(port);
            }
        },
        |_| {},
        || {},
    );
    let tb = async {
        let port = pb_rx.await.unwrap();
        run_take_with_preshared_secret(
            &format!("127.0.0.1:{port}"),
            &sec_bad,
            2,
            None,
            Some(foreign_pk),
            TakeOptions {
                state_dir: fx.giver_state.clone(),
                p2p_key_path: Some(fx.giver_p2p_key.clone()),
                secret_file_path: Some(fx.giver_secret_file.clone()),
                node_key_path: Some(fx.giver_node_key.clone()),
                config_path: Some(fx.giver_config.clone()),
                host: None,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
        )
        .await
    };
    let (rgb, rtb) = tokio::join!(gb, tb);
    let err = rgb.unwrap_err().to_string();
    assert!(
        err.contains(
            "this machine holds state from another cluster; run `oxideswarm handover retire` there"
        ),
        "{err}"
    );
    assert!(!err.contains("--replace"), "{err}");
    assert!(rtb.is_err());

    // Move 2 (happy path): B -> A with matching pinned cluster_master_pk and replace=false!
    let sec2 = ClusterSecret::generate().unwrap();
    let (p2_tx, p2_rx) = tokio::sync::oneshot::channel::<u16>();
    let mut p2_tx = Some(p2_tx);
    let g2 = run_give_with_preshared_secret(
        GiveOptions {
            state_dir: fx.taker_state.clone(),
            blob_dir: None,
            p2p_key_file: Some(fx.taker_p2p_key.clone()),
            node_key_path: Some(fx.taker_node_key.clone()),
            secret_file_path: Some(fx.taker_secret_file.clone()),
            config_path: Some(fx.taker_config.clone()),
            old_master_listen: None,
            default_old_master_listen: None,
            stop_timeout: Duration::from_secs(5),
            control_accept_timeout: Duration::from_secs(10),
            data_step_timeout: Duration::from_secs(30),
            code_override: None,
            bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udp_port_override: Some(0),
            post_commit_grace: Duration::ZERO,
            fault: None,
        },
        sec2.clone(),
        giver_a_pk,
        None,
        &secret_opts,
        |port| {
            if let Some(tx) = p2_tx.take() {
                let _ = tx.send(port);
            }
        },
        |_| {},
        || {},
    );
    let t2 = async {
        let port = p2_rx.await.unwrap();
        run_take_with_preshared_secret(
            &format!("127.0.0.1:{port}"),
            &sec2,
            2,
            None,
            Some(cluster_master_pk),
            TakeOptions {
                state_dir: fx.giver_state.clone(),
                p2p_key_path: Some(fx.giver_p2p_key.clone()),
                secret_file_path: Some(fx.giver_secret_file.clone()),
                node_key_path: Some(fx.giver_node_key.clone()),
                config_path: Some(fx.giver_config.clone()),
                host: None,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                advertise_addr: None,
                replace: false,
                bind_ip_override: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                udp_port_override: Some(0),
                free_disk_override: None,
                commit_poll_timeout: Duration::from_millis(200),
                commit_poll_interval: Duration::from_millis(50),
                fault: None,
            },
        )
        .await
    };
    let (rg2, rt2) = tokio::join!(g2, t2);
    assert!(rg2.unwrap().committed);
    let take2 = rt2.unwrap();
    assert_eq!(take2.epoch, 2);
    let backup = take2
        .replaced_backup
        .expect("old moved state dir must be renamed aside, never deleted");
    assert!(
        backup.is_dir(),
        "backup dir must exist: {}",
        backup.display()
    );
    let backup_state = HandoverState::load(&backup).unwrap();
    assert_eq!(backup_state.role, HandoverRole::Moved);
    assert_eq!(backup_state.epoch, 1);

    let active_a = HandoverState::load(&fx.giver_state).unwrap();
    assert_eq!(active_a.role, HandoverRole::Active);
    assert_eq!(active_a.epoch, 2);
    let moved_b = HandoverState::load(&fx.taker_state).unwrap();
    assert_eq!(moved_b.role, HandoverRole::Moved);
    assert_eq!(moved_b.epoch, 2);
}
