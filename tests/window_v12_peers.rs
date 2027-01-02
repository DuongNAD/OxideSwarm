//! A v13 master with peers one protocol version back (design 0083, design 0131 D1).
//!
//! The v12 peers here speak the v12 layouts that `crates/core/tests/data/wire_layout_previous.txt`
//! (the layout file of release v0.5.1) pins: `deserialize_message_as_v12` is the frozen v12 reader,
//! `serialize_v12_client_message` the v12 writer, and both are checked against the recorded v0.5.1
//! bytes by `crates/core/src/window_tests.rs`. In the Protocol 13 train base (design 0131 D1),
//! Protocol 12 (`v0.5.1`) already carries `ClusterStatus.cancelled_tasks`, `TaskResult.cached`,
//! and live output streaming (`SubscribeTaskOutput`, `TaskOutputChunk`, `TaskOutputEnd`), and
//! shares every existing message layout with Protocol 13. The real released binaries run in
//! `scripts/release_skew.py`.
//!
//! Tests: a v12 worker registers and runs a task; critical worker extensions still require `ext:`;
//! a v12 worker cannot forge `proto:13`; failover resume (`AssignTaskWithCheckpoint`); a v12 client
//! submits, polls, lists, and queries `ClusterStatus` (both codecs); `ClusterStatus` with 1 failed
//! and 1 cancelled task reports `(1, 1)` to both v13 and v12 peers; `cached` results and live
//! output streaming (`SubscribeTaskOutput`) keep working for v12 (`v0.5.1`) peers (design 0131 D1
//! trap guard); v11 peers are refused outside the `12..=13` window.

use std::time::Duration;

use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::placement::PROTO_TAG_PREFIX;
use rusty_grid_core::protocol::{
    deserialize_message, deserialize_message_as_v12, serialize_message,
    serialize_v12_client_message, ClientMessage, ClientResponse, MasterMessage, MessageTransport,
    OutputStream, ProtocolCapabilities, WireCodec, WorkerMessage, PROTOCOL_VERSION_CURRENT,
    PROTOCOL_VERSION_MIN_COMPATIBLE,
};
use rusty_grid_core::task::{
    Bytes, Extension, StagedFile, Task, TaskId, TaskRequirements, TaskResult, TaskSpec,
};
use rusty_grid_master::queue::TaskState;
use rusty_grid_master::scheduler::SchedulerConfig;
use rusty_grid_master::server::{
    MasterHandle, MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE,
};
use rusty_grid_master::ReaperConfig;
use rusty_grid_worker::client::WorkerClient;
use tokio::net::TcpStream;
use tokio::sync::watch;
use uuid::Uuid;

const V12: u32 = 12;
const CODECS: [WireCodec; 2] = [WireCodec::Bincode, WireCodec::Json];

/// A test extension of the `Task` list that a worker may ignore (`0x8001`, non-critical).
fn hint() -> Extension {
    Extension {
        id: 0x8001,
        critical: false,
        bytes: vec![0x01, 0x02],
    }
}

/// A critical extension the worker must understand (`0x8002`, scope `Worker`).
fn worker_limit() -> Extension {
    Extension {
        id: 0x8002,
        critical: true,
        bytes: vec![0x03],
    }
}

/// A critical extension only the master enforces (`0x8003`, scope `Master`).
fn master_limit() -> Extension {
    Extension {
        id: 0x8003,
        critical: true,
        bytes: vec![0x04],
    }
}

async fn spawn_master() -> MasterHandle {
    let sched_cfg = SchedulerConfig::default()
        .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
        .without_host_cpu_backpressure();
    MasterServer::spawn_with_config(
        ServerConfig::new("127.0.0.1:0".parse().unwrap()),
        sched_cfg,
        ReaperConfig::default(),
    )
    .await
    .expect("master starts")
}

fn echo_task(extensions: Vec<Extension>) -> Task {
    let mut task = Task::new(
        TaskSpec::command("echo", vec!["window".into()]),
        TaskRequirements::generic(1, 10),
    );
    task.extensions = extensions;
    task
}

