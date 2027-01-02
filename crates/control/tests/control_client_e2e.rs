//! End-to-end tests of `rusty_grid_control` (design 0130 CT2) against real `MasterServer` and
//! `SignpostServer` instances.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Notify};
use uuid::Uuid;

use rusty_grid_control::connect::set_client_p2p_minimal_preset_for_testing;
use rusty_grid_control::{
    enroll_with_invite, generate_device_keypair, parse_invite_token,
    reset_client_follow_state_for_testing, ClientHandoverCallback, ConnectionKind, ControlClient,
    ControlErrorKind, ControlTarget, InviteToken, DEFAULT_LAN_HEAD_START,
};
use rusty_grid_core::error::GridError;
use rusty_grid_core::noise_auth::{
    compute_enroll_proof, v3_server_handshake, MemberEntry, MemberRole, NodeKeypair,
};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, MessageTransport, PROTOCOL_VERSION_MIN_COMPATIBLE,
};
use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::server::{AuthMode, MasterServer, MemberStore, ServerConfig};
use rusty_grid_master::{SchedulerConfig, SignpostConfig, SignpostMode, SignpostServer};

async fn spawn_v3_master(
    dir: &std::path::Path,
    master_kp: NodeKeypair,
    members: MemberStore,
    enable_p2p: bool,
) -> rusty_grid_master::server::MasterHandle {
    let mut cfg = ServerConfig::default()
        .with_state_dir(dir.to_path_buf())
        .with_auth_mode(AuthMode::Members)
        .with_ephemeral_key(false)
        .with_master_noise_key(master_kp)
        .with_members(members);
    cfg.bind_addr = "127.0.0.1:0".parse().unwrap();
    cfg.enable_discovery = false;
    cfg.enable_web_ui = false;
    if enable_p2p {
        cfg = cfg.with_p2p(true).with_p2p_minimal_preset(true);
    } else {
        cfg.enable_p2p = false;
    }
    MasterServer::spawn_with_config(cfg, SchedulerConfig::default(), ReaperConfig::default())
        .await
        .expect("spawn real MasterServer")
}

