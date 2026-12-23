//! Writes the seed corpora under `fuzz/corpus/<target>/`: valid encodings of what each target
//! parses. Deterministic apart from the random nonces of the handshake seeds and the random salt
//! and nonce of the default-cost `invite.oxs` seed.
//!
//!     cd fuzz && cargo run --example gen_seeds                      # every target
//!     cd fuzz && cargo run --example gen_seeds -- aead_record       # only the targets named
//!
//! The committed files are the output of this program; regenerate them only when a format
//! changes, and only for the targets whose format changed.

use std::path::Path;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use rusty_grid_cli::join::{JoinToken, TOKEN_PREFIX};
use rusty_grid_cli::members_cmd::{InviteToken, INVITE_PREFIX};
use rusty_grid_cli::usb_kit::{encrypt_invite_oxs, INVITE_OXS_MAGIC};
use rusty_grid_core::blob::{BlobFile, BlobId, BlobSymlink, TreeManifest};
use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::discovery::{
    build_auth_probe, derive_rendezvous_key, sign_rendezvous_read_auth, MasterBeacon,
    RendezvousLease, DISCOVERY_MAGIC_REQUEST, DISCOVERY_PROBE_NONCE_LEN,
};
use rusty_grid_core::noise_auth::{
    v3_client_handshake, HandshakePurpose, MemberRole, NodeKeypair, RedactedBytes32,
};
use rusty_grid_core::protocol::{
    derive_aead_keys, serialize_message, ClientMessage, EndpointRole, MessageTransport, WireCodec,
    WorkerMessage,
};
use rusty_grid_core::task::{CheckpointData, Task, TaskId, TaskRequirements, TaskResult, TaskSpec};
use rusty_grid_fuzz::{
    block_on, frame, join_chunks, FuzzIo, TEST_CLIENT_KEY, TEST_MASTER_KEY, TEST_PASSPHRASE,
    TEST_SECRET, TEST_SESSION_KEY,
};
use rusty_grid_master::store::fuzzing::{
    journal_header, journal_record_frame, snapshot_image_file,
};
use rusty_grid_master::store::{JournalRecord, PersistedTaskEntry, SnapshotImage};
use rusty_grid_master::{RetryAttempt, TaskState};
use serde_json::{json, Value};
use uuid::Uuid;

fn put(dir: &Path, name: &str, bytes: &[u8]) {
    std::fs::create_dir_all(dir).expect("create corpus dir");
    std::fs::write(dir.join(name), bytes).expect("write seed");
    println!("{}/{name}: {} bytes", dir.display(), bytes.len());
}

/// `mode` byte, then `rest`.
fn with_mode(mode: u8, rest: &[u8]) -> Vec<u8> {
    let mut out = vec![mode];
    out.extend_from_slice(rest);
    out
}

fn caps() -> WorkerCapabilities {
    WorkerCapabilities {
        name: "seed-worker".into(),
        cpu_cores: 8,
        ram_mb: 16_384,
        has_gpu: false,
        is_simulated_gpu: false,
        gpu_device_name: None,
        tags: vec!["os:linux".into(), "tool:cargo".into()],
        mobile: None,
        has_blender: false,
        blender_version: None,
        vram_mb: None,
        has_cuda: false,
    }
}

fn blob_file(path: &str, content: &[u8], executable: bool) -> BlobFile {
    BlobFile {
        path: path.into(),
        id: BlobId::of(content),
        size: content.len() as u64,
        executable,
    }
}

/// A small command task with fixed id and time, so its encodings do not change between runs.
fn seed_task(n: u128) -> Task {
    let mut task = Task::new(
        TaskSpec::command("echo", vec!["seed".into()]),
        TaskRequirements::generic(1, 10),
    );
    task.id = TaskId(Uuid::from_u128(n));
    task.created_at_utc = 1_700_000_000;
    task.tags = vec!["require:os=linux".into()];
    task
}

