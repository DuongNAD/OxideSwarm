//! End-to-end tests for Protocol 13 D4 remote pause and resume (`P13-D`, design 0131 D4).
//!
//! Covers:
//! - Authorization matrix across all 6 caller classes (worker, client, non-owner admin, v2 cluster
//!   secret, owner key, and master machine's live key).
//! - Protocol-12 (`v0.5.1`) worker refusal without ever sending `MasterMessage::SetPause`.
//! - Worker confirmation timeout (`"not confirmed"`).
//! - Real `MasterServer` + `WorkerClient` pause/resume matrix: task hand-back, local pause +
//!   remote pause in every order, remote resume leaving local pause/limits intact, local
//!   `worker resume` lifting both and preventing re-application of that `order_id`, survival across
//!   worker restart and master restart via `worker_pauses.json`, and timed expiry on both sides.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::TcpStream;
use tokio::sync::watch;
use uuid::Uuid;

use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::noise_auth::{
    compute_enroll_proof, v3_client_handshake, HandshakePurpose, MemberRole, NodeKeypair, PublicKey,
};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, MasterMessage, MessageTransport,
    ProtocolCapabilities, WireCodec, WorkerMessage, PROTOCOL_VERSION_CURRENT,
};
use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::server::{AuthMode, MasterHandle, MasterServer, MemberStore, ServerConfig};
use rusty_grid_master::{SchedulerConfig, WORKER_PAUSES_FILE};
use rusty_grid_worker::{WorkerClient, WorkerConfig};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn enroll_member(
    members: &MemberStore,
    kp: &NodeKeypair,
    name: &str,
    roles: Vec<MemberRole>,
    seed: u8,
) {
    let require_approval = roles.contains(&MemberRole::Admin);
    let inv = members
        .create_invite(roles, 1, 3600, require_approval)
        .unwrap();
    let hash = [seed; 32];
    let proof = compute_enroll_proof(&inv.invite_secret.0, &hash);
    let outcome = members
        .handle_enroll_request(
            *kp.public_key(),
            &hash,
            "1111-2222-3333-4444",
            "127.0.0.1:50000",
            &inv.invite_id,
            &proof,
            name.to_string(),
            "linux".to_string(),
            "x86_64".to_string(),
        )
        .unwrap();
    if let rusty_grid_master::server::members::EnrollOutcome::Pending { pending_id, .. } = outcome {
        let code = rusty_grid_core::noise_auth::derive_pairing_code(&hash);
        let _ = members.approve_pending(&pending_id, code.as_str()).unwrap();
    }
}

async fn spawn_p13_master(
    dir: &Path,
    master_kp: NodeKeypair,
    members: MemberStore,
    auth_mode: AuthMode,
    cluster_secret: Option<ClusterSecret>,
    confirm_timeout: Duration,
) -> MasterHandle {
    let mut cfg = ServerConfig::default()
        .with_state_dir(dir.to_path_buf())
        .with_auth_mode(auth_mode)
        .with_ephemeral_key(false)
        .with_master_noise_key(master_kp)
        .with_members(members)
        .with_remote_pause_confirm_timeout(confirm_timeout);
    cfg.cluster_secret = cluster_secret;
    cfg.bind_addr = "127.0.0.1:0".parse().unwrap();
    cfg.enable_discovery = false;
    cfg.enable_web_ui = false;
    cfg.enable_p2p = false;
    let sched_cfg = SchedulerConfig {
        tick_interval: Duration::from_millis(25),
        ..Default::default()
    };
    MasterServer::spawn_with_config(
        cfg,
        sched_cfg,
        ReaperConfig::default().with_scan_interval(Duration::from_millis(100)),
    )
    .await
    .expect("spawn P13 MasterServer")
}

