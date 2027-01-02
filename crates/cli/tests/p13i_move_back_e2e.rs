//! Real-binary end-to-end tests for remote move-back (`A -> B -> A`) and signpost rollback
//! recovery (design 0131 D6a, `P13-I`).
//!
//! Spawns actual `oxideswarm` executables in isolated temporary homes:
//! 1. `p13i_live_binary_failed_move_back_restarts_signpost_then_remote_move_back_succeeds`:
//!    - Starts Master A (`box-a` home, `--state-dir`), standby worker A (`box-a`, targeting A's
//!      state dir & port), standby worker B (`box-b`), and an owner device; submits a queued task.
//!    - Move 1 (`A -> B`, epoch 1): owner runs `oxideswarm handover give --to box-b`. Proves B
//!      serves epoch 1 with the queued task while A transitions in-process into a persistent
//!      signpost holding `A_state/store.lock` and `A_addr`.
//!    - Failed move-back before commit (`B -> A`, step-5 failure): real `handover give` +
//!      `handover take --pre-shared-secret-stdin --expected-master-pubkey <A_pub>` with an
//!      unreachable `--advertise-addr` causes A's signpost to consume `handover.request` and free
//!      `A_addr` + `store.lock`, then step 5 fails before commit -> proves B resumes active
//!      (epoch 1), A's signpost automatically restarts on `A_addr` and re-acquires `store.lock`,
//!      and A's moved state dir stays completely intact (no `.replaced-*` / `.incoming-*` /
//!      `.take.lock`).
//!    - Live remote move-back (`B -> A`, epoch 2): owner runs `oxideswarm handover give --to box-a`
//!      while A's signpost is actively running -> proves A's signpost consumes `handover.request`,
//!      exits cleanly (status 0), old moved dir is renamed aside to `master-state.replaced-*`
//!      (never deleted, preserving old epoch-1 `handover.json`), A serves epoch 2 active master on
//!      `A_addr` with the queued task intact, and B becomes epoch-2 signpost pointing to `A_addr`.
//! 2. `p13i_live_binary_foreign_moved_dir_refused_with_single_clean_sentence`:
//!    - Pre-populates target `state_dir` with `role: moved` (epoch 1) belonging to a DIFFERENT
//!      cluster (`master_noise.key` mismatch) and verifies the owner device receives ONLY the
//!      single clean target refusal sentence (no nested `Error: Configuration error:` /
//!      `handover give aborted` wrappers, and never `--replace`).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::handover::{
    parse_handover_notice, HandoverNotice, HandoverRole, HandoverState,
};
use rusty_grid_core::noise_auth::{v3_client_handshake, HandshakePurpose, NodeKeypair, PublicKey};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, MessageTransport, WireCodec,
};
use rusty_grid_master::remote_handover::HANDOVER_DATA_PORT_PREFIX;
use rusty_grid_master::server::members::{MemberEntry, MemberRole, MemberStore};
use rusty_grid_master::store::try_acquire_state_dir_lock;
use tokio::net::TcpStream;

fn oxideswarm_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oxideswarm"))
}

struct ChildGuard {
    name: &'static str,
    child: Child,
}

impl ChildGuard {
    fn new(name: &'static str, child: Child) -> Self {
        Self { name, child }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        eprintln!("[p13i_e2e] stopped child '{}'", self.name);
    }
}

struct DetachedDirGuard {
    needle: String,
}

impl DetachedDirGuard {
    fn new(root: &Path) -> Self {
        Self {
            needle: root.display().to_string(),
        }
    }
}

impl Drop for DetachedDirGuard {
    fn drop(&mut self) {
        kill_processes_matching(&self.needle);
    }
}

fn kill_processes_matching(needle: &str) {
    let Ok(mut sys) = sysinfo::System::new() else {
        return;
    };
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always),
    );
    let needle_lower = needle.to_ascii_lowercase();
    let own_pid = std::process::id();
    for (pid, proc_info) in sys.processes() {
        if pid.as_u32() == own_pid {
            continue;
        }
        let matches = proc_info.cmd().iter().any(|arg| {
            arg.to_string_lossy()
                .to_ascii_lowercase()
                .contains(&needle_lower)
        });
        if matches {
            let _ = proc_info.kill();
        }
    }
}

