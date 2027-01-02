//! End-to-end tests of the Android JNI bridge crate (`oxidecontrol` / `rusty_grid_control_bridge`,
//! design 0130 CT2) against real `MasterServer` and `SignpostServer` instances.

use std::sync::Arc;
use std::time::Duration;

use oxidecontrol::jni_bridge;
use rusty_grid_control::{
    generate_device_keypair, reset_client_follow_state_for_testing, EnrollState,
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
        .create_invite(vec![MemberRole::Client], 1, 3600, false)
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
    let phone_priv = phone_gen.private_bytes;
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

    signpost.stop().await;
    let _ = master.shutdown();
}