#[tokio::test]
async fn ct2_full_d4_operations_and_d5_enroll_against_real_master() {
    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();
    let worker_member_kp = NodeKeypair::generate().unwrap();

    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "owner-phone", true)
        .unwrap();
    // Seed a worker-only member so we can verify role enforcement too.
    let seed_inv = members
        .create_invite(
            vec![MemberRole::Worker],
            1,
            3600,
            false,
            rusty_grid_master::server::members::AdminCaller::LocalHost,
        )
        .unwrap();
    let seed_hash = [0x11u8; 32];
    let seed_proof = compute_enroll_proof(&seed_inv.invite_secret.0, &seed_hash);
    members
        .handle_enroll_request(
            *worker_member_kp.public_key(),
            &seed_hash,
            "1111-2222-3333-4444",
            "127.0.0.1:50000",
            &seed_inv.invite_id,
            &seed_proof,
            "spare-worker".into(),
            "linux".into(),
            "x86_64".into(),
        )
        .unwrap();
    let claimed_wid = Uuid::new_v4();
    members
        .claim_worker_id(claimed_wid, &worker_member_kp.member_id())
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp, members, false).await;
    let addr = master.server_addr().to_string();

    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(addr.clone()),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp.clone(),
    )
    .unwrap();

    // 1. ClusterStatus & ListWorkers
    let status = client.cluster_status().await.unwrap();
    assert_eq!(status.meta.via, ConnectionKind::Lan);
    assert_eq!(status.data.total_tasks, 0);
    assert!(status.data.workers.is_empty());

    let workers = client.list_workers().await.unwrap();
    assert!(workers.data.is_empty());

    // 2. CancelTask (kept in library per design 0130 D4): enqueue a pending task directly, then
    //    cancel it via ControlClient.
    let queued_task = Task::new(
        TaskSpec::ShellScript {
            script: "echo hold".into(),
            interpreter: None,
            env: Default::default(),
        },
        TaskRequirements::default(),
    );
    let queued_id = queued_task.id;
    master.queue().submit(queued_task).await.unwrap();
    let cancelled = client.cancel_task(*queued_id.as_uuid()).await.unwrap();
    assert!(cancelled.data.cancelled);
    assert_eq!(cancelled.data.task_id, queued_id.to_string());

    // 3. CreateInvite -> parse_invite_token -> ListInvites -> D5 enroll_with_invite ->
    //    ListPendingEnrollments -> ApproveEnrollment -> ListMembers -> Rename -> Revoke ->
    //    RevokeInvite -> ReleaseWorkerId.
    let created = client
        .create_invite(vec![MemberRole::Client], 2, 3600, true)
        .await
        .unwrap();
    assert!(created.data.invite_token.starts_with("oxs1-invite:"));
    let preview = parse_invite_token(&created.data.invite_token).unwrap();
    assert_eq!(preview.invite_id, created.data.invite_id);
    assert_eq!(preview.master_key_hex, master_pub.to_hex());
    assert!(!preview.expired);
    assert!(preview.require_approval);
    let parsed_full = InviteToken::decode(&created.data.invite_token).unwrap();
    assert_eq!(parsed_full.master.as_deref(), Some(addr.as_str()));

    let invites = client.list_invites().await.unwrap();
    assert!(invites
        .data
        .iter()
        .any(|i| i.invite_id == created.data.invite_id && !i.revoked));

    // Start a real D5 enrollment for a joining laptop, receive its 6-digit pairing code via
    // callback, list pending requests on the phone, and approve it!
    let laptop_gen = generate_device_keypair().unwrap();
    let laptop_kp = NodeKeypair::from_private_bytes(*laptop_gen.private_bytes).unwrap();
    let (pending_tx, pending_rx) = tokio::sync::oneshot::channel();
    let invite_str = created.data.invite_token.clone();
    let enroll_task = tokio::spawn(async move {
        enroll_with_invite(
            &invite_str,
            &laptop_kp,
            "my-laptop",
            "macos",
            "aarch64",
            None,
            None,
            move |info| {
                let _ = pending_tx.send(info);
            },
        )
        .await
    });

    let prompt = tokio::time::timeout(Duration::from_secs(5), pending_rx)
        .await
        .expect("timed out waiting for EnrollPending")
        .expect("pending sender dropped");
    assert_eq!(prompt.pairing_code.len(), 6);
    assert_eq!(prompt.master_fingerprint, master_pub.fingerprint());

    let pending_list = client.list_pending_enrollments().await.unwrap();
    assert_eq!(pending_list.data.len(), 1);
    assert_eq!(pending_list.data[0].pending_id, prompt.pending_id);
    assert_eq!(pending_list.data[0].name, "my-laptop");

    // Wrong 6-digit code is rejected cleanly by the master without consuming the request.
    let bad_code = if prompt.pairing_code == "000000" {
        "111111"
    } else {
        "000000"
    };
    assert!(client
        .approve_enrollment(&prompt.pending_id, bad_code, None)
        .await
        .is_err());

    let approved = client
        .approve_enrollment(
            &prompt.pending_id,
            &prompt.pairing_code,
            Some(&prompt.master_fingerprint),
        )
        .await
        .unwrap();
    assert_eq!(approved.data.name, "my-laptop");
    assert_eq!(approved.data.member_id, laptop_gen.identity.member_id);

    let enrolled = enroll_task.await.unwrap().unwrap();
    assert_eq!(enrolled.member_id, laptop_gen.identity.member_id);
    assert_eq!(enrolled.roles, vec![MemberRole::Client]);

    // Also exercise RejectEnrollment on a second joining device.
    let reject_kp = NodeKeypair::generate().unwrap();
    let (rej_tx, rej_rx) = tokio::sync::oneshot::channel();
    let invite_str2 = created.data.invite_token.clone();
    let reject_enroll_task = tokio::spawn(async move {
        enroll_with_invite(
            &invite_str2,
            &reject_kp,
            "stranger-box",
            "linux",
            "x86_64",
            None,
            None,
            move |info| {
                let _ = rej_tx.send(info);
            },
        )
        .await
    });
    let rej_prompt = tokio::time::timeout(Duration::from_secs(5), rej_rx)
        .await
        .unwrap()
        .unwrap();
    let rej_out = client
        .reject_enrollment(&rej_prompt.pending_id)
        .await
        .unwrap();
    assert_eq!(rej_out.data, rej_prompt.pending_id);
    assert!(matches!(
        reject_enroll_task.await.unwrap(),
        Err(GridError::AuthFailed(_))
    ));

    // ListMembers, RenameMember, RevokeMember, RevokeInvite, ReleaseWorkerId.
    let member_list = client.list_members().await.unwrap();
    assert_eq!(member_list.data.len(), 3);

    let renamed = client
        .rename_member(&laptop_gen.identity.member_id, "work-laptop")
        .await
        .unwrap();
    assert_eq!(renamed.data.name, "work-laptop");

    let revoked = client
        .revoke_member(&laptop_gen.identity.member_id)
        .await
        .unwrap();
    assert_eq!(revoked.data.member_id, laptop_gen.identity.member_id);

    let revoked_inv = client.revoke_invite(&created.data.invite_id).await.unwrap();
    assert_eq!(revoked_inv.data, created.data.invite_id);

    let released = client.release_worker_id(claimed_wid).await.unwrap();
    assert_eq!(released.data, claimed_wid);

    // 4. Security checks: non-admin member is refused admin ops; wrong pinned master key is refused.
    let worker_client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(addr.clone()),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        worker_member_kp,
    )
    .unwrap();
    let worker_err = worker_client.list_members().await.unwrap_err();
    assert_eq!(worker_err.kind, ControlErrorKind::Refused);

    let wrong_master_kp = NodeKeypair::generate().unwrap();
    let wrong_pin_client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(addr),
            p2p_ticket: None,
            master_key: *wrong_master_kp.public_key(),
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();
    let wrong_pin_err = wrong_pin_client.cluster_status().await.unwrap_err();
    assert!(matches!(
        wrong_pin_err.kind,
        ControlErrorKind::AuthFailed | ControlErrorKind::HandshakeFailed
    ));

    let _ = master.shutdown();
}

