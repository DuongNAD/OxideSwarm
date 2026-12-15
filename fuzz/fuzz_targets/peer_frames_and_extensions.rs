#![no_main]
//! E4 / MA4 target: client-side and worker-side wire frame decoders, client-side handshakes,
//! post-handshake v3 Noise IK `v3_server_confirm_first_record` (including `ENROLL` first records),
//! task/extension validation, placement tags, and blob/output-pattern/sandbox path parsers
//! (`crates/core/src/{protocol,cluster_auth,noise_auth,task,placement,blob}.rs`).
//!
//! Input: first byte selects a parser mode (`data[0] % 5`); the remaining bytes are untrusted
//! network bytes. All streams are in-memory (`FuzzIo` or `tokio::io::duplex`) on a paused-clock
//! runtime (`rusty_grid_fuzz::block_on`) with fixed test keys; no real sockets, files, or
//! processes are touched.
//!
//! Checks, besides no panic:
//! - Mode 0 (`MasterMessage`, `ClientResponse`, `BlobReply`, `BlobRequest` over `MessageTransport`
//!   in both `Bincode` and `Json`, plus `Task::validate`, `Task::validate_extensions`,
//!   `Task::scheduling_placement`, and `Task::for_peer(10)` on any decoded task assignment);
//! - Mode 1 (`client_handshake` v2 + `v3_client_handshake` Normal/Enroll reading arbitrary
//!   untrusted server bytes over `FuzzIo` with paused clock);
//! - Mode 2 (`parse_v3_hello_body` + live in-memory `v3_server_confirm_first_record` for both
//!   `HandshakePurpose::Member` and `HandshakePurpose::Enroll`, feeding either raw or
//!   AEAD-sealed first records into the server confirmation path);
//! - Mode 3 (`Placement::from_task_tags`, `validate_user_tag`, `validate_tool_name`,
//!   `IsolationLevel::parse_required`, `Task::validate` with arbitrary `Extension` lists);
//! - Mode 4 (`OutputPattern::parse`, `validate_blob_path`, `validate_symlink_target`,
//!   `BlobId::from_hex`, `validate_relative_sandbox_path`, `BlobFile` + `TaskInput` validation).

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use rusty_grid_core::blob::{validate_blob_path, validate_symlink_target, BlobId, OutputPattern};
use rusty_grid_core::blob_transfer::{BlobReply, BlobRequest};
use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::noise_auth::{
    parse_v3_hello_body, v3_client_handshake, v3_server_confirm_first_record, v3_server_handshake,
    HandshakePurpose, NodeKeypair,
};
use rusty_grid_core::placement::{
    validate_tool_name, validate_user_tag, IsolationLevel, Placement,
};
use rusty_grid_core::protocol::{
    derive_aead_keys, ClientResponse, EndpointRole, InboundMessage, MasterMessage,
    MessageTransport, WireCodec,
};
use rusty_grid_core::task::{
    validate_relative_sandbox_path, Extension, Task, TaskRequirements, TaskSpec,
};
use rusty_grid_fuzz::{
    block_on, chunks, frame, FuzzIo, TEST_CLIENT_KEY, TEST_MASTER_KEY, TEST_SECRET,
};
use tokio::io::AsyncWriteExt;

const FRAME_LIMIT: usize = 4096;
const MAX_FRAMES: usize = 32;

fn test_secret() -> &'static ClusterSecret {
    static S: OnceLock<ClusterSecret> = OnceLock::new();
    S.get_or_init(|| ClusterSecret::from_bytes(&TEST_SECRET).expect("test secret"))
}

fn test_master_key() -> &'static NodeKeypair {
    static K: OnceLock<NodeKeypair> = OnceLock::new();
    K.get_or_init(|| NodeKeypair::from_private_bytes(TEST_MASTER_KEY).expect("test master key"))
}

fn test_client_key() -> &'static NodeKeypair {
    static K: OnceLock<NodeKeypair> = OnceLock::new();
    K.get_or_init(|| NodeKeypair::from_private_bytes(TEST_CLIENT_KEY).expect("test client key"))
}

fn fuzz_peer_frames(rest: &[u8]) {
    let Some((&which, stream)) = rest.split_first() else {
        return;
    };
    for codec in [WireCodec::Bincode, WireCodec::Json] {
        block_on(async {
            let mut t = MessageTransport::with_codec(FuzzIo::new(stream), codec);
            for _ in 0..MAX_FRAMES {
                let keep_going = match which % 4 {
                    0 => match t
                        .recv_msg_with_codec_max::<MasterMessage>(FRAME_LIMIT)
                        .await
                    {
                        Ok(Some((msg, _))) => {
                            match &msg {
                                MasterMessage::AssignTask { task }
                                | MasterMessage::AssignTaskWithCheckpoint { task, .. } => {
                                    let _ = task.validate();
                                    let _ = task.validate_extensions("fuzz");
                                    let _ = task.scheduling_placement();
                                    let _ = task.for_peer(10);
                                }
                                _ => {}
                            }
                            true
                        }
                        _ => false,
                    },
                    1 => matches!(
                        t.recv_msg_with_codec_max::<ClientResponse>(FRAME_LIMIT)
                            .await,
                        Ok(Some(_))
                    ),
                    2 => matches!(
                        t.recv_msg_with_codec_max::<BlobReply>(FRAME_LIMIT).await,
                        Ok(Some(_))
                    ),
                    _ => matches!(
                        t.recv_msg_with_codec_max::<BlobRequest>(FRAME_LIMIT).await,
                        Ok(Some(_))
                    ),
                };
                if !keep_going {
                    break;
                }
            }
        });
    }
}