/// A worker that speaks protocol 12 (`v0.5.1`) over a raw transport.
struct V12Worker {
    transport: MessageTransport<TcpStream>,
    id: Uuid,
    codec: WireCodec,
}

impl V12Worker {
    async fn register(master: &MasterHandle, name: &str, codec: WireCodec) -> Self {
        Self::register_with_tags(master, name, Vec::new(), codec).await
    }

    async fn register_with_tags(
        master: &MasterHandle,
        name: &str,
        tags: Vec<String>,
        codec: WireCodec,
    ) -> Self {
        let stream = TcpStream::connect(master.server_addr()).await.unwrap();
        let mut transport = MessageTransport::with_codec(stream, codec);
        let id = Uuid::new_v4();
        let mut caps = WorkerCapabilities::new(name, 4, 8_192, false, false, None);
        caps.tags = tags;
        transport
            .send_msg(&WorkerMessage::Register {
                worker_id: id,
                capabilities: caps,
                protocol_version: V12,
                features: ProtocolCapabilities::all_supported(),
            })
            .await
            .unwrap();
        let mut worker = Self {
            transport,
            id,
            codec,
        };
        match worker.next_message(Duration::from_secs(5)).await {
            Some(MasterMessage::RegisterAck {
                accepted,
                protocol_version,
                ..
            }) => {
                assert!(accepted, "the v13 master accepts a v12 worker");
                assert_eq!(protocol_version, V12, "the ack echoes the worker's version");
            }
            other => panic!("expected RegisterAck, got {other:?}"),
        }
        worker
    }

    /// The next message the master sends, read the way a v12 worker reads it.
    async fn next_message(&mut self, timeout: Duration) -> Option<MasterMessage> {
        let frame = tokio::time::timeout(timeout, self.transport.recv_raw_frame())
            .await
            .ok()?
            .expect("read")?;
        let (msg, codec) = deserialize_message_as_v12::<MasterMessage>(&frame)
            .unwrap_or_else(|e| panic!("a v12 worker cannot read a frame of the master: {e}"));
        assert_eq!(codec, self.codec);
        Some(msg)
    }

    /// The next `AssignTask` within `timeout`, skipping other messages.
    async fn next_assigned_task(&mut self, timeout: Duration) -> Option<(Task, Vec<u8>)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let left = deadline.checked_duration_since(tokio::time::Instant::now())?;
            let frame = tokio::time::timeout(left, self.transport.recv_raw_frame())
                .await
                .ok()?
                .expect("read")?;
            let (msg, _) = deserialize_message_as_v12::<MasterMessage>(&frame).unwrap();
            if let MasterMessage::AssignTask { task } = msg {
                return Some((task, frame.to_vec()));
            }
        }
    }

    async fn finish(&mut self, task_id: TaskId, exit_code: i32) {
        let result = if exit_code == 0 {
            TaskResult::success(self.id, task_id, "window\n", 1, false)
        } else {
            TaskResult::failure(self.id, task_id, exit_code, "", "failed", 1, None)
        };
        self.transport
            .send_msg(&WorkerMessage::from(result))
            .await
            .unwrap();
    }
}

/// A v12 worker registers with a v13 master and runs a task. `Master`-scope extensions are
/// stripped from its copy while non-critical ones stay; the stored task keeps both; the worker is
/// listed as `proto:12`.
#[tokio::test]
async fn v12_worker_registers_and_runs_a_task() {
    for codec in CODECS {
        let master = spawn_master().await;
        let mut worker = V12Worker::register(&master, "v12-worker", codec).await;

        let listed = master.list_workers().await.unwrap();
        let info = listed.iter().find(|w| w.worker_id == worker.id).unwrap();
        assert!(
            info.capabilities
                .tags
                .contains(&format!("{PROTO_TAG_PREFIX}{V12}")),
            "{codec:?}: tags {:?}",
            info.capabilities.tags
        );

        let task = echo_task(vec![hint(), master_limit()]);
        let task_id = master.submit_task(task.clone()).await.unwrap();

        let (assigned, _frame) = worker
            .next_assigned_task(Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("{codec:?}: the v12 worker got no task"));
        assert_eq!(assigned.id, task_id);
        assert_eq!(
            assigned.extensions,
            vec![hint()],
            "{codec:?}: Master-scope extension is stripped while non-critical stays"
        );

        let stored = master.queue().get_task_spec(&task_id).await.unwrap();
        assert_eq!(stored.extensions, vec![hint(), master_limit()]);

        worker.finish(task_id, 0).await;
        let result = master
            .wait_task(task_id, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.worker_id, worker.id);
        let _ = master.shutdown();
    }
}

