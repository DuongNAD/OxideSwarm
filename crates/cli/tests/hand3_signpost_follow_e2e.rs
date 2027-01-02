//! End-to-end verification of design 0127 D5 & D6 (`HAND-3`):
//! - Signpost listener (TCP-only, v2 secret & v3 Noise IK, moving -> moved mode switch)
//! - Worker and client authenticated following (pinned key, cluster secret, config file, flag)
//! - Running task preservation across a move (resume window stays open, runs once, zero failovers)
//! - Refusals: open loopback cluster, lower/stale epoch, wrong key/secret, signpost loops
//! - `oxideswarm master` startup behavior on `role: incoming` and `role: moved` state directories
//!   plus blocking `0xFFFF_FFFF` snapshot header refusal.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusty_grid_cli::connect::{connect_master, with_client_local_v3_fallback, with_client_v3_auth};
use rusty_grid_cli::handover_follow::{
    reset_client_follow_state_for_testing, with_client_handover_callback,
    with_client_master_addr_source, worker_handover_callback, ClientHandoverCallback,
    ClientHandoverEvent, MasterAddrSource,
};
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::handover::{
    blocking_snapshot_header, format_moved_refusal, is_blocking_snapshot_header,
    moved_snapshot_filename, now_unix_secs, parse_handover_notice, HandoverNotice, HandoverState,
    MovedNotice, SNAPSHOT_MAGIC,
};
use rusty_grid_core::noise_auth::{master_noise_key_path, NodeKeypair};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};
use rusty_grid_core::GridError;
use rusty_grid_master::server::{AuthMode, MemberStore, ServerConfig};
use rusty_grid_master::store::TaskStore;
use rusty_grid_master::{
    MasterServer, ReaperConfig, SchedulerConfig, SignpostConfig, SignpostMode, SignpostServer,
};
use rusty_grid_worker::{
    BackoffConfig, ExponentialBackoff, MasterHandoverCallback, MasterHandoverEvent, WorkerClient,
    WorkerConfig,
};
use tokio::sync::watch;

fn test_secret(byte: u8) -> ClusterSecret {
    ClusterSecret::from_bytes(&[byte; 32]).expect("32-byte test secret")
}

fn oxideswarm_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oxideswarm"))
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).expect("create dst dir");
    for entry in std::fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        if name == "store.lock" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if from.is_dir() {
            copy_dir_recursive(&from, &to);
        } else {
            std::fs::copy(&from, &to).expect("copy file");
        }
    }
}

fn sleep_and_count_task_secs(marker_file: &std::path::Path, sleep_secs: u64) -> Task {
    #[cfg(unix)]
    let spec = TaskSpec::new_shell_script(format!(
        "echo start >> '{}'\nsleep {sleep_secs}\necho moved-once\n",
        marker_file.display()
    ));
    #[cfg(windows)]
    let spec = TaskSpec::new_shell_script(format!(
        "echo start>>\"{}\"\r\nping -n {} 127.0.0.1 >nul\r\necho moved-once\r\n",
        marker_file.display(),
        sleep_secs + 1
    ));
    Task::new(spec, TaskRequirements::generic(1, 64))
}

fn sleep_and_count_task(marker_file: &std::path::Path) -> Task {
    sleep_and_count_task_secs(marker_file, 3)
}