#[tokio::test]
async fn ct2_lan_first_and_p2p_fallback_against_real_p2p_master() {
    set_client_p2p_minimal_preset_for_testing(true);

    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();
    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "phone", true)
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp, members, true).await;
    let lan_addr = master.server_addr().to_string();
    let p2p_ticket = master
        .p2p_ticket()
        .map(str::to_string)
        .expect("master with_p2p(true) must publish a ticket");

    // 1. Both LAN and P2P known, LAN reachable -> uses LAN first.
    let lan_client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(lan_addr),
            p2p_ticket: Some(p2p_ticket.clone()),
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp.clone(),
    )
    .unwrap();
    let res_lan = lan_client.cluster_status().await.unwrap();
    assert_eq!(res_lan.meta.via, ConnectionKind::Lan);

    // 2. Dead LAN address (closed loopback port) + valid P2P ticket -> falls back to P2P with
    //    the exact same pinned master key.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap().to_string();
    drop(dead_listener);

    let fallback_client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(dead_addr),
            p2p_ticket: Some(p2p_ticket),
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();
    let res_p2p = fallback_client.cluster_status().await.unwrap();
    assert_eq!(res_p2p.meta.via, ConnectionKind::P2p);
    assert!(res_p2p.meta.connected_addr.starts_with("iroh://"));

    let _ = master.shutdown();
}

