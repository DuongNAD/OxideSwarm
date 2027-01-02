//! End-to-end tests for Protocol 13 `ListTasks` (P13-B, design 0131 D2) and `ListOwners`
//! (P13-C, design 0131 D3).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::process::Command;
use uuid::Uuid;

use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::cluster_auth::{client_handshake, ClusterSecret};
use rusty_grid_core::noise_auth::{
    compute_enroll_proof, derive_pairing_code, v3_client_handshake, HandshakePurpose, MemberRole,
    NodeKeypair, PublicKey,
};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, MessageTransport, TaskListFilter, WireCodec,
    MAX_TASK_LIST_LIMIT,
};
use rusty_grid_core::task::{Task, TaskRequirements, TaskResult, TaskSpec, TaskStatus};
use rusty_grid_master::reaper::ReaperConfig;
use rusty_grid_master::server::{
    AdminCaller, AuthMode, MasterHandle, MasterServer, MemberStore, ServerConfig,
};
use rusty_grid_master::SchedulerConfig;

const BIN: &str = env!("CARGO_BIN_EXE_oxideswarm");

fn enroll_member(
    members: &MemberStore,
    kp: &NodeKeypair,
    name: &str,
    roles: Vec<MemberRole>,
    seed: u8,
) {
    let require_approval = roles.contains(&MemberRole::Admin);
    let inv = members
        .create_invite(roles, 1, 3600, require_approval, AdminCaller::LocalHost)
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
        let code = derive_pairing_code(&hash);
        let _ = members
            .approve_pending(&pending_id, code.as_str(), AdminCaller::LocalHost)
            .unwrap();
    }
}

async fn spawn_p13_master(
    dir: &Path,
    master_kp: NodeKeypair,
    members: MemberStore,
    secret: ClusterSecret,
) -> MasterHandle {
    let mut cfg = ServerConfig::default()
        .with_state_dir(dir.to_path_buf())
        .with_auth_mode(AuthMode::Both)
        .with_ephemeral_key(false)
        .with_master_noise_key(master_kp)
        .with_members(members);
    cfg.cluster_secret = Some(secret);
    cfg.bind_addr = "127.0.0.1:0".parse().unwrap();
    cfg.enable_discovery = false;
    cfg.enable_web_ui = false;
    cfg.enable_p2p = false;
    MasterServer::spawn_with_config(
        cfg,
        SchedulerConfig::default(),
        ReaperConfig::new(Duration::from_secs(600), Duration::from_secs(600)),
    )
    .await
    .expect("spawn P13 master")
}

async fn send_v3(
    addr: std::net::SocketAddr,
    client_kp: &NodeKeypair,
    master_pub: &PublicKey,
    msg: &ClientMessage,
) -> ClientResponse {
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let key = v3_client_handshake(
        &mut transport,
        client_kp,
        master_pub,
        HandshakePurpose::Member,
    )
    .await
    .unwrap();
    transport.enable_encryption(&key, EndpointRole::Client);
    transport.send_msg(msg).await.unwrap();
    transport
        .recv_msg::<ClientResponse>()
        .await
        .unwrap()
        .unwrap()
}

async fn send_v2(
    addr: std::net::SocketAddr,
    secret: &ClusterSecret,
    msg: &ClientMessage,
) -> ClientResponse {
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let key = client_handshake(&mut transport, secret).await.unwrap();
    transport.enable_encryption(&key, EndpointRole::Client);
    transport.send_msg(msg).await.unwrap();
    transport
        .recv_msg::<ClientResponse>()
        .await
        .unwrap()
        .unwrap()
}

async fn cli_in_home(home: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
        .env_remove("OXIDESWARM_SECRET")
        .env_remove("OXIDESWARM_SECRET_FILE")
        .env_remove("RUSTY_GRID_CONFIG")
        .env_remove("RUSTY_GRID_MASTER")
        .env_remove("RUSTY_GRID_MASTER_ADDR")
        .env_remove("RUSTY_GRID_INSECURE")
        .env("NO_COLOR", "1");
    cmd.output().await.expect("run oxideswarm cli")
}

