use bytes::Bytes;
use std::collections::HashMap;
use uuid::Uuid;

use crate::capabilities::WorkerCapabilities;
use crate::task::{Task, TaskId, TaskRequirements, TaskSpec, TaskStatus};

use super::*;

#[test]
fn test_worker_message_roundtrip() {
    let worker_id = Uuid::new_v4();
    let task_id = TaskId::new();

    let messages = vec![
        WorkerMessage::Register {
            worker_id,
            capabilities: WorkerCapabilities {
                name: "test-worker-1".into(),
                cpu_cores: 8,
                ram_mb: 16384,
                has_gpu: true,
                is_simulated_gpu: true,
                gpu_device_name: Some("Simulated M1 GPU".into()),
                tags: vec!["fast".into()],
                mobile: None,
                ..Default::default()
            },
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported(),
        },
        WorkerMessage::Heartbeat {
            worker_id,
            timestamp: 1726747200,
            active_tasks: 2,
            cpu_usage_pct: 42.5,
            ram_available_mb: 8192,
        },
        WorkerMessage::TaskProgress {
            worker_id,
            task_id,
            status: TaskStatus::Running,
        },
        WorkerMessage::TaskResult {
            worker_id,
            task_id,
            exit_code: 0,
            stdout: "Success output".into(),
            stderr: "".into(),
            execution_time_ms: 120,
            is_gpu_executed: true,
            device_name: Some("Simulated M1 GPU".into()),
            error: None,
            asset_bytes: None,
            artifacts: Vec::new(),
            outputs: Vec::new(),
        },
        WorkerMessage::Checkpoint {
            task_id,
            sequence: 1,
            delta_state: TaskBytes::copy_from_slice(b"checkpoint-50"),
        },
        WorkerMessage::Disconnecting {
            worker_id,
            reason: "Normal shutdown".into(),
        },
    ];

    for msg in messages {
        let json = serde_json::to_string(&msg).expect("serialization failed");
        let deserialized: WorkerMessage =
            serde_json::from_str(&json).expect("deserialization failed");
        assert_eq!(msg, deserialized);
        if let WorkerMessage::Checkpoint { .. } = msg {
            assert_eq!(msg.worker_id(), Uuid::nil());
        } else {
            assert_eq!(msg.worker_id(), worker_id);
        }
        assert!(!msg.variant_name().is_empty());
    }
}

#[test]
fn test_master_message_roundtrip() {
    let worker_id = Uuid::new_v4();
    let task_id = TaskId::new();

    let messages = vec![
        MasterMessage::RegisterAck {
            accepted: true,
            worker_id,
            heartbeat_interval_secs: 3,
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported(),
            message: Some("Registered".into()),
        },
        MasterMessage::HeartbeatAck {
            timestamp: 1726747201,
        },
        MasterMessage::AssignTask {
            task: Task {
                id: task_id,
                spec: TaskSpec::Command {
                    program: "cargo".into(),
                    args: vec!["test".into()],
                    env: HashMap::new(),
                    working_dir: None,
                    stdin: None,
                },
                requirements: TaskRequirements {
                    cpu_cores: 4,
                    ram_mb: 8192,
                    gpu_required: false,
                    timeout_secs: 60,
                    max_retries: None,
                    vram_mb: None,
                    extensions: Vec::new(),
                },
                created_at_utc: 1726747200,
                tags: vec!["test".into()],
                latest_checkpoint: None,
                staged_files: Vec::new(),
                expected_outputs: Vec::new(),
                inputs: Vec::new(),
                output_globs: Vec::new(),
                workspace: None,
                extensions: Vec::new(),
            },
        },
        MasterMessage::AssignTaskWithCheckpoint {
            task: Task {
                id: task_id,
                spec: TaskSpec::Command {
                    program: "cargo".into(),
                    args: vec!["test".into()],
                    env: HashMap::new(),
                    working_dir: None,
                    stdin: None,
                },
                requirements: TaskRequirements {
                    cpu_cores: 4,
                    ram_mb: 8192,
                    gpu_required: false,
                    timeout_secs: 60,
                    max_retries: None,
                    vram_mb: None,
                    extensions: Vec::new(),
                },
                created_at_utc: 1726747200,
                tags: vec!["test".into()],
                latest_checkpoint: None,
                staged_files: Vec::new(),
                expected_outputs: Vec::new(),
                inputs: Vec::new(),
                output_globs: Vec::new(),
                workspace: None,
                extensions: Vec::new(),
            },
            latest_checkpoint: Some(CheckpointData::new(
                5,
                TaskBytes::copy_from_slice(b"checkpoint-state"),
            )),
        },
        MasterMessage::CancelTask {
            task_id,
            reason: Some("Canceled by test".into()),
        },
        MasterMessage::Shutdown {
            reason: "Shutdown command".into(),
            grace_period_secs: Some(10),
        },
    ];

    for msg in messages {
        let json = serde_json::to_string(&msg).expect("serialization failed");
        let deserialized: MasterMessage =
            serde_json::from_str(&json).expect("deserialization failed");
        assert_eq!(msg, deserialized);

        assert!(!msg.variant_name().is_empty());
    }
}

#[test]
fn test_codec_big_endian_wire_layout() {
    use bytes::BytesMut;
    use tokio_util::codec::{Decoder, Encoder};

    let mut codec = default_codec();
    let mut buf = BytesMut::new();
    let payload = Bytes::from_static(b"{\"type\":\"HeartbeatAck\",\"timestamp\":123}");

    codec.encode(payload.clone(), &mut buf).unwrap();

    // Must prepend 4-byte big-endian length prefix
    assert_eq!(buf.len(), 4 + payload.len());
    let wire_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    assert_eq!(wire_len, payload.len());
    assert_eq!(&buf[4..], payload.as_ref());

    // Decode must strip prefix and yield exact payload
    let decoded = codec.decode(&mut buf).unwrap().unwrap();
    assert_eq!(decoded, payload);
    assert_eq!(buf.len(), 0);
}

#[tokio::test]
async fn test_message_transport_duplex() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let mut client = MessageTransport::new(client_io);
    let mut server = MessageTransport::new(server_io);

    let worker_id = Uuid::new_v4();
    let reg = WorkerMessage::Register {
        worker_id,
        capabilities: WorkerCapabilities {
            name: "w1".into(),
            cpu_cores: 4,
            ram_mb: 8192,
            has_gpu: false,
            is_simulated_gpu: false,
            gpu_device_name: None,
            tags: vec![],
            mobile: None,
            ..Default::default()
        },
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
    };

    // Client -> Server
    client.send_msg(&reg).await.unwrap();
    let server_recv: Option<WorkerMessage> = server.recv_msg().await.unwrap();
    assert_eq!(server_recv, Some(reg));

    // Server -> Client
    let ack = MasterMessage::RegisterAck {
        accepted: true,
        worker_id,
        heartbeat_interval_secs: 3,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
        message: None,
    };
    server.send_msg(&ack).await.unwrap();
    let client_recv: Option<MasterMessage> = client.recv_msg().await.unwrap();
    assert_eq!(client_recv, Some(ack));
}

#[tokio::test]
async fn test_message_transport_split() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut client_tx, mut client_rx) = MessageTransport::new(client_io).split();
    let (mut server_tx, mut server_rx) = MessageTransport::new(server_io).split();

    let hb = WorkerMessage::Heartbeat {
        worker_id: Uuid::new_v4(),
        timestamp: 1000,
        active_tasks: 0,
        cpu_usage_pct: 0.0,
        ram_available_mb: 0,
    };

    client_tx.send_msg(&hb).await.unwrap();
    let received: Option<WorkerMessage> = server_rx.recv_msg().await.unwrap();
    assert_eq!(received, Some(hb));

    let ack = MasterMessage::HeartbeatAck { timestamp: 1000 };
    server_tx.send_msg(&ack).await.unwrap();
    let ack_received: Option<MasterMessage> = client_rx.recv_msg().await.unwrap();
    assert_eq!(ack_received, Some(ack));
}

#[test]
fn test_partial_frame_streaming() {
    use bytes::BytesMut;
    use tokio_util::codec::Decoder;

    let mut codec = default_codec();
    let mut buf = BytesMut::new();

    // 1. Feed only 2 bytes of length prefix (< 4 bytes)
    buf.extend_from_slice(&[0, 0]);
    let res = codec.decode(&mut buf).unwrap();
    assert!(res.is_none());

    // 2. Complete the 4-byte header: length = 10
    buf.extend_from_slice(&[0, 10]);
    // And feed only 4 bytes of payload
    buf.extend_from_slice(b"abcd");
    let res = codec.decode(&mut buf).unwrap();
    assert!(res.is_none());

    // 3. Feed remaining 6 bytes of payload
    buf.extend_from_slice(b"efghij");
    let res = codec.decode(&mut buf).unwrap().unwrap();
    assert_eq!(res, Bytes::from_static(b"abcdefghij"));
    assert_eq!(buf.len(), 0);
}

#[test]
fn test_pipelined_multiple_frames() {
    use bytes::BytesMut;
    use tokio_util::codec::{Decoder, Encoder};

    let mut codec = default_codec();
    let mut buf = BytesMut::new();

    let msg1 = Bytes::from_static(b"frame 1");
    let msg2 = Bytes::from_static(b"frame 2");
    let msg3 = Bytes::from_static(b"frame 3");

    codec.encode(msg1.clone(), &mut buf).unwrap();
    codec.encode(msg2.clone(), &mut buf).unwrap();
    codec.encode(msg3.clone(), &mut buf).unwrap();

    // Verify sequential retrieval from combined buffer
    assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), msg1);
    assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), msg2);
    assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), msg3);
    assert!(codec.decode(&mut buf).unwrap().is_none());
}