#[tokio::test]
async fn ct2_follows_authenticated_handover_and_refuses_unauthenticated_spy() {
    reset_client_follow_state_for_testing();

    let dir_new = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();

    let members_new = MemberStore::load_from_dir(Some(dir_new.path())).unwrap();
    members_new
        .ensure_local_host_admin(*phone_kp.public_key(), "phone", true)
        .unwrap();
    let new_master = spawn_v3_master(dir_new.path(), master_kp.clone(), members_new, false).await;
    let new_addr = new_master.server_addr().to_string();

    // Start a spy listener that speaks open (no auth) and answers Hello — ControlClient MUST
    // reject it before sending Hello when a signpost lists it before the real new master!
    let spy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let spy_addr = spy_listener.local_addr().unwrap().to_string();
    let spy_saw_hello = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spy_saw_hello_task = Arc::clone(&spy_saw_hello);
    let spy_handle = tokio::spawn(async move {
        if let Ok((stream, _)) = spy_listener.accept().await {
            let mut t = MessageTransport::new(stream);
            if let Ok(Some(ClientMessage::Hello)) = t.recv_msg::<ClientMessage>().await {
                spy_saw_hello_task.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = t
                    .send_msg(&ClientResponse::Hello {
                        min_compatible_version:
                            rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE,
                    })
                    .await;
            }
        }
    });

    // Old master signpost: lists spy first, real new master second.
    let signpost_members = MemberStore::from_entries(vec![MemberEntry::new(
        "phone",
        *phone_kp.public_key(),
        vec![MemberRole::Admin],
    )]);
    let signpost_cfg = SignpostConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        state_dir: None,
        port_file: None,
        handshake_timeout_secs: 5,
        max_connections: 32,
        max_pending_handshakes: 16,
        wire_codec: Default::default(),
        cluster_secret: None,
        auth_mode: AuthMode::Members,
        master_noise_key: Some(master_kp),
        members: Arc::new(signpost_members),
        mode: SignpostMode::Moved {
            epoch: 2,
            moved_to: vec![spy_addr, new_addr.clone()],
        },
    };
    let signpost = SignpostServer::spawn(signpost_cfg).await.unwrap();
    let old_addr = signpost.local_addr().to_string();

    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_cb = Arc::clone(&observed);
    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(old_addr.clone()),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap()
    .with_handover_callback(ClientHandoverCallback(Arc::new(move |ev| {
        observed_cb.lock().unwrap().push(ev.clone());
    })));

    let res = client.cluster_status().await.unwrap();
    assert_eq!(res.meta.connected_addr, new_addr);
    let ho = res
        .meta
        .handover
        .expect("meta must report followed handover");
    assert_eq!(ho.old_master_addr, old_addr);
    assert_eq!(ho.new_master_addr, new_addr);
    assert_eq!(ho.epoch, 2);
    assert_eq!(client.target().lan_addr.as_deref(), Some(new_addr.as_str()));
    assert_eq!(observed.lock().unwrap().len(), 1);
    assert!(
        !spy_saw_hello.load(std::sync::atomic::Ordering::SeqCst),
        "spy master must never receive Hello"
    );

    spy_handle.abort();
    signpost.stop().await;
    let _ = new_master.shutdown();
}

#[tokio::test]
async fn ct2_finding1_stalled_lan_races_p2p_and_remembers_winning_route() {
    set_client_p2p_minimal_preset_for_testing(true);
    assert_eq!(DEFAULT_LAN_HEAD_START, Duration::from_secs(1));

    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();
    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "phone", true)
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp, members, true).await;
    let p2p_ticket = master
        .p2p_ticket()
        .map(str::to_string)
        .expect("master with_p2p(true) must publish a ticket");

    // Stalled LAN listener: accepts TCP connections, counts them, and never sends any bytes.
    let stalled_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_addr = stalled_listener.local_addr().unwrap().to_string();
    let lan_accepts = Arc::new(AtomicUsize::new(0));
    let lan_accepts_task = Arc::clone(&lan_accepts);
    let stalled_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = stalled_listener.accept().await {
            lan_accepts_task.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });

    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(stalled_addr.clone()),
            p2p_ticket: Some(p2p_ticket.clone()),
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap()
    .with_lan_head_start(Duration::from_millis(100));

    // Call 1: LAN stalls -> P2P races beside LAN and wins -> route remembered as P2P.
    let first = client.cluster_status().await.unwrap();
    assert_eq!(first.meta.via, ConnectionKind::P2p);
    assert_eq!(client.preferred_route(), Some(ConnectionKind::P2p));
    assert_eq!(lan_accepts.load(Ordering::SeqCst), 1);

    // Close cached connection so Call 2 must open a fresh connection; remembered P2P route must
    // win without touching the stalled LAN listener again.
    client.close_connection().await;
    let second = client.cluster_status().await.unwrap();
    assert_eq!(second.meta.via, ConnectionKind::P2p);
    assert_eq!(lan_accepts.load(Ordering::SeqCst), 1);

    // Updating target addresses forgets the remembered route.
    client
        .update_target_addresses(Some(stalled_addr), Some(p2p_ticket), None)
        .unwrap();
    assert_eq!(client.preferred_route(), None);

    stalled_task.abort();
    let _ = master.shutdown();
}