#[tokio::test]
async fn hand3_worker_follows_v3_pinned_key_keeps_running_task_and_updates_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_a = tmp.path().join("state-a");
    let state_b = tmp.path().join("state-b");
    let worker_sb = tmp.path().join("worker-sb");
    let marker = tmp.path().join("starts.log");
    let cfg_path = tmp.path().join("oxideswarm.toml");
    std::fs::create_dir_all(&state_a).unwrap();
    std::fs::create_dir_all(&worker_sb).unwrap();

    // Generate shared cluster v3 identity + enrolled worker member.
    let master_kp = NodeKeypair::generate().expect("master kp");
    let worker_kp = NodeKeypair::generate().expect("worker kp");
    let master_pub = *master_kp.public_key();
    let mk_hex = master_pub.to_hex();

    master_kp
        .save_file(&master_noise_key_path(Some(&state_a)).unwrap(), true)
        .expect("save master_noise.key");
    let members_a = MemberStore::load_from_dir(Some(&state_a)).expect("load members");
    let invite = members_a
        .create_invite(
            vec![
                rusty_grid_master::server::MemberRole::Worker,
                rusty_grid_master::server::MemberRole::Client,
            ],
            1,
            3600,
            false,
            rusty_grid_master::server::members::AdminCaller::LocalHost,
        )
        .expect("create invite");
    let hh = [0x42u8; 32];
    let proof = rusty_grid_core::noise_auth::compute_enroll_proof(&invite.invite_secret.0, &hh);
    let _ = members_a
        .handle_enroll_request(
            *worker_kp.public_key(),
            &hh,
            &master_pub.fingerprint(),
            "127.0.0.1:0",
            &invite.invite_id,
            &proof,
            "worker-node".to_string(),
            "test".to_string(),
            "test".to_string(),
        )
        .expect("enroll worker+client");

    // 1. Start Master A (v3 members-only, epoch 0, 30 s session-resume hold).
    let master_a = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_a)
            .with_session_resume_hold(Duration::from_secs(30))
            .with_auth_mode(AuthMode::Members)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master A");
    let addr_a = master_a.server_addr();
    let addr_a_str = addr_a.to_string();

    // Write initial config file with p2p_ticket + master_key that must survive the move.
    let initial_toml = format!(
        "[worker]\nmaster = \"{addr_a_str}\"\np2p_ticket = \"node1keepme\"\nmaster_key = \"{mk_hex}\"\n\n\
         [submit]\nmaster = \"{addr_a_str}\"\nmaster_key = \"{mk_hex}\"\n\n\
         [status]\nmaster = \"{addr_a_str}\"\nmaster_key = \"{mk_hex}\"\n"
    );
    std::fs::write(&cfg_path, initial_toml).expect("write initial toml");

    // 2. Start worker with v3 pinned key + combined callback (config persistence + event capture).
    let events: Arc<Mutex<Vec<MasterHandoverEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let cfg_cb = worker_handover_callback(MasterAddrSource::ConfigFile {
        path: cfg_path.clone(),
    });
    let combined_cb = MasterHandoverCallback(Arc::new(move |ev: &MasterHandoverEvent| {
        events_cb.lock().unwrap().push(ev.clone());
        (cfg_cb.0)(ev);
    }));

    let worker_cfg = WorkerConfig::new(addr_a_str.clone())
        .with_v3_auth(worker_kp.clone(), master_pub)
        .with_name("hand3-v3-worker")
        .with_cores(2)
        .with_ram_mb(2048)
        .with_no_battery(true)
        .with_sandbox_base_dir(&worker_sb)
        .with_redirection_portal(false)
        .with_handover_callback(combined_cb);
    let mut worker = WorkerClient::new(worker_cfg);
    let worker_id = worker.worker_id();
    let (stop_tx, stop_rx) = watch::channel(false);
    let worker_handle = tokio::spawn(async move {
        let _ = worker.run(stop_rx).await;
        worker
    });

    // Wait for worker registration on Master A.
    let reg_deadline = Instant::now() + Duration::from_secs(15);
    while master_a.list_workers().await.unwrap().is_empty() {
        assert!(
            Instant::now() < reg_deadline,
            "worker failed to join master A"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 3. Submit a 3 s task and wait until it actually starts running (marker file written).
    let task_id = master_a
        .submit_task(sleep_and_count_task(&marker))
        .await
        .expect("submit task");
    let start_deadline = Instant::now() + Duration::from_secs(15);
    while !marker.exists() {
        assert!(
            Instant::now() < start_deadline,
            "task did not start on worker"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 4. Stop Master A cleanly (like step 4), transfer state to state_b at epoch 1, start Master B,
    //    and bind the signpost on Master A's exact port (Moving -> Moved).
    let _ = master_a.shutdown();
    copy_dir_recursive(&state_a, &state_b);
    HandoverState::active(1, now_unix_secs())
        .save(&state_b)
        .expect("save state_b active epoch 1");

    let master_b = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_b)
            .with_session_resume_hold(Duration::from_secs(30))
            .with_auth_mode(AuthMode::Members)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master B");
    let addr_b_str = master_b.server_addr().to_string();

    // Start signpost on Master A's port in Moving mode first, then commit to Moved.
    let members_signpost = Arc::new(MemberStore::load_from_dir(Some(&state_a)).unwrap());
    let signpost = SignpostServer::spawn(
        SignpostConfig::new(addr_a, SignpostMode::Moving)
            .with_auth_mode(AuthMode::Members)
            .with_master_noise_key(master_kp)
            .with_members(members_signpost),
    )
    .await
    .expect("spawn signpost on old port");

    tokio::time::sleep(Duration::from_millis(600)).await;
    signpost
        .set_mode(SignpostMode::Moved {
            epoch: 1,
            moved_to: vec![addr_b_str.clone()],
        })
        .expect("switch signpost to moved");

    // 5. Task must complete cleanly on Master B with zero reruns (adopted via ResumeSession).
    let result = master_b
        .wait_task(task_id, Some(Duration::from_secs(20)))
        .await
        .expect("task completed on master B");
    assert_eq!(result.exit_code, 0, "stderr={}", result.stderr_str());
    assert!(
        result.stdout_str().contains("moved-once"),
        "stdout={}",
        result.stdout_str()
    );
    let starts = std::fs::read_to_string(&marker)
        .expect("read marker")
        .lines()
        .count();
    assert_eq!(
        starts, 1,
        "running task must complete exactly once across move"
    );

    // 6. Verify signpost tracked the worker, callback fired once, and config updated preserving ticket & key.
    assert!(
        signpost.seen_workers().contains_key(&worker_id),
        "signpost must record worker_id for handover status"
    );
    let recorded = events.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "callback must fire once: {recorded:?}");
    assert_eq!(recorded[0].old_master_addr, addr_a_str);
    assert_eq!(recorded[0].new_master_addr, addr_b_str);
    assert_eq!(recorded[0].epoch, 1);

    let updated_toml = std::fs::read_to_string(&cfg_path).expect("read updated toml");
    assert!(
        updated_toml.contains(&format!("master = \"{addr_b_str}\"")),
        "config must point to new master: {updated_toml}"
    );
    assert!(
        !updated_toml.contains(&addr_a_str),
        "old master address must be replaced: {updated_toml}"
    );
    assert!(
        updated_toml.contains("p2p_ticket = \"node1keepme\""),
        "p2p_ticket must stay intact: {updated_toml}"
    );
    assert!(
        updated_toml.contains(&format!("master_key = \"{mk_hex}\"")),
        "master_key must stay intact: {updated_toml}"
    );

    // 7. Also verify a CLI client with v3 pinned key + CliFlag source follows without editing config.
    reset_client_follow_state_for_testing();
    let client_events: Arc<Mutex<Vec<ClientHandoverEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let client_events_cb = Arc::clone(&client_events);
    let mut client_transport = with_client_v3_auth(
        Some((worker_kp, master_pub)),
        with_client_master_addr_source(
            MasterAddrSource::CliFlag,
            with_client_handover_callback(
                Some(ClientHandoverCallback(Arc::new(move |ev| {
                    client_events_cb.lock().unwrap().push(ev.clone());
                }))),
                connect_master(&addr_a_str, None),
            ),
        ),
    )
    .await
    .expect("v3 client follows signpost to master B");
    client_transport
        .send_msg(&ClientMessage::ClusterStatus)
        .await
        .expect("send status");
    let status_resp: ClientResponse = client_transport
        .recv_msg()
        .await
        .expect("recv status")
        .expect("some status");
    assert!(matches!(status_resp, ClientResponse::ClusterStatus { .. }));
    assert_eq!(client_events.lock().unwrap().len(), 1);

    let _ = stop_tx.send(true);
    let stopped_worker = tokio::time::timeout(Duration::from_secs(10), worker_handle)
        .await
        .expect("worker stops")
        .expect("worker join");
    assert_eq!(stopped_worker.highest_seen_master_epoch(), 1);
    assert_eq!(stopped_worker.current_master_addr(), addr_b_str);

    signpost.stop().await;
    let _ = master_b.shutdown();
}

#[tokio::test]
async fn hand3_secret_follow_multi_addr_and_client_config_update() {
    reset_client_follow_state_for_testing();
    let tmp = tempfile::tempdir().expect("tempdir");
    let worker_sb = tmp.path().join("w-sb");
    let cfg_path = tmp.path().join("oxideswarm.toml");
    std::fs::create_dir_all(&worker_sb).unwrap();

    let secret = test_secret(0x42);
    let master_b = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_cluster_secret(secret.clone())
            .with_auth_mode(AuthMode::Secret)
            .with_handover_epoch(2)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master B");
    let addr_b_str = master_b.server_addr().to_string();

    // First candidate is an unbound loopback port; second candidate is Master B.
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap().to_string();
    drop(dead_listener);

    let signpost = SignpostServer::spawn(
        SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 2,
                moved_to: vec![dead_addr.clone(), addr_b_str.clone()],
            },
        )
        .with_auth_mode(AuthMode::Secret)
        .with_cluster_secret(secret.clone()),
    )
    .await
    .expect("spawn signpost");
    let signpost_str = signpost.local_addr().to_string();

    // 1. Worker with cluster secret skips unreachable candidate 0 and registers on Master B.
    let worker_cfg = WorkerConfig::new(signpost_str.clone())
        .with_cluster_secret(secret.clone())
        .with_name("hand3-secret-worker")
        .with_cores(2)
        .with_ram_mb(2048)
        .with_no_battery(true)
        .with_sandbox_base_dir(&worker_sb)
        .with_redirection_portal(false);
    let mut worker = WorkerClient::new(worker_cfg);
    let (stop_tx, stop_rx) = watch::channel(false);
    let worker_handle = tokio::spawn(async move {
        let _ = worker.run(stop_rx).await;
        worker
    });

    let deadline = Instant::now() + Duration::from_secs(15);
    while master_b.list_workers().await.unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "secret worker failed to follow to master B"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 2. Client with cluster secret + ConfigFile source skips candidate 0, connects to Master B,
    //    and updates oxideswarm.toml.
    std::fs::write(
        &cfg_path,
        format!("[worker]\nmaster = \"{signpost_str}\"\n[submit]\nmaster = \"{signpost_str}\"\n[status]\nmaster = \"{signpost_str}\"\n"),
    )
    .unwrap();
    let mut client = with_client_v3_auth(
        None,
        with_client_master_addr_source(
            MasterAddrSource::ConfigFile {
                path: cfg_path.clone(),
            },
            connect_master(&signpost_str, Some(&secret)),
        ),
    )
    .await
    .expect("secret client follows signpost");
    client
        .send_msg(&ClientMessage::ClusterStatus)
        .await
        .unwrap();
    let resp: ClientResponse = client.recv_msg().await.unwrap().unwrap();
    assert!(matches!(resp, ClientResponse::ClusterStatus { .. }));
    let updated = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        updated.contains(&format!("master = \"{addr_b_str}\"")),
        "{updated}"
    );

    let _ = stop_tx.send(true);
    let w = tokio::time::timeout(Duration::from_secs(10), worker_handle)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(w.highest_seen_master_epoch(), 2);
    signpost.stop().await;
    let _ = master_b.shutdown();
}