#[test]
fn test_oversized_frame_rejection() {
    use bytes::BytesMut;
    use tokio_util::codec::Decoder;

    let mut codec = default_codec();
    let mut buf = BytesMut::new();

    // Send a frame length of 70 MB (> 64 MB MAX_FRAME_SIZE)
    let bad_length: u32 = 70 * 1024 * 1024;
    buf.extend_from_slice(&bad_length.to_be_bytes());

    let res = codec.decode(&mut buf);
    assert!(res.is_err(), "Oversized frame must trigger error");
    let err = res.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn test_malformed_json_recovery() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let mut client_writer = MessageWriter::new(client_io);
    let mut server = MessageTransport::new(server_io);

    // Client sends corrupted JSON in Frame 1
    client_writer
        .send_raw_frame(Bytes::from_static(b"{\"type\": \"Corrupt\""))
        .await
        .unwrap();

    // Client sends valid JSON in Frame 2
    let valid_hb = WorkerMessage::Heartbeat {
        worker_id: Uuid::new_v4(),
        timestamp: 2000,
        active_tasks: 0,
        cpu_usage_pct: 0.0,
        ram_available_mb: 0,
    };
    client_writer.send_msg(&valid_hb).await.unwrap();

    // Server reads Frame 1 -> JSON parse error
    let res1: Result<Option<WorkerMessage>, _> = server.recv_msg().await;
    assert!(res1.is_err(), "Frame 1 must fail JSON deserialization");

    // Server reads Frame 2 -> Frame boundary preserved, succeeds!
    let res2: Option<WorkerMessage> = server.recv_msg().await.unwrap();
    assert_eq!(res2, Some(valid_hb));
}

#[tokio::test]
async fn test_eof_handling() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let mut server = MessageTransport::new(server_io);

    // Drop client immediately (clean EOF)
    drop(client_io);

    let msg: Option<WorkerMessage> = server.recv_msg().await.unwrap();
    assert!(msg.is_none(), "Clean disconnect must return Ok(None)");
}

#[test]
fn test_heartbeat_serde_default_backward_compat() {
    // Old JSON without cpu_usage_pct and ram_available_mb
    let json = r#"{"type":"Heartbeat","worker_id":"00000000-0000-0000-0000-000000000001","timestamp":100,"active_tasks":1}"#;
    let parsed: WorkerMessage = serde_json::from_str(json).expect("deserialize old heartbeat");
    match parsed {
        WorkerMessage::Heartbeat {
            cpu_usage_pct,
            ram_available_mb,
            ..
        } => {
            assert_eq!(cpu_usage_pct, 0.0);
            assert_eq!(ram_available_mb, 0);
        }
        _ => panic!("Expected Heartbeat"),
    }
}

#[test]
fn test_client_message_response_roundtrip() {
    let task_id = TaskId::new();
    let submit_msg = ClientMessage::GetTaskStatus { task_id };
    let json = serde_json::to_string(&submit_msg).expect("serialize ClientMessage");
    let deserialized: ClientMessage = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(submit_msg, deserialized);

    let response = ClientResponse::TaskSubmitted { task_id };
    let resp_json = serde_json::to_string(&response).expect("serialize ClientResponse");
    let resp_deserialized: ClientResponse = serde_json::from_str(&resp_json).expect("deserialize");
    assert_eq!(response, resp_deserialized);
}

#[test]
fn test_wire_codec_discriminator_serialization() {
    let wid = Uuid::new_v4();
    let msg = WorkerMessage::Heartbeat {
        worker_id: wid,
        timestamp: 12345,
        active_tasks: 2,
        cpu_usage_pct: 12.5,
        ram_available_mb: 4096,
    };

    // Bincode serialized format begins with 0x02
    let bin_bytes = serialize_message(&msg, WireCodec::Bincode).expect("serialize bincode");
    assert_eq!(bin_bytes[0], WIRE_FORMAT_BINCODE);

    // JSON serialized format begins with 0x01
    let json_bytes = serialize_message(&msg, WireCodec::Json).expect("serialize json");
    assert_eq!(json_bytes[0], WIRE_FORMAT_JSON);

    // Verify deserialization correctly recovers the message and detected codec
    let (recovered_bin, codec_bin): (WorkerMessage, WireCodec) =
        deserialize_message(&bin_bytes).expect("deserialize bincode");
    assert_eq!(recovered_bin, msg);
    assert_eq!(codec_bin, WireCodec::Bincode);

    let (recovered_json, codec_json): (WorkerMessage, WireCodec) =
        deserialize_message(&json_bytes).expect("deserialize json");
    assert_eq!(recovered_json, msg);
    assert_eq!(codec_json, WireCodec::Json);
}

#[test]
fn test_wire_codec_raw_json_fallback() {
    let wid = Uuid::new_v4();
    let raw_json = format!(
        r#"{{"type":"Heartbeat","worker_id":"{}","timestamp":999,"active_tasks":0,"cpu_usage_pct":0.0,"ram_available_mb":1024}}"#,
        wid
    );
    let raw_bytes = Bytes::copy_from_slice(raw_json.as_bytes());

    let (msg, codec): (WorkerMessage, WireCodec) =
        deserialize_message(&raw_bytes).expect("deserialize raw json");
    assert_eq!(codec, WireCodec::Json);
    match msg {
        WorkerMessage::Heartbeat {
            worker_id,
            timestamp,
            ..
        } => {
            assert_eq!(worker_id, wid);
            assert_eq!(timestamp, 999);
        }
        _ => panic!("unexpected message variant"),
    }
}

#[test]
fn test_wire_codec_invalid_discriminator() {
    let bad_payload = Bytes::from_static(&[0xFF, 0x01, 0x02, 0x03]);
    let err = deserialize_message::<WorkerMessage>(&bad_payload).unwrap_err();
    match err {
        ProtocolError::InvalidFormatTag(0xFF) => {}
        other => panic!("expected InvalidFormatTag(0xFF), got {other:?}"),
    }
}

#[tokio::test]
async fn test_transport_auto_codec_negotiation() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    // Client uses Json codec
    let mut client = MessageTransport::with_codec(client_io, WireCodec::Json);
    // Server defaults to Bincode
    let mut server = MessageTransport::with_codec(server_io, WireCodec::Bincode);

    let wid = Uuid::new_v4();
    let reg_msg = WorkerMessage::Register {
        worker_id: wid,
        capabilities: crate::capabilities::WorkerCapabilities::new(
            "worker-1", 4, 8192, false, false, None,
        ),
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
    };

    // Client sends Register message in JSON format
    client.send_msg(&reg_msg).await.expect("client send");

    // Server receives and auto-detects codec
    let (inbound, detected_codec) = server
        .recv_msg_with_codec::<InboundMessage>()
        .await
        .expect("server recv")
        .expect("some message");

    assert_eq!(detected_codec, WireCodec::Json);
    assert_eq!(inbound, InboundMessage::Worker(reg_msg));

    // Server adjusts outbound codec to match client
    server.set_outbound_codec(detected_codec);

    let ack = MasterMessage::RegisterAck {
        accepted: true,
        worker_id: wid,
        heartbeat_interval_secs: 3,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
        message: None,
    };
    server.send_msg(&ack).await.expect("server send ack");

    // Client receives RegisterAck successfully in JSON
    let client_ack: MasterMessage = client
        .recv_msg()
        .await
        .expect("client recv")
        .expect("some ack");
    assert_eq!(client_ack, ack);
}

#[tokio::test]
async fn test_recv_raw_frame_max_enforces_limit_on_header_and_restores_it() {
    use tokio::io::AsyncWriteExt;
    let (mut raw, server_io) = tokio::io::duplex(1 << 20);
    let mut server = MessageTransport::new(server_io);

    // Exactly at the limit is accepted; the transport limit is back to normal afterwards.
    let mut frame = (64u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&[7u8; 64]);
    raw.write_all(&frame).await.unwrap();
    let got = server.recv_raw_frame_max(64).await.unwrap().unwrap();
    assert_eq!(got.len(), 64);

    let mut big = (4096u32).to_be_bytes().to_vec();
    big.extend_from_slice(&[9u8; 4096]);
    raw.write_all(&big).await.unwrap();
    assert_eq!(server.recv_raw_frame().await.unwrap().unwrap().len(), 4096);

    // One byte over is refused from the header alone: the payload never has to arrive.
    raw.write_all(&(65u32).to_be_bytes()).await.unwrap();
    match server.recv_raw_frame_max(64).await {
        Err(ProtocolError::FrameTooLarge { max, .. }) => assert_eq!(max, 64),
        other => panic!("expected FrameTooLarge, got {other:?}"),
    }

    // Clean EOF is reported as None, and the limit cannot be raised above the global cap.
    let (raw2, io2) = tokio::io::duplex(64);
    let mut server2 = MessageTransport::new(io2);
    drop(raw2);
    assert!(server2
        .recv_raw_frame_max(usize::MAX)
        .await
        .unwrap()
        .is_none());
}