#[tokio::test]
async fn ct2_finding2_ten_status_calls_reuse_one_master_connection_and_retry_once_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();
    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "phone", true)
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp, members, false).await;
    let master_addr = master.server_addr().to_string();

    // Counting TCP proxy in front of MasterServer with deterministic connection drop trigger.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap().to_string();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_task = Arc::clone(&accepted);
    let (drop_tx, drop_rx) = watch::channel(0u64);
    let dropped_notify = Arc::new(Notify::new());
    let dropped_notify_task = Arc::clone(&dropped_notify);

    let proxy_task = tokio::spawn(async move {
        while let Ok((mut client_stream, _)) = proxy_listener.accept().await {
            accepted_task.fetch_add(1, Ordering::SeqCst);
            let upstream_addr = master_addr.clone();
            let mut conn_drop_rx = drop_rx.clone();
            conn_drop_rx.borrow_and_update();
            let dropped = Arc::clone(&dropped_notify_task);
            tokio::spawn(async move {
                let Ok(mut upstream_stream) = TcpStream::connect(&upstream_addr).await else {
                    return;
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client_stream, &mut upstream_stream) => {}
                    _ = conn_drop_rx.changed() => {
                        drop(client_stream);
                        drop(upstream_stream);
                        dropped.notify_one();
                    }
                }
            });
        }
    });

    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(proxy_addr),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();

    // 10 sequential read-only calls reuse the single cached master connection.
    for _ in 0..10 {
        let st = client.cluster_status().await.unwrap();
        assert_eq!(st.meta.via, ConnectionKind::Lan);
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 1);

    // Drop the upstream proxy connection; next read-only call reconnects transparently once.
    let drop_wait = dropped_notify.notified();
    drop_tx.send(1).unwrap();
    drop_wait.await;

    let recovered = client.cluster_status().await.unwrap();
    assert_eq!(recovered.meta.via, ConnectionKind::Lan);
    assert_eq!(accepted.load(Ordering::SeqCst), 2);

    proxy_task.abort();
    let _ = master.shutdown();
}

#[tokio::test]
async fn ct2_finding3_and_4_handover_reported_when_post_hop_request_refused() {
    reset_client_follow_state_for_testing();

    let dir_new = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();

    // Enroll phone as Client (NOT Admin) so handover succeeds, then `list_members` is refused.
    let members_new = MemberStore::load_from_dir(Some(dir_new.path())).unwrap();
    let inv = members_new
        .create_invite(
            vec![MemberRole::Client],
            1,
            3600,
            false,
            rusty_grid_master::server::members::AdminCaller::LocalHost,
        )
        .unwrap();
    let hash = [0x33u8; 32];
    let proof = compute_enroll_proof(&inv.invite_secret.0, &hash);
    members_new
        .handle_enroll_request(
            *phone_kp.public_key(),
            &hash,
            "3333-4444-5555-6666",
            "127.0.0.1:50002",
            &inv.invite_id,
            &proof,
            "viewer-phone".into(),
            "android".into(),
            "aarch64".into(),
        )
        .unwrap();

    let new_master = spawn_v3_master(dir_new.path(), master_kp.clone(), members_new, false).await;
    let new_addr = new_master.server_addr().to_string();

    let signpost_members = MemberStore::from_entries(vec![MemberEntry::new(
        "viewer-phone",
        *phone_kp.public_key(),
        vec![MemberRole::Client],
    )]);
    let signpost = SignpostServer::spawn(SignpostConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        state_dir: None,
        port_file: None,
        handshake_timeout_secs: 5,
        max_connections: 32,
        max_pending_handshakes: 16,
        wire_codec: Default::default(),
        cluster_secret: None,
        auth_mode: AuthMode::Members,
        master_noise_key: Some(master_kp),
        members: Arc::new(signpost_members),
        mode: SignpostMode::Moved {
            epoch: 2,
            moved_to: vec![new_addr.clone()],
        },
    })
    .await
    .unwrap();
    let old_addr = signpost.local_addr().to_string();

    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(old_addr.clone()),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();

    let err = client.list_members().await.unwrap_err();
    assert_eq!(err.kind, ControlErrorKind::Refused);
    let ho = err
        .handover
        .expect("error must preserve authenticated handover update");
    assert_eq!(ho.old_master_addr, old_addr);
    assert_eq!(ho.new_master_addr, new_addr);
    assert_eq!(ho.epoch, 2);
    assert_eq!(client.target().lan_addr.as_deref(), Some(new_addr.as_str()));

    // Distinct from local input validation errors.
    let bad_input = client.revoke_invite("   ").await.unwrap_err();
    assert_eq!(bad_input.kind, ControlErrorKind::InvalidInput);

    signpost.stop().await;
    let _ = new_master.shutdown();
}