fn inbound_frame(dir: &Path) {
    // Framed messages, in both codecs.
    let worker = WorkerMessage::register(Uuid::from_u128(1), caps());
    let task_id = TaskId(Uuid::from_u128(2));
    let clients = [
        ("hello", ClientMessage::Hello),
        ("list_workers", ClientMessage::ListWorkers),
        ("cluster_status", ClientMessage::ClusterStatus),
        ("get_task_status", ClientMessage::GetTaskStatus { task_id }),
        ("cancel_task", ClientMessage::CancelTask { task_id }),
    ];
    for (codec, tag) in [(WireCodec::Bincode, "bin"), (WireCodec::Json, "json")] {
        let bytes = serialize_message(&worker, codec).unwrap();
        put(dir, &format!("worker_register_{tag}"), &frame(&bytes));
        for (name, msg) in &clients {
            let bytes = serialize_message(msg, codec).unwrap();
            put(dir, &format!("client_{name}_{tag}"), &frame(&bytes));
        }
    }
    // Several frames in a row, and raw legacy JSON without a format byte.
    let mut two = frame(&serialize_message(&ClientMessage::Hello, WireCodec::Bincode).unwrap());
    two.extend(frame(
        &serialize_message(&ClientMessage::ListWorkers, WireCodec::Bincode).unwrap(),
    ));
    put(dir, "two_frames_bin", &two);
    put(
        dir,
        "legacy_raw_json",
        &frame(br#"{"type":"Hello","protocol_version":9}"#),
    );
}

fn server_handshake(dir: &Path) {
    // Mode byte (0 = v2, 1 = v3) + what a client sends first.
    let mut v2 = FuzzIo::new(&[]);
    {
        let mut t = MessageTransport::new(&mut v2);
        let secret = ClusterSecret::from_bytes(&TEST_SECRET).unwrap();
        let _ = block_on(client_handshake(&mut t, &secret));
    }
    let mut seed = vec![0u8];
    seed.extend_from_slice(&v2.written);
    put(dir, "v2_hello", &seed);
    // HELLO, then a PROOF-shaped frame (kind 0x03, 32 bytes of MAC): rejected, but parsed.
    let mut proof = vec![0x03, 0x03];
    proof.extend_from_slice(&[0xab; 32]);
    seed.extend(frame(&proof));
    put(dir, "v2_hello_bad_proof", &seed);
    put(dir, "v2_old_version_hello", &{
        let mut hello = vec![0x03, 0x01, 1];
        hello.extend_from_slice(&[7; 32]);
        let mut s = vec![0u8];
        s.extend(frame(&hello));
        s
    });

    let mut v3 = FuzzIo::new(&[]);
    {
        let mut t = MessageTransport::new(&mut v3);
        let client = NodeKeypair::from_private_bytes(TEST_CLIENT_KEY).unwrap();
        let master = NodeKeypair::from_private_bytes(TEST_MASTER_KEY).unwrap();
        let _ = block_on(v3_client_handshake(
            &mut t,
            &client,
            master.public_key(),
            HandshakePurpose::Member,
        ));
    }
    let mut seed = vec![1u8];
    seed.extend_from_slice(&v3.written);
    put(dir, "v3_hello_msg1", &seed);
}

fn tree_manifest(dir: &Path) {
    // The v1 and the v2 encodings.
    let v1 = TreeManifest::new(vec![
        blob_file("a.txt", b"alpha", false),
        blob_file("src/main.rs", b"fn main() {}", true),
    ])
    .unwrap();
    put(dir, "v1_two_files", &v1.encode());
    let v2 = TreeManifest::with_entries(
        vec![blob_file("bin/run.sh", b"#!/bin/sh", true)],
        vec![BlobSymlink {
            path: "link".into(),
            target: "bin/run.sh".into(),
        }],
        vec!["empty".into()],
    )
    .unwrap();
    put(dir, "v2_link_and_empty_dir", &v2.encode());
    put(
        dir,
        "v1_empty",
        &TreeManifest::new(vec![]).unwrap().encode(),
    );
}

fn aead_record(dir: &Path) {
    let messages = [
        (
            "hello_bin",
            serialize_message(&ClientMessage::Hello, WireCodec::Bincode).unwrap(),
        ),
        (
            "list_workers_json",
            serialize_message(&ClientMessage::ListWorkers, WireCodec::Json).unwrap(),
        ),
        (
            "submit_task_bin",
            serialize_message(
                &ClientMessage::SubmitTask {
                    task: seed_task(3),
                    wait: false,
                },
                WireCodec::Bincode,
            )
            .unwrap(),
        ),
        (
            "worker_register_bin",
            serialize_message(
                &WorkerMessage::register(Uuid::from_u128(1), caps()),
                WireCodec::Bincode,
            )
            .unwrap(),
        ),
    ];

    // Mode 0: records sealed by the client, as the server reads them off the wire.
    let (mut writer, _) = derive_aead_keys(&TEST_SESSION_KEY, EndpointRole::Client);
    let mut stream = Vec::new();
    for (name, plain) in &messages {
        let record = writer.encrypt_frame(plain).unwrap();
        stream.extend(frame(&record));
        put(dir, &format!("raw_upto_{name}"), &with_mode(0, &stream));
    }

    // Mode 1: `[len][op][plaintext]` chunks; op 0 keeps a record.
    let op_chunk = |op: u8, plain: &[u8]| with_mode(op, plain);
    let keep: Vec<Vec<u8>> = messages.iter().map(|(_, p)| op_chunk(0, p)).collect();
    put(
        dir,
        "sealed_keep_all",
        &with_mode(1, &join_chunks(keep.iter().map(Vec::as_slice))),
    );
    // Flip a bit in the middle of the second record (op 1, offset 16/32).
    let flip = [
        op_chunk(0, &messages[0].1),
        op_chunk(1 | (16 << 3), &messages[1].1),
    ];
    put(
        dir,
        "sealed_flip_second",
        &with_mode(1, &join_chunks(flip.iter().map(Vec::as_slice))),
    );
    // Drop the first record, replay the second, cut the third to 3/32.
    let mixed = [
        op_chunk(2, &messages[0].1),
        op_chunk(3, &messages[1].1),
        op_chunk(4 | (3 << 3), &messages[2].1),
    ];
    put(
        dir,
        "sealed_drop_replay_cut",
        &with_mode(1, &join_chunks(mixed.iter().map(Vec::as_slice))),
    );
}

fn seed_invite() -> InviteToken {
    let master = NodeKeypair::from_private_bytes(TEST_MASTER_KEY).unwrap();
    InviteToken {
        master: Some("127.0.0.1:8088".into()),
        ticket: None,
        master_key: *master.public_key(),
        invite_id: "0123456789abcdef0123456789abcdef".into(),
        invite_secret: RedactedBytes32([0x44; 32]),
        expires_at: 2_000_000_000,
        roles: vec![MemberRole::Worker, MemberRole::Client],
        require_approval: true,
    }
}

/// The base64url payload of a token or invite, decoded.
fn payload_json(token: &str, prefix: &str) -> Vec<u8> {
    let (text, _) = token[prefix.len()..].rsplit_once('.').unwrap();
    URL_SAFE_NO_PAD.decode(text).unwrap()
}

/// An `invite.oxs` with a cheap Argon2id cost (16 KiB, one pass), fixed salt and nonce, and the
/// test passphrase: the layout of `usb_kit::encrypt_invite_oxs`, which always uses the default
/// cost.
fn cheap_invite_oxs(invite: &str) -> Vec<u8> {
    let (m, t, p) = (16u32, 1u32, 1u32);
    let salt = [0x55u8; 16];
    let nonce = [0x66u8; 12];
    let mut header = Vec::new();
    header.extend_from_slice(INVITE_OXS_MAGIC);
    header.extend_from_slice(&m.to_le_bytes());
    header.extend_from_slice(&t.to_le_bytes());
    header.extend_from_slice(&p.to_le_bytes());
    header.extend_from_slice(&salt);
    header.extend_from_slice(&nonce);
    let params = Params::new(m, t, p, Some(32)).unwrap();
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(TEST_PASSPHRASE.as_bytes(), &salt, &mut key)
        .unwrap();
    let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).unwrap());
    let mut body = invite.as_bytes().to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(&header[..]),
        &mut body,
    )
    .unwrap();
    header.extend_from_slice(&body);
    header
}

fn join_invite(dir: &Path) {
    let secret = ClusterSecret::from_bytes(&TEST_SECRET).unwrap();
    let with_master = JoinToken {
        master: Some("127.0.0.1:8088".into()),
        ticket: None,
        secret: secret.clone(),
    }
    .encode();
    let with_ticket = JoinToken {
        master: None,
        ticket: Some("nodeabc123relay".into()),
        secret,
    }
    .encode();
    let invite = seed_invite().encode();

    // Mode 0: the text piped into `oxideswarm join`.
    put(
        dir,
        "piped_join_token",
        &with_mode(0, format!("{with_master}\n").as_bytes()),
    );
    put(
        dir,
        "piped_invite",
        &with_mode(0, format!("{invite}\n").as_bytes()),
    );
    // Mode 1 and 2: the JSON payloads.
    put(
        dir,
        "join_payload_master",
        &with_mode(1, &payload_json(&with_master, TOKEN_PREFIX)),
    );
    put(
        dir,
        "join_payload_ticket",
        &with_mode(1, &payload_json(&with_ticket, TOKEN_PREFIX)),
    );
    put(
        dir,
        "invite_payload",
        &with_mode(2, &payload_json(&invite, INVITE_PREFIX)),
    );
    // Mode 3: `invite.oxs` files, at the default cost (only validated) and at a cheap cost.
    put(
        dir,
        "invite_oxs_default_cost",
        &with_mode(3, &encrypt_invite_oxs(&invite, TEST_PASSPHRASE).unwrap()),
    );
    put(
        dir,
        "invite_oxs_cheap_cost",
        &with_mode(3, &cheap_invite_oxs(&invite)),
    );
}