/// Bincode is positional, so a new variant is only wire-compatible if it is appended: every
/// existing variant must keep its index and `GetTaskResult` must take the next free one.
#[test]
fn test_get_task_result_is_appended_last_and_keeps_existing_bincode_indices() {
    fn variant_index(msg: &ClientMessage) -> u32 {
        let bytes = serialize_message(msg, WireCodec::Bincode).expect("serialize");
        assert_eq!(bytes[0], WIRE_FORMAT_BINCODE);
        u32::from_le_bytes(bytes[1..5].try_into().unwrap())
    }
    let task_id = TaskId::new();
    let job = crate::mapreduce::MapReduceJobSpec::new(
        "idx",
        vec!["a".into()],
        crate::mapreduce::MapFunctionSpec::Builtin {
            operator: "word_count".into(),
        },
        crate::mapreduce::ReduceFunctionSpec::Builtin {
            operator: "sum".into(),
        },
        1,
        1,
        30,
    );
    let task = Task::new(
        TaskSpec::command("echo", vec!["x".into()]),
        TaskRequirements::generic(1, 10),
    );
    assert_eq!(
        variant_index(&ClientMessage::SubmitTask { task, wait: false }),
        0
    );
    assert_eq!(variant_index(&ClientMessage::GetTaskStatus { task_id }), 1);
    assert_eq!(variant_index(&ClientMessage::CancelTask { task_id }), 2);
    assert_eq!(variant_index(&ClientMessage::ClusterStatus), 3);
    assert_eq!(variant_index(&ClientMessage::ListWorkers), 4);
    assert_eq!(variant_index(&ClientMessage::SubmitMapReduce { job }), 5);
    assert_eq!(variant_index(&ClientMessage::GetTaskResult { task_id }), 6);
}

#[test]
fn test_get_task_result_roundtrip_both_codecs() {
    let task_id = TaskId::new();
    let msg = ClientMessage::GetTaskResult { task_id };

    // Plain serde_json (human-readable mirror enum)
    let json = serde_json::to_string(&msg).expect("serialize json");
    assert!(json.contains("\"type\":\"GetTaskResult\""), "{json}");
    let back: ClientMessage = serde_json::from_str(&json).expect("deserialize json");
    assert_eq!(back, msg);

    // Both wire codecs, as a raw ClientMessage and wrapped in an InboundMessage
    for codec in [WireCodec::Bincode, WireCodec::Json] {
        let bytes = serialize_message(&msg, codec).expect("serialize");
        let (recovered, detected): (ClientMessage, WireCodec) =
            deserialize_message(&bytes).expect("deserialize ClientMessage");
        assert_eq!(recovered, msg);
        assert_eq!(detected, codec);

        // A peer that opens with the bare ClientMessage (what the CLI does) must be routed as a client.
        let (inbound, detected): (InboundMessage, WireCodec) =
            deserialize_message(&bytes).expect("deserialize InboundMessage from bare message");
        assert_eq!(inbound, InboundMessage::Client(msg.clone()));
        assert_eq!(detected, codec);

        let wrapped = InboundMessage::Client(msg.clone());
        let bytes = serialize_message(&wrapped, codec).expect("serialize inbound");
        let (recovered, _): (InboundMessage, WireCodec) =
            deserialize_message(&bytes).expect("deserialize wrapped");
        assert_eq!(recovered, wrapped);
    }
}

/// `MobileTelemetry` is appended after `Disconnecting`: every earlier `WorkerMessage` keeps its
/// positional (bincode) index and the new variant takes the next free one.
#[test]
#[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
fn test_mobile_telemetry_is_appended_last_and_keeps_existing_bincode_indices() {
    fn variant_index(msg: &WorkerMessage) -> u32 {
        let bytes = serialize_message(msg, WireCodec::Bincode).expect("serialize");
        assert_eq!(bytes[0], WIRE_FORMAT_BINCODE);
        u32::from_le_bytes(bytes[1..5].try_into().unwrap())
    }
    let worker_id = Uuid::new_v4();
    let task_id = TaskId::new();
    assert_eq!(
        variant_index(&WorkerMessage::Register {
            worker_id,
            capabilities: WorkerCapabilities::detect(Some("idx".into()), Some(1), false),
            protocol_version: PROTOCOL_VERSION_CURRENT,
            features: ProtocolCapabilities::all_supported(),
        }),
        0
    );
    assert_eq!(
        variant_index(&WorkerMessage::Heartbeat {
            worker_id,
            timestamp: 1,
            active_tasks: 0,
            cpu_usage_pct: 0.0,
            ram_available_mb: 1,
        }),
        1
    );
    assert_eq!(
        variant_index(&WorkerMessage::TaskProgress {
            worker_id,
            task_id,
            status: TaskStatus::Running,
        }),
        2
    );
    assert_eq!(
        variant_index(&WorkerMessage::Checkpoint {
            task_id,
            sequence: 1,
            delta_state: TaskBytes::copy_from_slice(b"x"),
        }),
        4
    );
    assert_eq!(
        variant_index(&WorkerMessage::Disconnecting {
            worker_id,
            reason: "bye".into(),
        }),
        5
    );
    assert_eq!(
        variant_index(&WorkerMessage::MobileTelemetry {
            worker_id,
            battery_pct: Some(9),
            is_charging: Some(false),
            thermal_throttled: true,
            battery_temperature: None,
            network_type: None,
            battery_tier: None,
            thermal_tier: None,
        }),
        6
    );
}

#[test]
fn test_mobile_telemetry_roundtrip_both_codecs() {
    let worker_id = Uuid::new_v4();
    let cases = [
        WorkerMessage::MobileTelemetry {
            worker_id,
            battery_pct: Some(14),
            is_charging: Some(false),
            thermal_throttled: true,
            battery_temperature: Some(38.5),
            network_type: Some("cellular".into()),
            battery_tier: Some(crate::capabilities::BatteryTier::Critical),
            thermal_tier: Some(crate::capabilities::ThermalTier::Warm),
        },
        // Unknown readings are legitimate (no battery sensor reachable): `None` must survive.
        WorkerMessage::MobileTelemetry {
            worker_id,
            battery_pct: None,
            is_charging: None,
            thermal_throttled: false,
            battery_temperature: None,
            network_type: None,
            battery_tier: None,
            thermal_tier: None,
        },
    ];
    for msg in cases {
        assert_eq!(msg.variant_name(), "MobileTelemetry");
        assert_eq!(msg.worker_id(), worker_id);

        // Plain serde_json goes through the human-readable mirror.
        let json = serde_json::to_string(&msg).expect("serialize json");
        assert!(json.contains("\"type\":\"MobileTelemetry\""), "{json}");
        let back: WorkerMessage = serde_json::from_str(&json).expect("deserialize json");
        assert_eq!(back, msg);

        for codec in [WireCodec::Bincode, WireCodec::Json] {
            let bytes = serialize_message(&msg, codec).expect("serialize");
            let (recovered, detected): (WorkerMessage, WireCodec) =
                deserialize_message(&bytes).expect("deserialize");
            assert_eq!(recovered, msg);
            assert_eq!(detected, codec);
        }
    }

    // A JSON peer may omit the optional readings entirely.
    let sparse = format!(r#"{{"type":"MobileTelemetry","worker_id":"{worker_id}"}}"#);
    let parsed: WorkerMessage = serde_json::from_str(&sparse).expect("sparse json");
    assert_eq!(
        parsed,
        WorkerMessage::MobileTelemetry {
            worker_id,
            battery_pct: None,
            is_charging: None,
            thermal_throttled: false,
            battery_temperature: None,
            network_type: None,
            battery_tier: None,
            thermal_tier: None,
        }
    );
}

/// Bytes a transport read ahead of a handshake (the next frame sent right behind `RegisterAck`)
/// must be delivered by the split reader at once, not stranded until more bytes arrive.
#[tokio::test]
async fn test_split_reader_decodes_frames_that_were_read_ahead_of_the_split() {
    use tokio::io::AsyncWriteExt;
    let (mut peer, ours) = tokio::io::duplex(64 * 1024);
    let ack = MasterMessage::HeartbeatAck { timestamp: 1 };
    let next = MasterMessage::HeartbeatAck { timestamp: 2 };
    // Both frames arrive in a single write, so one socket read buffers both.
    let mut both = Vec::new();
    for msg in [&ack, &next] {
        let payload = serialize_message(msg, WireCodec::Bincode).unwrap();
        both.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        both.extend_from_slice(&payload);
    }
    peer.write_all(&both).await.unwrap();

    let mut transport = MessageTransport::new(ours);
    assert_eq!(
        transport.recv_msg::<MasterMessage>().await.unwrap(),
        Some(ack)
    );

    // The peer sends nothing more. The second frame is already in the buffer.
    let (_writer, mut reader) = transport.split();
    let got = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        reader.recv_msg::<MasterMessage>(),
    )
    .await
    .expect("a frame read ahead of the split must not wait for more socket traffic")
    .unwrap();
    assert_eq!(got, Some(next));
}