#[tokio::test]
async fn ct2_finding2_mutating_approve_sent_once_when_connection_breaks() {
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();
    let phone_pub = *phone_kp.public_key();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let approve_count = Arc::new(AtomicUsize::new(0));
    let approve_count_task = Arc::clone(&approve_count);

    // Authenticating mock server: answers Hello + ClusterStatus, counts ApproveEnrollment and
    // immediately drops TCP without replying. Continues accepting connections so any buggy retry
    // would be observed as approve_count > 1.
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mk = master_kp.clone();
            let count = Arc::clone(&approve_count_task);
            tokio::spawn(async move {
                let mut transport = MessageTransport::new(stream);
                let Ok(pending) =
                    v3_server_handshake(&mut transport, &mk, |pk| pk == &phone_pub).await
                else {
                    return;
                };
                transport.enable_encryption(pending.session_key(), EndpointRole::Server);
                while let Ok(Some(msg)) = transport.recv_msg::<ClientMessage>().await {
                    match msg {
                        ClientMessage::Hello => {
                            let _ = transport
                                .send_msg(&ClientResponse::Hello {
                                    min_compatible_version: PROTOCOL_VERSION_MIN_COMPATIBLE,
                                })
                                .await;
                        }
                        ClientMessage::ClusterStatus => {
                            let _ = transport
                                .send_msg(&ClientResponse::ClusterStatus {
                                    total_tasks: 0,
                                    pending_tasks: 0,
                                    running_tasks: 0,
                                    completed_tasks: 0,
                                    failed_tasks: 0,
                                    cancelled_tasks: 0,
                                    active_bytes: 0,
                                    max_active_bytes: 1024,
                                    store_error: None,
                                    workers: Vec::new(),
                                })
                                .await;
                        }
                        ClientMessage::ApproveEnrollment { .. } => {
                            count.fetch_add(1, Ordering::SeqCst);
                            break;
                        }
                        _ => break,
                    }
                }
            });
        }
    });

    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(addr),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();

    // Open and cache the connection with a read-only call first.
    let st = client.cluster_status().await.unwrap();
    assert_eq!(st.meta.via, ConnectionKind::Lan);

    // Mutating ApproveEnrollment sees the broken connection and MUST NOT retry.
    let err = client
        .approve_enrollment("pending-test", "123456", None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ControlErrorKind::ConnectionFailed);
    assert_eq!(approve_count.load(Ordering::SeqCst), 1);

    server_task.abort();
}

#[tokio::test]
async fn ct2_point1_instant_cancel_interrupts_stalled_master_with_not_unlocked() {
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();

    // Master accepts TCP and never replies.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let accepted_notify = Arc::new(Notify::new());
    let accepted_notify_task = Arc::clone(&accepted_notify);
    let stalled_server = tokio::spawn(async move {
        if let Ok((_stream, _)) = listener.accept().await {
            accepted_notify_task.notify_one();
            std::future::pending::<()>().await;
        }
    });

    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(addr),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();

    let accept_wait = accepted_notify.notified();
    let call_client = client.clone();
    let call_task = tokio::spawn(async move { call_client.cluster_status().await });

    // Once the stalled master has accepted the TCP stream, cancel the session immediately.
    accept_wait.await;
    client.cancel();

    let err = call_task.await.unwrap().unwrap_err();
    assert_eq!(err.kind, ControlErrorKind::NotUnlocked);
    stalled_server.abort();
}