fn seed_records() -> Vec<JournalRecord> {
    let task = seed_task(10);
    let id = task.id;
    let worker = Uuid::from_u128(20);
    let attempt = RetryAttempt {
        attempt: 1,
        timestamp_utc: 42,
        failed_worker_id: Some(worker),
        reason: "worker lost".into(),
        exit_code: Some(137),
        error: Some("killed".into()),
    };
    let mut checkpoint = CheckpointData::new(3, vec![1u8, 2, 3]);
    checkpoint.timestamp = 1_700_000_001;
    vec![
        JournalRecord::TaskSubmitted {
            task: Box::new(task),
            priority: 9,
            sequence: 7,
            submitted_at_utc: 11,
        },
        JournalRecord::TaskDispatched {
            task_id: id,
            worker_id: worker,
            timestamp_utc: 12,
        },
        JournalRecord::TaskRunning {
            task_id: id,
            worker_id: worker,
            timestamp_utc: 13,
        },
        JournalRecord::CheckpointRecorded {
            task_id: id,
            checkpoint,
        },
        JournalRecord::TaskRequeued {
            task_id: id,
            state: TaskState::Retrying,
            retry_count: 2,
            failover_count: 1,
            evacuation_count: 3,
            rejection_count: 4,
            avoid_workers: vec![worker],
            retry_attempt: Some(attempt.clone()),
            retry_delay_ms: Some(250),
        },
        JournalRecord::TaskAdopted {
            task_id: id,
            worker_id: worker,
            timestamp_utc: 14,
        },
        JournalRecord::TaskTerminal {
            task_id: id,
            state: TaskState::Failed,
            assigned_worker_id: Some(worker),
            retry_count: 2,
            failover_count: 1,
            evacuation_count: 3,
            rejection_count: 4,
            retry_attempt: Some(attempt),
            result: Some(TaskResult::failure(
                worker,
                id,
                1,
                "out",
                "err",
                9,
                Some("boom".into()),
            )),
            error_message: Some("boom".into()),
            timestamp_utc: 15,
        },
        JournalRecord::TaskEvicted { task_id: id },
        JournalRecord::TaskSubmitterRecorded {
            task_id: id,
            member_id: "0123456789abcdef".into(),
        },
    ]
}

fn store_journal(dir: &Path) {
    // Mode 0: a whole journal of generation 0 with one record of each kind.
    let frames: Vec<Vec<u8>> = seed_records()
        .iter()
        .map(|r| journal_record_frame(r).unwrap())
        .collect();
    let mut journal = journal_header(0).to_vec();
    for f in &frames {
        journal.extend_from_slice(f);
    }
    put(dir, "journal_all_records", &with_mode(0, &journal));
    put(
        dir,
        "journal_torn_tail",
        &with_mode(0, &journal[..journal.len() - 7]),
    );
    put(
        dir,
        "journal_header_only",
        &with_mode(0, &journal_header(0)),
    );
    // Mode 4: the snapshot is one generation newer, so the journal is stale.
    put(dir, "journal_stale", &with_mode(4, &journal));
    // Mode 2: the payloads only; the target writes header, lengths and hashes.
    let payloads: Vec<&[u8]> = frames.iter().map(|f| &f[40..]).collect();
    put(
        dir,
        "journal_framed_payloads",
        &with_mode(2, &join_chunks(payloads)),
    );

    // Mode 1: whole snapshots. Mode 3: the JSON payload only.
    let task = seed_task(11);
    let image = SnapshotImage {
        next_sequence: 2,
        terminal_order: vec![task.id],
        tasks: vec![PersistedTaskEntry {
            priority: 5,
            sequence: 1,
            state: TaskState::Completed,
            assigned_worker_id: Some(Uuid::from_u128(21)),
            submitted_at_utc: 1_700_000_000,
            retry_count: 0,
            failover_count: 0,
            evacuation_count: 0,
            rejection_count: 0,
            avoid_workers: Vec::new(),
            adoptable_by_worker: None,
            fail_if_not_adopted: false,
            retry_history: Vec::new(),
            result: Some(TaskResult::success(
                Uuid::from_u128(21),
                task.id,
                "seed\n",
                5,
                false,
            )),
            error_message: None,
            cold_result: None,
            submitter_member_id: Some("0123456789abcdef".to_string()),
            task,
        }],
    };
    let snapshot = snapshot_image_file(3, &image).unwrap();
    put(dir, "snapshot_one_task", &with_mode(1, &snapshot));
    put(
        dir,
        "snapshot_empty",
        &with_mode(
            1,
            &snapshot_image_file(0, &SnapshotImage::default()).unwrap(),
        ),
    );
    put(
        dir,
        "snapshot_framed_json",
        &with_mode(3, &snapshot[24 + 40..]),
    );
}

/// A `tools/call` request for `name` with `arguments`.
fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

fn mcp_request_line(dir: &Path) {
    let task_id = Uuid::from_u128(7).to_string();
    let lines: Vec<(&str, Value)> = vec![
        // The requests of the lifecycle test in tests/mcp_server_e2e.rs.
        (
            "initialize",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "clientInfo": { "name": "seed-agent", "version": "1.0.0" }
                }
            }),
        ),
        (
            "notifications_initialized",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        ),
        (
            "ping",
            json!({ "jsonrpc": "2.0", "id": "p-1", "method": "ping" }),
        ),
        (
            "tools_list",
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
        ),
        (
            "notifications_cancelled",
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": 6, "reason": "seed" }
            }),
        ),
        // One `tools/call` per tool, with arguments that `validate_tool_arguments` accepts.
        (
            "call_status",
            tool_call(4, "status", json!({ "workers": true, "task_id": task_id })),
        ),
        (
            "call_workers",
            tool_call(
                5,
                "workers",
                json!({ "connected_only": true, "os": "linux", "arch": "x86_64", "gpu_only": false }),
            ),
        ),
        (
            "call_submit_command",
            tool_call(
                6,
                "submit",
                json!({
                    "command": "echo",
                    "args": ["hi"],
                    "env": { "A": "1" },
                    "stdin": "",
                    "cores": 1,
                    "ram_mb": 512,
                    "timeout_secs": 30,
                    "max_retries": 1,
                    "wait": true,
                    "wait_secs": 10,
                    "isolation": "fs",
                    "os": "linux",
                    "arch": "x86_64",
                    "worker": "seed-worker",
                    "require_tags": ["fast"],
                    "tools": ["cargo"],
                    "max_output_bytes": 4096,
                    "verify": 2,
                    "verify_any_system": false
                }),
            ),
        ),
        (
            "call_submit_shell",
            tool_call(
                7,
                "submit",
                json!({ "type": "shell", "script": "echo hi | wc -c", "interpreter": "sh" }),
            ),
        ),
        (
            "call_submit_gpu",
            tool_call(
                8,
                "submit",
                json!({ "type": "gpu", "gpu": true, "matrix_dim": 256, "work_group_size": 16, "vram_mb": 1024 }),
            ),
        ),
        (
            "call_submit_compile",
            tool_call(
                9,
                "submit",
                json!({
                    "type": "compile",
                    "source_files": { "src/main.rs": "fn main() {}\n" },
                    "outputs": ["target/release/*"],
                    "output_dir": "out"
                }),
            ),
        ),
        (
            "call_submit_workspace",
            tool_call(
                10,
                "submit",
                json!({
                    "command": "cargo",
                    "args": ["build"],
                    "workspace": { "name": "demo", "sync_dir": ".", "cwd": "crates/a" }
                }),
            ),
        ),
        (
            "call_task_result",
            tool_call(
                11,
                "task_result",
                json!({ "task_id": task_id, "wait": true, "timeout_secs": 10, "max_output_bytes": 4096 }),
            ),
        ),
        (
            "call_cancel",
            tool_call(12, "cancel", json!({ "task_id": task_id })),
        ),
        (
            "call_doctor",
            tool_call(
                13,
                "doctor",
                json!({ "expect_workers": 2, "timeout_secs": 30, "skip_gpu": true, "skip_spread": true }),
            ),
        ),
        ("call_workspaces", tool_call(14, "workspaces", json!({}))),
        // Malformed lines, refused at different steps.
        (
            "bad_batch_array",
            json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]),
        ),
        (
            "bad_id_object",
            json!({ "jsonrpc": "2.0", "id": {}, "method": "ping" }),
        ),
        (
            "bad_version",
            json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" }),
        ),
        (
            "bad_params_string",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": "x" }),
        ),
        (
            "bad_unknown_method",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" }),
        ),
        (
            "bad_call_unknown_tool",
            tool_call(15, "shutdown", json!({})),
        ),
        (
            "bad_call_task_id",
            tool_call(16, "cancel", json!({ "task_id": "not-a-uuid" })),
        ),
    ];
    for (name, value) in lines {
        put(dir, name, value.to_string().as_bytes());
    }
    put(dir, "bad_not_json", br#"{"jsonrpc":"2.0","#);
}