fn base_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(oxideswarm_bin());
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
        .env("RUSTY_GRID_NO_BATTERY", "1")
        .env("RUSTY_GRID_HANDOVER_BIND_HOST", "127.0.0.1")
        .env("RUSTY_GRID_HANDOVER_UDP_PORT", "0")
        .env("RUSTY_GRID_DASHBOARD_PORT", "0")
        .env("RUSTY_GRID_DISCOVERY_PORT", "0")
        .env("RUSTY_GRID_TEST_ALLOW_STANDBY_IN_JOB", "1");
    cmd
}

fn pick_loopback_port() -> u16 {
    let sock = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    sock.local_addr().unwrap().port()
}

fn wait_for_port_file(port_file: &Path, timeout: Duration) -> u16 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(port_file) {
            if let Ok(port) = text.trim().parse::<u16>() {
                if port != 0 {
                    return port;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {}", port_file.display());
}

async fn query_v3_status(
    addr: SocketAddr,
    client_kp: &NodeKeypair,
    master_pub: &PublicKey,
) -> Result<ClientResponse, String> {
    let stream = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let mut t = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let sk = v3_client_handshake(&mut t, client_kp, master_pub, HandshakePurpose::Member)
        .await
        .map_err(|e| e.to_string())?;
    t.enable_encryption(&sk, EndpointRole::Client);
    t.send_msg(&ClientMessage::ClusterStatus)
        .await
        .map_err(|e| e.to_string())?;
    match t.recv_msg::<ClientResponse>().await {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err("connection closed".into()),
        Err(e) => Err(e.to_string()),
    }
}

async fn probe_v3_moved_notice(
    addr: SocketAddr,
    client_kp: &NodeKeypair,
    master_pub: &PublicKey,
) -> Option<HandoverNotice> {
    let stream = TcpStream::connect(addr).await.ok()?;
    let mut t = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let sk =
        match v3_client_handshake(&mut t, client_kp, master_pub, HandshakePurpose::Member).await {
            Ok(sk) => sk,
            Err(e) => return parse_handover_notice(&e.to_string()),
        };
    t.enable_encryption(&sk, EndpointRole::Client);
    t.send_msg(&ClientMessage::ClusterStatus).await.ok()?;
    match t.recv_msg::<ClientResponse>().await.ok()?? {
        ClientResponse::Error { message } => parse_handover_notice(&message),
        _ => None,
    }
}

async fn wait_for_standby_worker(
    addr: SocketAddr,
    owner_kp: &NodeKeypair,
    master_pub: &PublicKey,
    worker_name: &str,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(ClientResponse::ClusterStatus { workers, .. }) =
            query_v3_status(addr, owner_kp, master_pub).await
        {
            if workers.iter().any(|w| {
                w.name == worker_name
                    && w.tags
                        .iter()
                        .any(|t| t == rusty_grid_core::placement::FEAT_STANDBY_MASTER_TAG)
            }) {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    panic!("timed out waiting for standby worker '{worker_name}' on {addr}");
}

async fn wait_for_moved_signpost(
    addr: SocketAddr,
    owner_kp: &NodeKeypair,
    master_pub: &PublicKey,
    expected_epoch: u64,
    expected_target: SocketAddr,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    let target_str = expected_target.to_string();
    while Instant::now() < deadline {
        if let Some(HandoverNotice::Moved(n)) =
            probe_v3_moved_notice(addr, owner_kp, master_pub).await
        {
            if n.epoch == expected_epoch && n.to.contains(&target_str) {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    panic!(
        "timed out waiting for signpost on {addr} announcing epoch={expected_epoch} to={target_str}"
    );
}

#[tokio::test]
async fn p13i_live_binary_failed_move_back_restarts_signpost_then_remote_move_back_succeeds() {
    let root = tempfile::tempdir().expect("tempdir");
    let _detached_cleanup = DetachedDirGuard::new(root.path());

    let home_a = root.path().join("home-a");
    let home_b = root.path().join("home-b");
    let owner_home = root.path().join("owner-home");
    for d in [&home_a, &home_b, &owner_home] {
        fs::create_dir_all(d.join(".oxideswarm")).unwrap();
    }

    let state_a = home_a.join("master-state");
    let state_b = home_b.join("master-state");
    fs::create_dir_all(&state_a).unwrap();

    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    master_kp
        .save_file(&state_a.join("master_noise.key"), false)
        .unwrap();

    let key_a = NodeKeypair::generate().unwrap();
    key_a
        .save_file(&home_a.join(".oxideswarm").join("node.key"), false)
        .unwrap();
    let key_b = NodeKeypair::generate().unwrap();
    key_b
        .save_file(&home_b.join(".oxideswarm").join("node.key"), false)
        .unwrap();
    let owner_kp = NodeKeypair::generate().unwrap();
    owner_kp
        .save_file(&owner_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    let store = MemberStore::from_entries(vec![
        MemberEntry::new(
            "local-host",
            *key_a.public_key(),
            vec![MemberRole::Admin, MemberRole::Client, MemberRole::Worker],
        ),
        MemberEntry::new("box-b", *key_b.public_key(), vec![MemberRole::Worker]),
        MemberEntry::new(
            "owner-device",
            *owner_kp.public_key(),
            vec![MemberRole::Admin, MemberRole::Client],
        ),
    ]);
    store.set_save_path(Some(state_a.join("members.json")));
    store.set_owner("owner-device").unwrap();
    store.flush_dirty().unwrap();

    let port_a = pick_loopback_port();
    let port_b = pick_loopback_port();
    let addr_a: SocketAddr = format!("127.0.0.1:{port_a}").parse().unwrap();
    let addr_b: SocketAddr = format!("127.0.0.1:{port_b}").parse().unwrap();
    let port_file_a = home_a.join("master.port");

    fs::write(
        owner_home.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[client]\nmaster_key = \"{}\"\n\n[submit]\nmaster = \"{addr_a}\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();
    fs::write(
        home_a.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[worker]\nmaster = \"{addr_a}\"\nmaster_key = \"{}\"\nname = \"box-a\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();
    fs::write(
        home_b.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[worker]\nmaster = \"{addr_a}\"\nmaster_key = \"{}\"\nname = \"box-b\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();

    // 1. Start Master A, standby worker A (on machine A), and standby worker B (on machine B).
    let master_a_log = home_a.join("master-a.stderr.log");
    let mut master_a = ChildGuard::new(
        "master-a",
        base_cmd(&home_a)
            .args([
                "master",
                "--listen",
                &addr_a.to_string(),
                "--state-dir",
                &state_a.display().to_string(),
                "--auth",
                "members",
                "--port-file",
                &port_file_a.display().to_string(),
                "--dashboard-port",
                "0",
                "--discovery-port",
                "0",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&master_a_log).unwrap()))
            .spawn()
            .expect("spawn master A"),
    );
    assert_eq!(
        wait_for_port_file(&port_file_a, Duration::from_secs(20)),
        port_a
    );

    let worker_a_log = home_a.join("worker-a.stderr.log");
    let _worker_a = ChildGuard::new(
        "worker-a",
        base_cmd(&home_a)
            .args([
                "worker",
                "--master",
                &addr_a.to_string(),
                "--name",
                "box-a",
                "--no-portal",
                "--standby-master",
                "--standby-state-dir",
                &state_a.display().to_string(),
                "--standby-listen",
                &addr_a.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&worker_a_log).unwrap()))
            .spawn()
            .expect("spawn worker A"),
    );

    let worker_b_log = home_b.join("worker-b.stderr.log");
    let _worker_b = ChildGuard::new(
        "worker-b",
        base_cmd(&home_b)
            .args([
                "worker",
                "--master",
                &addr_a.to_string(),
                "--name",
                "box-b",
                "--no-portal",
                "--standby-master",
                "--standby-state-dir",
                &state_b.display().to_string(),
                "--standby-listen",
                &addr_b.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&worker_b_log).unwrap()))
            .spawn()
            .expect("spawn worker B"),
    );

    wait_for_standby_worker(
        addr_a,
        &owner_kp,
        &master_pub,
        "box-a",
        Duration::from_secs(20),
    )
    .await;
    wait_for_standby_worker(
        addr_a,
        &owner_kp,
        &master_pub,
        "box-b",
        Duration::from_secs(20),
    )
    .await;

    // Submit a queued task that must survive A -> B -> (failed B->A) -> A.
    let sub = base_cmd(&owner_home)
        .args([
            "submit",
            "--master",
            &addr_a.to_string(),
            "--require-tag",
            "stay-queued-p13i",
            "--command",
            "echo",
            "--",
            "survived-move-back",
        ])
        .output()
        .expect("submit queued task");
    assert!(
        sub.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&sub.stderr)
    );

    // 2. Move 1 (A -> B, epoch 1): owner initiates remote handover to box-b.
    let mut move1 = base_cmd(&owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "box-b",
            "--master",
            &addr_a.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn move 1");
    move1.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let move1_out = move1.wait_with_output().unwrap();
    assert!(
        move1_out.status.success(),
        "Move 1 (A -> B) failed: stdout={} stderr={}",
        String::from_utf8_lossy(&move1_out.stdout),
        String::from_utf8_lossy(&move1_out.stderr)
    );

    // Verify A is running as signpost holding both addr_a and state_a/store.lock.
    wait_for_moved_signpost(
        addr_a,
        &owner_kp,
        &master_pub,
        1,
        addr_b,
        Duration::from_secs(20),
    )
    .await;
    assert!(master_a.is_alive(), "Master A must stay alive as signpost");
    assert!(
        try_acquire_state_dir_lock(&state_a).unwrap().is_none(),
        "Signpost A must hold state_a/store.lock while running"
    );

    // Wait for box-a to follow A's signpost to Master B and advertise feat:standby-master.
    wait_for_standby_worker(
        addr_b,
        &owner_kp,
        &master_pub,
        "box-a",
        Duration::from_secs(20),
    )
    .await;

    // 3. Failed Move-Back Before Commit (B -> A step-5 verify unreachable):
    //    Signpost A stops via handover.request, take binds addr_a, step-5 probe to dead_port
    //    fails before commit -> B resumes active (epoch 1), Signpost A automatically restarts on
    //    addr_a and re-acquires store.lock, and state_a remains role: moved (epoch 1) intact!
    let dead_port = pick_loopback_port();
    let fail_secret = ClusterSecret::generate().unwrap();
    let mut give_fail = base_cmd(&home_b)
        .args([
            "handover",
            "give",
            "--pre-shared-secret-stdin",
            "--expected-taker-pubkey",
            &key_a.public_key().to_hex(),
            "--state-dir",
            &state_b.display().to_string(),
            "--listen",
            &addr_b.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn failed-move-back give");
    give_fail
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{}\n", fail_secret.to_hex()).as_bytes())
        .unwrap();
    let mut give_stdout = BufReader::new(give_fail.stdout.take().unwrap());
    let mut data_port = None;
    let mut line = String::new();
    while give_stdout.read_line(&mut line).unwrap() > 0 {
        if let Some(raw) = line.trim().strip_prefix(HANDOVER_DATA_PORT_PREFIX) {
            data_port = raw.trim().parse::<u16>().ok();
            break;
        }
        line.clear();
    }
    let data_port = data_port.expect("handover give did not emit HANDOVER_DATA_PORT");

    let mut take_fail = base_cmd(&home_a)
        .args([
            "handover",
            "take",
            "--pre-shared-secret-stdin",
            "--giver-data-addr",
            &format!("127.0.0.1:{data_port}"),
            "--next-epoch",
            "2",
            "--state-dir",
            &state_a.display().to_string(),
            "--listen",
            &addr_a.to_string(),
            "--advertise-addr",
            &format!("127.0.0.1:{dead_port}"),
            "--expected-master-pubkey",
            &master_pub.to_hex(),
            "--no-start",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn failed-move-back take");
    take_fail
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{}\n", fail_secret.to_hex()).as_bytes())
        .unwrap();

    let take_fail_out = take_fail.wait_with_output().unwrap();
    let give_fail_status = give_fail.wait().unwrap();
    assert!(
        !take_fail_out.status.success(),
        "step-5 unreachable move-back take must fail"
    );
    assert!(
        !give_fail_status.success(),
        "step-5 unreachable move-back give must fail before commit"
    );

    // Signpost A must STILL be alive and automatically restart serving [oxs-moved epoch=1 to=B]!
    assert!(
        master_a.is_alive(),
        "Signpost A must stay alive and restart after pre-commit move-back failure; stderr={}",
        fs::read_to_string(&master_a_log).unwrap_or_default()
    );
    wait_for_moved_signpost(
        addr_a,
        &owner_kp,
        &master_pub,
        1,
        addr_b,
        Duration::from_secs(20),
    )
    .await;
    assert!(
        try_acquire_state_dir_lock(&state_a).unwrap().is_none(),
        "Restarted Signpost A must hold state_a/store.lock again"
    );
    let state_a_after_fail = HandoverState::load(&state_a).unwrap();
    assert_eq!(state_a_after_fail.role, HandoverRole::Moved);
    assert_eq!(state_a_after_fail.epoch, 1);
    assert!(
        !home_a.join("master-state.take.lock").exists(),
        "take.lock must be cleaned up after failed move-back"
    );
    let replaced_after_fail: Vec<_> = fs::read_dir(&home_a)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("master-state.replaced-")
        })
        .collect();
    assert!(
        replaced_after_fail.is_empty(),
        "failed pre-commit move-back must not rename state_a aside: {replaced_after_fail:?}"
    );

    // Master B must have resumed active (epoch 1) with the queued task intact and box-a back.
    wait_for_standby_worker(
        addr_b,
        &owner_kp,
        &master_pub,
        "box-a",
        Duration::from_secs(20),
    )
    .await;
    let b_status = query_v3_status(addr_b, &owner_kp, &master_pub)
        .await
        .expect("Master B must be active after rollback");
    assert!(matches!(
        b_status,
        ClientResponse::ClusterStatus {
            total_tasks,
            pending_tasks,
            ..
        } if total_tasks >= 1 && pending_tasks >= 1
    ));

    // 4. Live Remote Move-Back (B -> A, epoch 2): owner moves master back to box-a while
    //    Signpost A is actively running on addr_a holding store.lock!
    let mut move2 = base_cmd(&owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "box-a",
            "--master",
            &addr_b.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn live move-back B -> A");
    move2.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let move2_out = move2.wait_with_output().unwrap();
    assert!(
        move2_out.status.success(),
        "Move 2 (B -> A remote move-back) failed:\nstdout={}\nstderr={}\nmaster_a_log={}\nA master.log={}",
        String::from_utf8_lossy(&move2_out.stdout),
        String::from_utf8_lossy(&move2_out.stderr),
        fs::read_to_string(&master_a_log).unwrap_or_default(),
        fs::read_to_string(home_a.join(".oxideswarm").join("run").join("master.log"))
            .unwrap_or_default()
    );

    // Signpost A's original process must exit cleanly (status 0) once move-back commits.
    let exit_deadline = Instant::now() + Duration::from_secs(15);
    let mut old_signpost_status = None;
    while Instant::now() < exit_deadline {
        if let Some(st) = master_a.try_wait().unwrap() {
            old_signpost_status = Some(st);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let old_signpost_status =
        old_signpost_status.expect("Signpost A process must exit after move-back commits");
    assert!(
        old_signpost_status.success(),
        "Signpost A must exit cleanly with status 0, got {old_signpost_status}"
    );

    // Verify Master A is active again at epoch 2 on addr_a with the queued task intact.
    let a_deadline = Instant::now() + Duration::from_secs(20);
    let mut a_active = false;
    while Instant::now() < a_deadline {
        if let Ok(ClientResponse::ClusterStatus {
            total_tasks,
            pending_tasks,
            ..
        }) = query_v3_status(addr_a, &owner_kp, &master_pub).await
        {
            if total_tasks >= 1 && pending_tasks >= 1 {
                a_active = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert!(
        a_active,
        "Master A did not come back up serving queued task at epoch 2 on {addr_a}"
    );
    let final_a_state = HandoverState::load(&state_a).unwrap();
    assert_eq!(final_a_state.role, HandoverRole::Active);
    assert_eq!(final_a_state.epoch, 2);

    // Verify old moved state dir on A was renamed aside (never deleted) with epoch-1 moved state.
    let replaced_dirs: Vec<PathBuf> = fs::read_dir(&home_a)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with("master-state.replaced-"))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(
        replaced_dirs.len(),
        1,
        "expected exactly one renamed backup of A's old moved state dir, got {replaced_dirs:?}"
    );
    let backup_state = HandoverState::load(&replaced_dirs[0]).unwrap();
    assert_eq!(backup_state.role, HandoverRole::Moved);
    assert_eq!(backup_state.epoch, 1);

    // Verify Master B transitioned into epoch-2 signpost pointing back to addr_a.
    wait_for_moved_signpost(
        addr_b,
        &owner_kp,
        &master_pub,
        2,
        addr_a,
        Duration::from_secs(20),
    )
    .await;
}

#[tokio::test]
async fn p13i_live_binary_foreign_moved_dir_refused_with_single_clean_sentence() {
    let root = tempfile::tempdir().expect("tempdir");
    let _detached_cleanup = DetachedDirGuard::new(root.path());

    let home_a = root.path().join("home-a");
    let home_b = root.path().join("home-b");
    let owner_home = root.path().join("owner-home");
    for d in [&home_a, &home_b, &owner_home] {
        fs::create_dir_all(d.join(".oxideswarm")).unwrap();
    }

    let state_a = home_a.join("master-state");
    let state_b = home_b.join("master-state");
    fs::create_dir_all(&state_a).unwrap();
    fs::create_dir_all(&state_b).unwrap();

    // Populate state_b with a moved state dir from a DIFFERENT cluster!
    let foreign_master_kp = NodeKeypair::generate().unwrap();
    foreign_master_kp
        .save_file(&state_b.join("master_noise.key"), false)
        .unwrap();
    HandoverState::moved(1, vec!["127.0.0.1:19001".into()], 1_700_000_000)
        .unwrap()
        .save(&state_b)
        .unwrap();

    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    master_kp
        .save_file(&state_a.join("master_noise.key"), false)
        .unwrap();

    let key_a = NodeKeypair::generate().unwrap();
    key_a
        .save_file(&home_a.join(".oxideswarm").join("node.key"), false)
        .unwrap();
    let key_b = NodeKeypair::generate().unwrap();
    key_b
        .save_file(&home_b.join(".oxideswarm").join("node.key"), false)
        .unwrap();
    let owner_kp = NodeKeypair::generate().unwrap();
    owner_kp
        .save_file(&owner_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    let store = MemberStore::from_entries(vec![
        MemberEntry::new(
            "local-host",
            *key_a.public_key(),
            vec![MemberRole::Admin, MemberRole::Client],
        ),
        MemberEntry::new("box-b", *key_b.public_key(), vec![MemberRole::Worker]),
        MemberEntry::new(
            "owner-device",
            *owner_kp.public_key(),
            vec![MemberRole::Admin, MemberRole::Client],
        ),
    ]);
    store.set_save_path(Some(state_a.join("members.json")));
    store.set_owner("owner-device").unwrap();
    store.flush_dirty().unwrap();

    let port_a = pick_loopback_port();
    let port_b = pick_loopback_port();
    let addr_a: SocketAddr = format!("127.0.0.1:{port_a}").parse().unwrap();
    let addr_b: SocketAddr = format!("127.0.0.1:{port_b}").parse().unwrap();
    let port_file_a = home_a.join("master.port");

    fs::write(
        owner_home.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[client]\nmaster_key = \"{}\"\n\n[submit]\nmaster = \"{addr_a}\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();
    fs::write(
        home_b.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[worker]\nmaster = \"{addr_a}\"\nmaster_key = \"{}\"\nname = \"box-b\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();

    let _master_a = ChildGuard::new(
        "master-a",
        base_cmd(&home_a)
            .args([
                "master",
                "--listen",
                &addr_a.to_string(),
                "--state-dir",
                &state_a.display().to_string(),
                "--auth",
                "members",
                "--port-file",
                &port_file_a.display().to_string(),
                "--dashboard-port",
                "0",
                "--discovery-port",
                "0",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn master A"),
    );
    assert_eq!(
        wait_for_port_file(&port_file_a, Duration::from_secs(20)),
        port_a
    );

    let _worker_b = ChildGuard::new(
        "worker-b",
        base_cmd(&home_b)
            .args([
                "worker",
                "--master",
                &addr_a.to_string(),
                "--name",
                "box-b",
                "--no-portal",
                "--standby-master",
                "--standby-state-dir",
                &state_b.display().to_string(),
                "--standby-listen",
                &addr_b.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn worker B"),
    );
    wait_for_standby_worker(
        addr_a,
        &owner_kp,
        &master_pub,
        "box-b",
        Duration::from_secs(20),
    )
    .await;

    let mut child = base_cmd(&owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "box-b",
            "--master",
            &addr_a.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn give --to foreign moved target");
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "foreign moved state dir must be refused"
    );

    // Exact single clean sentence check (no nested Error: / Configuration error: / handover give aborted).
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.trim(),
        "this machine holds state from another cluster; run `oxideswarm handover retire` there",
        "owner must see only the exact single target refusal sentence, got stderr={stderr:?}"
    );
    assert_eq!(
        HandoverState::load(&state_a).unwrap().role,
        HandoverRole::Active
    );
    assert_eq!(
        HandoverState::load(&state_b).unwrap().role,
        HandoverRole::Moved
    );
}