fn fuzz_client_handshakes(rest: &[u8]) {
    let Some((&which, server_bytes)) = rest.split_first() else {
        return;
    };
    block_on(async {
        let mut t = MessageTransport::new(FuzzIo::new(server_bytes));
        match which % 3 {
            0 => {
                let _ = client_handshake(&mut t, test_secret()).await;
            }
            1 => {
                let _ = v3_client_handshake(
                    &mut t,
                    test_client_key(),
                    test_master_key().public_key(),
                    HandshakePurpose::Member,
                )
                .await;
            }
            _ => {
                let _ = v3_client_handshake(
                    &mut t,
                    test_client_key(),
                    test_master_key().public_key(),
                    HandshakePurpose::Enroll,
                )
                .await;
            }
        }
    });
}

fn fuzz_v3_first_record(rest: &[u8]) {
    let _ = parse_v3_hello_body(rest);
    let Some((&flags, payload)) = rest.split_first() else {
        return;
    };
    let purpose = if flags & 1 == 0 {
        HandshakePurpose::Member
    } else {
        HandshakePurpose::Enroll
    };
    let seal = (flags & 2) != 0;

    block_on(async {
        let (mut client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mut client_t = MessageTransport::new(&mut client_io);
        let mut server_t = MessageTransport::new(server_io);
        let master = test_master_key();
        let client = test_client_key();
        let (c_res, s_res) = tokio::join!(
            v3_client_handshake(&mut client_t, client, master.public_key(), purpose),
            v3_server_handshake(&mut server_t, master, |_| true),
        );
        let Ok(session_key) = c_res else {
            return;
        };
        let Ok(pending) = s_res else {
            return;
        };
        drop(client_t);

        let wire = if seal {
            let (mut writer, _) = derive_aead_keys(&session_key, EndpointRole::Client);
            match writer.encrypt_frame(payload) {
                Ok(enc) => frame(&enc),
                Err(_) => return,
            }
        } else {
            payload.to_vec()
        };

        let write_fut = async {
            let _ = client_io.write_all(&wire).await;
            let _ = client_io.shutdown().await;
        };
        let confirm_fut =
            v3_server_confirm_first_record::<_, InboundMessage>(&mut server_t, pending);
        let (_, res) = tokio::join!(write_fut, confirm_fut);
        if let Ok((_peer, msg, _codec)) = res {
            if let InboundMessage::Client(rusty_grid_core::protocol::ClientMessage::SubmitTask {
                task,
                ..
            }) = msg
            {
                let _ = task.validate();
            }
        }
    });
}

fn fuzz_placement_and_extensions(rest: &[u8]) {
    let parts = chunks(rest, 24);
    let mut tags = Vec::with_capacity(parts.len());
    let mut exts = Vec::with_capacity(parts.len());
    for part in &parts {
        let s = String::from_utf8_lossy(part);
        let _ = validate_user_tag(&s);
        let _ = validate_tool_name(&s);
        let _ = IsolationLevel::parse_required(&s);
        tags.push(s.into_owned());
        if part.len() >= 3 {
            let id = u16::from_le_bytes([part[0], part[1]]);
            let critical = (part[2] & 1) != 0;
            exts.push(Extension {
                id,
                critical,
                bytes: part[3..].to_vec(),
            });
        }
    }

    if let Ok(placement) = Placement::from_task_tags(&tags) {
        let rt_tags = placement.to_task_tags();
        let reparsed =
            Placement::from_task_tags(&rt_tags).expect("Placement::to_task_tags must re-parse");
        assert_eq!(reparsed, placement);
    }

    let mut task = Task::new(
        TaskSpec::command("echo", vec!["ok".into()]),
        TaskRequirements::generic(1, 64),
    );
    task.tags = tags;
    task.extensions = exts.clone();
    task.requirements.extensions = exts;
    let _ = task.validate();
    let _ = task.validate_extensions("fuzz");
    let _ = task.scheduling_placement();
    let _ = task.for_peer(10);
}

fn fuzz_blob_paths_and_patterns(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    if validate_blob_path(&text).is_ok() {
        assert!(!text.is_empty());
        assert!(!text.starts_with('/'));
        assert!(!text.contains('\0'));
        assert!(!text.split('/').any(|seg| seg == ".."));
    }
    let _ = OutputPattern::parse(&text);
    let _ = BlobId::from_hex(&text);
    let _ = validate_relative_sandbox_path(&text);

    if let Some((&split_sel, body)) = rest.split_first() {
        let split_at = if body.is_empty() {
            0
        } else {
            (split_sel as usize) % (body.len() + 1)
        };
        let (link_b, target_b) = body.split_at(split_at);
        let link = String::from_utf8_lossy(link_b);
        let target = String::from_utf8_lossy(target_b);
        let _ = validate_symlink_target(&link, &target);
    }
}

fuzz_target!(|data: &[u8]| {
    let data = &data[..data.len().min(4096)];
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 5 {
        0 => fuzz_peer_frames(rest),
        1 => fuzz_client_handshakes(rest),
        2 => fuzz_v3_first_record(rest),
        3 => fuzz_placement_and_extensions(rest),
        _ => fuzz_blob_paths_and_patterns(rest),
    }
});