async fn send_v3_client_msg(
    addr: std::net::SocketAddr,
    client_kp: &NodeKeypair,
    master_pub: &PublicKey,
    msg: &ClientMessage,
) -> ClientResponse {
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let session_key = v3_client_handshake(
        &mut transport,
        client_kp,
        master_pub,
        HandshakePurpose::Member,
    )
    .await
    .unwrap();
    transport.enable_encryption(&session_key, EndpointRole::Client);
    transport.send_msg(&ClientMessage::Hello).await.unwrap();
    let hello = transport
        .recv_msg::<ClientResponse>()
        .await
        .unwrap()
        .expect("Hello reply");
    assert!(matches!(hello, ClientResponse::Hello { .. }));
    transport.send_msg(msg).await.unwrap();
    transport
        .recv_msg::<ClientResponse>()
        .await
        .unwrap()
        .expect("client response")
}

async fn send_v2_client_msg(
    addr: std::net::SocketAddr,
    secret: &ClusterSecret,
    msg: &ClientMessage,
) -> ClientResponse {
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let session_key = client_handshake(&mut transport, secret).await.unwrap();
    transport.enable_encryption(&session_key, EndpointRole::Client);
    transport.send_msg(&ClientMessage::Hello).await.unwrap();
    let hello = transport
        .recv_msg::<ClientResponse>()
        .await
        .unwrap()
        .expect("Hello reply");
    assert!(matches!(hello, ClientResponse::Hello { .. }));
    transport.send_msg(msg).await.unwrap();
    transport
        .recv_msg::<ClientResponse>()
        .await
        .unwrap()
        .expect("v2 client response")
}

async fn connect_raw_v3_worker(
    addr: std::net::SocketAddr,
    worker_kp: &NodeKeypair,
    master_pub: &PublicKey,
    worker_id: Uuid,
    name: &str,
    protocol_version: u32,
    features: ProtocolCapabilities,
) -> MessageTransport<TcpStream> {
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let session_key = v3_client_handshake(
        &mut transport,
        worker_kp,
        master_pub,
        HandshakePurpose::Member,
    )
    .await
    .unwrap();
    transport.enable_encryption(&session_key, EndpointRole::Client);
    let caps = WorkerCapabilities::new(name, 4, 4096, false, false, None);
    transport
        .send_msg(&WorkerMessage::Register {
            worker_id,
            capabilities: caps,
            protocol_version,
            features,
        })
        .await
        .unwrap();
    let ack = transport
        .recv_msg::<MasterMessage>()
        .await
        .unwrap()
        .expect("RegisterAck");
    match ack {
        MasterMessage::RegisterAck { accepted: true, .. } => {}
        other => panic!("expected accepted RegisterAck, got {other:?}"),
    }
    transport
}

async fn wait_for_condition<F, Fut>(mut check: F, desc: &str)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {desc}");
}