/// A v12 worker without `ext:<id>` does not receive a task carrying a critical `Worker`
/// extension; a v12 worker that carries `ext:<id>` does.
#[tokio::test]
async fn critical_worker_extension_requires_ext_tag_on_v12_worker() {
    let master = spawn_master().await;
    let mut plain_v12 = V12Worker::register(&master, "v12-plain", WireCodec::Bincode).await;

    let task_id = master
        .submit_task(echo_task(vec![worker_limit()]))
        .await
        .unwrap();
    assert!(
        plain_v12
            .next_assigned_task(Duration::from_millis(1_200))
            .await
            .is_none(),
        "a task with a critical Worker extension must not reach a worker without ext:<id>"
    );
    assert_eq!(
        master.queue().get_state(&task_id).await,
        Some(TaskState::Queued)
    );

    let mut tagged_v12 = V12Worker::register_with_tags(
        &master,
        "v12-tagged",
        vec!["ext:32770".into()],
        WireCodec::Bincode,
    )
    .await;
    let (assigned, _) = tagged_v12
        .next_assigned_task(Duration::from_secs(5))
        .await
        .expect("v12 worker with ext:32770 receives the critical extension task");
    assert_eq!(assigned.id, task_id);
    assert_eq!(assigned.extensions, vec![worker_limit()]);
    tagged_v12.finish(task_id, 0).await;
    let result = master
        .wait_task(task_id, Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(result.worker_id, tagged_v12.id);
    assert_eq!(result.exit_code, 0);
    let _ = master.shutdown();
}

/// A v12 worker cannot forge a `proto:13` tag; the master drops worker-supplied `proto:*` tags
/// and records `proto:12` alongside user tags.
#[tokio::test]
async fn v12_worker_cannot_forge_proto_tag() {
    let master = spawn_master().await;
    let v12 = V12Worker::register_with_tags(
        &master,
        "forger",
        vec!["proto:13".into(), "zone:lab".into()],
        WireCodec::Bincode,
    )
    .await;
    let listed = master.list_workers().await.unwrap();
    let tags = &listed
        .iter()
        .find(|w| w.worker_id == v12.id)
        .unwrap()
        .capabilities
        .tags;
    assert!(tags.contains(&"zone:lab".to_string()), "{tags:?}");
    let protos: Vec<_> = tags.iter().filter(|t| t.starts_with("proto:")).collect();
    assert_eq!(
        protos,
        vec![&format!("{PROTO_TAG_PREFIX}{V12}")],
        "{tags:?}"
    );
    let _ = master.shutdown();
}

/// A task resumed from a checkpoint reaches a v12 worker as `AssignTaskWithCheckpoint`.
#[tokio::test]
async fn v12_worker_gets_assign_task_with_checkpoint_after_failover() {
    let master = spawn_master().await;
    let mut first = V12Worker::register(&master, "v12-first", WireCodec::Bincode).await;
    let task_id = master.submit_task(echo_task(vec![hint()])).await.unwrap();
    first
        .next_assigned_task(Duration::from_secs(5))
        .await
        .expect("first v12 worker gets the task");
    first
        .transport
        .send_msg(&WorkerMessage::Checkpoint {
            task_id,
            sequence: 1,
            delta_state: Bytes::from_static(b"state"),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(first);

    let mut second = V12Worker::register(&master, "v12-second", WireCodec::Bincode).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(11);
    loop {
        let left = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("AssignTaskWithCheckpoint must arrive");
        let Some(msg) = second.next_message(left).await else {
            panic!("no AssignTaskWithCheckpoint arrived");
        };
        if let MasterMessage::AssignTaskWithCheckpoint {
            task,
            latest_checkpoint,
        } = msg
        {
            assert_eq!(task.id, task_id);
            assert_eq!(task.extensions, vec![hint()]);
            assert_eq!(
                latest_checkpoint.expect("the checkpoint").delta_state,
                Bytes::from_static(b"state")
            );
            break;
        }
    }
    let _ = master.shutdown();
}

async fn v12_call(
    client: &mut MessageTransport<TcpStream>,
    codec: WireCodec,
    msg: ClientMessage,
) -> ClientResponse {
    let frame = serialize_v12_client_message(&msg, codec).unwrap();
    client.send_raw_frame(frame).await.unwrap();
    let reply = client.recv_raw_frame().await.unwrap().expect("a reply");
    let (resp, _) = deserialize_message_as_v12::<ClientResponse>(&reply)
        .unwrap_or_else(|e| panic!("a v12 client cannot read the reply: {e}"));
    if !matches!(resp, ClientResponse::Error { .. }) {
        // Stamped 12: the v13 reader (which takes only its own version) refuses it.
        assert!(
            deserialize_message::<ClientResponse>(&reply).is_err(),
            "the reply to a v12 client must be stamped 12"
        );
    }
    resp
}

/// A v12 client: `Hello`, `SubmitTask` (waiting), `GetTaskResult`, `GetTaskStatus`, `ListWorkers`,
/// and `ClusterStatus` against a v13 master. Every reply is stamped 12 and decodes with the frozen
/// v12 reader, not with the v13 one; the worker listing shows `proto:13`.
#[tokio::test]
async fn v12_client_round_trip() {
    for codec in CODECS {
        let master = spawn_master().await;
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut worker = WorkerClient::for_testing(
            master.server_addr().to_string(),
            Some("v13-worker".into()),
            Some(2),
            false,
        );
        tokio::spawn(async move {
            let _ = worker.run(stop_rx).await;
        });
        tokio::time::timeout(Duration::from_secs(11), async {
            while master.list_workers().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the v13 worker registers");

        let stream = TcpStream::connect(master.server_addr()).await.unwrap();
        let mut client = MessageTransport::with_codec(stream, codec);

        match v12_call(&mut client, codec, ClientMessage::Hello).await {
            ClientResponse::Hello {
                min_compatible_version,
            } => assert_eq!(min_compatible_version, V12),
            other => panic!("expected Hello, got {other:?}"),
        }

        let task = echo_task(Vec::new());
        let task_id = task.id;
        match v12_call(
            &mut client,
            codec,
            ClientMessage::SubmitTask { task, wait: true },
        )
        .await
        {
            ClientResponse::TaskCompleted {
                task_id: id,
                result,
            } => {
                assert_eq!(id, task_id);
                assert_eq!(result.exit_code, 0);
            }
            other => panic!("expected TaskCompleted, got {other:?}"),
        }
        match v12_call(&mut client, codec, ClientMessage::GetTaskResult { task_id }).await {
            ClientResponse::TaskCompleted { result, .. } => assert_eq!(result.exit_code, 0),
            other => panic!("expected TaskCompleted, got {other:?}"),
        }
        match v12_call(&mut client, codec, ClientMessage::GetTaskStatus { task_id }).await {
            ClientResponse::TaskStatusInfo { task_id: id, .. } => assert_eq!(id, task_id),
            other => panic!("expected TaskStatusInfo, got {other:?}"),
        }
        match v12_call(&mut client, codec, ClientMessage::ListWorkers).await {
            ClientResponse::WorkerList { workers } => {
                assert_eq!(workers.len(), 1);
                assert!(
                    workers[0]
                        .tags
                        .contains(&format!("{PROTO_TAG_PREFIX}{PROTOCOL_VERSION_CURRENT}")),
                    "{:?}",
                    workers[0].tags
                );
            }
            other => panic!("expected WorkerList, got {other:?}"),
        }
        match v12_call(&mut client, codec, ClientMessage::ClusterStatus).await {
            ClientResponse::ClusterStatus {
                completed_tasks,
                cancelled_tasks,
                workers,
                ..
            } => {
                assert_eq!(completed_tasks, 1);
                assert_eq!(cancelled_tasks, 0);
                assert_eq!(workers.len(), 1);
            }
            other => panic!("expected ClusterStatus, got {other:?}"),
        }

        let _ = stop_tx.send(true);
        let _ = master.shutdown();
    }
}

/// BUG-22 preserved across the 12..=13 window: with 1 failed task and 1 cancelled task on a v13
/// master, both a v13 client and a v12 (`v0.5.1`) client decode `ClusterStatus` with
/// `(failed_tasks: 1, cancelled_tasks: 1)` (the v12 reply stamped 12).
#[tokio::test]
async fn cluster_status_with_failed_and_cancelled_preserved_for_v13_and_v12() {
    let master = spawn_master().await;
    let mut worker = V12Worker::register(&master, "v12-worker", WireCodec::Bincode).await;

    // 1. One failed task (exit code 2).
    let failed_id = master.submit_task(echo_task(Vec::new())).await.unwrap();
    let (assigned, _) = worker
        .next_assigned_task(Duration::from_secs(5))
        .await
        .expect("worker receives failing task");
    assert_eq!(assigned.id, failed_id);
    worker.finish(failed_id, 2).await;
    let failed_res = master
        .wait_task(failed_id, Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(failed_res.exit_code, 2);

    // 2. One cancelled task (unrunnable GPU task cancelled while queued).
    let cancelled_task = Task::new(
        TaskSpec::command("echo", vec!["never".into()]),
        TaskRequirements::gpu(11),
    );
    let cancelled_id = master.submit_task(cancelled_task).await.unwrap();
    master.cancel_task(cancelled_id).await.unwrap();
    assert_eq!(
        master.queue().get_state(&cancelled_id).await,
        Some(TaskState::Cancelled)
    );

    for codec in CODECS {
        // v13 client sees 1 and 1.
        let stream_v13 = TcpStream::connect(master.server_addr()).await.unwrap();
        let mut client_v13 = MessageTransport::with_codec(stream_v13, codec);
        client_v13
            .send_msg(&ClientMessage::ClusterStatus)
            .await
            .unwrap();
        match client_v13
            .recv_msg::<ClientResponse>()
            .await
            .unwrap()
            .expect("v13 ClusterStatus")
        {
            ClientResponse::ClusterStatus {
                total_tasks,
                pending_tasks,
                running_tasks,
                completed_tasks,
                failed_tasks,
                cancelled_tasks,
                ..
            } => {
                assert_eq!(total_tasks, 2, "{codec:?}");
                assert_eq!(pending_tasks, 0, "{codec:?}");
                assert_eq!(running_tasks, 0, "{codec:?}");
                assert_eq!(completed_tasks, 0, "{codec:?}");
                assert_eq!(failed_tasks, 1, "{codec:?}: BUG-22 failed count");
                assert_eq!(cancelled_tasks, 1, "{codec:?}: BUG-22 cancelled count");
            }
            other => panic!("expected ClusterStatus, got {other:?}"),
        }

        // v12 client also sees split (failed_tasks: 1, cancelled_tasks: 1) stamped 12.
        let stream_v12 = TcpStream::connect(master.server_addr()).await.unwrap();
        let mut client_v12 = MessageTransport::with_codec(stream_v12, codec);
        match v12_call(&mut client_v12, codec, ClientMessage::ClusterStatus).await {
            ClientResponse::ClusterStatus {
                total_tasks,
                pending_tasks,
                running_tasks,
                completed_tasks,
                failed_tasks,
                cancelled_tasks,
                ..
            } => {
                assert_eq!(total_tasks, 2, "{codec:?}");
                assert_eq!(pending_tasks, 0, "{codec:?}");
                assert_eq!(running_tasks, 0, "{codec:?}");
                assert_eq!(completed_tasks, 0, "{codec:?}");
                assert_eq!(failed_tasks, 1, "{codec:?}: v12 preserves failed count");
                assert_eq!(
                    cancelled_tasks, 1,
                    "{codec:?}: v12 preserves cancelled count"
                );
            }
            other => panic!("expected ClusterStatus, got {other:?}"),
        }
    }

    let _ = master.shutdown();
}

/// Peers below `PROTOCOL_VERSION_MIN_COMPATIBLE` (12) — such as protocol 11 (`v0.4.11`) — are
/// refused by a v13 master with a clear version error naming `12..=13`.
#[tokio::test]
async fn v11_peers_are_refused_outside_window() {
    let master = spawn_master().await;

    // 1. v11 worker.
    let stream = TcpStream::connect(master.server_addr()).await.unwrap();
    let mut worker = MessageTransport::new(stream);
    worker
        .send_msg(&WorkerMessage::Register {
            worker_id: Uuid::new_v4(),
            capabilities: WorkerCapabilities::new("v11-worker", 2, 4_096, false, false, None),
            protocol_version: 11,
            features: ProtocolCapabilities::all_supported(),
        })
        .await
        .unwrap();
    match worker.recv_msg::<MasterMessage>().await.unwrap() {
        Some(MasterMessage::RegisterAck {
            accepted: false,
            message: Some(msg),
            ..
        }) => {
            assert!(
                msg.contains("Incompatible protocol version 11")
                    && msg.contains(&format!(
                        "{PROTOCOL_VERSION_MIN_COMPATIBLE}..={PROTOCOL_VERSION_CURRENT}"
                    )),
                "unexpected v11 worker refusal: {msg}"
            );
        }
        other => panic!("expected rejected RegisterAck, got {other:?}"),
    }

    // 2. v11 client Hello frame.
    let mut hello = serialize_message(&ClientMessage::Hello, WireCodec::Bincode)
        .unwrap()
        .to_vec();
    let len = hello.len();
    hello[len - 4..].copy_from_slice(&11u32.to_le_bytes());

    let stream = TcpStream::connect(master.server_addr()).await.unwrap();
    let mut client = MessageTransport::new(stream);
    client.send_raw_frame(hello.into()).await.unwrap();
    match client.recv_msg::<ClientResponse>().await.unwrap() {
        Some(ClientResponse::Error { message }) => {
            assert!(
                message.contains("Incompatible protocol version 11")
                    && message.contains(&format!(
                        "{PROTOCOL_VERSION_MIN_COMPATIBLE}..={PROTOCOL_VERSION_CURRENT}"
                    )),
                "unexpected v11 client refusal: {message}"
            );
        }
        other => panic!("expected ClientResponse::Error, got {other:?}"),
    }

    let _ = master.shutdown();
}

/// Design 0131 D1 trap guard: when a v13 master serves a cached completion and live task output
/// streaming (`SubscribeTaskOutput`), BOTH v13 and v12 (`v0.5.1`) clients receive `cached == true`
/// and `TaskOutputChunk` / `TaskOutputEnd` (stamped `12` for v12 peers).
#[tokio::test]
async fn v13_cached_task_result_and_live_output_work_for_v12_clients() {
    let master = spawn_master().await;
    let mut worker =
        V12Worker::register(&master, "v12-cache-live-worker", WireCodec::Bincode).await;

    let mut first = Task::new(
        TaskSpec::command("echo", vec!["cached-window".into()]),
        TaskRequirements::generic(1, 10),
    )
    .with_action_cache()
    .with_live_output();
    first
        .staged_files
        .push(StagedFile::new("in.txt", b"seed".to_vec(), false));
    let first_id = first.id;
    master.submit_task(first).await.unwrap();

    let (assigned, _) = worker
        .next_assigned_task(Duration::from_secs(5))
        .await
        .expect("worker receives first cacheable + live-output task");
    assert_eq!(assigned.id, first_id);
    assert!(
        !assigned.is_action_cache_enabled(),
        "Master-scope action-cache extension must be stripped before dispatching to worker"
    );
    assert!(
        assigned.has_live_output(),
        "Non-critical live-output extension must reach v12 worker intact"
    );

    // Emit one live output chunk from the v12 worker, then finish.
    worker
        .transport
        .send_msg(&WorkerMessage::TaskOutputChunk {
            worker_id: worker.id,
            task_id: first_id,
            stream: OutputStream::Stdout,
            seq: 1,
            bytes: Bytes::from_static(b"live-from-v12\n"),
        })
        .await
        .unwrap();
    worker.finish(first_id, 0).await;
    let first_res = master
        .wait_task(first_id, Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(!first_res.cached);

    // Identical task hits the master cache directly without dispatching to the worker.
    let mut second = Task::new(
        TaskSpec::command("echo", vec!["cached-window".into()]),
        TaskRequirements::generic(1, 10),
    )
    .with_action_cache()
    .with_live_output();
    second
        .staged_files
        .push(StagedFile::new("in.txt", b"seed".to_vec(), false));
    let second_id = second.id;
    master.submit_task(second).await.unwrap();
    let second_res = master
        .wait_task(second_id, Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(second_res.cached, "second submit must hit action cache");
    assert!(
        worker
            .next_assigned_task(Duration::from_millis(200))
            .await
            .is_none(),
        "cached hit must not dispatch to worker"
    );

    for codec in CODECS {
        // 1. v12 (`v0.5.1`) client sees `cached: true` stamped 12!
        let stream_v12 = TcpStream::connect(master.server_addr()).await.unwrap();
        let mut client_v12 = MessageTransport::with_codec(stream_v12, codec);
        match v12_call(
            &mut client_v12,
            codec,
            ClientMessage::GetTaskResult { task_id: second_id },
        )
        .await
        {
            ClientResponse::TaskCompleted { task_id, result } => {
                assert_eq!(task_id, second_id);
                assert!(
                    result.cached,
                    "{codec:?}: v12 client must keep cached: true under v13 master"
                );
                assert_eq!(result.exit_code, 0);
            }
            other => panic!("expected TaskCompleted, got {other:?}"),
        }

        // 2. v12 (`v0.5.1`) client subscribing to live output gets TaskOutputChunk + TaskOutputEnd
        //    stamped 12 (NOT refused as requiring protocol 13!).
        let stream_live = TcpStream::connect(master.server_addr()).await.unwrap();
        let mut client_live = MessageTransport::with_codec(stream_live, codec);
        let sub_frame = serialize_v12_client_message(
            &ClientMessage::SubscribeTaskOutput {
                task_id: first_id,
                after_seq: None,
                follow: false,
            },
            codec,
        )
        .unwrap();
        client_live.send_raw_frame(sub_frame).await.unwrap();

        let mut saw_chunk = false;
        let mut saw_end = false;
        for _ in 0..4 {
            let reply = client_live
                .recv_raw_frame()
                .await
                .unwrap()
                .expect("live output frame");
            let (resp, _) = deserialize_message_as_v12::<ClientResponse>(&reply)
                .unwrap_or_else(|e| panic!("{codec:?}: v12 client must decode live output: {e}"));
            match resp {
                ClientResponse::TaskOutputChunk {
                    task_id,
                    seq,
                    stream,
                    bytes,
                    ..
                } => {
                    assert_eq!(task_id, first_id);
                    assert_eq!(seq, 1);
                    assert_eq!(stream, OutputStream::Stdout);
                    assert_eq!(bytes.0.as_ref(), b"live-from-v12\n");
                    saw_chunk = true;
                }
                ClientResponse::TaskOutputEnd { task_id, .. } => {
                    assert_eq!(task_id, first_id);
                    saw_end = true;
                    break;
                }
                other => panic!("{codec:?}: unexpected live-output response for v12: {other:?}"),
            }
        }
        assert!(
            saw_chunk && saw_end,
            "{codec:?}: v12 client must receive both TaskOutputChunk and TaskOutputEnd"
        );
    }

    let _ = master.shutdown();
}