#[tokio::test]
async fn hand3_refuses_open_cluster_lower_epoch_other_key_and_signpost_loop() {
    reset_client_follow_state_for_testing();
    let tmp = tempfile::tempdir().expect("tempdir");

    // --- 1. Open loopback cluster: NEVER follow (D6 rule 1) ---
    let open_target = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_auth_mode(AuthMode::Secret)
            .with_handover_epoch(3)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn open target");
    let open_signpost = SignpostServer::spawn(
        SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 3,
                moved_to: vec![open_target.server_addr().to_string()],
            },
        )
        .with_auth_mode(AuthMode::Secret),
    )
    .await
    .expect("spawn open signpost");
    let open_sp_addr = open_signpost.local_addr().to_string();

    let open_client_err = with_client_v3_auth(None, connect_master(&open_sp_addr, None))
        .await
        .err()
        .expect("expected open signpost refusal");
    assert!(
        matches!(open_client_err, GridError::ConnectionFailed(ref m) if m.contains("This master moved to")),
        "open client must refuse to follow and print signpost text, got: {open_client_err}"
    );

    let open_cb_hits = Arc::new(Mutex::new(0usize));
    let open_cb_hits_c = Arc::clone(&open_cb_hits);
    let mut open_worker = WorkerClient::new(
        WorkerConfig::new(open_sp_addr.clone())
            .with_name("open-w")
            .with_cores(1)
            .with_ram_mb(512)
            .with_no_battery(true)
            .with_sandbox_base_dir(tmp.path().join("open-sb"))
            .with_redirection_portal(false)
            .with_handover_callback(MasterHandoverCallback(Arc::new(move |_| {
                *open_cb_hits_c.lock().unwrap() += 1;
            }))),
    );
    let (open_stop_tx, open_stop_rx) = watch::channel(false);
    let open_wh = tokio::spawn(async move {
        let _ = open_worker.run(open_stop_rx).await;
        open_worker
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        open_target.list_workers().await.unwrap().is_empty(),
        "unauthenticated worker must NEVER follow redirect to open target"
    );
    let _ = open_stop_tx.send(true);
    let open_w = tokio::time::timeout(Duration::from_secs(5), open_wh)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open_w.current_master_addr(), open_sp_addr);
    assert_eq!(*open_cb_hits.lock().unwrap(), 0);
    open_signpost.stop().await;
    let _ = open_target.shutdown();

    // --- 2. Lower epoch: worker that saw epoch 3 refuses active master at epoch 1 (D5) ---
    let secret_ep = test_secret(0x11);
    let stale_master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_cluster_secret(secret_ep.clone())
            .with_auth_mode(AuthMode::Secret)
            .with_handover_epoch(1)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn stale master");
    let mut stale_w = WorkerClient::new(
        WorkerConfig::new(stale_master.server_addr().to_string())
            .with_cluster_secret(secret_ep.clone())
            .with_initial_master_epoch(3)
            .with_name("epoch3-w")
            .with_cores(1)
            .with_ram_mb(512)
            .with_no_battery(true)
            .with_sandbox_base_dir(tmp.path().join("stale-sb"))
            .with_redirection_portal(false),
    );
    let (stale_tx, stale_rx) = watch::channel(false);
    let stale_wh = tokio::spawn(async move {
        let _ = stale_w.run(stale_rx).await;
        stale_w
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _ = stale_tx.send(true);
    let stale_w = tokio::time::timeout(Duration::from_secs(5), stale_wh)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stale_w.highest_seen_master_epoch(), 3);
    let _ = stale_master.shutdown();

    // --- 3. Other key / wrong secret: redirect to rogue master refused (D6 rule 3) ---
    let secret_good = test_secret(0x22);
    let secret_rogue = test_secret(0x99);
    let rogue_master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_cluster_secret(secret_rogue)
            .with_auth_mode(AuthMode::Secret)
            .with_handover_epoch(4)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn rogue master");
    let sp_to_rogue = SignpostServer::spawn(
        SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 4,
                moved_to: vec![rogue_master.server_addr().to_string()],
            },
        )
        .with_auth_mode(AuthMode::Secret)
        .with_cluster_secret(secret_good.clone()),
    )
    .await
    .expect("spawn signpost to rogue");
    let sp_rogue_addr = sp_to_rogue.local_addr().to_string();

    let rogue_client_err =
        with_client_v3_auth(None, connect_master(&sp_rogue_addr, Some(&secret_good)))
            .await
            .err()
            .expect("expected auth failure on rogue master");
    assert!(
        matches!(rogue_client_err, GridError::AuthFailed(_)),
        "redirect to wrong-secret master must fail auth, got: {rogue_client_err}"
    );
    assert!(rogue_master.list_workers().await.unwrap().is_empty());

    let rogue_cb_hits = Arc::new(Mutex::new(0usize));
    let rogue_cb_hits_c = Arc::clone(&rogue_cb_hits);
    let mut rogue_w = WorkerClient::new(
        WorkerConfig::new(sp_rogue_addr.clone())
            .with_cluster_secret(secret_good.clone())
            .with_name("good-w")
            .with_cores(1)
            .with_ram_mb(512)
            .with_no_battery(true)
            .with_sandbox_base_dir(tmp.path().join("rogue-sb"))
            .with_redirection_portal(false)
            .with_handover_callback(MasterHandoverCallback(Arc::new(move |_| {
                *rogue_cb_hits_c.lock().unwrap() += 1;
            }))),
    );
    let (r_tx, r_rx) = watch::channel(false);
    let r_wh = tokio::spawn(async move {
        let _ = rogue_w.run(r_rx).await;
        rogue_w
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _ = r_tx.send(true);
    let rogue_w = tokio::time::timeout(Duration::from_secs(5), r_wh)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rogue_w.current_master_addr(), sp_rogue_addr);
    assert_eq!(*rogue_cb_hits.lock().unwrap(), 0);
    assert!(rogue_master.list_workers().await.unwrap().is_empty());
    sp_to_rogue.stop().await;
    let _ = rogue_master.shutdown();

    // --- 4. Loop of two signposts (A -> B -> A): stops cleanly without hanging ---
    let secret_loop = test_secret(0x33);
    let sp_x = SignpostServer::spawn(
        SignpostConfig::new("127.0.0.1:0".parse().unwrap(), SignpostMode::Moving)
            .with_auth_mode(AuthMode::Secret)
            .with_cluster_secret(secret_loop.clone()),
    )
    .await
    .expect("spawn sp_x");
    let sp_y = SignpostServer::spawn(
        SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 2,
                moved_to: vec![sp_x.local_addr().to_string()],
            },
        )
        .with_auth_mode(AuthMode::Secret)
        .with_cluster_secret(secret_loop.clone()),
    )
    .await
    .expect("spawn sp_y");
    sp_x.set_mode(SignpostMode::Moved {
        epoch: 2,
        moved_to: vec![sp_y.local_addr().to_string()],
    })
    .unwrap();

    let loop_res = tokio::time::timeout(
        Duration::from_secs(5),
        with_client_v3_auth(
            None,
            connect_master(&sp_x.local_addr().to_string(), Some(&secret_loop)),
        ),
    )
    .await
    .expect("signpost loop must terminate quickly, not hang");
    assert!(loop_res.is_err(), "signpost loop must fail cleanly");

    sp_x.stop().await;
    sp_y.stop().await;
}