#[tokio::test]
async fn p13d_caller_authorization_matrix_v12_worker_refusal_and_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let host_kp = NodeKeypair::generate().unwrap();
    let owner_kp = NodeKeypair::generate().unwrap();
    let other_admin_kp = NodeKeypair::generate().unwrap();
    let client_kp = NodeKeypair::generate().unwrap();
    let worker_kp = NodeKeypair::generate().unwrap();
    let secret = ClusterSecret::generate().unwrap();

    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*host_kp.public_key(), "master-host", true)
        .unwrap();
    enroll_member(
        &members,
        &owner_kp,
        "owner-phone",
        vec![MemberRole::Admin],
        1,
    );
    members.set_owner_key(*owner_kp.public_key()).unwrap();
    enroll_member(
        &members,
        &other_admin_kp,
        "other-admin",
        vec![MemberRole::Admin],
        2,
    );
    enroll_member(
        &members,
        &client_kp,
        "regular-client",
        vec![MemberRole::Client],
        3,
    );
    enroll_member(
        &members,
        &worker_kp,
        "worker-node",
        vec![MemberRole::Worker],
        4,
    );

    let master = spawn_p13_master(
        dir.path(),
        master_kp,
        members,
        AuthMode::Both,
        Some(secret.clone()),
        Duration::from_millis(150),
    )
    .await;
    let addr = master.server_addr();

    // 1. Connect a protocol-12 (v0.5.1) worker WITHOUT REMOTE_PAUSE.
    let v12_wid = Uuid::new_v4();
    let mut v12_features = ProtocolCapabilities::all_supported();
    v12_features.remove(ProtocolCapabilities::REMOTE_PAUSE);
    let mut v12_worker = connect_raw_v3_worker(
        addr,
        &worker_kp,
        &master_pub,
        v12_wid,
        "v12-box",
        12,
        v12_features,
    )
    .await;

    // 2. Connect a protocol-13 worker WITH REMOTE_PAUSE that answers PauseState when asked.
    let v13_wid = Uuid::new_v4();
    let mut v13_worker = connect_raw_v3_worker(
        addr,
        &worker_kp,
        &master_pub,
        v13_wid,
        "v13-box",
        PROTOCOL_VERSION_CURRENT,
        ProtocolCapabilities::all_supported(),
    )
    .await;

    // 3. Who may what: worker, client, non-owner admin, and v2 cluster secret MUST be refused.
    let req_v13 = ClientMessage::SetWorkerPause {
        worker_id: v13_wid,
        pause: true,
        until_epoch_ms: None,
        reason: Some("unauthorized check".into()),
    };
    for (label, kp) in [
        ("worker member", &worker_kp),
        ("client member", &client_kp),
        ("non-owner admin", &other_admin_kp),
    ] {
        let resp = send_v3_client_msg(addr, kp, &master_pub, &req_v13).await;
        match resp {
            ClientResponse::Error { message } => {
                assert!(
                    message.to_lowercase().contains("owner"),
                    "{label}: expected owner refusal, got: {message}"
                );
            }
            other => panic!("{label} must be refused, got {other:?}"),
        }
    }
    let v2_resp = send_v2_client_msg(addr, &secret, &req_v13).await;
    assert!(
        matches!(v2_resp, ClientResponse::Error { .. }),
        "v2 cluster-secret caller must be refused, got {v2_resp:?}"
    );

    // 4. v12 worker is refused clearly and NEVER receives MasterMessage::SetPause.
    let v12_req = ClientMessage::SetWorkerPause {
        worker_id: v12_wid,
        pause: true,
        until_epoch_ms: None,
        reason: None,
    };
    let v12_resp = send_v3_client_msg(addr, &owner_kp, &master_pub, &v12_req).await;
    match v12_resp {
        ClientResponse::Error { message } => {
            assert!(
                message.contains("update") && message.contains("12"),
                "expected clear v12 upgrade message, got: {message}"
            );
        }
        other => panic!("expected Error for v12 worker, got {other:?}"),
    }
    // Verify v12 worker received no SetPause and stays alive for Heartbeat -> HeartbeatAck.
    v12_worker
        .send_msg(&WorkerMessage::Heartbeat {
            worker_id: v12_wid,
            timestamp: 42,
            active_tasks: 0,
            cpu_usage_pct: 1.0,
            ram_available_mb: 1024,
        })
        .await
        .unwrap();
    let v12_reply = v12_worker
        .recv_msg::<MasterMessage>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v12_reply, MasterMessage::HeartbeatAck { timestamp: 42 });

    // 5. Silent v13 worker triggers confirmation timeout -> "not confirmed".
    let timeout_resp = send_v3_client_msg(addr, &owner_kp, &master_pub, &req_v13).await;
    match timeout_resp {
        ClientResponse::WorkerPauseResult {
            worker_id,
            confirmed,
            message,
            ..
        } => {
            assert_eq!(worker_id, v13_wid);
            assert!(!confirmed);
            assert_eq!(message, "not confirmed");
        }
        other => panic!("expected unconfirmed WorkerPauseResult, got {other:?}"),
    }
    // Drain the SetPause frame the silent worker ignored.
    let sent_directive = v13_worker
        .recv_msg::<MasterMessage>()
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        sent_directive,
        MasterMessage::SetPause { pause: true, .. }
    ));

    // 6. Both owner key AND master machine's live key succeed when worker confirms PauseState.
    let responder_task = tokio::spawn(async move {
        for _ in 0..2 {
            let msg = v13_worker
                .recv_msg::<MasterMessage>()
                .await
                .unwrap()
                .unwrap();
            if let MasterMessage::SetPause {
                order_id, pause, ..
            } = msg
            {
                v13_worker
                    .send_msg(&WorkerMessage::PauseState {
                        worker_id: v13_wid,
                        order_id,
                        paused: pause,
                    })
                    .await
                    .unwrap();
            } else {
                panic!("unexpected message: {msg:?}");
            }
        }
    });

    // Master machine's own key pauses v13_wid.
    let host_pause = send_v3_client_msg(addr, &host_kp, &master_pub, &req_v13).await;
    assert!(matches!(
        host_pause,
        ClientResponse::WorkerPauseResult {
            confirmed: true,
            paused: true,
            ..
        }
    ));

    // Owner key resumes v13_wid.
    let owner_resume = send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id: v13_wid,
            pause: false,
            until_epoch_ms: None,
            reason: None,
        },
    )
    .await;
    assert!(matches!(
        owner_resume,
        ClientResponse::WorkerPauseResult {
            confirmed: true,
            paused: false,
            ..
        }
    ));

    responder_task.await.unwrap();
    let _ = master.shutdown();
}