#[test]
fn test_auth_frames_are_not_typed_messages() {
    // The typed decoder must refuse handshake frames, never misparse them as messages.
    let frame = [WIRE_FORMAT_AUTH, 0x01, 1, 2, 3];
    assert!(matches!(
        deserialize_message::<WorkerMessage>(&frame),
        Err(ProtocolError::InvalidFormatTag(WIRE_FORMAT_AUTH))
    ));
    assert!(matches!(
        deserialize_message::<MasterMessage>(&frame),
        Err(ProtocolError::InvalidFormatTag(WIRE_FORMAT_AUTH))
    ));
    assert!(matches!(
        deserialize_message::<InboundMessage>(&frame),
        Err(ProtocolError::InvalidFormatTag(WIRE_FORMAT_AUTH))
    ));
}
#[test]
fn test_master_feature_announcement_round_trips_and_old_masters_announce_nothing() {
    use super::master_features::{announced, announcement, MOBILE_TELEMETRY, SUPPORTED};

    let message = announcement(SUPPORTED);
    assert!(announced(Some(&message), MOBILE_TELEMETRY));
    assert!(announced(
        Some("features=other, mobile-telemetry"),
        MOBILE_TELEMETRY
    ));
    // A master built before the announcement sends no message on an accepted ack.
    assert!(!announced(None, MOBILE_TELEMETRY));
    assert!(!announced(Some(""), MOBILE_TELEMETRY));
    // Not a feature list, or a different one: nothing is assumed.
    assert!(!announced(Some("mobile-telemetry"), MOBILE_TELEMETRY));
    assert!(!announced(
        Some("features=mobile-telemetry-v2"),
        MOBILE_TELEMETRY
    ));
    assert!(!announced(Some("features="), MOBILE_TELEMETRY));

    // The announcement is just the `message` of an accepted RegisterAck: both codecs carry it.
    let ack = MasterMessage::RegisterAck {
        accepted: true,
        worker_id: Uuid::nil(),
        heartbeat_interval_secs: 3,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
        message: Some(message),
    };
    for codec in [WireCodec::Json, WireCodec::Bincode] {
        let bytes = serialize_message(&ack, codec).unwrap();
        let (back, _): (MasterMessage, _) = deserialize_message(&bytes).unwrap();
        assert_eq!(back, ack, "{codec:?}");
    }
}

#[test]
fn test_session_resume_feature_and_message_round_trip() {
    use super::master_features::{
        announced, announcement, parse_session_resume_hold_secs, session_resume_feature, BLOBS,
        MAX_SESSION_RESUME_HOLD_SECS, MOBILE_TELEMETRY, SESSION_RESUME_PREFIX,
    };

    assert_eq!(ProtocolCapabilities::SESSION_RESUME.bits(), 1 << 12);
    assert!(
        ProtocolCapabilities::all_supported().contains(ProtocolCapabilities::SESSION_RESUME),
        "SESSION_RESUME must be advertised in all_supported()"
    );
    assert_eq!(SESSION_RESUME_PREFIX, "session-resume=");
    assert_eq!(MAX_SESSION_RESUME_HOLD_SECS, 3_600);

    let token = session_resume_feature(30);
    assert_eq!(token, "session-resume=30");
    let msg = announcement(&[MOBILE_TELEMETRY, &token, BLOBS]);
    assert_eq!(msg, "features=mobile-telemetry,session-resume=30,blobs");
    assert!(announced(Some(&msg), MOBILE_TELEMETRY));
    assert!(announced(Some(&msg), BLOBS));
    assert_eq!(parse_session_resume_hold_secs(Some(&msg)), Some(30));
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=session-resume=0")),
        Some(0)
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=mobile-telemetry, session-resume=45")),
        Some(45)
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=session-resume=3600")),
        Some(3_600)
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=session-resume=3601")),
        None
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some(&format!("features=session-resume={}", u64::MAX))),
        None
    );
    assert_eq!(parse_session_resume_hold_secs(None), None);
    assert_eq!(parse_session_resume_hold_secs(Some("")), None);
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=mobile-telemetry,blobs")),
        None
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some("session-resume=30")),
        None
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=session-resume=")),
        None
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=session-resume=abc")),
        None
    );
    assert_eq!(
        parse_session_resume_hold_secs(Some("features=session-resume=-5")),
        None
    );

    let worker_id = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    let t1 = TaskId(Uuid::from_u128(0xaaaa));
    let t2 = TaskId(Uuid::from_u128(0xbbbb));
    let resume = WorkerMessage::ResumeSession {
        worker_id,
        running: vec![t1, t2],
    };
    assert_eq!(resume.variant_name(), "ResumeSession");
    assert_eq!(resume.worker_id(), worker_id);

    for codec in [WireCodec::Bincode, WireCodec::Json] {
        let bytes = serialize_message(&resume, codec).unwrap();
        let (decoded, detected): (WorkerMessage, _) = deserialize_message(&bytes).unwrap();
        assert_eq!(detected, codec);
        assert_eq!(decoded, resume);

        let (inbound, _): (InboundMessage, _) = deserialize_message(&bytes).unwrap();
        assert_eq!(inbound, InboundMessage::Worker(resume.clone()));
    }
}

#[test]
fn test_wire_codec_from_str_and_display_error_paths() {
    assert_eq!("bincode".parse::<WireCodec>(), Ok(WireCodec::Bincode));
    assert_eq!("BIN".parse::<WireCodec>(), Ok(WireCodec::Bincode));
    assert_eq!(" binary ".parse::<WireCodec>(), Ok(WireCodec::Bincode));
    assert_eq!(" JSON ".parse::<WireCodec>(), Ok(WireCodec::Json));
    assert_eq!(WireCodec::Bincode.to_string(), "bincode");
    assert_eq!(WireCodec::Json.to_string(), "json");

    for bad in ["", "msgpack", "protobuf", "cbor"] {
        let err = bad.parse::<WireCodec>().unwrap_err();
        assert!(
            err.contains("Unknown wire codec"),
            "unexpected error for {bad:?}: {err}"
        );
    }
}

#[test]
fn test_result_ack_reason_format_parse_and_rejections() {
    use master_features::{format_result_ack_reason, parse_result_ack_reason, RESULT_ACK_REASON};

    assert_eq!(parse_result_ack_reason(RESULT_ACK_REASON), Some(None));
    let ack_id: u64 = 42;
    let formatted = format_result_ack_reason(ack_id);
    assert_eq!(formatted, format!("{RESULT_ACK_REASON}:000000000000002a"));
    assert_eq!(parse_result_ack_reason(&formatted), Some(Some(ack_id)));

    for non_ack in [
        "",
        "cancelled by user",
        "oxs:result-ack:",
        "oxs:result-ack:zzzz",
        "oxs:result-ack-extra",
        "oxs:result-ack:10000000000000000", // overflows u64
    ] {
        assert_eq!(
            parse_result_ack_reason(non_ack),
            None,
            "{non_ack:?} must not parse as result-ack"
        );
    }
}