fn discovery_rendezvous(dir: &Path) {
    // Modes 5 and 6: the HTTP replies to the probes and lookups.
    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n";
    let http = |body: serde_json::Value| format!("{ok}{body}").into_bytes();
    put(
        dir,
        "probe_status_master",
        &with_mode(
            5,
            &http(json!({"master":{"role":"MASTER","host":"seed"},"workers":[{}]})),
        ),
    );
    put(
        dir,
        "probe_status_portal",
        &with_mode(
            5,
            &http(
                json!({"role":"WORKER_PORTAL","redirect_url":"http://192.0.2.7:8080",
                         "master_cluster_addr":"192.0.2.7:8088"}),
            ),
        ),
    );
    let mut signed = MasterBeacon::new("192.0.2.10:8088", "http://192.0.2.10:8080", "seed", 1);
    signed.timestamp = 1_700_000_000;
    signed.sign(
        &ClusterSecret::from_bytes(&TEST_SECRET).expect("test secret"),
        &[0x42u8; DISCOVERY_PROBE_NONCE_LEN],
    );
    let mut reply = ok.as_bytes().to_vec();
    reply.extend_from_slice(&signed.to_bytes().expect("beacon"));
    put(dir, "probe_signed", &with_mode(5, &reply));
    let lease = RendezvousLease::new(
        "192.0.2.10:8088",
        "http://192.0.2.10:8080",
        "seed",
        None,
        1,
        60,
    );
    put(
        dir,
        "lookup_lease",
        &with_mode(6, &http(serde_json::to_value(lease).expect("lease"))),
    );
    put(
        dir,
        "dev_status_challenge",
        &with_mode(
            6,
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"OxideSwarm\"\r\n\r\nno",
        ),
    );

    let secret = ClusterSecret::from_bytes(&TEST_SECRET).expect("test secret");
    let nonce = [0x42u8; DISCOVERY_PROBE_NONCE_LEN];

    // Mode 0: UDP discovery probes & beacons (plain, authenticated, signed, IPv6).
    put(
        dir,
        "udp_plain_probe",
        &with_mode(0, DISCOVERY_MAGIC_REQUEST),
    );
    put(
        dir,
        "udp_auth_probe",
        &with_mode(0, &build_auth_probe(&nonce)),
    );
    let mut beacon = MasterBeacon::new(
        "192.0.2.10:8088",
        "http://192.0.2.10:8080",
        "seed-master",
        3,
    );
    beacon.timestamp = 1_700_000_000;
    put(
        dir,
        "beacon_unsigned",
        &with_mode(0, &beacon.to_bytes().unwrap()),
    );
    beacon.sign(&secret, &nonce);
    put(
        dir,
        "beacon_signed",
        &with_mode(0, &beacon.to_bytes().unwrap()),
    );
    let mut beacon_v6 = MasterBeacon::new(
        "[2001:db8::10]:8088",
        "https://[2001:db8::10]:8443",
        "seed-v6",
        1,
    );
    beacon_v6.timestamp = 1_700_000_000;
    put(
        dir,
        "beacon_ipv6",
        &with_mode(0, &beacon_v6.to_bytes().unwrap()),
    );

    // Mode 1: RendezvousLease JSON (signed and unsigned, IPv4 and IPv6).
    let mut lease = RendezvousLease::new(
        "192.0.2.10:8088",
        "http://192.0.2.10:8080",
        "seed-master",
        None,
        4,
        120,
    );
    lease.timestamp = 1_700_000_000;
    put(
        dir,
        "lease_unsigned",
        &with_mode(1, &serde_json::to_vec(&lease).unwrap()),
    );
    lease.sign(&secret);
    put(
        dir,
        "lease_signed",
        &with_mode(1, &serde_json::to_vec(&lease).unwrap()),
    );

    // Mode 2: X-OxideSwarm-Lease-Auth header (valid key + signed header).
    let key = derive_rendezvous_key(&secret);
    let auth_hdr = sign_rendezvous_read_auth(&secret, &key, 1_700_000_000);
    put(
        dir,
        "read_auth_valid",
        &with_mode(2, format!("{key}\n{auth_hdr}").as_bytes()),
    );
    put(
        dir,
        "read_auth_hdr_only",
        &with_mode(2, auth_hdr.as_bytes()),
    );

    // Mode 3: Host, origin, and rendezvous URL sanitizers.
    for (name, sample) in [
        ("url_http_ipv4", "http://192.0.2.10:8090/v1"),
        ("url_http_ipv6", "http://[2001:db8::1]:8090/rz"),
        ("url_https_origin", "https://grid.example.com:8443/"),
        ("host_port_v4", "192.0.2.10:8088"),
        ("host_port_v6", "[2001:db8::1]:8088"),
        ("candidates_csv", "192.0.2.1, grid.example.com, [::1]"),
    ] {
        put(dir, name, &with_mode(3, sample.as_bytes()));
    }

    // Mode 4: P2P ticket JSON & custom HTTPS relay URL.
    put(
        dir,
        "relay_https_valid",
        &with_mode(4, b"https://relay.example.com:443"),
    );
    put(
        dir,
        "relay_https_ipv6",
        &with_mode(4, b"https://[2001:db8::9]:8443"),
    );
    put(
        dir,
        "ticket_json_shape",
        &with_mode(
            4,
            br#"{"id":"0000000000000000000000000000000000000000000000000000000000000000","addrs":[]}"#,
        ),
    );
}