#[tokio::test]
async fn ct2_point2_stranger_version_refusal_on_lan_does_not_block_p2p() {
    set_client_p2p_minimal_preset_for_testing(true);

    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();
    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "phone", true)
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp, members, true).await;
    let p2p_ticket = master
        .p2p_ticket()
        .map(str::to_string)
        .expect("master with_p2p(true) must publish a ticket");

    // Fake stranger on the LAN address sends a pre-authentication v3 REJECT naming an
    // incompatible protocol version without ever proving the pinned master key.
    let fake_lan = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake_lan_addr = fake_lan.local_addr().unwrap().to_string();
    let fake_task = tokio::spawn(async move {
        while let Ok((stream, _)) = fake_lan.accept().await {
            tokio::spawn(async move {
                let mut t = MessageTransport::new(stream);
                let _ = rusty_grid_core::cluster_auth::recv_auth_frame(&mut t).await;
                let _ = rusty_grid_core::cluster_auth::send_reject(
                    &mut t,
                    "Incompatible protocol version 12 from client (supported: 99..=99)",
                )
                .await;
            });
        }
    });

    // With both fake LAN and real P2P configured, P2P must still be tried and succeed!
    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(fake_lan_addr.clone()),
            p2p_ticket: Some(p2p_ticket),
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp.clone(),
    )
    .unwrap();
    let res = client.cluster_status().await.unwrap();
    assert_eq!(res.meta.via, ConnectionKind::P2p);

    // When ONLY the fake LAN route exists (every configured route fails), surface IncompatibleVersion.
    let lan_only = ControlClient::new(
        ControlTarget {
            lan_addr: Some(fake_lan_addr),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();
    let err = lan_only.cluster_status().await.unwrap_err();
    assert_eq!(err.kind, ControlErrorKind::IncompatibleVersion);

    fake_task.abort();
    let _ = master.shutdown();
}

#[tokio::test]
async fn ct2_point4_reset_connection_drops_route_and_interrupts_stalled_call_without_locking() {
    assert_eq!(
        rusty_grid_control::CONTROL_READ_RPC_TIMEOUT,
        Duration::from_secs(5)
    );
    assert_eq!(
        rusty_grid_control::CONTROL_MUTATE_RPC_TIMEOUT,
        Duration::from_secs(15)
    );

    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_kp = NodeKeypair::generate().unwrap();
    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "phone", true)
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp, members, false).await;
    let real_addr = master.server_addr().to_string();

    // Start connected to a stalled listener, interrupt with reset_connection, then repoint to real master.
    let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_addr = stalled.local_addr().unwrap().to_string();
    let accepted = Arc::new(Notify::new());
    let accepted_task = Arc::clone(&accepted);
    let stalled_task = tokio::spawn(async move {
        if let Ok((_stream, _)) = stalled.accept().await {
            accepted_task.notify_one();
            std::future::pending::<()>().await;
        }
    });

    let client = ControlClient::new(
        ControlTarget {
            lan_addr: Some(stalled_addr),
            p2p_ticket: None,
            master_key: master_pub,
            relay_url: None,
        },
        phone_kp,
    )
    .unwrap();

    let wait_accept = accepted.notified();
    let c2 = client.clone();
    let stalled_call = tokio::spawn(async move { c2.cluster_status().await });
    wait_accept.await;

    // Network change reset interrupts the stalled call immediately without locking the session.
    client.reset_connection();
    let err = stalled_call.await.unwrap().unwrap_err();
    assert_eq!(err.kind, ControlErrorKind::ConnectionFailed);
    assert_eq!(client.preferred_route(), None);

    // Session is still unlocked and succeeds after updating target addresses.
    client
        .update_target_addresses(Some(real_addr), None, None)
        .unwrap();
    let ok = client.cluster_status().await.unwrap();
    assert_eq!(ok.meta.via, ConnectionKind::Lan);
    assert_eq!(client.preferred_route(), Some(ConnectionKind::Lan));

    // Resetting while idle drops the remembered route while keeping the session unlocked.
    client.reset_connection();
    assert_eq!(client.preferred_route(), None);
    let ok2 = client.cluster_status().await.unwrap();
    assert_eq!(ok2.meta.via, ConnectionKind::Lan);

    stalled_task.abort();
    let _ = master.shutdown();
}