#[test]
fn test_deserialize_message_as_v12_and_legacy_client_response_errors() {
    // v12 decoder rejects accepted RegisterAck stamped with protocol_version != 12.
    let ack_v13 = MasterMessage::RegisterAck {
        accepted: true,
        worker_id: Uuid::new_v4(),
        heartbeat_interval_secs: 5,
        message: None,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
    };
    let ack_json = serialize_message(&ack_v13, WireCodec::Json).unwrap();
    match deserialize_message_as_v12::<MasterMessage>(&ack_json) {
        Err(ProtocolError::IncompatibleVersion {
            peer_version,
            current_version,
            min_compatible_version,
        }) => {
            assert_eq!(peer_version, PROTOCOL_VERSION_CURRENT);
            assert_eq!(current_version, 12);
            assert_eq!(min_compatible_version, 12);
        }
        other => {
            panic!("expected IncompatibleVersion for v13 RegisterAck on v12 peer, got {other:?}")
        }
    }

    // v12 decoder rejects JSON non-error ClientResponse stamped != 12, invalid tag, and empty bytes.
    let resp = ClientResponse::TaskSubmitted {
        task_id: TaskId::new(),
    };
    let resp_json_v13 = serialize_message(&resp, WireCodec::Json).unwrap();
    assert!(matches!(
        deserialize_message_as_v12::<ClientResponse>(&resp_json_v13),
        Err(ProtocolError::IncompatibleVersion {
            peer_version: PROTOCOL_VERSION_CURRENT,
            current_version: 12,
            min_compatible_version: 12,
        })
    ));
    let resp_json_v12 = serialize_client_response_with_version(&resp, 12, WireCodec::Json).unwrap();
    let (decoded_v12, codec_v12) =
        deserialize_message_as_v12::<ClientResponse>(&resp_json_v12).unwrap();
    assert_eq!(codec_v12, WireCodec::Json);
    assert_eq!(decoded_v12, resp);

    assert!(matches!(
        deserialize_message_as_v12::<ClientResponse>(&[0xFF, 0x00]),
        Err(ProtocolError::InvalidFormatTag(0xFF))
    ));
    assert!(matches!(
        deserialize_message_as_v12::<ClientResponse>(&[]),
        Err(ProtocolError::UnexpectedEof)
    ));

    // Legacy v3/v4 ClusterStatus (variant index 4) bincode maps to IncompatibleVersion(4).
    let mut v4_frame = vec![WIRE_FORMAT_BINCODE];
    v4_frame.extend_from_slice(
        &bincode::serialize(&(
            4u32,
            1usize,
            0usize,
            0usize,
            1usize,
            0usize,
            Vec::<WorkerCapabilities>::new(),
            0usize,
            1024usize,
            4u32,
        ))
        .unwrap(),
    );
    match deserialize_message::<ClientResponse>(&v4_frame) {
        Err(ProtocolError::IncompatibleVersion { peer_version, .. }) => assert_eq!(peer_version, 4),
        other => panic!("expected IncompatibleVersion(4), got {other:?}"),
    }

    // Legacy v2 Error (variant index 8) still decodes cleanly; legacy v2 TaskSubmitted (index 0)
    // maps to IncompatibleVersion(2).
    let mut v2_err_frame = vec![WIRE_FORMAT_BINCODE];
    v2_err_frame.extend_from_slice(&bincode::serialize(&(8u32, "legacy boom")).unwrap());
    assert_eq!(
        deserialize_message::<ClientResponse>(&v2_err_frame)
            .unwrap()
            .0,
        ClientResponse::Error {
            message: "legacy boom".into(),
        }
    );

    let mut v2_ok_frame = vec![WIRE_FORMAT_BINCODE];
    v2_ok_frame.extend_from_slice(&bincode::serialize(&(0u32, TaskId::new())).unwrap());
    match deserialize_message::<ClientResponse>(&v2_ok_frame) {
        Err(ProtocolError::IncompatibleVersion { peer_version, .. }) => assert_eq!(peer_version, 2),
        other => panic!("expected IncompatibleVersion(2), got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn test_idle_timeout_stalled_and_progressing_reads_and_writes() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let msg = MasterMessage::HeartbeatAck { timestamp: 12345 };

    // 1. Stalled recv times out with ErrorKind::TimedOut.
    let (client_io, _server_io) = tokio::io::duplex(256);
    let mut rx_transport = MessageTransport::new(client_io);
    let err = rx_transport
        .recv_msg_with_idle_timeout::<MasterMessage>(Duration::from_millis(50))
        .await
        .unwrap_err();
    match err {
        ProtocolError::Io(io_err) => assert_eq!(io_err.kind(), std::io::ErrorKind::TimedOut),
        other => panic!("expected Io(TimedOut), got {other:?}"),
    }

    // 2. Trickling recv extends past a single idle_timeout while bytes keep arriving.
    let payload = serialize_message(&msg, WireCodec::Bincode).unwrap();
    let mut wire = Vec::with_capacity(4 + payload.len());
    wire.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    wire.extend_from_slice(&payload);
    let split_at = wire.len() / 2;

    let (client_io, mut server_io) = tokio::io::duplex(256);
    let mut rx_transport = MessageTransport::new(client_io);
    let writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        server_io.write_all(&wire[..split_at]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        server_io.write_all(&wire[split_at..]).await.unwrap();
        server_io.flush().await.unwrap();
    });
    let got = rx_transport
        .recv_msg_with_idle_timeout::<MasterMessage>(Duration::from_millis(50))
        .await
        .unwrap();
    writer.await.unwrap();
    assert_eq!(got, Some(msg.clone()));

    // 3. Stalled send on a tiny full duplex buffer times out with ErrorKind::TimedOut.
    let big = ClientResponse::Error {
        message: "x".repeat(512),
    };
    let (tx_io, _stuck_rx) = tokio::io::duplex(32);
    let mut tx_transport = MessageTransport::new(tx_io);
    let err = tx_transport
        .send_msg_with_idle_timeout(&big, Duration::from_millis(50))
        .await
        .unwrap_err();
    match err {
        ProtocolError::Io(io_err) => assert_eq!(io_err.kind(), std::io::ErrorKind::TimedOut),
        other => panic!("expected write Io(TimedOut), got {other:?}"),
    }

    // 4. Slow-draining reader allows send_msg_with_idle_timeout to make progress across ticks.
    let (tx_io, mut slow_rx) = tokio::io::duplex(32);
    let mut tx_transport = MessageTransport::new(tx_io);
    let drainer = tokio::spawn(async move {
        let mut buf = [0u8; 32];
        let mut total = 0usize;
        while total < 520 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let n = slow_rx.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    });
    tx_transport
        .send_msg_with_idle_timeout(&big, Duration::from_millis(50))
        .await
        .unwrap();
    drop(tx_transport);
    assert!(drainer.await.unwrap() >= 512);
}

#[tokio::test]
async fn test_reader_writer_transport_framing_error_paths() {
    use tokio::io::AsyncWriteExt;

    // 1. Oversized length prefix (only 4 wire bytes) triggers FrameTooLarge on MessageReader & MessageTransport.
    let oversized_hdr = ((MAX_FRAME_SIZE + 1) as u32).to_be_bytes();

    let (r_io, mut w_io) = tokio::io::duplex(64);
    w_io.write_all(&oversized_hdr).await.unwrap();
    drop(w_io);
    let mut reader = MessageReader::new(r_io);
    assert!(matches!(
        reader.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::FrameTooLarge {
            max: MAX_FRAME_SIZE,
            ..
        })
    ));

    let (r_io, mut w_io) = tokio::io::duplex(64);
    w_io.write_all(&oversized_hdr).await.unwrap();
    drop(w_io);
    let mut reader = MessageReader::new(r_io);
    assert!(matches!(
        reader.recv_raw_frame().await,
        Err(ProtocolError::FrameTooLarge {
            max: MAX_FRAME_SIZE,
            ..
        })
    ));

    let (r_io, mut w_io) = tokio::io::duplex(64);
    w_io.write_all(&oversized_hdr).await.unwrap();
    drop(w_io);
    let mut transport = MessageTransport::new(r_io);
    assert!(matches!(
        transport.recv_raw_frame().await,
        Err(ProtocolError::FrameTooLarge {
            max: MAX_FRAME_SIZE,
            ..
        })
    ));

    // 2. Underlying AsyncRead/AsyncWrite returning UnexpectedEof or BrokenPipe maps accurately
    //    across MessageReader, MessageWriter, and MessageTransport.
    struct FailingIo(std::io::ErrorKind);
    impl tokio::io::AsyncRead for FailingIo {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::new(self.0, "injected read error")))
        }
    }
    impl tokio::io::AsyncWrite for FailingIo {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::new(self.0, "injected write error")))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::new(self.0, "injected flush error")))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    let mut reader = MessageReader::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        reader.recv_raw_frame().await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut reader = MessageReader::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        reader.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        transport.recv_raw_frame().await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        transport.recv_raw_frame_max(64).await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        transport.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        transport.send_raw_frame(Bytes::from_static(b"hi")).await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut writer = MessageWriter::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        writer
            .send_msg(&MasterMessage::HeartbeatAck { timestamp: 1 })
            .await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut writer = MessageWriter::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        writer.send_raw_frame(Bytes::from_static(b"hi")).await,
        Err(ProtocolError::UnexpectedEof)
    ));

    // Non-EOF IO errors map to ProtocolError::Io across reader, writer, and transport.
    let mut reader = MessageReader::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        reader.recv_raw_frame().await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));
    let mut reader = MessageReader::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        reader.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        transport.recv_raw_frame().await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));
    let mut writer = MessageWriter::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        writer.send_raw_frame(Bytes::from_static(b"hi")).await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));

    // Truncated mid-frame EOF surfaces as ProtocolError::Io(Other) ("bytes remaining on stream").
    let truncated = [0u8, 0, 0, 20, 1, 2, 3];
    let (r_io, mut w_io) = tokio::io::duplex(64);
    w_io.write_all(&truncated).await.unwrap();
    drop(w_io);
    let mut reader = MessageReader::new(r_io);
    assert!(matches!(
        reader.recv_raw_frame().await,
        Err(ProtocolError::Io(_))
    ));

    // 3. Clean EOF returns Ok(None) on MessageReader::recv_raw_frame.
    let (r_io, w_io) = tokio::io::duplex(64);
    drop(w_io);
    let mut reader = MessageReader::new(r_io);
    assert_eq!(reader.recv_raw_frame().await.unwrap(), None);

    // 4. MessageWriter::send_raw_frame rejects payload > MAX_FRAME_SIZE with FrameTooLarge.
    let (w_io, _r_io) = tokio::io::duplex(64);
    let mut writer = MessageWriter::new(w_io);
    let too_big = Bytes::from(vec![0u8; MAX_FRAME_SIZE + 1]);
    assert!(matches!(
        writer.send_raw_frame(too_big).await,
        Err(ProtocolError::FrameTooLarge {
            size,
            max: MAX_FRAME_SIZE,
        }) if size == MAX_FRAME_SIZE + 1
    ));

    // 5. Additional UnexpectedEof vs BrokenPipe & FrameTooLarge mappings across transport/writer.
    let hb = MasterMessage::HeartbeatAck { timestamp: 1 };
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        transport.send_msg(&hb).await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        transport.send_msg(&hb).await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        transport.send_raw_frame(Bytes::from_static(b"hi")).await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));
    let mut transport = MessageTransport::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        transport.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));
    let mut writer = MessageWriter::new(FailingIo(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        writer.send_msg(&hb).await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));

    // recv_msg_with_codec_max enforces temporary limit and maps InvalidData -> FrameTooLarge.
    let (r_io, mut w_io) = tokio::io::duplex(64);
    w_io.write_all(&32u32.to_be_bytes()).await.unwrap();
    drop(w_io);
    let mut transport = MessageTransport::new(r_io);
    assert!(matches!(
        transport.recv_msg_with_codec_max::<MasterMessage>(16).await,
        Err(ProtocolError::FrameTooLarge { max: 16, .. })
    ));

    // send_msg_with_idle_timeout maps UnexpectedEof vs BrokenPipe on both feed and flush paths.
    struct FlushOnlyFail(std::io::ErrorKind);
    impl tokio::io::AsyncRead for FlushOnlyFail {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    impl tokio::io::AsyncWrite for FlushOnlyFail {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::new(self.0, "flush err")))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    let timeout = std::time::Duration::from_secs(1);
    // Prime Framed's write_buffer past its 8 KiB backpressure boundary with a Pending write,
    // then arm the write error so the second call's SinkExt::feed() hits poll_ready -> poll_write.
    struct ArmedFeedFail {
        armed: bool,
        kind: std::io::ErrorKind,
    }
    impl tokio::io::AsyncRead for ArmedFeedFail {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    impl tokio::io::AsyncWrite for ArmedFeedFail {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.armed {
                std::task::Poll::Ready(Err(std::io::Error::new(self.kind, "feed write err")))
            } else {
                std::task::Poll::Pending
            }
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    let big_err = ClientResponse::Error {
        message: "z".repeat(16 * 1024),
    };
    let short_timeout = std::time::Duration::from_millis(5);
    let mut t_feed_eof = MessageTransport::new(ArmedFeedFail {
        armed: false,
        kind: std::io::ErrorKind::UnexpectedEof,
    });
    let _ = t_feed_eof
        .send_msg_with_idle_timeout(&big_err, short_timeout)
        .await;
    assert!(t_feed_eof.write_buffer_len() >= 16 * 1024);
    t_feed_eof.get_mut().armed = true;
    assert!(matches!(
        t_feed_eof.send_msg_with_idle_timeout(&hb, timeout).await,
        Err(ProtocolError::UnexpectedEof)
    ));

    let mut t_feed_pipe = MessageTransport::new(ArmedFeedFail {
        armed: false,
        kind: std::io::ErrorKind::BrokenPipe,
    });
    let _ = t_feed_pipe
        .send_msg_with_idle_timeout(&big_err, short_timeout)
        .await;
    assert!(t_feed_pipe.write_buffer_len() >= 16 * 1024);
    t_feed_pipe.get_mut().armed = true;
    assert!(matches!(
        t_feed_pipe.send_msg_with_idle_timeout(&hb, timeout).await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));

    let mut t_flush_eof = MessageTransport::new(FlushOnlyFail(std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(
        t_flush_eof.send_msg_with_idle_timeout(&hb, timeout).await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut t_flush_pipe = MessageTransport::new(FlushOnlyFail(std::io::ErrorKind::BrokenPipe));
    assert!(matches!(
        t_flush_pipe.send_msg_with_idle_timeout(&hb, timeout).await,
        Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe
    ));
}

#[test]
fn test_protocol_constants_capabilities_and_variant_name() {
    assert_eq!(MAX_FRAME_SIZE, 67_108_864);

    assert_eq!(ProtocolCapabilities::NONE.bits(), 0);
    assert!(ProtocolCapabilities::NONE.is_empty());
    assert!(!ProtocolCapabilities::AEAD_ENCRYPTION.is_empty());

    assert_eq!(ProtocolCapabilities::AEAD_ENCRYPTION.bits(), 1 << 0);
    assert_eq!(ProtocolCapabilities::MOBILE_TELEMETRY.bits(), 1 << 1);
    assert_eq!(ProtocolCapabilities::CHECKPOINT_DELTA.bits(), 1 << 2);
    assert_eq!(ProtocolCapabilities::GPU_SCHEDULE_PRIO.bits(), 1 << 3);
    assert_eq!(ProtocolCapabilities::EXTENDED_ERROR_INFO.bits(), 1 << 4);
    assert_eq!(ProtocolCapabilities::BATCH_DISPATCH.bits(), 1 << 5);
    assert_eq!(ProtocolCapabilities::FILE_STAGING.bits(), 1 << 6);
    assert_eq!(ProtocolCapabilities::ROLE_ARBITRAGE.bits(), 1 << 7);
    assert_eq!(ProtocolCapabilities::ADAPTIVE_KEEPALIVE.bits(), 1 << 8);
    assert_eq!(ProtocolCapabilities::BLOB_TRANSFER.bits(), 1 << 9);
    assert_eq!(ProtocolCapabilities::WORKSPACES.bits(), 1 << 10);
    assert_eq!(ProtocolCapabilities::THREE_D.bits(), 1 << 11);
    assert_eq!(ProtocolCapabilities::SESSION_RESUME.bits(), 1 << 12);
    assert_eq!(ProtocolCapabilities::TREE_V2.bits(), 1 << 13);

    let expected_all: u64 = (1 << 0)
        | (1 << 1)
        | (1 << 2)
        | (1 << 3)
        | (1 << 4)
        | (1 << 5)
        | (1 << 6)
        | (1 << 8)
        | (1 << 9)
        | (1 << 11)
        | (1 << 12)
        | (1 << 13)
        | (1 << 14);
    assert_eq!(ProtocolCapabilities::all_supported().bits(), expected_all);

    let a = ProtocolCapabilities::AEAD_ENCRYPTION;
    let b = ProtocolCapabilities::BLOB_TRANSFER;
    assert!(a.intersects(a | b));
    assert!(!a.intersects(b));
    assert!(!ProtocolCapabilities::NONE.intersects(ProtocolCapabilities::NONE));

    let mut caps = ProtocolCapabilities::NONE;
    caps.insert(a);
    assert_eq!(caps, a);
    caps.insert(b);
    assert_eq!(caps.bits(), a.bits() | b.bits());
    caps.remove(a);
    assert_eq!(caps, b);

    assert_eq!(ProtocolCapabilities::from_bits_truncate(0x05).bits(), 0x05);
    assert_eq!((a | b).bits(), a.bits() | b.bits());
    assert_eq!((a | a).bits(), a.bits());
    assert_eq!(((a | b) & a).bits(), a.bits());
    assert_eq!((a & b).bits(), 0);

    assert_eq!(
        MasterMessage::HeartbeatAck { timestamp: 0 }.variant_name(),
        "HeartbeatAck"
    );
}

#[test]
fn test_default_codec_and_v11_bincode_and_error_roundtrips() {
    assert_eq!(default_codec().max_frame_length(), MAX_FRAME_SIZE);

    let ack_v13 = MasterMessage::RegisterAck {
        accepted: true,
        worker_id: Uuid::new_v4(),
        heartbeat_interval_secs: 5,
        message: None,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
    };
    let bincode_v12 = serialize_message_for_peer(&ack_v13, WireCodec::Bincode, 12).unwrap();
    let (decoded_ack, codec) = deserialize_message_as_v12::<MasterMessage>(&bincode_v12).unwrap();
    assert_eq!(codec, WireCodec::Bincode);
    assert!(matches!(
        decoded_ack,
        MasterMessage::RegisterAck {
            accepted: true,
            protocol_version: 12,
            ..
        }
    ));

    let bincode_v13 =
        serialize_message_for_peer(&ack_v13, WireCodec::Bincode, PROTOCOL_VERSION_CURRENT).unwrap();
    assert!(matches!(
        deserialize_message_as_v12::<MasterMessage>(&bincode_v13),
        Err(ProtocolError::IncompatibleVersion {
            peer_version: PROTOCOL_VERSION_CURRENT,
            ..
        })
    ));

    // v12 Bincode AssignTask roundtrips cleanly through serialize_message_for_peer(..., 12).
    let assign = MasterMessage::AssignTask {
        task: Task::new(
            crate::task::TaskSpec::new_command("echo", vec!["v12".to_string()]),
            crate::task::TaskRequirements::generic(1, 60),
        ),
    };
    let assign_v12_bin = serialize_message_for_peer(&assign, WireCodec::Bincode, 12).unwrap();
    let (decoded_assign, assign_codec) =
        deserialize_message_as_v12::<MasterMessage>(&assign_v12_bin).unwrap();
    assert_eq!(assign_codec, WireCodec::Bincode);
    assert_eq!(decoded_assign, assign);

    // ClientResponse::Error stamped v13 must still be accepted by v12 peers (both codecs).
    let err_resp = ClientResponse::Error {
        message: "server error".into(),
    };
    for wire in [WireCodec::Bincode, WireCodec::Json] {
        let frame = serialize_message(&err_resp, wire).unwrap();
        let (decoded, got_codec) = deserialize_message_as_v12::<ClientResponse>(&frame).unwrap();
        assert_eq!(got_codec, wire);
        assert_eq!(decoded, err_resp);
    }

    // Non-Error ClientResponse adapted for v12 decodes cleanly on v12 peers in both codecs.
    let ok_resp = ClientResponse::TaskSubmitted {
        task_id: TaskId::new(),
    };
    let ok_v12_bin = serialize_message_for_peer(&ok_resp, WireCodec::Bincode, 12).unwrap();
    let (decoded_ok, got_codec) =
        deserialize_message_as_v12::<ClientResponse>(&ok_v12_bin).unwrap();
    assert_eq!(got_codec, WireCodec::Bincode);
    assert_eq!(decoded_ok, ok_resp);

    // Messages outside MasterMessage/ClientResponse pass through deserialize_message_as_v12.
    let hb = WorkerMessage::Heartbeat {
        worker_id: Uuid::new_v4(),
        active_tasks: 0,
        ram_available_mb: 1024,
        cpu_usage_pct: 5.0,
        timestamp: 1,
    };
    let hb_frame = serialize_message(&hb, WireCodec::Bincode).unwrap();
    let (decoded_hb, hb_codec) = deserialize_message_as_v12::<WorkerMessage>(&hb_frame).unwrap();
    assert_eq!(hb_codec, WireCodec::Bincode);
    assert_eq!(decoded_hb, hb);
}

#[tokio::test(start_paused = true)]
async fn test_recv_idle_timeout_tracks_both_len_and_capacity_growth() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    // A > 8 KiB frame ensures chunk 1 (4-byte header only) grows read_buffer capacity while
    // read_buffer len remains 0, and chunk 2 grows len while capacity remains unchanged.
    let big = ClientResponse::Error {
        message: "m".repeat(16 * 1024),
    };
    let payload = serialize_message(&big, WireCodec::Bincode).unwrap();
    assert!(payload.len() > 16 * 1024);

    let (client_io, mut server_io) = tokio::io::duplex(32 * 1024);
    let mut rx_transport = MessageTransport::new(client_io);
    let writer = tokio::spawn(async move {
        // Chunk 1: 4-byte length header only -> LengthDelimitedCodec consumes header (len=0)
        // and reserves payload capacity (cap > 0).
        tokio::time::sleep(Duration::from_millis(30)).await;
        server_io
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .unwrap();
        server_io.flush().await.unwrap();

        // Chunk 2: partial body -> len grows while capacity stays constant.
        tokio::time::sleep(Duration::from_millis(45)).await;
        server_io.write_all(&payload[..128]).await.unwrap();
        server_io.flush().await.unwrap();

        // Chunk 3: rest of frame -> completes decode.
        tokio::time::sleep(Duration::from_millis(45)).await;
        server_io.write_all(&payload[128..]).await.unwrap();
        server_io.flush().await.unwrap();
    });

    let got = rx_transport
        .recv_msg_with_idle_timeout::<ClientResponse>(Duration::from_millis(60))
        .await
        .unwrap();
    writer.await.unwrap();
    assert_eq!(got, Some(big));
}

#[tokio::test]
async fn test_transport_reader_writer_accessors_peek_buffers_and_prefill() {
    use bytes::BytesMut;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    // 1. MessageTransport accessors & peek_wire_codec preservation on decode failure.
    let (a, mut b) = tokio::io::duplex(4096);
    let mut t = MessageTransport::new(a);
    assert!(!t.is_encrypted());
    assert_eq!(t.codec(), WireCodec::Bincode);
    assert_eq!(t.peer_version(), PROTOCOL_VERSION_CURRENT);
    assert_eq!(t.last_detected_codec(), None);
    assert_eq!(t.last_peer_version(), None);
    assert_eq!(t.read_buffer_len(), 0);
    assert_eq!(t.write_buffer_len(), 0);

    t.set_outbound_codec(WireCodec::Json);
    assert_eq!(t.codec(), WireCodec::Json);
    t.set_peer_version(9);
    assert_eq!(t.peer_version(), 9);
    t.note_peer_version(9);
    assert_eq!(t.last_peer_version(), Some(9));

    // Unrecognized tag leaves last_detected_codec as None.
    let bad_tag = [0xFFu8, 0x00];
    b.write_all(&(bad_tag.len() as u32).to_be_bytes())
        .await
        .unwrap();
    b.write_all(&bad_tag).await.unwrap();
    assert!(matches!(
        t.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::InvalidFormatTag(0xFF))
    ));
    assert_eq!(t.last_detected_codec(), None);

    // Malformed JSON still records Json via peek_wire_codec.
    let bad_json = [WIRE_FORMAT_JSON, b'{', b'x'];
    b.write_all(&(bad_json.len() as u32).to_be_bytes())
        .await
        .unwrap();
    b.write_all(&bad_json).await.unwrap();
    assert!(matches!(
        t.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::Json(_))
    ));
    assert_eq!(t.last_detected_codec(), Some(WireCodec::Json));

    // Malformed Bincode records Bincode via peek_wire_codec.
    let bad_bin = [WIRE_FORMAT_BINCODE, 0xFF, 0xFF];
    b.write_all(&(bad_bin.len() as u32).to_be_bytes())
        .await
        .unwrap();
    b.write_all(&bad_bin).await.unwrap();
    assert!(matches!(
        t.recv_msg_with_codec::<MasterMessage>().await,
        Err(ProtocolError::Bincode(_))
    ));
    assert_eq!(t.last_detected_codec(), Some(WireCodec::Bincode));

    // Back-to-back frames populate read_buffer_len() and read_buffer_capacity().
    let hb = MasterMessage::HeartbeatAck { timestamp: 7 };
    let frame = serialize_message(&hb, WireCodec::Json).unwrap();
    let mut two_frames = Vec::new();
    for _ in 0..2 {
        two_frames.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        two_frames.extend_from_slice(&frame);
    }
    b.write_all(&two_frames).await.unwrap();
    b.flush().await.unwrap();
    let _ = t.recv_msg_with_codec::<MasterMessage>().await.unwrap();
    assert!(t.read_buffer_len() >= 2);
    assert!(t.read_buffer_capacity() >= 64);

    // Stalled send leaves unwritten bytes in write_buffer_len().
    let (tx_io, _stuck_rx) = tokio::io::duplex(32);
    let mut tx_t = MessageTransport::new(tx_io);
    let big = ClientResponse::Error {
        message: "w".repeat(256),
    };
    let _ = tx_t
        .send_msg_with_idle_timeout(&big, Duration::from_millis(10))
        .await;
    assert!(tx_t.write_buffer_len() >= 2);

    // 2. MessageReader & MessageWriter accessors, last_detected_codec, last_peer_version,
    //    recv_raw_frame, and pre-buffered write_buffer preservation.
    let (r_io, w_io) = tokio::io::duplex(4096);
    let mut reader = MessageReader::new(r_io);
    let mut writer = MessageWriter::new(w_io);
    assert!(!reader.is_encrypted());
    assert!(!writer.is_encrypted());
    assert_eq!(reader.last_detected_codec(), None);
    assert_eq!(reader.last_peer_version(), None);
    assert_eq!(writer.codec(), WireCodec::Bincode);
    assert_eq!(writer.peer_version(), PROTOCOL_VERSION_CURRENT);

    writer.set_codec(WireCodec::Json);
    assert_eq!(writer.codec(), WireCodec::Json);
    writer.set_peer_version(12);
    assert_eq!(writer.peer_version(), 12);

    let v12_status =
        serialize_v12_client_message(&ClientMessage::ClusterStatus, WireCodec::Json).unwrap();
    writer.send_raw_frame(v12_status).await.unwrap();
    let (got_msg, got_codec) = reader
        .recv_msg_with_codec::<ClientMessage>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_msg, ClientMessage::ClusterStatus);
    assert_eq!(got_codec, WireCodec::Json);
    assert_eq!(reader.last_detected_codec(), Some(WireCodec::Json));
    assert_eq!(reader.last_peer_version(), Some(12));

    writer
        .send_raw_frame(Bytes::from_static(b"raw-frame-xyz"))
        .await
        .unwrap();
    assert_eq!(
        reader.recv_raw_frame().await.unwrap(),
        Some(Bytes::from_static(b"raw-frame-xyz"))
    );

    // MessageWriter::with_codec_and_buffer must preserve non-empty pre-buffered bytes.
    let (r2, w2) = tokio::io::duplex(1024);
    let mut prefill = BytesMut::new();
    prefill.extend_from_slice(&(9u32).to_be_bytes());
    prefill.extend_from_slice(b"prefilled");
    let mut w_prefill = MessageWriter::with_codec_and_buffer(w2, WireCodec::Bincode, prefill);
    let mut r_prefill = MessageReader::new(r2);
    w_prefill
        .send_raw_frame(Bytes::from_static(b"second"))
        .await
        .unwrap();
    assert_eq!(
        r_prefill.recv_raw_frame().await.unwrap(),
        Some(Bytes::from_static(b"prefilled"))
    );
    assert_eq!(
        r_prefill.recv_raw_frame().await.unwrap(),
        Some(Bytes::from_static(b"second"))
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
async fn test_reader_and_writer_enable_encryption_roundtrip() {
    let key = [0x33u8; 32];
    let (c_w, _c_r) = derive_aead_keys(&key, EndpointRole::Client);
    let (_s_w, s_r) = derive_aead_keys(&key, EndpointRole::Server);

    let (r_io, w_io) = tokio::io::duplex(4096);
    let mut writer = MessageWriter::new(w_io);
    let mut reader = MessageReader::new(r_io);
    assert!(!writer.is_encrypted());
    assert!(!reader.is_encrypted());

    writer.enable_encryption(c_w);
    reader.enable_encryption(s_r);
    assert!(writer.is_encrypted());
    assert!(reader.is_encrypted());

    let msg = MasterMessage::HeartbeatAck { timestamp: 99 };
    writer.send_msg(&msg).await.unwrap();
    let got = reader.recv_msg::<MasterMessage>().await.unwrap();
    assert_eq!(got, Some(msg));
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "Miri: 64 MiB allocation and ring AEAD are slow under Miri"
)]
async fn test_max_frame_size_exact_boundaries_and_overflow() {
    // 1. AeadWriterSession::encrypt_frame accepts exact MAX_FRAME_SIZE and rejects +1.
    let key = [0x55u8; 32];
    let (mut aead_w, _) = derive_aead_keys(&key, EndpointRole::Client);
    let exact_aead_pt = vec![0u8; MAX_FRAME_SIZE - AEAD_RECORD_OVERHEAD];
    let sealed = aead_w.encrypt_frame(&exact_aead_pt).unwrap();
    assert_eq!(sealed.len(), MAX_FRAME_SIZE);
    drop(sealed);
    drop(exact_aead_pt);

    // 2. serialize_message (Bincode & JSON) accept exact MAX_FRAME_SIZE and reject +1.
    for codec in [WireCodec::Bincode, WireCodec::Json] {
        let empty = ClientResponse::Error {
            message: String::new(),
        };
        let overhead = serialize_message(&empty, codec).unwrap().len();
        let exact_msg = ClientResponse::Error {
            message: "a".repeat(MAX_FRAME_SIZE - overhead),
        };
        let exact_frame = serialize_message(&exact_msg, codec).unwrap();
        assert_eq!(exact_frame.len(), MAX_FRAME_SIZE);
        drop(exact_frame);
        drop(exact_msg);

        let over_msg = ClientResponse::Error {
            message: "a".repeat(MAX_FRAME_SIZE - overhead + 1),
        };
        assert!(matches!(
            serialize_message(&over_msg, codec),
            Err(ProtocolError::FrameTooLarge {
                max: MAX_FRAME_SIZE,
                ..
            })
        ));
    }

    // 3. serialize_message_for_peer (v10 Bincode MasterMessage) exact boundary and +1.
    let tid = TaskId::new();
    let empty_cancel = MasterMessage::CancelTask {
        task_id: tid,
        reason: Some(String::new()),
    };
    let v10_overhead = serialize_message_for_peer(&empty_cancel, WireCodec::Bincode, 10)
        .unwrap()
        .len();
    let exact_cancel = MasterMessage::CancelTask {
        task_id: tid,
        reason: Some("b".repeat(MAX_FRAME_SIZE - v10_overhead)),
    };
    let exact_v10 = serialize_message_for_peer(&exact_cancel, WireCodec::Bincode, 10).unwrap();
    assert_eq!(exact_v10.len(), MAX_FRAME_SIZE);
    drop(exact_v10);
    drop(exact_cancel);

    let over_cancel = MasterMessage::CancelTask {
        task_id: tid,
        reason: Some("b".repeat(MAX_FRAME_SIZE - v10_overhead + 1)),
    };
    assert!(matches!(
        serialize_message_for_peer(&over_cancel, WireCodec::Bincode, 10),
        Err(ProtocolError::FrameTooLarge {
            max: MAX_FRAME_SIZE,
            ..
        })
    ));

    // 4. MessageTransport::send_raw_frame & MessageWriter::send_raw_frame accept exact
    //    MAX_FRAME_SIZE (using an AsyncRead+AsyncWrite sink for O(1) writes) and reject +1.
    struct SinkRw;
    impl tokio::io::AsyncRead for SinkRw {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    impl tokio::io::AsyncWrite for SinkRw {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    let exact_raw = Bytes::from(vec![0u8; MAX_FRAME_SIZE]);
    let mut sink_transport = MessageTransport::new(SinkRw);
    sink_transport
        .send_raw_frame(exact_raw.clone())
        .await
        .unwrap();
    let mut sink_writer = MessageWriter::new(SinkRw);
    sink_writer.send_raw_frame(exact_raw).await.unwrap();

    let over_raw = Bytes::from(vec![0u8; MAX_FRAME_SIZE + 1]);
    assert!(matches!(
        sink_transport.send_raw_frame(over_raw).await,
        Err(ProtocolError::FrameTooLarge {
            max: MAX_FRAME_SIZE,
            ..
        })
    ));
}

#[test]
fn ma3_protocol_codec_v12_and_trailing_byte_error_paths() {
    // 1. Empty slice -> ProtocolError::Json on deserialize_message and UnexpectedEof on v12 ClientResponse.
    assert!(matches!(
        deserialize_message::<MasterMessage>(&[]),
        Err(ProtocolError::Json(_))
    ));
    assert!(matches!(
        deserialize_message::<ClientResponse>(&[]),
        Err(ProtocolError::Json(_))
    ));
    assert!(matches!(
        deserialize_message::<crate::blob_transfer::BlobReply>(&[]),
        Err(ProtocolError::Json(_))
    ));
    assert!(matches!(
        deserialize_message_as_v12::<ClientResponse>(&[]),
        Err(ProtocolError::UnexpectedEof)
    ));

    // 2. Invalid wire format tags -> InvalidFormatTag.
    for tag in [0x00u8, 0x03, 0x7f, 0xff] {
        assert!(matches!(
            deserialize_message::<MasterMessage>(&[tag, 0x00]),
            Err(ProtocolError::InvalidFormatTag(t)) if t == tag
        ));
        assert!(matches!(
            deserialize_message::<ClientResponse>(&[tag, 0x00]),
            Err(ProtocolError::InvalidFormatTag(t)) if t == tag
        ));
        assert!(matches!(
            deserialize_message::<crate::blob_transfer::BlobReply>(&[tag, 0x00]),
            Err(ProtocolError::InvalidFormatTag(t)) if t == tag
        ));
        assert!(matches!(
            deserialize_message_as_v12::<ClientResponse>(&[tag, 0x00]),
            Err(ProtocolError::InvalidFormatTag(t)) if t == tag
        ));
    }

    // 3. Bincode trailing bytes rejected by bincode_exact_deserialize on MasterMessage & ClientResponse.
    let mut hb_frame = serialize_message(
        &MasterMessage::HeartbeatAck { timestamp: 7 },
        WireCodec::Bincode,
    )
    .unwrap()
    .to_vec();
    hb_frame.push(0x99);
    assert!(matches!(
        deserialize_message::<MasterMessage>(&hb_frame),
        Err(ProtocolError::Bincode(_))
    ));

    let mut err_frame = serialize_message(
        &ClientResponse::Error {
            message: "oops".into(),
        },
        WireCodec::Bincode,
    )
    .unwrap()
    .to_vec();
    err_frame.push(0x42);
    assert!(matches!(
        deserialize_message::<ClientResponse>(&err_frame),
        Err(ProtocolError::Bincode(_))
    ));

    // 4. v12 MasterMessage::RegisterAck with accepted=true & current protocol_version -> IncompatibleVersion.
    let reg_current = serialize_message(
        &MasterMessage::RegisterAck {
            accepted: true,
            protocol_version: PROTOCOL_VERSION_CURRENT,
            worker_id: Uuid::new_v4(),
            heartbeat_interval_secs: 5,
            features: ProtocolCapabilities::default(),
            message: None,
        },
        WireCodec::Bincode,
    )
    .unwrap();
    assert!(matches!(
        deserialize_message_as_v12::<MasterMessage>(&reg_current),
        Err(ProtocolError::IncompatibleVersion {
            peer_version,
            current_version: 12,
            min_compatible_version: 12,
        }) if peer_version == PROTOCOL_VERSION_CURRENT
    ));

    // 5. Malformed JSON and truncated bincode BlobReply frames fail cleanly.
    assert!(matches!(
        deserialize_message::<crate::blob_transfer::BlobReply>(&[WIRE_FORMAT_JSON, b'{']),
        Err(ProtocolError::Json(_))
    ));
    assert!(matches!(
        deserialize_message::<crate::blob_transfer::BlobReply>(&[WIRE_FORMAT_BINCODE, 0x01]),
        Err(ProtocolError::Bincode(_))
    ));
}

#[test]
fn test_p13f_remote_handover_variants_roundtrip_and_v12_downgrade() {
    assert_eq!(ProtocolCapabilities::STANDBY_MASTER.bits(), 1 << 17);
    assert!(
        !ProtocolCapabilities::all_supported().contains(ProtocolCapabilities::STANDBY_MASTER),
        "STANDBY_MASTER is opt-in and must never be in all_supported()"
    );
    assert_eq!(PROTOCOL_VERSION_REMOTE_HANDOVER_SINCE, 13);

    let wid = Uuid::new_v4();
    let prepare = MasterMessage::PrepareTakeover {
        handover_secret: crate::noise_auth::RedactedBytes32([0x42; 32]),
        data_port: 18_555,
        next_epoch: 3,
        old_master_probe_addr: Some("127.0.0.1:18088".into()),
        giver_data_addr: Some("127.0.0.1:18555".into()),
    };
    assert_eq!(prepare.variant_name(), "PrepareTakeover");

    let plan_req = ClientMessage::PlanHandover { worker_id: wid };
    let confirm_req = ClientMessage::ConfirmHandover {
        plan_id: "plan-abc123".into(),
    };
    let plan_resp = ClientResponse::HandoverPlan {
        plan_id: "plan-abc123".into(),
        target_worker_id: wid,
        target_name: "standby-1".into(),
        target_key_short: "deadbeef0123".into(),
        tasks_waiting: 2,
        tasks_running: 1,
        tasks_zero_retry_running: 1,
        files_bytes: 4096,
        members_count: 3,
        warnings: vec!["no isolation".into()],
        expires_in_secs: 120,
    };
    let prog_resp = ClientResponse::HandoverProgress {
        step: "pre-copy".into(),
    };

    for codec in [WireCodec::Bincode, WireCodec::Json] {
        let f = serialize_message(&prepare, codec).unwrap();
        let (dec, got) = deserialize_message::<MasterMessage>(&f).unwrap();
        assert_eq!(got, codec);
        assert_eq!(dec, prepare);

        for cm in [&plan_req, &confirm_req] {
            let f = serialize_message(cm, codec).unwrap();
            let (dec, got) = deserialize_message::<ClientMessage>(&f).unwrap();
            assert_eq!(got, codec);
            assert_eq!(&dec, cm);
        }

        for cr in [&plan_resp, &prog_resp] {
            let f = serialize_message(cr, codec).unwrap();
            let (dec, got) = deserialize_message::<ClientResponse>(&f).unwrap();
            assert_eq!(got, codec);
            assert_eq!(&dec, cr);
        }
    }

    // Protocol 12 (v0.5.1) peers must never receive HandoverPlan or HandoverProgress.
    assert!(matches!(
        plan_resp.for_peer(12),
        ClientResponse::Error { ref message } if message.contains("protocol 13")
    ));
    assert!(matches!(
        prog_resp.for_peer(12),
        ClientResponse::Error { ref message } if message.contains("protocol 13")
    ));
    assert_eq!(plan_resp.for_peer(13), plan_resp);
    assert_eq!(prog_resp.for_peer(13), prog_resp);
}