fn agent_mesh_envelope(dir: &Path) {
    let mut put_mode = |name: &str, mode: u8, payload: &[u8]| {
        let mut out = Vec::with_capacity(1 + payload.len());
        out.push(mode);
        out.extend_from_slice(payload);
        put(dir, name, &out);
    };

    // Mode 0: AgentMeshEnvelope::from_json_str across variants & aliases
    let mode0_cases: [(&str, serde_json::Value); 9] = [
        (
            "m0_register_canonical",
            json!({"type":"NodeRegistration","from":"agent-a","platform":"linux","hostname":"h1","capabilities":{"gpu":true}}),
        ),
        (
            "m0_register_aliases",
            json!({"msg_type":"register","id":"c1","node_id":"agent-b","token":"secret-placeholder"}),
        ),
        (
            "m0_heartbeat",
            json!({"type":"heartbeat","from":"agent-a","cpu_usage_pct":25.0,"memory_free_mb":4096,"active_commands":1}),
        ),
        (
            "m0_node_list",
            json!({"type":"query_nodes","from":"agent-a","filter_platform":"macos"}),
        ),
        (
            "m0_command_request",
            json!({"type":"command_request","from":"agent-a","to":"grid","command":"grid_status","args":{}}),
        ),
        (
            "m0_command_response",
            json!({"type":"command_result","from":"grid","to":"agent-a","status":"ok","exit_code":0,"stdout":"hi","stderr":""}),
        ),
        (
            "m0_data_payload",
            json!({"type":"DataPayload","from":"a","to":"b","content_type":"text/plain","encoding":"base64","data":"aGVsbG8=","sha256":"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824","chunk_index":0,"total_chunks":1}),
        ),
        (
            "m0_delivery_ack",
            json!({"type":"DeliveryAck","from":"b","to":"a","status":"data_received_verified"}),
        ),
        (
            "m0_broadcast",
            json!({"type":"Broadcast","from":"a","to":"all","event":"ping","data":{"ok":true}}),
        ),
    ];
    for (name, val) in mode0_cases {
        put_mode(name, 0, val.to_string().as_bytes());
    }
    put_mode("m0_truncated", 0, br#"{"type":"CommandRequest","#);

    // Mode 1: normalize_json_value + bridge.handle_command
    put_mode(
        "m1_bridge_submit_alias",
        1,
        json!({"msg_type":"route_command","id":"c2","node_id":"agent-a","to":"grid","command":"grid_submit","args":{"command":"echo","args":["hi"],"wait":true}})
            .to_string()
            .as_bytes(),
    );
    put_mode(
        "m1_bridge_non_command",
        1,
        json!({"type":"Heartbeat","from":"agent-a"})
            .to_string()
            .as_bytes(),
    );

    // Mode 2: targeted bridge.execute_command across all 8 grid commands
    let mode2_cases: [(&str, u8, serde_json::Value); 8] = [
        (
            "m2_compute",
            0,
            json!({"test_name":"cpu_burn","iterations":100,"duration_ms":1}),
        ),
        (
            "m2_compile",
            1,
            json!({"source_code":"fn main() {}","release":false}),
        ),
        (
            "m2_submit",
            2,
            json!({"command":"echo","args":["ok"],"files":{"a.txt":"aGVsbG8="},"tags":["require:os=linux"],"wait":false}),
        ),
        ("m2_status", 3, json!({"task_id":"not-a-uuid"})),
        (
            "m2_result",
            4,
            json!({"task_id":"00000000-0000-0000-0000-000000000001","wait":false}),
        ),
        (
            "m2_cancel",
            5,
            json!({"task_id":"00000000-0000-0000-0000-000000000001"}),
        ),
        (
            "m2_3d_generate",
            6,
            json!({"prompt":"cube","provider":"sdf","format":"glb"}),
        ),
        (
            "m2_auto_rig",
            7,
            json!({"preset":"biped","mesh_data":"Z2xURg==","preferred_provider":"rust"}),
        ),
    ];
    for (name, cmd_idx, args) in mode2_cases {
        let mut buf = vec![cmd_idx];
        buf.extend_from_slice(args.to_string().as_bytes());
        put_mode(name, 2, &buf);
    }

    // Mode 3: node_id, origin_is_loopback, remote_backend helpers
    for (name, raw) in [
        ("m3_origin_localhost", "http://localhost:8080"),
        ("m3_origin_ipv6", "ws://[::1]:9000"),
        ("m3_origin_sub", "https://sub.localhost:443"),
        ("m3_origin_evil", "http://localhost@evil.example"),
        ("m3_node_reserved", "grid-master"),
        ("m3_node_valid", "agent-mac-ag"),
        ("m3_addr_ipv6", "[::1]:8088"),
    ] {
        put_mode(name, 3, raw.as_bytes());
    }

    // Mode 4: verify_sha256 + new_data_payload_chunks
    let mut m4 = vec![5u8];
    m4.extend_from_slice(b"hello");
    m4.extend_from_slice(b"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
    put_mode("m4_sha256_valid", 4, &m4);
}

fn build_tar_gz_seed(entry_name: &str, payload: &[u8]) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    let mut hdr = [0u8; 512];
    let name_bytes = entry_name.as_bytes();
    let n = name_bytes.len().min(100);
    hdr[..n].copy_from_slice(&name_bytes[..n]);
    hdr[100..108].copy_from_slice(b"0000755\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_octal = format!("{:011o}\0", payload.len());
    hdr[124..136].copy_from_slice(size_octal.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let chksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let chksum_str = format!("{chksum:06o}\0 ");
    hdr[148..156].copy_from_slice(chksum_str.as_bytes());

    let mut tar = Vec::new();
    tar.extend_from_slice(&hdr);
    tar.extend_from_slice(payload);
    let rem = payload.len() % 512;
    if rem != 0 {
        tar.extend(std::iter::repeat_n(0u8, 512 - rem));
    }
    tar.extend(std::iter::repeat_n(0u8, 1024));

    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar).unwrap();
    enc.finish().unwrap()
}

fn build_stored_zip_seed(entry_name: &str, payload: &[u8]) -> Vec<u8> {
    // Minimal stored (method 0) ZIP archive with local header + central directory + EOCD.
    let crc = {
        let mut c: u32 = 0xFFFF_FFFF;
        for &b in payload {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0xEDB8_8320
                } else {
                    c >> 1
                };
            }
        }
        !c
    };
    let name = entry_name.as_bytes();
    let mut z = Vec::new();
    // Local file header
    z.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    z.extend_from_slice(&20u16.to_le_bytes()); // version needed
    z.extend_from_slice(&0u16.to_le_bytes()); // flags
    z.extend_from_slice(&0u16.to_le_bytes()); // stored
    z.extend_from_slice(&0u16.to_le_bytes()); // time
    z.extend_from_slice(&0u16.to_le_bytes()); // date
    z.extend_from_slice(&crc.to_le_bytes());
    z.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    z.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    z.extend_from_slice(&(name.len() as u16).to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes()); // extra len
    z.extend_from_slice(name);
    z.extend_from_slice(payload);

    let cd_offset = z.len() as u32;
    // Central directory header
    z.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    z.extend_from_slice(&20u16.to_le_bytes());
    z.extend_from_slice(&20u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&crc.to_le_bytes());
    z.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    z.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    z.extend_from_slice(&(name.len() as u16).to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u32.to_le_bytes());
    z.extend_from_slice(&0u32.to_le_bytes()); // local header offset
    z.extend_from_slice(name);
    let cd_size = (z.len() as u32) - cd_offset;

    // EOCD
    z.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z.extend_from_slice(&1u16.to_le_bytes());
    z.extend_from_slice(&1u16.to_le_bytes());
    z.extend_from_slice(&cd_size.to_le_bytes());
    z.extend_from_slice(&cd_offset.to_le_bytes());
    z.extend_from_slice(&0u16.to_le_bytes());
    z
}

