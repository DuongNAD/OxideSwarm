//! End-to-end tests of `oxidecontrol` (`rusty_grid_control`, design 0130 CT2) against real
//! `MasterServer` and `SignpostServer` instances.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpListener;
use uuid::Uuid;

use oxidecontrol::connect::set_client_p2p_minimal_preset_for_testing;
use oxidecontrol::jni_bridge;
use oxidecontrol::{
    enroll_with_invite, generate_device_keypair, parse_invite_token,
    reset_client_follow_state_for_testing, ClientHandoverCallback, ConnectionKind, ControlClient,
    ControlTarget, EnrollState, InviteToken,
};
use rusty_grid_core::error::GridError;
use rusty_grid_core::noise_auth::{compute_enroll_proof, MemberEntry, MemberRole, NodeKeypair};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse, MessageTransport};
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
        .create_invite(vec![MemberRole::Worker], 1, 3600, false)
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
    assert!(worker_client.list_members().await.is_err());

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
    assert!(matches!(
        wrong_pin_client.cluster_status().await,
        Err(GridError::AuthFailed(_) | GridError::HandshakeFailed(_))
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
async fn ct2_jni_json_session_lifecycle_wipe_and_enroll_polling() {
    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_gen = generate_device_keypair().unwrap();
    let phone_kp = NodeKeypair::from_private_bytes(*phone_gen.private_bytes).unwrap();
    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "owner-phone", true)
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp, members.clone(), false).await;
    let addr = master.server_addr().to_string();

    // Run blocking JNI JSON helpers on spawn_blocking since they use the bridge's Tokio runtime.
    let addr_c = addr.clone();
    let mk_hex = master_pub.to_hex();
    let priv_bytes = phone_gen.private_bytes;
    let invite_token =
        tokio::task::spawn_blocking(move || {
            jni_bridge::clear_session();
            let unlocked: serde_json::Value = serde_json::from_str(
                &jni_bridge::unlock_session_json(Some(addr_c), None, &mk_hex, None, priv_bytes),
            )
            .unwrap();
            assert_eq!(unlocked["ok"], true);

            let st: serde_json::Value =
                serde_json::from_str(&jni_bridge::cluster_status_json()).unwrap();
            assert_eq!(st["ok"], true);
            assert_eq!(st["meta"]["via"], "lan");

            let inv: serde_json::Value =
                serde_json::from_str(&jni_bridge::create_invite_json("client", 1, 600, true))
                    .unwrap();
            assert_eq!(inv["ok"], true);
            let tok = inv["data"]["invite_token"].as_str().unwrap().to_string();

            // Wipe session (D3): subsequent call must fail with not_unlocked.
            jni_bridge::clear_session();
            let after_clear: serde_json::Value =
                serde_json::from_str(&jni_bridge::cluster_status_json()).unwrap();
            assert_eq!(after_clear["ok"], false);
            assert_eq!(after_clear["error_kind"], "not_unlocked");
            tok
        })
        .await
        .unwrap();

    // Exercise non-blocking D5 EnrollSession polling + approval via JNI helpers.
    let spare_gen = generate_device_keypair().unwrap();
    let spare_id = spare_gen.identity.member_id.clone();
    let start_val: serde_json::Value = tokio::task::spawn_blocking(move || {
        serde_json::from_str(&jni_bridge::start_enroll_json(
            invite_token,
            spare_gen.private_bytes,
            "spare-phone".into(),
            "android".into(),
            "aarch64".into(),
            None,
        ))
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(start_val["ok"], true);

    let pending_info = loop {
        let snap: serde_json::Value = tokio::task::spawn_blocking(|| {
            serde_json::from_str(&jni_bridge::poll_enroll_json()).unwrap()
        })
        .await
        .unwrap();
        let state: EnrollState = serde_json::from_value(snap["data"].clone()).unwrap();
        match state {
            EnrollState::Pending(info) => break info,
            EnrollState::Connecting => tokio::time::sleep(Duration::from_millis(20)).await,
            other => panic!("unexpected enroll state: {other:?}"),
        }
    };
    assert_eq!(pending_info.pairing_code.len(), 6);
    members
        .approve_pending(&pending_info.pending_id, &pending_info.pairing_code)
        .unwrap();

    let enrolled = loop {
        let snap: serde_json::Value = tokio::task::spawn_blocking(|| {
            serde_json::from_str(&jni_bridge::poll_enroll_json()).unwrap()
        })
        .await
        .unwrap();
        let state: EnrollState = serde_json::from_value(snap["data"].clone()).unwrap();
        match state {
            EnrollState::Enrolled(res) => break res,
            EnrollState::Pending(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            other => panic!("unexpected enroll state after approve: {other:?}"),
        }
    };
    assert_eq!(enrolled.member_id, spare_id);
    assert_eq!(enrolled.master_key_hex, master_pub.to_hex());

    let cancel_snap: serde_json::Value = tokio::task::spawn_blocking(|| {
        serde_json::from_str(&jni_bridge::cancel_enroll_json()).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(cancel_snap["ok"], true);

    let _ = master.shutdown();
}