#[tokio::test]
async fn p13_b_and_c_rbac_pagination_secrecy_cold_isolation_and_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    let secret = ClusterSecret::generate().unwrap();

    let host_kp = NodeKeypair::generate().unwrap();
    let owner_kp = NodeKeypair::generate().unwrap();
    let admin_kp = NodeKeypair::generate().unwrap();
    let client_kp = NodeKeypair::generate().unwrap();
    let worker_kp = NodeKeypair::generate().unwrap();

    let members = MemberStore::new();
    members
        .ensure_local_host_admin(*host_kp.public_key(), "master-host", false)
        .unwrap();
    enroll_member(
        &members,
        &owner_kp,
        "owner-phone",
        vec![MemberRole::Admin, MemberRole::Client],
        1,
    );
    enroll_member(
        &members,
        &admin_kp,
        "plain-admin",
        vec![MemberRole::Admin, MemberRole::Client],
        2,
    );
    enroll_member(
        &members,
        &client_kp,
        "alice-client",
        vec![MemberRole::Client],
        3,
    );
    enroll_member(
        &members,
        &worker_kp,
        "bob-worker",
        vec![MemberRole::Worker],
        4,
    );
    members.set_owner("owner-phone").unwrap();

    let master = spawn_p13_master(&state_dir, master_kp, members, secret.clone()).await;
    let addr = master.server_addr();

    // Register a worker so assigned/running tasks resolve `worker_name`.
    let wid = Uuid::new_v4();
    let (w_tx, _w_rx) = tokio::sync::mpsc::channel(16);
    let _session = master
        .registry()
        .register(
            wid,
            WorkerCapabilities::new("rig-alpha", 4, 8192, true, false, None),
            "127.0.0.1:18901".parse().unwrap(),
            w_tx,
            None,
        )
        .await
        .unwrap();

    // 1. RBAC matrix across all 6 caller classes for both ListTasks and ListOwners.
    let list_active = ClientMessage::ListTasks {
        filter: TaskListFilter::Active,
        before: None,
        limit: 50,
    };
    for (label, kp) in [("worker", &worker_kp), ("client", &client_kp)] {
        let r_tasks = send_v3(addr, kp, &master_pub, &list_active).await;
        assert!(
            matches!(r_tasks, ClientResponse::Error { .. }),
            "{label} must be refused ListTasks, got {r_tasks:?}"
        );
        let r_owners = send_v3(addr, kp, &master_pub, &ClientMessage::ListOwners).await;
        assert!(
            matches!(r_owners, ClientResponse::Error { .. }),
            "{label} must be refused ListOwners, got {r_owners:?}"
        );
    }

    // Owner, non-owner admin, local host admin, and v2 secret all succeed on ListOwners with exact `you_are_owner`.
    let expected_owner_id = owner_kp.member_id();
    for (label, resp, want_owner) in [
        (
            "owner",
            send_v3(addr, &owner_kp, &master_pub, &ClientMessage::ListOwners).await,
            true,
        ),
        (
            "admin",
            send_v3(addr, &admin_kp, &master_pub, &ClientMessage::ListOwners).await,
            false,
        ),
        (
            "host-admin",
            send_v3(addr, &host_kp, &master_pub, &ClientMessage::ListOwners).await,
            false,
        ),
        (
            "v2-secret",
            send_v2(addr, &secret, &ClientMessage::ListOwners).await,
            false,
        ),
    ] {
        match resp {
            ClientResponse::OwnersList {
                member_ids,
                you_are_owner,
            } => {
                assert_eq!(member_ids, vec![expected_owner_id.clone()], "{label}");
                assert_eq!(you_are_owner, want_owner, "{label}");
            }
            other => panic!("{label} expected OwnersList, got {other:?}"),
        }
    }

    // 2. Submit tasks with secrets (paths, args, env, stdin, shell script) and verify secrecy + metadata.
    let secret_cmd_task = Task::new(
        TaskSpec::Command {
            program: "/home/secretuser/private/bin/ffmpeg".into(),
            args: vec!["--api-key=SUPER_SECRET_ARG".into()],
            env: HashMap::from([("SECRET_ENV_KEY".into(), "TOP_SECRET_VAL".into())]),
            working_dir: Some(PathBuf::from("/home/secretuser/workdir")),
            stdin: Some(b"SECRET_STDIN_DATA".to_vec()),
        },
        TaskRequirements::gpu(60),
    );
    let cmd_tid = secret_cmd_task.id;
    let submit_cmd = send_v3(
        addr,
        &client_kp,
        &master_pub,
        &ClientMessage::SubmitTask {
            task: secret_cmd_task,
            wait: false,
        },
    )
    .await;
    assert!(matches!(submit_cmd, ClientResponse::TaskSubmitted { .. }));

    let secret_shell_task = Task::new(
        TaskSpec::ShellScript {
            script: "export MY_PASS=hunter2; cat /etc/secret.txt".into(),
            interpreter: Some("/bin/bash".into()),
            env: HashMap::from([("SH_SECRET".into(), "VAL".into())]),
        },
        TaskRequirements::generic(1, 64),
    );
    let shell_tid = secret_shell_task.id;
    let submit_sh = send_v2(
        addr,
        &secret,
        &ClientMessage::SubmitTask {
            task: secret_shell_task,
            wait: false,
        },
    )
    .await;
    assert!(matches!(submit_sh, ClientResponse::TaskSubmitted { .. }));

    // Transition cmd_tid to Running and shell_tid to Completed with large output.
    master
        .queue()
        .schedule_tasks_batch_in_sessions(&[(cmd_tid, wid, 1)])
        .await;
    master.queue().mark_running(&cmd_tid, wid).await.unwrap();

    master
        .queue()
        .schedule_tasks_batch_in_sessions(&[(shell_tid, wid, 1)])
        .await;
    master.queue().mark_running(&shell_tid, wid).await.unwrap();
    master
        .queue()
        .record_result(TaskResult::success(
            wid,
            shell_tid,
            "SUPER_SECRET_STDOUT_OUTPUT",
            15,
            false,
        ))
        .await
        .unwrap();

    // Verify Active list: contains cmd_tid only, with basename program, worker_name, submitter_member_name, started_at, gpu=true, and ZERO secrets.
    let active_resp = send_v3(addr, &owner_kp, &master_pub, &list_active).await;
    let active_json = serde_json::to_string(&active_resp).unwrap();
    for forbidden in [
        "secretuser",
        "SUPER_SECRET_ARG",
        "SECRET_ENV_KEY",
        "TOP_SECRET_VAL",
        "workdir",
        "SECRET_STDIN_DATA",
        "hunter2",
        "SUPER_SECRET_STDOUT_OUTPUT",
    ] {
        assert!(
            !active_json.contains(forbidden),
            "TasksList leaked forbidden secret '{forbidden}': {active_json}"
        );
    }
    match active_resp {
        ClientResponse::TasksList { tasks, next } => {
            assert!(next.is_none());
            let entry = tasks
                .iter()
                .find(|t| t.task_id == cmd_tid)
                .expect("running command task in active list");
            assert_eq!(entry.state, TaskStatus::Running);
            assert_eq!(entry.kind, "command");
            assert_eq!(entry.program.as_deref(), Some("ffmpeg"));
            assert_eq!(entry.worker_name.as_deref(), Some("rig-alpha"));
            assert_eq!(entry.submitter_member_name.as_deref(), Some("alice-client"));
            assert!(entry.started_at_utc.is_some());
            assert_eq!(entry.tries, 1);
            assert!(entry.gpu);
            assert!(tasks.iter().all(|t| t.task_id != shell_tid));
        }
        other => panic!("expected TasksList, got {other:?}"),
    }

    // Verify Finished list: contains shell_tid with program=None, submitter=None (v2), ZERO script/output leak.
    let fin_resp = send_v3(
        addr,
        &admin_kp,
        &master_pub,
        &ClientMessage::ListTasks {
            filter: TaskListFilter::Finished,
            before: None,
            limit: 50,
        },
    )
    .await;
    let fin_json = serde_json::to_string(&fin_resp).unwrap();
    for forbidden in [
        "hunter2",
        "secret.txt",
        "SH_SECRET",
        "SUPER_SECRET_STDOUT_OUTPUT",
        "/bin/bash",
    ] {
        assert!(
            !fin_json.contains(forbidden),
            "Finished TasksList leaked '{forbidden}': {fin_json}"
        );
    }
    match fin_resp {
        ClientResponse::TasksList { tasks, next } => {
            assert!(next.is_none());
            assert_eq!(tasks.len(), 1);
            let e = &tasks[0];
            assert_eq!(e.task_id, shell_tid);
            assert_eq!(e.state, TaskStatus::Completed);
            assert_eq!(e.kind, "shell_script");
            assert_eq!(e.program, None);
            assert_eq!(e.worker_name.as_deref(), Some("rig-alpha"));
            assert_eq!(e.submitter_member_name, None);
            assert_eq!(e.tries, 1);
            assert!(!e.gpu);
        }
        other => panic!("expected finished TasksList, got {other:?}"),
    }

    // 3. Hard cap at 200 entries even when limit=500 is requested + cursor pagination covers all tasks newest-first.
    let mut submitted_ids = vec![cmd_tid];
    for i in 0..205u32 {
        let t = Task::new(
            TaskSpec::command(format!("/opt/bin/job_{i}"), vec![]),
            TaskRequirements::generic(1, 64),
        );
        let id = t.id;
        master.queue().submit(t).await.unwrap();
        submitted_ids.push(id);
    }
    let page1 = send_v3(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::ListTasks {
            filter: TaskListFilter::Active,
            before: None,
            limit: 500,
        },
    )
    .await;
    let (p1_tasks, p1_next) = match page1 {
        ClientResponse::TasksList { tasks, next } => (tasks, next),
        other => panic!("expected TasksList page1, got {other:?}"),
    };
    assert_eq!(
        p1_tasks.len(),
        MAX_TASK_LIST_LIMIT as usize,
        "page 1 must be hard-capped at 200 even when limit=500"
    );
    assert!(p1_next.is_some(), "page 1 must return a next cursor");

    let page2 = send_v3(
        addr,
        &owner_kp,
        &master_pub,
        &ClientMessage::ListTasks {
            filter: TaskListFilter::Active,
            before: p1_next,
            limit: 500,
        },
    )
    .await;
    let (p2_tasks, p2_next) = match page2 {
        ClientResponse::TasksList { tasks, next } => (tasks, next),
        other => panic!("expected TasksList page2, got {other:?}"),
    };
    assert_eq!(
        p2_tasks.len(),
        submitted_ids.len() - MAX_TASK_LIST_LIMIT as usize
    );
    assert!(p2_next.is_none());

    // Verify strict descending (submitted_at_utc, task_id) order and zero duplicates across pages.
    let all_pages: Vec<_> = p1_tasks.iter().chain(p2_tasks.iter()).collect();
    assert_eq!(all_pages.len(), submitted_ids.len());
    for pair in all_pages.windows(2) {
        let a = (pair[0].submitted_at_utc, pair[0].task_id.0);
        let b = (pair[1].submitted_at_utc, pair[1].task_id.0);
        assert!(
            a > b,
            "expected strictly descending order, got {a:?} before {b:?}"
        );
    }

    // 4. Real CLI binary verification: `oxideswarm tasks`, `oxideswarm tasks --finished --json`,
    //    and `oxideswarm members list` / `--json` displaying `owner`.
    let cli_home = tmp.path().join("cli_home");
    let ox_dir = cli_home.join(".oxideswarm");
    std::fs::create_dir_all(&ox_dir).unwrap();
    secret
        .save_file(&ox_dir.join("cluster.secret"), true)
        .unwrap();
    let addr_str = addr.to_string();

    let tasks_fin_json = cli_in_home(
        &cli_home,
        &["tasks", "--finished", "--json", "--master", &addr_str],
    )
    .await;
    assert!(
        tasks_fin_json.status.success(),
        "oxideswarm tasks --finished --json failed: {}",
        String::from_utf8_lossy(&tasks_fin_json.stderr)
    );
    let parsed_tasks: serde_json::Value = serde_json::from_slice(&tasks_fin_json.stdout).unwrap();
    assert_eq!(parsed_tasks["filter"], "finished");
    assert_eq!(parsed_tasks["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed_tasks["tasks"][0]["task_id"], shell_tid.to_string());

    let tasks_active_text =
        cli_in_home(&cli_home, &["tasks", "--limit", "5", "--master", &addr_str]).await;
    assert!(
        tasks_active_text.status.success(),
        "oxideswarm tasks failed: {}",
        String::from_utf8_lossy(&tasks_active_text.stderr)
    );
    let active_stdout = String::from_utf8_lossy(&tasks_active_text.stdout);
    assert!(
        active_stdout.contains("more active tasks available"),
        "{active_stdout}"
    );

    // Explicit `--limit 500` follows `next` across pages until all 207 active tasks are collected.
    let tasks_500_json = cli_in_home(
        &cli_home,
        &["tasks", "--limit", "500", "--json", "--master", &addr_str],
    )
    .await;
    assert!(
        tasks_500_json.status.success(),
        "oxideswarm tasks --limit 500 --json failed: {}",
        String::from_utf8_lossy(&tasks_500_json.stderr)
    );
    let parsed_500: serde_json::Value = serde_json::from_slice(&tasks_500_json.stdout).unwrap();
    assert_eq!(
        parsed_500["tasks"].as_array().unwrap().len(),
        submitted_ids.len()
    );
    assert!(parsed_500["next"].is_null());

    // Explicit `--limit 202` follows `next` to 202 tasks and reports "more" without a total count.
    let tasks_202_text = cli_in_home(
        &cli_home,
        &["tasks", "--limit", "202", "--master", &addr_str],
    )
    .await;
    assert!(
        tasks_202_text.status.success(),
        "oxideswarm tasks --limit 202 failed: {}",
        String::from_utf8_lossy(&tasks_202_text.stderr)
    );
    let stdout_202 = String::from_utf8_lossy(&tasks_202_text.stdout);
    let row_count_202 = stdout_202.lines().filter(|l| l.contains("state=")).count();
    assert_eq!(row_count_202, 202, "expected 202 rows:\n{stdout_202}");
    assert!(
        stdout_202.contains("more active tasks available"),
        "{stdout_202}"
    );

    // Without `--limit`, fetches one page (200) and indicates more.
    let tasks_default_json =
        cli_in_home(&cli_home, &["tasks", "--json", "--master", &addr_str]).await;
    assert!(tasks_default_json.status.success());
    let parsed_default: serde_json::Value =
        serde_json::from_slice(&tasks_default_json.stdout).unwrap();
    assert_eq!(
        parsed_default["tasks"].as_array().unwrap().len(),
        MAX_TASK_LIST_LIMIT as usize
    );
    assert!(!parsed_default["next"].is_null());

    let members_text = cli_in_home(&cli_home, &["members", "list", "--master", &addr_str]).await;
    assert!(
        members_text.status.success(),
        "oxideswarm members list failed: {}",
        String::from_utf8_lossy(&members_text.stderr)
    );
    let members_stdout = String::from_utf8_lossy(&members_text.stdout);
    let owner_line = members_stdout
        .lines()
        .find(|l| l.contains("name=owner-phone"))
        .expect("owner-phone row");
    assert!(
        owner_line.contains("  owner"),
        "expected owner tag on owner-phone: {owner_line}"
    );
    let admin_line = members_stdout
        .lines()
        .find(|l| l.contains("name=plain-admin"))
        .expect("plain-admin row");
    assert!(
        !admin_line.contains("  owner"),
        "non-owner must not show owner tag: {admin_line}"
    );

    let members_json_out = cli_in_home(
        &cli_home,
        &["members", "list", "--json", "--master", &addr_str],
    )
    .await;
    assert!(members_json_out.status.success());
    let members_arr: Vec<serde_json::Value> =
        serde_json::from_slice(&members_json_out.stdout).unwrap();
    let owner_obj = members_arr
        .iter()
        .find(|m| m["name"] == "owner-phone")
        .unwrap();
    let admin_obj = members_arr
        .iter()
        .find(|m| m["name"] == "plain-admin")
        .unwrap();
    assert_eq!(owner_obj["owner"], true);
    assert_eq!(admin_obj["owner"], false);

    // 5. Verify v12 peer rejection: sending a v12-stamped ListTasks / ListOwners frame receives
    //    ClientResponse::Error (never a v13 response variant).
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut v12_transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let key = client_handshake(&mut v12_transport, &secret).await.unwrap();
    v12_transport.enable_encryption(&key, EndpointRole::Client);
    let (mut v12_writer, _) =
        rusty_grid_core::protocol::derive_aead_keys(&key, EndpointRole::Client);
    let mut raw_v12_owners = rusty_grid_core::protocol::serialize_message(
        &ClientMessage::ListOwners,
        WireCodec::Bincode,
    )
    .unwrap()
    .to_vec();
    let len = raw_v12_owners.len();
    raw_v12_owners[len - 4..].copy_from_slice(&12u32.to_le_bytes());
    let enc_owners = v12_writer.encrypt_frame(&raw_v12_owners).unwrap();
    v12_transport.send_raw_frame(enc_owners).await.unwrap();
    let reply: ClientResponse = v12_transport.recv_msg().await.unwrap().unwrap();
    assert!(
        matches!(reply, ClientResponse::Error { ref message } if message.contains("13")),
        "v12 peer ListOwners must receive protocol-13 Error, got {reply:?}"
    );

    let mut raw_v12_tasks = rusty_grid_core::protocol::serialize_message(
        &ClientMessage::ListTasks {
            filter: TaskListFilter::Active,
            before: None,
            limit: 10,
        },
        WireCodec::Bincode,
    )
    .unwrap()
    .to_vec();
    let tlen = raw_v12_tasks.len();
    raw_v12_tasks[tlen - 4..].copy_from_slice(&12u32.to_le_bytes());
    let enc_tasks = v12_writer.encrypt_frame(&raw_v12_tasks).unwrap();
    v12_transport.send_raw_frame(enc_tasks).await.unwrap();
    let tasks_reply: ClientResponse = v12_transport.recv_msg().await.unwrap().unwrap();
    assert!(
        matches!(tasks_reply, ClientResponse::Error { ref message } if message.contains("13")),
        "v12 peer ListTasks must receive protocol-13 Error, got {tasks_reply:?}"
    );

    let _ = master.shutdown();
}
