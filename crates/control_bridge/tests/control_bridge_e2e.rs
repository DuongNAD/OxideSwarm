//! End-to-end tests of the Android JNI bridge crate (`oxidecontrol` / `rusty_grid_control_bridge`,
//! design 0130 CT2) against real `MasterServer` and `SignpostServer` instances.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::Notify;

use oxidecontrol::jni_bridge;
use rusty_grid_control::{
    generate_device_keypair, reset_client_follow_state_for_testing, ApprovedMember,
    CancelTaskOutcome, ClusterSummary, ConnectionKind, ControlCallMeta, ControlError,
    ControlErrorKind, CreatedInvite, DeviceIdentity, EnrollState, EnrolledResult, HandoverUpdate,
    InviteItem, MemberItem, PairingPromptInfo, ParsedInvitePreview, PendingRequestItem,
    RenameOutcome, RevokeOutcome, WorkerInfoData,
};
use rusty_grid_core::noise_auth::{compute_enroll_proof, MemberEntry, MemberRole, NodeKeypair};
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::server::{AuthMode, MasterServer, MemberStore, ServerConfig};
use rusty_grid_master::{SchedulerConfig, SignpostConfig, SignpostMode, SignpostServer};

async fn spawn_v3_master(
    dir: &std::path::Path,
    master_kp: NodeKeypair,
    members: MemberStore,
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
    cfg.enable_p2p = false;
    MasterServer::spawn_with_config(cfg, SchedulerConfig::default(), ReaperConfig::default())
        .await
        .expect("spawn real MasterServer")
}