#[tokio::test]
async fn hand3_master_cli_incoming_refusal_moved_signpost_and_blocking_snapshot_header() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let incoming_dir = tmp.path().join("incoming");
    let moved_dir = tmp.path().join("moved");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&incoming_dir).unwrap();
    std::fs::create_dir_all(&moved_dir).unwrap();

    // 1. `oxideswarm master` on `role: incoming` refuses and names `handover take --finish`.
    HandoverState::incoming(2, now_unix_secs())
        .save(&incoming_dir)
        .expect("save incoming");
    let out = Command::new(oxideswarm_bin())
        .args([
            "master",
            "--listen",
            "127.0.0.1:0",
            "--discovery-port",
            "0",
            "--state-dir",
        ])
        .arg(&incoming_dir)
        .env("HOME", &home)
        .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
        .env("RUSTY_GRID_DISABLE_WEB_UI", "1")
        .output()
        .expect("run master on incoming dir");
    assert!(
        !out.status.success(),
        "incoming state dir must refuse to start"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("handover take --finish"),
        "stderr must name handover take --finish: {stderr}"
    );

    // 2. Blocking 0xFFFF_FFFF snapshot header causes TaskStore::open (and older binaries) to refuse.
    std::fs::write(moved_dir.join("snapshot.bin"), blocking_snapshot_header(3))
        .expect("write blocking header");
    let store_err = TaskStore::open(&moved_dir).unwrap_err().to_string();
    assert!(
        store_err.contains("this binary reads versions 1 to 6"),
        "blocking snapshot header must trigger version refusal: {store_err}"
    );

    // 3. `oxideswarm master` on `role: moved` recovers an unblocked snapshot.bin (D5 crash window
    //    between commit steps 2 and 3) and starts the TCP signpost.
    let mut unblocked_snap = vec![0u8; 48];
    unblocked_snap[..8].copy_from_slice(SNAPSHOT_MAGIC);
    unblocked_snap[8..12].copy_from_slice(&6u32.to_le_bytes());
    std::fs::write(moved_dir.join("snapshot.bin"), &unblocked_snap)
        .expect("write unblocked v6 snapshot to simulate step 2->3 crash");
    let secret = test_secret(0x77);
    let secret_file = tmp.path().join("cluster.secret");
    secret.save_file(&secret_file, true).expect("save secret");
    HandoverState::moved(3, vec!["192.0.2.10:8088".into()], now_unix_secs())
        .unwrap()
        .save(&moved_dir)
        .expect("save moved");
    let port_file = tmp.path().join("signpost.port");

    let mut child = Command::new(oxideswarm_bin())
        .args([
            "master",
            "--listen",
            "127.0.0.1:0",
            "--discovery-port",
            "0",
            "--auth",
            "secret",
            "--secret-file",
        ])
        .arg(&secret_file)
        .arg("--state-dir")
        .arg(&moved_dir)
        .arg("--port-file")
        .arg(&port_file)
        .env("HOME", &home)
        .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
        .env("RUSTY_GRID_DISABLE_WEB_UI", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn moved master signpost");

    let deadline = Instant::now() + Duration::from_secs(15);
    let port: u16 = loop {
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            if let Ok(p) = text.trim().parse::<u16>() {
                break p;
            }
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "moved master signpost exited prematurely"
        );
        assert!(Instant::now() < deadline, "signpost port file not written");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // D5 recovery must have written the blocking header and backed up snapshot.moved-3.bin.
    let recovered_snap = std::fs::read(moved_dir.join("snapshot.bin")).expect("read snapshot.bin");
    assert!(
        is_blocking_snapshot_header(&recovered_snap),
        "moved master startup must write blocking 0xFFFF_FFFF header into snapshot.bin"
    );
    assert_eq!(
        std::fs::read(moved_dir.join(moved_snapshot_filename(3))).expect("backup snapshot"),
        unblocked_snap
    );

    // Connect a raw worker handshake and verify exact D6 refusal sentence + 0.5.1 retryability.
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to CLI signpost");
    let mut transport = rusty_grid_core::MessageTransport::new(stream);
    let worker = WorkerClient::new(
        WorkerConfig::new(format!("127.0.0.1:{port}"))
            .with_cluster_secret(secret)
            .with_no_battery(true)
            .with_sandbox_base_dir(tmp.path().join("legacy-sb"))
            .with_redirection_portal(false),
    );
    let hs_err = worker
        .perform_handshake(&mut transport)
        .await
        .expect_err("signpost must refuse Register");
    assert!(
        ExponentialBackoff::is_retryable_error(&hs_err),
        "0.5.1 worker must treat signpost refusal as retryable (stay alive): {hs_err}"
    );
    match hs_err {
        GridError::RegistrationRejected(msg) => {
            assert_eq!(
                msg,
                format_moved_refusal(3, &["192.0.2.10:8088".into()]).unwrap()
            );
            assert_eq!(
                parse_handover_notice(&msg),
                Some(HandoverNotice::Moved(MovedNotice {
                    epoch: 3,
                    to: vec!["192.0.2.10:8088".into()],
                }))
            );
        }
        other => panic!("expected RegistrationRejected, got {other:?}"),
    }

    let _ = child.kill();
    let _ = child.wait();
}