#[tokio::test]
async fn p13d_real_worker_local_remote_precedence_handback_restarts_and_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let owner_kp = NodeKeypair::generate().unwrap();
    let worker_kp = NodeKeypair::generate().unwrap();

    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*owner_kp.public_key(), "owner-phone", true)
        .unwrap();
    members.set_owner_key(*owner_kp.public_key()).unwrap();
    enroll_member(
        &members,
        &worker_kp,
        "lab-worker",
        vec![MemberRole::Worker],
        7,
    );

    let master = spawn_p13_master(
        dir.path(),
        master_kp.clone(),
        members,
        AuthMode::Members,
        None,
        Duration::from_secs(5),
    )
    .await;
    let addr = master.server_addr();

    let worker_id = Uuid::new_v4();
    let make_worker_cfg = |master_addr: std::net::SocketAddr| {
        let mut cfg =
            WorkerConfig::new(master_addr.to_string()).with_v3_auth(worker_kp.clone(), master_pub);
        cfg.worker_id = Some(worker_id);
        cfg.name = Some("lab-worker".into());
        cfg
    };

    let (w_shutdown_tx, w_shutdown_rx) = watch::channel(false);
    let mut worker = WorkerClient::new(make_worker_cfg(addr));
    let control = worker.control_handle();
    let worker_task = tokio::spawn(async move {
        let _ = worker.run(w_shutdown_rx).await;
    });

    wait_for_condition(
        || async {
            master
                .registry()
                .get_connected_worker_remote_pause_info(&worker_id)
                .await
                .is_some()
        },
        "worker registration",
    )
    .await;

    // 1. Running task is handed back on remote pause; new tasks wait until resumed.
    let long_task = Task::new(
        TaskSpec::BuiltinTest {
            test_name: "sleep_spin".into(),
            iterations: 0,
            duration_ms: 30_000,
            should_fail: false,
            require_gpu: false,
        },
        TaskRequirements::default(),
    );
    let long_id = long_task.id;
    master.queue().submit(long_task).await.unwrap();
    master.scheduler_notify().notify_one();
    wait_for_condition(
        || async {
            master
                .queue()
                .get_task(&long_id)
                .await
                .is_some_and(|t| t.state == rusty_grid_master::TaskState::Running)
        },
        "long task running on worker",
    )
    .await;

    let pause_resp = send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: true,
            until_epoch_ms: None,
            reason: Some("owner quiet hours".into()),
        },
    )
    .await;
    let first_order_id = match pause_resp {
        ClientResponse::WorkerPauseResult {
            order_id,
            paused: true,
            confirmed: true,
            ..
        } => order_id,
        other => panic!("expected confirmed remote pause, got {other:?}"),
    };
    assert!(control.is_remotely_paused());
    assert!(!control.is_locally_paused());
    assert!(dir.path().join(WORKER_PAUSES_FILE).is_file());

    // Running task is handed back cleanly (requeued, no longer running).
    wait_for_condition(
        || async {
            master
                .queue()
                .get_task(&long_id)
                .await
                .is_some_and(|t| t.state != rusty_grid_master::TaskState::Running)
        },
        "running task handed back on remote pause",
    )
    .await;
    let _ = master.queue().cancel_task(&long_id, None).await;

    // 2. Local pause + remote pause -> remote resume lifts ONLY remote order; local pause stays!
    control.pause(None, Some("local gaming".into())).unwrap();
    assert!(control.is_locally_paused());
    assert!(control.is_remotely_paused());

    let remote_resume_while_local = send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: false,
            until_epoch_ms: None,
            reason: None,
        },
    )
    .await;
    match remote_resume_while_local {
        ClientResponse::WorkerPauseResult {
            paused: true,
            confirmed: true,
            message,
            ..
        } => assert!(message.to_lowercase().contains("local")),
        other => panic!("expected paused=true (local pause remains), got {other:?}"),
    }
    assert!(control.is_locally_paused());
    assert!(!control.is_remotely_paused());

    // Reverse order: local pause ALREADY active -> remote pause -> remote resume still keeps local!
    let remote_pause_over_local = send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: true,
            until_epoch_ms: None,
            reason: Some("stacked remote".into()),
        },
    )
    .await;
    let stacked_order_id = match remote_pause_over_local {
        ClientResponse::WorkerPauseResult {
            order_id,
            paused: true,
            confirmed: true,
            ..
        } => order_id,
        other => panic!("expected confirmed stacked pause, got {other:?}"),
    };
    assert!(stacked_order_id > first_order_id);
    assert!(control.is_locally_paused() && control.is_remotely_paused());

    let remote_resume_again = send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: false,
            until_epoch_ms: None,
            reason: None,
        },
    )
    .await;
    assert!(matches!(
        remote_resume_again,
        ClientResponse::WorkerPauseResult {
            paused: true,
            confirmed: true,
            ..
        }
    ));
    assert!(control.is_locally_paused() && !control.is_remotely_paused());

    // 3. Local `worker resume` lifts BOTH local & remote pause, clears master order, and that
    //    exact `order_id` is never accepted again.
    let order_to_override = match send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: true,
            until_epoch_ms: None,
            reason: Some("override me locally".into()),
        },
    )
    .await
    {
        ClientResponse::WorkerPauseResult {
            order_id,
            confirmed: true,
            ..
        } => order_id,
        other => panic!("expected confirmed remote pause, got {other:?}"),
    };
    assert!(master.worker_pauses().has_active_order(worker_id));

    // Local person runs `worker resume` -> lifts both local and remote!
    control.resume();
    assert!(!control.is_locally_paused());
    assert!(!control.is_remotely_paused());
    assert!(
        !control.apply_remote_pause(order_to_override, true, None, None),
        "locally cleared order_id must never be re-applied"
    );
    wait_for_condition(
        || async { !master.worker_pauses().has_active_order(worker_id) },
        "master clears locally-overridden remote pause order",
    )
    .await;

    // Local limits (`held`) stay independent of remote pause/resume.
    control.set_held(true, Some("on battery".into()), false);
    let _ = send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: true,
            until_epoch_ms: None,
            reason: None,
        },
    )
    .await;
    let _ = send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: false,
            until_epoch_ms: None,
            reason: None,
        },
    )
    .await;
    assert!(!control.is_remotely_paused());
    assert!(
        control.is_paused_or_held(),
        "remote resume must not lift local limits hold"
    );
    control.set_held(false, None, false);

    // 4. Persisted remote pause survives WORKER restart AND MASTER restart!
    let persisted_order_id = match send_v3_client_msg(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: true,
            until_epoch_ms: None,
            reason: Some("survive restarts".into()),
        },
    )
    .await
    {
        ClientResponse::WorkerPauseResult {
            order_id,
            confirmed: true,
            paused: true,
            ..
        } => order_id,
        other => panic!("expected confirmed remote pause before restarts, got {other:?}"),
    };

    // Stop worker #1 and spawn fresh worker #2 -> master replays SetPause on register.
    let _ = w_shutdown_tx.send(true);
    let _ = worker_task.await;

    let (w2_shutdown_tx, w2_shutdown_rx) = watch::channel(false);
    let mut worker2 = WorkerClient::new(make_worker_cfg(addr));
    let control2 = worker2.control_handle();
    let worker2_task = tokio::spawn(async move {
        let _ = worker2.run(w2_shutdown_rx).await;
    });
    wait_for_condition(
        || async { control2.is_remotely_paused() },
        "restarted worker receives replayed remote pause",
    )
    .await;

    // Stop worker #2 and master #1, then start master #2 on the SAME state_dir.
    let _ = w2_shutdown_tx.send(true);
    let _ = worker2_task.await;
    let _ = master.shutdown();

    let members2 = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    let master2 = spawn_p13_master(
        dir.path(),
        master_kp,
        members2,
        AuthMode::Members,
        None,
        Duration::from_secs(5),
    )
    .await;
    let addr2 = master2.server_addr();
    assert_eq!(
        master2
            .worker_pauses()
            .active_order_for_worker(worker_id)
            .map(|o| o.order_id),
        Some(persisted_order_id),
        "restarted master must reload open order from worker_pauses.json"
    );

    let (w3_shutdown_tx, w3_shutdown_rx) = watch::channel(false);
    let mut worker3 = WorkerClient::new(make_worker_cfg(addr2));
    let control3 = worker3.control_handle();
    let worker3_task = tokio::spawn(async move {
        let _ = worker3.run(w3_shutdown_rx).await;
    });
    wait_for_condition(
        || async { control3.is_remotely_paused() },
        "worker receives replayed remote pause after master restart",
    )
    .await;

    // 5. Timed expiry ends automatically on both sides (and past timestamps are refused).
    let past_resp = send_v3_client_msg(
        addr2,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: true,
            until_epoch_ms: Some(1),
            reason: None,
        },
    )
    .await;
    assert!(matches!(past_resp, ClientResponse::Error { .. }));

    let timed_resp = send_v3_client_msg(
        addr2,
        &owner_kp,
        &master_pub,
        &ClientMessage::SetWorkerPause {
            worker_id,
            pause: true,
            until_epoch_ms: Some(now_ms() + 300),
            reason: Some("short timed pause".into()),
        },
    )
    .await;
    assert!(matches!(
        timed_resp,
        ClientResponse::WorkerPauseResult {
            confirmed: true,
            paused: true,
            ..
        }
    ));

    wait_for_condition(
        || async {
            !control3.is_remotely_paused() && !master2.worker_pauses().has_active_order(worker_id)
        },
        "timed remote pause expires automatically on both worker and master",
    )
    .await;

    // Confirm worker executes a real task cleanly once timed pause expires.
    let probe_task = Task::new(
        TaskSpec::BuiltinTest {
            test_name: "sleep_spin".into(),
            iterations: 10,
            duration_ms: 10,
            should_fail: false,
            require_gpu: false,
        },
        TaskRequirements::default(),
    );
    let probe_id = probe_task.id;
    master2.queue().submit(probe_task).await.unwrap();
    master2.scheduler_notify().notify_one();
    wait_for_condition(
        || async {
            master2
                .queue()
                .get_task(&probe_id)
                .await
                .is_some_and(|t| t.state == rusty_grid_master::TaskState::Completed)
        },
        "probe task completes after timed pause expires",
    )
    .await;

    let _ = w3_shutdown_tx.send(true);
    let _ = worker3_task.await;
    let _ = master2.shutdown();
}