#[tokio::test]
async fn ct2_bridge_session_lifecycle_handover_error_envelope_and_enroll_polling() {
    reset_client_follow_state_for_testing();

    let dir = tempfile::tempdir().unwrap();
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let phone_gen = generate_device_keypair().unwrap();
    let phone_kp = NodeKeypair::from_private_bytes(*phone_gen.private_bytes).unwrap();
    let members = MemberStore::load_from_dir(Some(dir.path())).unwrap();
    members
        .ensure_local_host_admin(*phone_kp.public_key(), "owner-phone", true)
        .unwrap();

    // Enroll a non-admin client key to verify post-hop `refused` error envelopes carry `handover`.
    let viewer_gen = generate_device_keypair().unwrap();
    let viewer_kp = NodeKeypair::from_private_bytes(*viewer_gen.private_bytes).unwrap();
    let seed_inv = members
        .create_invite(
            vec![MemberRole::Client],
            1,
            3600,
            false,
            rusty_grid_master::server::members::AdminCaller::LocalHost,
        )
        .unwrap();
    let seed_hash = [0x22u8; 32];
    let seed_proof = compute_enroll_proof(&seed_inv.invite_secret.0, &seed_hash);
    members
        .handle_enroll_request(
            *viewer_kp.public_key(),
            &seed_hash,
            "2222-3333-4444-5555",
            "127.0.0.1:50001",
            &seed_inv.invite_id,
            &seed_proof,
            "viewer-phone".into(),
            "android".into(),
            "aarch64".into(),
        )
        .unwrap();

    let master = spawn_v3_master(dir.path(), master_kp.clone(), members.clone()).await;
    let addr = master.server_addr().to_string();

    // Signpost redirecting viewer_kp to `master`.
    let signpost_members = MemberStore::from_entries(vec![MemberEntry::new(
        "viewer-phone",
        *viewer_kp.public_key(),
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
            moved_to: vec![addr.clone()],
        },
    })
    .await
    .unwrap();
    let old_addr = signpost.local_addr().to_string();

    // 1. Unlock as admin, verify status + invite creation + clear_session wipe (D3).
    let addr_c = addr.clone();
    let mk_hex = master_pub.to_hex();
    let phone_priv = phone_gen.private_bytes.clone();
    let invite_token =
        tokio::task::spawn_blocking(move || {
            jni_bridge::clear_session();
            let unlocked: serde_json::Value = serde_json::from_str(
                &jni_bridge::unlock_session_json(Some(addr_c), None, &mk_hex, None, phone_priv),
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

    // 2. Unlock as non-admin viewer pointing at signpost -> hop succeeds, then `list_members` is
    //    refused -> JSON error envelope MUST carry `error_kind: "refused"` AND `handover`!
    let old_addr_c = old_addr.clone();
    let new_addr_c = addr.clone();
    let mk_hex2 = master_pub.to_hex();
    let viewer_priv = viewer_gen.private_bytes;
    tokio::task::spawn_blocking(move || {
        let unlocked: serde_json::Value = serde_json::from_str(&jni_bridge::unlock_session_json(
            Some(old_addr_c.clone()),
            None,
            &mk_hex2,
            None,
            viewer_priv,
        ))
        .unwrap();
        assert_eq!(unlocked["ok"], true);

        let refused: serde_json::Value =
            serde_json::from_str(&jni_bridge::list_members_json()).unwrap();
        assert_eq!(refused["ok"], false);
        assert_eq!(refused["error_kind"], "refused");
        assert_eq!(refused["handover"]["old_master_addr"], old_addr_c);
        assert_eq!(refused["handover"]["new_master_addr"], new_addr_c);
        assert_eq!(refused["handover"]["epoch"], 2);
        jni_bridge::clear_session();
    })
    .await
    .unwrap();

    // 3. Non-blocking D5 EnrollSession polling + approval via JNI JSON helpers.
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
        .approve_pending(
            &pending_info.pending_id,
            &pending_info.pairing_code,
            rusty_grid_master::server::members::AdminCaller::LocalHost,
        )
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

    // Point 3: cancel_enroll_json after approval ALREADY arrived MUST return `enrolled`, never
    // `cancelled`, so the app never deletes a key for an already-enrolled member.
    let cancel_after_enrolled: serde_json::Value = tokio::task::spawn_blocking(|| {
        serde_json::from_str(&jni_bridge::cancel_enroll_json()).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(cancel_after_enrolled["ok"], true);
    let after_state: EnrollState =
        serde_json::from_value(cancel_after_enrolled["data"].clone()).unwrap();
    match after_state {
        EnrollState::Enrolled(res) => assert_eq!(res.member_id, spare_id),
        other => panic!("expected Enrolled on cancel after approval, got {other:?}"),
    }

    // Cancelling when no session is active (or while still pending) returns `cancelled`.
    let cancel_idle: serde_json::Value = tokio::task::spawn_blocking(|| {
        serde_json::from_str(&jni_bridge::cancel_enroll_json()).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(cancel_idle["ok"], true);
    assert_eq!(cancel_idle["data"]["state"], "cancelled");

    // Point 1 (JNI): clear_session during a stalled master call finishes immediately with
    // `not_unlocked` without waiting for the stalled master to answer.
    let stalled_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_addr = stalled_listener.local_addr().unwrap().to_string();
    let accepted = Arc::new(Notify::new());
    let accepted_task = Arc::clone(&accepted);
    let stalled_server = tokio::spawn(async move {
        if let Ok((_stream, _)) = stalled_listener.accept().await {
            accepted_task.notify_one();
            std::future::pending::<()>().await;
        }
    });

    let unlock_mk = master_pub.to_hex();
    let unlock_priv = phone_gen.private_bytes;
    let stalled_addr_c = stalled_addr.clone();
    tokio::task::spawn_blocking(move || {
        let unlocked: serde_json::Value = serde_json::from_str(&jni_bridge::unlock_session_json(
            Some(stalled_addr_c),
            None,
            &unlock_mk,
            None,
            unlock_priv,
        ))
        .unwrap();
        assert_eq!(unlocked["ok"], true);
        let reset: serde_json::Value =
            serde_json::from_str(&jni_bridge::reset_connection_json()).unwrap();
        assert_eq!(reset["ok"], true);
        assert_eq!(reset["data"]["reset"], true);
    })
    .await
    .unwrap();

    let wait_accept = accepted.notified();
    let in_flight = tokio::task::spawn_blocking(|| {
        serde_json::from_str::<serde_json::Value>(&jni_bridge::cluster_status_json()).unwrap()
    });
    wait_accept.await;
    tokio::task::spawn_blocking(jni_bridge::clear_session)
        .await
        .unwrap();
    let interrupted = in_flight.await.unwrap();
    assert_eq!(interrupted["ok"], false);
    assert_eq!(interrupted["error_kind"], "not_unlocked");

    stalled_server.abort();
    signpost.stop().await;
    let _ = master.shutdown();
}

/// Canonical JSON envelope contract shared between Rust (`crates/control_bridge`) and Kotlin
/// (`packaging/android/app/control`, design 0130a §6). Fails if any recorded file in
/// `crates/control_bridge/tests/data/envelopes/` is missing, extra, or differs.
///
/// Regenerate intentionally with:
/// `UPDATE_ENVELOPES=1 cargo test -p rusty_grid_control_bridge --test control_bridge_e2e`
#[test]
fn ct2_envelope_samples_match_recorded_files() {
    let sample_handover = HandoverUpdate {
        old_master_addr: "192.0.2.10:8088".into(),
        new_master_addr: "192.0.2.20:8088".into(),
        epoch: 2,
        all_addrs: vec!["192.0.2.20:8088".into(), "iroh://sample-ticket".into()],
    };
    let meta_lan = ControlCallMeta {
        via: ConnectionKind::Lan,
        connected_addr: "192.0.2.10:8088".into(),
        handover: None,
    };
    let meta_p2p_handover = ControlCallMeta {
        via: ConnectionKind::P2p,
        connected_addr: "iroh://sample-ticket".into(),
        handover: Some(sample_handover.clone()),
    };
    let worker = WorkerInfoData {
        name: "gpu-rig".into(),
        cpu_cores: 16,
        ram_mb: 32_768,
        has_gpu: true,
        is_simulated_gpu: false,
        gpu_device_name: Some("RTX 4070".into()),
        vram_mb: Some(12_288),
        has_cuda: true,
        has_blender: true,
        blender_version: Some("4.5.4".into()),
        tags: vec!["zone:lab".into()],
        mobile_os_version: Some("Android 14".into()),
        mobile_soc_model: Some("Snapdragon 8 Gen 2".into()),
        mobile_battery_pct: Some(85),
        mobile_is_charging: Some(true),
        mobile_thermal_throttled: false,
    };

    let mut samples: BTreeMap<&'static str, String> = BTreeMap::new();
    samples.insert(
        "ok_identity.json",
        jni_bridge::encode_ok_for_testing(
            &DeviceIdentity {
                public_key_hex: "11".repeat(32),
                member_id: "0123456789abcdef".into(),
                fingerprint: "1111-2222-3333-4444".into(),
            },
            None,
        ),
    );
    samples.insert(
        "ok_cluster_status.json",
        jni_bridge::encode_ok_for_testing(
            &ClusterSummary {
                total_tasks: 12,
                pending_tasks: 2,
                running_tasks: 3,
                completed_tasks: 6,
                failed_tasks: 1,
                cancelled_tasks: 0,
                active_bytes: 4_096,
                max_active_bytes: 268_435_456,
                store_error: None,
                workers: vec![worker.clone()],
            },
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_cluster_status_handover.json",
        jni_bridge::encode_ok_for_testing(
            &ClusterSummary {
                total_tasks: 1,
                pending_tasks: 0,
                running_tasks: 1,
                completed_tasks: 0,
                failed_tasks: 0,
                cancelled_tasks: 0,
                active_bytes: 0,
                max_active_bytes: 268_435_456,
                store_error: None,
                workers: vec![],
            },
            Some(&meta_p2p_handover),
        ),
    );
    samples.insert(
        "ok_workers_list.json",
        jni_bridge::encode_ok_for_testing(&vec![worker], Some(&meta_lan)),
    );
    samples.insert(
        "ok_cancel_task.json",
        jni_bridge::encode_ok_for_testing(
            &CancelTaskOutcome {
                task_id: "77697265-0000-4000-8000-000000000002".into(),
                cancelled: true,
            },
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_created_invite.json",
        jni_bridge::encode_ok_for_testing(
            &CreatedInvite {
                invite_id: "0102030405060708".into(),
                invite_token: "oxs1-invite:SAMPLE".into(),
                roles: vec![MemberRole::Worker],
                max_uses: 1,
                expires_at: 1_767_229_200,
                require_approval: true,
                master_key_hex: "22".repeat(32),
                master_fingerprint: "aaaa-bbbb-cccc-dddd".into(),
                p2p_ticket: Some("iroh://sample-ticket".into()),
            },
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_invites_list.json",
        jni_bridge::encode_ok_for_testing(
            &vec![InviteItem {
                invite_id: "0102030405060708".into(),
                roles: vec![MemberRole::Worker],
                max_uses: 1,
                uses_remaining: 1,
                expires_at: 1_767_229_200,
                require_approval: true,
                revoked: false,
            }],
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_invite_revoked.json",
        jni_bridge::encode_ok_for_testing(
            &serde_json::json!({ "invite_id": "0102030405060708" }),
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_pending_enrollments.json",
        jni_bridge::encode_ok_for_testing(
            &vec![PendingRequestItem {
                pending_id: "aabbccdd".into(),
                member_id: "fedcba9876543210".into(),
                public_key_hex: "33".repeat(32),
                fingerprint: "5555-6666-7777-8888".into(),
                name: "laptop".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                roles: vec![MemberRole::Client],
                invite_id: "0102030405060708".into(),
                master_fingerprint: "aaaa-bbbb-cccc-dddd".into(),
                remote_addr: "192.0.2.30:51234".into(),
                requested_at: 1_767_225_600,
                expires_at: 1_767_226_200,
            }],
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_approved_member.json",
        jni_bridge::encode_ok_for_testing(
            &ApprovedMember {
                pending_id: "aabbccdd".into(),
                member_id: "fedcba9876543210".into(),
                name: "laptop".into(),
                roles: vec![MemberRole::Client],
            },
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_rejected_enrollment.json",
        jni_bridge::encode_ok_for_testing(
            &serde_json::json!({ "pending_id": "aabbccdd" }),
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_members_list.json",
        jni_bridge::encode_ok_for_testing(
            &vec![MemberItem {
                id: "0123456789abcdef".into(),
                name: "owner-phone".into(),
                public_key_hex: "11".repeat(32),
                fingerprint: "1111-2222-3333-4444".into(),
                roles: vec![MemberRole::Admin, MemberRole::Client],
                enrolled_at: Some(1_767_225_600),
                last_seen: Some(1_767_225_700),
                via_invite: Some("0102030405060708".into()),
            }],
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_member_renamed.json",
        jni_bridge::encode_ok_for_testing(
            &RenameOutcome {
                member_id: "fedcba9876543210".into(),
                name: "work-laptop".into(),
            },
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_member_revoked.json",
        jni_bridge::encode_ok_for_testing(
            &RevokeOutcome {
                member_id: "fedcba9876543210".into(),
                disconnected_sessions: 2,
            },
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_worker_id_released.json",
        jni_bridge::encode_ok_for_testing(
            &serde_json::json!({ "worker_id": "77697265-0000-4000-8000-000000000001" }),
            Some(&meta_lan),
        ),
    );
    samples.insert(
        "ok_parsed_invite.json",
        jni_bridge::encode_ok_for_testing(
            &ParsedInvitePreview {
                master: Some("192.0.2.10:8088".into()),
                has_ticket: true,
                master_key_hex: "22".repeat(32),
                master_fingerprint: "aaaa-bbbb-cccc-dddd".into(),
                invite_id: "0102030405060708".into(),
                expires_at: 1_767_229_200,
                expired: false,
                roles: vec![MemberRole::Admin],
                require_approval: true,
            },
            None,
        ),
    );
    samples.insert(
        "ok_update_target.json",
        jni_bridge::encode_ok_for_testing(&serde_json::json!({ "updated": true }), None),
    );
    samples.insert(
        "ok_reset_connection.json",
        jni_bridge::encode_ok_for_testing(&serde_json::json!({ "reset": true }), None),
    );
    samples.insert(
        "ok_enroll_idle.json",
        jni_bridge::encode_ok_for_testing(&EnrollState::Idle, None),
    );
    samples.insert(
        "ok_enroll_connecting.json",
        jni_bridge::encode_ok_for_testing(&EnrollState::Connecting, None),
    );
    samples.insert(
        "ok_enroll_pending.json",
        jni_bridge::encode_ok_for_testing(
            &EnrollState::Pending(PairingPromptInfo {
                pending_id: "aabbccdd".into(),
                pairing_code: "123456".into(),
                master_fingerprint: "aaaa-bbbb-cccc-dddd".into(),
                via: ConnectionKind::Lan,
                connected_addr: "192.0.2.10:8088".into(),
            }),
            None,
        ),
    );
    samples.insert(
        "ok_enroll_enrolled.json",
        jni_bridge::encode_ok_for_testing(
            &EnrollState::Enrolled(EnrolledResult {
                member_id: "0123456789abcdef".into(),
                roles: vec![MemberRole::Admin],
                master_key_hex: "22".repeat(32),
                master_fingerprint: "aaaa-bbbb-cccc-dddd".into(),
                lan_addr: Some("192.0.2.10:8088".into()),
                p2p_ticket: Some("iroh://sample-ticket".into()),
                via: ConnectionKind::Lan,
            }),
            None,
        ),
    );
    samples.insert(
        "ok_enroll_cancelled.json",
        jni_bridge::encode_ok_for_testing(&EnrollState::Cancelled, None),
    );
    samples.insert(
        "ok_enroll_failed.json",
        jni_bridge::encode_ok_for_testing(
            &EnrollState::Failed {
                error_kind: "auth_failed".into(),
                message: "invite has expired".into(),
            },
            None,
        ),
    );
    samples.insert(
        "err_not_unlocked.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::new(
            ControlErrorKind::NotUnlocked,
            "control session is locked; unlock with device key first",
        )),
    );
    samples.insert(
        "err_refused_with_handover.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::refused(
            "only admin members can list members",
            Some(sample_handover),
        )),
    );
    samples.insert(
        "err_auth_failed.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::new(
            ControlErrorKind::AuthFailed,
            "authentication failed: member revoked",
        )),
    );
    samples.insert(
        "err_incompatible_version.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::new(
            ControlErrorKind::IncompatibleVersion,
            "Incompatible protocol version 12 from client (supported: 13..=13)",
        )),
    );
    samples.insert(
        "err_connection_failed.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::new(
            ControlErrorKind::ConnectionFailed,
            "connection closed by master before reply arrived",
        )),
    );
    samples.insert(
        "err_timeout.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::new(
            ControlErrorKind::Timeout,
            "control request timed out after 5s",
        )),
    );
    samples.insert(
        "err_invalid_input.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::new(
            ControlErrorKind::InvalidInput,
            "invite_id cannot be empty",
        )),
    );
    samples.insert(
        "err_internal.json",
        jni_bridge::encode_control_error_for_testing(&ControlError::new(
            ControlErrorKind::Internal,
            "unexpected internal panic in control bridge",
        )),
    );

    // Point 2 (12:58 mail): verify error `handover` uses the exact same field name and shape as
    // `meta.handover` in an OkEnvelope.
    let ok_ho_val: serde_json::Value =
        serde_json::from_str(&samples["ok_cluster_status_handover.json"]).unwrap();
    let err_ho_val: serde_json::Value =
        serde_json::from_str(&samples["err_refused_with_handover.json"]).unwrap();
    assert_eq!(ok_ho_val["meta"]["handover"], err_ho_val["handover"]);

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/envelopes");
    let update = std::env::var("UPDATE_ENVELOPES").as_deref() == Ok("1");
    if update {
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in &samples {
            std::fs::write(dir.join(name), format!("{body}\n")).unwrap();
        }
    }

    assert!(
        dir.is_dir(),
        "missing envelope sample directory {}; run UPDATE_ENVELOPES=1 cargo test -p rusty_grid_control_bridge --test control_bridge_e2e",
        dir.display()
    );
    let mut on_disk = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.ends_with(".json") {
            let content = std::fs::read_to_string(entry.path()).unwrap();
            on_disk.insert(fname, content);
        }
    }

    let expected: BTreeMap<String, String> = samples
        .into_iter()
        .map(|(k, v)| (k.to_string(), format!("{v}\n")))
        .collect();

    assert_eq!(
        on_disk.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "envelope sample file set drifted in {}; run UPDATE_ENVELOPES=1",
        dir.display()
    );
    for (name, want) in &expected {
        let got = &on_disk[name];
        assert_eq!(
            got, want,
            "envelope sample {} drifted; update Kotlin EnvelopeParser and rerun with UPDATE_ENVELOPES=1",
            name
        );
    }
}