#[tokio::test]
async fn hand3_local_v3_client_refuses_open_master_before_hello_and_follows_real_master() {
    use std::sync::atomic::{AtomicBool, Ordering};

    reset_client_follow_state_for_testing();
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_new = tmp.path().join("state-new");
    std::fs::create_dir_all(&state_new).unwrap();
    let cfg_path = tmp.path().join("oxideswarm.toml");

    // Cluster identity + local-host member enrolled on both signpost and new master.
    let master_kp = NodeKeypair::generate().expect("master kp");
    let local_kp = NodeKeypair::generate().expect("local kp");
    let master_pub = *master_kp.public_key();
    master_kp
        .save_file(&master_noise_key_path(Some(&state_new)).unwrap(), true)
        .expect("save master_noise.key");
    let members_new = MemberStore::load_from_dir(Some(&state_new)).expect("load members");
    members_new
        .ensure_local_host_admin(*local_kp.public_key(), "local-host", true)
        .expect("add local-host member");
    let members_sp = Arc::new(MemberStore::load_from_dir(Some(&state_new)).expect("load sp"));

    // Spy listener that acts like an open server reading a plaintext ClientMessage (must NEVER
    // receive a decoded ClientMessage from a local-v3-only client hopping from a signpost).
    let spy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind spy");
    let spy_addr = spy_listener.local_addr().unwrap().to_string();
    let spy_accepted = Arc::new(AtomicBool::new(false));
    let spy_accepted_flag = Arc::clone(&spy_accepted);
    let spy_received_client_msg = Arc::new(AtomicBool::new(false));
    let spy_flag = Arc::clone(&spy_received_client_msg);
    let spy_task = tokio::spawn(async move {
        if let Ok((stream, _)) = spy_listener.accept().await {
            spy_accepted_flag.store(true, Ordering::SeqCst);
            let mut transport = rusty_grid_core::MessageTransport::new(stream);
            if let Ok(Some(_msg)) = tokio::time::timeout(
                Duration::from_millis(800),
                transport.recv_msg::<ClientMessage>(),
            )
            .await
            .unwrap_or(Ok(None))
            {
                spy_flag.store(true, Ordering::SeqCst);
            }
        }
    });

    // Real open MasterServer (no secret, no members).
    let open_master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_auth_mode(AuthMode::Secret)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn open master");
    let open_addr = open_master.server_addr().to_string();

    // Signpost initially points to [spy_addr, open_addr] at epoch 1.
    let signpost = SignpostServer::spawn(
        SignpostConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SignpostMode::Moved {
                epoch: 1,
                moved_to: vec![spy_addr, open_addr],
            },
        )
        .with_auth_mode(AuthMode::Members)
        .with_master_noise_key(master_kp)
        .with_members(members_sp),
    )
    .await
    .expect("spawn signpost");
    let sp_addr = signpost.local_addr().to_string();

    let initial_cfg = format!("[submit]\nmaster = \"{sp_addr}\"\n");
    std::fs::write(&cfg_path, &initial_cfg).expect("write initial cfg");

    // (a) Local-v3-only client (no pinned v3 auth, no cluster secret): signpost -> open targets
    //     MUST fail before sending Hello, leave config unchanged, and record nothing.
    let events: Arc<Mutex<Vec<ClientHandoverEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_c = Arc::clone(&events);
    let err = with_client_v3_auth(
        None,
        with_client_local_v3_fallback(
            Some((local_kp.clone(), master_pub)),
            with_client_master_addr_source(
                MasterAddrSource::ConfigFile {
                    path: cfg_path.clone(),
                },
                with_client_handover_callback(
                    Some(ClientHandoverCallback(Arc::new(move |ev| {
                        events_c.lock().unwrap().push(ev.clone());
                    }))),
                    connect_master(&sp_addr, None),
                ),
            ),
        ),
    )
    .await
    .err()
    .expect("local-v3-only client MUST refuse open handover targets");
    assert!(
        !matches!(err, GridError::UnexpectedMessage { .. }),
        "unexpected error variant: {err}"
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), spy_task).await;
    assert!(
        spy_accepted.load(Ordering::SeqCst),
        "client must have authenticated with the signpost and attempted the pinned handshake to the candidate"
    );
    assert!(
        !spy_received_client_msg.load(Ordering::SeqCst),
        "no plaintext Hello or ClientMessage may reach an unauthenticated handover target"
    );
    assert!(
        events.lock().unwrap().is_empty(),
        "no handover event may be emitted when targets fail auth"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        initial_cfg,
        "config file must stay unchanged when handover targets fail auth"
    );
    let _ = open_master.shutdown();

    // (b) Same local-v3-only client follows the SAME signpost (still epoch 1, proving nothing was
    //     recorded in step a) to the real new members-only master and succeeds.
    HandoverState::active(1, now_unix_secs())
        .save(&state_new)
        .expect("save state_new active epoch 1");
    let real_master = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_new)
            .with_auth_mode(AuthMode::Members)
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn real new master");
    let real_addr = real_master.server_addr().to_string();
    signpost
        .set_mode(SignpostMode::Moved {
            epoch: 1,
            moved_to: vec![real_addr.clone()],
        })
        .expect("point signpost to real master");

    let events_ok: Arc<Mutex<Vec<ClientHandoverEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_ok_c = Arc::clone(&events_ok);
    let mut transport = with_client_v3_auth(
        None,
        with_client_local_v3_fallback(
            Some((local_kp.clone(), master_pub)),
            with_client_master_addr_source(
                MasterAddrSource::ConfigFile {
                    path: cfg_path.clone(),
                },
                with_client_handover_callback(
                    Some(ClientHandoverCallback(Arc::new(move |ev| {
                        events_ok_c.lock().unwrap().push(ev.clone());
                    }))),
                    connect_master(&sp_addr, None),
                ),
            ),
        ),
    )
    .await
    .expect("local-v3-only client must follow to real members-only new master");

    transport
        .send_msg(&ClientMessage::ClusterStatus)
        .await
        .expect("send status");
    let status: ClientResponse = transport
        .recv_msg()
        .await
        .expect("recv status")
        .expect("some status");
    assert!(matches!(status, ClientResponse::ClusterStatus { .. }));

    {
        let evs = events_ok.lock().unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].new_master_addr, real_addr);
        assert_eq!(evs[0].epoch, 1);
    }
    let updated_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(updated_cfg.contains(&real_addr), "cfg={updated_cfg}");

    // (c) "v2 secret failed, local v3 worked": client carrying a rejected v2 secret still pins
    //     the local v3 identity that authenticated the signpost and follows to the members-only
    //     new master.
    reset_client_follow_state_for_testing();
    let wrong_v2_secret = test_secret(0xee);
    let mut transport_v2_fb = with_client_v3_auth(
        None,
        with_client_local_v3_fallback(
            Some((local_kp, master_pub)),
            connect_master(&sp_addr, Some(&wrong_v2_secret)),
        ),
    )
    .await
    .expect("client whose v2 secret failed and local v3 succeeded must follow with pinned v3");
    transport_v2_fb
        .send_msg(&ClientMessage::ClusterStatus)
        .await
        .expect("send status after v2->v3 fallback hop");
    let status_fb: ClientResponse = transport_v2_fb
        .recv_msg()
        .await
        .expect("recv status")
        .expect("some status");
    assert!(matches!(status_fb, ClientResponse::ClusterStatus { .. }));

    signpost.stop().await;
    let _ = real_master.shutdown();
}