fn update_manifest_and_sums(dir: &Path) {
    // Mode 6: `SHA256SUMS` of `usb create`. Mode 7: HTTP responses; the byte after the mode picks
    // the read size and the body limit.
    let sums = format!(
        "{}  one.tar.gz\n{} *two.zip\n",
        "0".repeat(64),
        "A".repeat(64)
    );
    put(dir, "m6_sums", &with_mode(6, sums.as_bytes()));
    for (name, sel, response) in [
        (
            "m7_length",
            0xc3u8,
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
        ),
        (
            "m7_chunked",
            0xc0,
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;x=1\r\nhello\r\n0\r\n\r\n",
        ),
        (
            "m7_redirect",
            0x80,
            "HTTP/1.1 302 Found\r\nLocation: /next\r\n\r\n",
        ),
    ] {
        let mut body = vec![sel];
        body.extend_from_slice(response.as_bytes());
        put(dir, name, &with_mode(7, &body));
    }

    let put_mode = |name: &str, mode: u8, payload: &[u8]| {
        let mut out = Vec::with_capacity(1 + payload.len());
        out.push(mode);
        out.extend_from_slice(payload);
        put(dir, name, &out);
    };

    // Mode 0: ReleaseMetadata JSON
    put_mode(
        "m0_release_valid",
        0,
        json!({
            "tag_name": "v0.4.9",
            "html_url": "https://github.com/DuongNAD/OxideSwarm/releases/tag/v0.4.9",
            "assets": [
                {"name": "SHA256SUMS", "browser_download_url": "https://github.com/DuongNAD/OxideSwarm/releases/download/v0.4.9/SHA256SUMS"},
                {"name": "SHA256SUMS.sig", "browser_download_url": "https://objects.githubusercontent.com/sig"}
            ]
        })
        .to_string()
        .as_bytes(),
    );
    put_mode("m0_release_bad", 0, br#"{"tag_name":"v0.4.9","assets":[{"#);

    // Mode 1: SemVer & URLs
    for (name, raw) in [
        ("m1_semver_plain", "v0.4.9"),
        ("m1_semver_pre", "0.5.0-rc.1+build.42"),
        (
            "m1_url_github",
            "https://github.com/DuongNAD/OxideSwarm/releases/download/v0.4.9/SHA256SUMS",
        ),
        ("m1_url_loopback", "http://127.0.0.1:8080/releases/latest"),
        ("m1_url_evil_creds", "https://user:pass@github.com/file"),
    ] {
        put_mode(name, 1, raw.as_bytes());
    }

    // Mode 2: Ed25519 signature decoding (raw 64, 128 hex, base64)
    put_mode("m2_sig_raw64", 2, &[0x42u8; 64]);
    put_mode("m2_sig_hex128", 2, &"ab".repeat(64).into_bytes());
    put_mode(
        "m2_sig_b64",
        2,
        b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
    );

    // Mode 3: SHA256SUMS parsing
    put_mode(
        "m3_sums_valid",
        3,
        b"# release checksums\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  oxideswarm-0.4.9-x86_64-unknown-linux-gnu.tar.gz\nfedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210 *./oxideswarm-0.4.9-x86_64-pc-windows-msvc.zip\n",
    );
    put_mode(
        "m3_sums_conflict",
        3,
        b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  oxideswarm-0.4.9-x86_64-unknown-linux-gnu.tar.gz\nffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff  oxideswarm-0.4.9-x86_64-unknown-linux-gnu.tar.gz\n",
    );

    // Mode 4: archive entry paths
    for (name, raw) in [
        ("m4_path_ok", "oxideswarm-0.4.9/oxideswarm"),
        ("m4_path_traversal", "../oxideswarm"),
        ("m4_path_drive", "C:\\oxideswarm.exe"),
    ] {
        put_mode(name, 4, raw.as_bytes());
    }

    // Mode 5: real tar.gz and zip archives
    let mut tar_seed = vec![0u8];
    tar_seed.extend_from_slice(&build_tar_gz_seed(
        "oxideswarm-0.4.9/oxideswarm",
        b"#!/bin/sh\necho ok\n",
    ));
    put_mode("m5_valid_targz", 5, &tar_seed);

    let mut zip_seed = vec![1u8];
    zip_seed.extend_from_slice(&build_stored_zip_seed(
        "oxideswarm-0.4.9/oxideswarm.exe",
        b"MZfake",
    ));
    put_mode("m5_valid_zip", 5, &zip_seed);
}

fn peer_frames_and_extensions(dir: &Path) {
    use rusty_grid_core::blob::{BlobId, OutputPattern};
    use rusty_grid_core::blob_transfer::{BlobReply, BlobRequest};
    use rusty_grid_core::noise_auth::RedactedBytes32;
    use rusty_grid_core::protocol::{
        serialize_message, ClientMessage, ClientResponse, MasterMessage, WireCodec,
        PROTOCOL_VERSION_MIN_COMPATIBLE,
    };
    use rusty_grid_core::task::{Task, TaskId, TaskRequirements, TaskSpec};
    use rusty_grid_fuzz::{frame, join_chunks};

    let put_mode = |name: &str, mode: u8, payload: &[u8]| {
        let mut out = Vec::with_capacity(1 + payload.len());
        out.push(mode);
        out.extend_from_slice(payload);
        put(dir, name, &out);
    };

    // Mode 0: MasterMessage, ClientResponse, BlobReply, BlobRequest frames (both codecs)
    let assign = MasterMessage::AssignTask {
        task: Task::new(
            TaskSpec::command("echo", vec!["seed".into()]),
            TaskRequirements::generic(1, 64),
        ),
    };
    for (codec_name, codec) in [("bin", WireCodec::Bincode), ("json", WireCodec::Json)] {
        let mut b = vec![0u8];
        b.extend_from_slice(&frame(&serialize_message(&assign, codec).unwrap()));
        put_mode(&format!("m0_master_assign_{codec_name}"), 0, &b);

        let resp = ClientResponse::Hello {
            min_compatible_version: PROTOCOL_VERSION_MIN_COMPATIBLE,
        };
        let mut r = vec![1u8];
        r.extend_from_slice(&frame(&serialize_message(&resp, codec).unwrap()));
        put_mode(&format!("m0_client_resp_{codec_name}"), 0, &r);

        let breply = BlobReply::NotFound {
            id: BlobId::of(b"seed"),
        };
        let mut br = vec![2u8];
        br.extend_from_slice(&frame(&serialize_message(&breply, codec).unwrap()));
        put_mode(&format!("m0_blob_reply_{codec_name}"), 0, &br);

        let breq = BlobRequest::Missing {
            ids: vec![BlobId::of(b"seed")],
        };
        let mut bq = vec![3u8];
        bq.extend_from_slice(&frame(&serialize_message(&breq, codec).unwrap()));
        put_mode(&format!("m0_blob_req_{codec_name}"), 0, &bq);
    }

    // Mode 1: client handshakes reading crafted auth frames (v2, v3 Normal, v3 Enroll)
    for (idx, name) in [
        (0u8, "m1_v2_reject"),
        (1u8, "m1_v3_normal_reject"),
        (2u8, "m1_v3_enroll_reject"),
    ] {
        let mut b = vec![idx];
        let mut reject_body = vec![0x03u8];
        reject_body.extend_from_slice(b"REJECT:authentication failed");
        b.extend_from_slice(&frame(&reject_body));
        put_mode(name, 1, &b);
    }

    // Mode 2: v3_server_confirm_first_record (Normal + Enroll, raw + sealed)
    let hello_bin = serialize_message(&ClientMessage::Hello, WireCodec::Bincode).unwrap();
    let mut m2_normal_sealed = vec![2u8]; // flags: Normal (0) + seal (2)
    m2_normal_sealed.extend_from_slice(&hello_bin);
    put_mode("m2_v3_normal_sealed_hello", 2, &m2_normal_sealed);

    let enroll_json = serialize_message(
        &ClientMessage::Enroll {
            invite_id: "01".repeat(16),
            proof: RedactedBytes32([0u8; 32]),
            name: "fuzz-node".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        },
        WireCodec::Json,
    )
    .unwrap();
    let mut m2_enroll_sealed = vec![3u8]; // flags: Enroll (1) + seal (2)
    m2_enroll_sealed.extend_from_slice(&enroll_json);
    put_mode("m2_v3_enroll_sealed", 2, &m2_enroll_sealed);

    let mut m2_raw_bad = vec![0u8]; // flags: Normal (0) + raw (0)
    m2_raw_bad.extend_from_slice(&frame(b"\x01{\"type\":\"Hello\"}"));
    put_mode("m2_v3_raw_plaintext_refused", 2, &m2_raw_bad);

    // Mode 3: Placement tags and task extensions
    let _ = TaskId::new();
    let p3 = join_chunks([
        b"require:os=linux".as_slice(),
        b"require:arch=x86_64".as_slice(),
        b"require:iso=fs".as_slice(),
        b"require:tool=cargo".as_slice(),
        b"opt:repeatable".as_slice(),
        &[0x01, 0x80, 0x00, 0xaa, 0xbb], // experimental non-critical ext 0x8001
    ]);
    put_mode("m3_placement_and_ext", 3, &p3);

    // Mode 4: Blob paths, output patterns, symlink targets
    let _ = OutputPattern::parse("out/**/*.bin");
    for (name, raw) in [
        ("m4_blob_path_ok", "dir/sub/file.bin"),
        ("m4_blob_glob", "out/**/*.json"),
        (
            "m4_blob_hex",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ),
    ] {
        put_mode(name, 4, raw.as_bytes());
    }
    let mut m4_sym = vec![9u8];
    m4_sym.extend_from_slice(b"a/b/link1../target.txt");
    put_mode("m4_symlink_pair", 4, &m4_sym);
}

fn pair_exchange(dir: &Path) {
    use rusty_grid_fuzz::frame;

    let put_mode = |name: &str, mode: u8, payload: &[u8]| {
        let mut out = Vec::with_capacity(1 + payload.len());
        out.push(mode);
        out.extend_from_slice(payload);
        put(dir, name, &out);
    };

    // Mode 0: inviter stream inputs (33-byte SPAKE2-shaped frame + 32-byte confirm frame)
    let mut m0 = frame(&[0x42u8; 33]);
    m0.extend_from_slice(&frame(&[0x11u8; 32]));
    put_mode("m0_inviter_two_frames", 0, &m0);
    put_mode("m0_inviter_oversized_hdr", 0, &0x0001_0000u32.to_be_bytes());

    // Mode 1: joiner stream inputs
    let mut m1 = frame(&[0x55u8; 33]);
    m1.extend_from_slice(&frame(&[0x22u8; 32]));
    m1.extend_from_slice(&frame(&[0x33u8; 48]));
    put_mode("m1_joiner_three_frames", 1, &m1);

    // Mode 2: UDP discovery query, reply, and PairPendingNotice JSON
    put_mode(
        "m2_udp_query",
        2,
        json!({"kind":"oxideswarm-pair-query","v":1,"nameplate":"42"})
            .to_string()
            .as_bytes(),
    );
    put_mode(
        "m2_udp_reply",
        2,
        json!({"kind":"oxideswarm-pair-reply","v":1,"nameplate":"42","tcp_port":41234})
            .to_string()
            .as_bytes(),
    );
    put_mode(
        "m2_pending_notice",
        2,
        json!({"pending_id":"0123456789abcdef","node_name":"mac-worker","pairing_code":"123456","node_fingerprint":"0123-4567-89ab-cdef"})
            .to_string()
            .as_bytes(),
    );

    // Mode 3: PairCode::parse & parse_pair_host
    for (name, raw) in [
        ("m3_code_valid", "42-abandon-ability"),
        ("m3_code_typo", "7-roket-violin"),
        ("m3_code_secret_prefix", "oxs1-invite:abc"),
        ("m3_host_ipv4", "192.168.1.5:41234"),
        ("m3_host_ipv6", "[::1]:41234"),
    ] {
        put_mode(name, 3, raw.as_bytes());
    }

    // Mode 4: HKDF + AEAD open
    let mut m4 = vec![0u8; 8];
    m4.push(32u8); // split at 32 bytes key material
    m4.extend_from_slice(&[0xaa; 32]);
    m4.extend_from_slice(&[0xbb; 32]);
    put_mode("m4_aead_sample", 4, &m4);
}

fn dashboard_json(dir: &Path) {
    let put_mode = |name: &str, mode: u8, payload: &[u8]| {
        let mut out = Vec::with_capacity(1 + payload.len());
        out.push(mode);
        out.extend_from_slice(payload);
        put(dir, name, &out);
    };

    // Mode 0: SubmitTaskPayload & RunModePayload
    put_mode(
        "m0_submit_valid",
        0,
        json!({"command":"echo hi","cores":2,"ram_mb":512,"timeout_secs":30,"gpu_required":false})
            .to_string()
            .as_bytes(),
    );
    put_mode(
        "m0_submit_gpu_vram",
        0,
        json!({"command":"run-gpu","cores":1,"vram_mb":4096})
            .to_string()
            .as_bytes(),
    );
    put_mode(
        "m0_run_mode_valid",
        0,
        json!({"mode":"test","action":"unit","iterations":3})
            .to_string()
            .as_bytes(),
    );

    // Mode 1: DiscoveryProbeQuery nonce
    put_mode("m1_nonce_valid", 1, b"0123456789abcdef0123456789abcdef");
    put_mode("m1_nonce_short", 1, b"deadbeef");

    // Mode 2: WebSocket client text action
    put_mode("m2_ws_snapshot", 2, br#"{"action":"snapshot"}"#);
    put_mode("m2_ws_other", 2, br#"{"action":"ping"}"#);

    // Mode 3: Member management payloads & validators
    put_mode(
        "m3_approve_valid",
        3,
        json!({"pairing_code":"123-456","fingerprint":"0123-4567-89ab-cdef"})
            .to_string()
            .as_bytes(),
    );
    put_mode(
        "m3_rename_valid",
        3,
        json!({"name":"mac-worker"}).to_string().as_bytes(),
    );
    put_mode(
        "m3_create_invite",
        3,
        json!({"roles":["worker","client"],"max_uses":2,"expires_in_secs":3600,"require_approval":true})
            .to_string()
            .as_bytes(),
    );

    // Mode 4: Auth header/query + route classification
    put_mode(
        "m4_auth_bearer",
        4,
        b"\x00authorization\nBearer test-token-123\ntoken=abc\n/api/status",
    );
    put_mode(
        "m4_auth_apikey_post",
        4,
        b"\x01x-api-key\nmy-key\n\n/api/tasks",
    );
    put_mode(
        "m4_auth_discovery",
        4,
        b"\x00\n\nnonce=0123456789abcdef0123456789abcdef\n/api/discovery/probe",
    );
}

fn cold_results_spill(dir: &Path) {
    let ok = TaskResult::success(
        Uuid::nil(),
        TaskId::new(),
        b"hello cold spill".to_vec(),
        42,
        false,
    );
    let (ok_bin, ok_framed) = rusty_grid_master::cold_results::fuzzing::encode_seed_pair(&ok);
    put(dir, "valid_framed_success", &with_mode(0, &ok_framed));
    put(dir, "valid_bincode_success", &with_mode(1, &ok_bin));

    let fail = TaskResult::failure(
        Uuid::nil(),
        TaskId::new(),
        1,
        b"out".to_vec(),
        b"exit status 1".to_vec(),
        99,
        Some("exit status 1".into()),
    );
    let (fail_bin, fail_framed) = rusty_grid_master::cold_results::fuzzing::encode_seed_pair(&fail);
    put(dir, "valid_framed_failure", &with_mode(0, &fail_framed));
    put(dir, "valid_bincode_failure", &with_mode(1, &fail_bin));
}

fn task_output(dir: &Path) {
    let compiler = json!({"reason":"compiler-message","message":{"level":"error",
        "message":"mismatched types","code":{"code":"E0308"},
        "spans":[{"is_primary":true,"file_name":"src/lib.rs","line_start":3}]}});
    put(
        dir,
        "m0_compiler",
        &with_mode(0, format!("{compiler}\n").as_bytes()),
    );
    put(
        dir,
        "m0_libtest",
        &with_mode(
            0,
            b"test a::b ... FAILED\n\n---- a::b stdout ----\nthread 'a::b' panicked at src/lib.rs:4:5:\nboom\n\nfailures:\n    a::b\n",
        ),
    );
    put(
        dir,
        "m0_nextest",
        &with_mode(
            0,
            b"FAIL [ 0.01s] crate a::b\n--- STDERR: crate a::b ---\nthread 'a::b' panicked at 'x', src/lib.rs:4:5\n",
        ),
    );
    let record = json!({"task":"T1","commit":"0123456789abcdef","ok":false,"cells":[{
        "profile":"test","os":"linux","worker":"w1","toolchain":"1.96","exit":101,"secs":1.5,
        "task_id":"abc"}]});
    put(
        dir,
        "m1_record",
        &with_mode(1, record.to_string().as_bytes()),
    );
    put(
        dir,
        "m1_array",
        &with_mode(1, json!([record, record]).to_string().as_bytes()),
    );
    let manifest = json!({"binaries":[
        {"rel_path":"out/bins/000-a","target_name":"a","package_name":"a","manifest_dir":".",
         "tests":["t1","t2","t2"]},
        {"rel_path":"out/bins/001-b","target_name":"b","package_name":"b",
         "manifest_dir":"crates/b","tests":["t3"]}]});
    put(
        dir,
        "m2_manifest",
        &with_mode(2, manifest.to_string().as_bytes()),
    );
    put(
        dir,
        "m3_artifact",
        &with_mode(
            3,
            br#"{"reason":"compiler-artifact","profile":{"test":true},"executable":"/t/a","n":12,"s":"\u00e9\ud83e\udd80\n"}"#,
        ),
    );
    put(
        dir,
        "m3_libtest",
        &with_mode(
            3,
            b"a::b\nc\x1etest a::b ... ok\ntest c - should panic ... FAILED\n",
        ),
    );
    put(
        dir,
        "m4_markers",
        &with_mode(
            4,
            b"[PROGRESS: 45%] mesh\n[ENGINE: TripoSR-CPU]\n[DEVICE] cpu\n{\"key\":\"a\",\"value\":1}\nword\t2\nword 3\n",
        ),
    );
    // A `.glb` of one JSON chunk: magic, version 2, total length, chunk length, chunk type.
    let json = br#"{"asset":{"version":"2.0"}} "#;
    let mut glb = b"glTF".to_vec();
    for word in [2, 20 + json.len() as u32, json.len() as u32, 0x4E4F_534A] {
        glb.extend_from_slice(&word.to_le_bytes());
    }
    glb.extend_from_slice(json);
    put(dir, "m4_glb", &with_mode(4, &glb));
}

/// Writes the seeds of one target into the directory it is given.
type SeedWriter = fn(&Path);

fn main() {
    let wanted: Vec<String> = std::env::args().skip(1).collect();
    let root = Path::new("corpus");
    let targets: [(&str, SeedWriter); 15] = [
        ("inbound_frame", inbound_frame),
        ("server_handshake", server_handshake),
        ("tree_manifest", tree_manifest),
        ("aead_record", aead_record),
        ("join_invite", join_invite),
        ("store_journal", store_journal),
        ("mcp_request_line", mcp_request_line),
        ("discovery_rendezvous", discovery_rendezvous),
        ("agent_mesh_envelope", agent_mesh_envelope),
        ("update_manifest_and_sums", update_manifest_and_sums),
        ("peer_frames_and_extensions", peer_frames_and_extensions),
        ("pair_exchange", pair_exchange),
        ("dashboard_json", dashboard_json),
        ("cold_results_spill", cold_results_spill),
        ("task_output", task_output),
    ];
    for name in &wanted {
        assert!(
            targets.iter().any(|(t, _)| t == name),
            "unknown target {name}"
        );
    }
    for (name, write) in targets {
        if wanted.is_empty() || wanted.iter().any(|w| w == name) {
            write(&root.join(name));
        }
    }
}