#[tokio::test]
async fn hand3_moving_renews_short_resume_window_and_keeps_running_task_alive() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_a = tmp.path().join("state-a");
    let state_b = tmp.path().join("state-b");
    let worker_sb = tmp.path().join("worker-sb");
    let marker = tmp.path().join("moving-starts.log");
    std::fs::create_dir_all(&state_a).unwrap();
    std::fs::create_dir_all(&worker_sb).unwrap();

    let secret = test_secret(0x5d);
    // Master A negotiates 30s session-resume hold, capped on the worker to a short 2s effective
    // grace window (`effective_resume_grace() == 2s`). The signpost stays in Moving mode for 3.5s
    // (> 2s) so the task only survives if Moving renews `resume_deadline`.
    let master_a = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_a)
            .with_cluster_secret(secret.clone())
            .with_auth_mode(AuthMode::Secret)
            .with_session_resume_hold(Duration::from_secs(30))
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master A");
    let addr_a = master_a.server_addr();

    let mut worker = WorkerClient::new(
        WorkerConfig::new(addr_a.to_string())
            .with_cluster_secret(secret.clone())
            .with_name("hand3-moving-renew-w")
            .with_cores(2)
            .with_ram_mb(2048)
            .with_no_battery(true)
            .with_sandbox_base_dir(&worker_sb)
            .with_redirection_portal(false)
            .with_session_resume_grace_cap(Some(Duration::from_secs(2))),
    );
    worker.set_backoff_config(BackoffConfig {
        initial: Duration::from_millis(200),
        max: Duration::from_millis(300),
        factor: 1.5,
        jitter_ratio: 0.0,
    });
    let (stop_tx, stop_rx) = watch::channel(false);
    let wh = tokio::spawn(async move {
        let _ = worker.run(stop_rx).await;
        worker
    });

    let reg_deadline = Instant::now() + Duration::from_secs(15);
    while master_a.list_workers().await.unwrap().is_empty() {
        assert!(
            Instant::now() < reg_deadline,
            "worker did not join master A"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Start a 5s task and confirm it is executing before Master A stops.
    let task_id = master_a
        .submit_task(sleep_and_count_task_secs(&marker, 5))
        .await
        .expect("submit 5s task");
    let start_deadline = Instant::now() + Duration::from_secs(15);
    while !marker.exists() {
        assert!(Instant::now() < start_deadline, "task did not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let _ = master_a.shutdown();
    copy_dir_recursive(&state_a, &state_b);
    HandoverState::active(1, now_unix_secs())
        .save(&state_b)
        .expect("save state_b epoch 1");

    let master_b = MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_state_dir(&state_b)
            .with_cluster_secret(secret.clone())
            .with_auth_mode(AuthMode::Secret)
            .with_session_resume_hold(Duration::from_secs(30))
            .with_discovery(false)
            .with_web_ui(false),
        SchedulerConfig::default().without_host_cpu_backpressure(),
        ReaperConfig::default(),
    )
    .await
    .expect("spawn master B");
    let addr_b = master_b.server_addr().to_string();

    // Signpost stays in Moving mode for 3.5s (> 2.0s capped worker resume grace).
    let signpost = SignpostServer::spawn(
        SignpostConfig::new(addr_a, SignpostMode::Moving)
            .with_auth_mode(AuthMode::Secret)
            .with_cluster_secret(secret),
    )
    .await
    .expect("spawn moving signpost");
    tokio::time::sleep(Duration::from_millis(3500)).await;

    signpost
        .set_mode(SignpostMode::Moved {
            epoch: 1,
            moved_to: vec![addr_b.clone()],
        })
        .expect("switch signpost to moved");

    let result = master_b
        .wait_task(task_id, Some(Duration::from_secs(20)))
        .await
        .expect("task survived Moving past short resume window and finished on Master B");
    assert_eq!(result.exit_code, 0, "result={result:?}");
    let stdout = String::from_utf8_lossy(result.stdout.as_bytes());
    assert!(stdout.contains("moved-once"), "stdout={stdout}");

    let starts = std::fs::read_to_string(&marker).expect("read marker");
    let start_lines: Vec<&str> = starts.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        start_lines.len(),
        1,
        "task must run exactly once without being killed by the 2s initial resume window: {starts:?}"
    );

    let _ = stop_tx.send(true);
    let finished_w = tokio::time::timeout(Duration::from_secs(10), wh)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished_w.current_master_addr(), addr_b);
    signpost.stop().await;
    let _ = master_b.shutdown();
}
