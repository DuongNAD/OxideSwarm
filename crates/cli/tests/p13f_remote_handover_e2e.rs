//! Real-binary end-to-end tests for owner-initiated remote handover (design 0131 D6, `P13-F`).
//!
//! Spawns actual `oxideswarm` executables in isolated temporary homes:
//! 1. `p13f_live_binary_decline_keeps_master_active_and_refuses_second_plan`:
//!    - Starts a v3-capable master with `--state-dir`, a `--standby-master` worker, and an owner
//!      device key; submits a queued task.
//!    - Runs `oxideswarm handover give --to <worker>` declining with `n` -> proves plan summary +
//!      unisolated warning are printed, nothing changed, and a second overlapping plan is refused
//!      while the 2-minute plan window is open.
//! 2. `p13f_live_binary_confirm_moves_master_and_standby_reboot_recovers`:
//!    - Runs `oxideswarm handover give --to <worker>` confirming with `y` -> proves:
//!      - master spawns detached `handover give` and sends `PrepareTakeover` to standby worker;
//!      - standby worker spawns detached `handover take`, promotes state, and starts new master;
//!      - old master transitions into persistent signpost (`[oxs-moved v1 epoch=1 ...]`);
//!      - new master serves the queued task with cluster identity intact;
//!      - simulated target reboot with `oxideswarm worker --standby-master` auto-starts
//!        `oxideswarm master` when `handover.json` is `active` and `store.lock` is free (D6 #6).

use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rusty_grid_core::handover::{
    parse_handover_notice, HandoverNotice, HandoverRole, HandoverState,
};
use rusty_grid_core::noise_auth::{v3_client_handshake, HandshakePurpose, NodeKeypair, PublicKey};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, MessageTransport, WireCodec,
};
use rusty_grid_master::server::members::{MemberEntry, MemberRole, MemberStore};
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

    fn kill_and_wait(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        eprintln!("[p13f_e2e] stopped child '{}'", self.name);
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
        // Cargo's own Windows test runner wraps `cargo test` children in a non-breakaway
        // `KILL_ON_JOB_CLOSE` Job Object; allow standby-master in E2E tests that test moves
        // (`p13f_windows_kill_on_job_close_disables_standby_master` explicitly clears this var).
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

struct LiveP13fCluster {
    _root: tempfile::TempDir,
    _detached_cleanup: DetachedDirGuard,
    old_stderr_path: PathBuf,
    standby_stderr_path: PathBuf,
    owner_home: PathBuf,
    owner2_home: PathBuf,
    new_home: PathBuf,
    third_home: PathBuf,
    #[cfg(windows)]
    job_home: PathBuf,
    old_state: PathBuf,
    new_state: PathBuf,
    third_state: PathBuf,
    master_pub: PublicKey,
    owner_kp: NodeKeypair,
    old_addr: SocketAddr,
    new_addr: SocketAddr,
    third_addr: SocketAddr,
    old_master: ChildGuard,
    standby_worker: ChildGuard,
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

async fn setup_live_p13f_cluster() -> LiveP13fCluster {
    let root = tempfile::tempdir().expect("tempdir");
    let detached_cleanup = DetachedDirGuard::new(root.path());
    let old_home = root.path().join("old-home");
    let new_home = root.path().join("new-home");
    let third_home = root.path().join("third-home");
    #[cfg(windows)]
    let job_home = root.path().join("job-home");
    let owner_home = root.path().join("owner-home");
    let owner2_home = root.path().join("owner2-home");
    for d in [&old_home, &new_home, &third_home, &owner_home, &owner2_home] {
        fs::create_dir_all(d.join(".oxideswarm")).unwrap();
    }
    #[cfg(windows)]
    fs::create_dir_all(job_home.join(".oxideswarm")).unwrap();

    let old_state = old_home.join("master-state");
    let new_state = new_home.join("master-state");
    let third_state = third_home.join("master-state");
    fs::create_dir_all(&old_state).unwrap();

    // Pre-generate v3 cluster keys & members.json (old master, two owner devices, standby workers).
    let master_kp = NodeKeypair::generate().unwrap();
    let master_pub = *master_kp.public_key();
    master_kp
        .save_file(&old_state.join("master_noise.key"), false)
        .unwrap();

    let old_host_kp = NodeKeypair::generate().unwrap();
    old_host_kp
        .save_file(&old_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    let owner_kp = NodeKeypair::generate().unwrap();
    owner_kp
        .save_file(&owner_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    let owner2_kp = NodeKeypair::generate().unwrap();
    owner2_kp
        .save_file(&owner2_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    let standby_kp = NodeKeypair::generate().unwrap();
    standby_kp
        .save_file(&new_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    let standby2_kp = NodeKeypair::generate().unwrap();
    standby2_kp
        .save_file(&third_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    #[cfg(windows)]
    let job_worker_kp = {
        let kp = NodeKeypair::generate().unwrap();
        kp.save_file(&job_home.join(".oxideswarm").join("node.key"), false)
            .unwrap();
        kp
    };

    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut entries = vec![
        MemberEntry::new(
            "local-host",
            *old_host_kp.public_key(),
            vec![MemberRole::Admin, MemberRole::Client],
        ),
        MemberEntry::new(
            "owner-device",
            *owner_kp.public_key(),
            vec![MemberRole::Admin, MemberRole::Client],
        ),
        MemberEntry::new(
            "owner-device-2",
            *owner2_kp.public_key(),
            vec![MemberRole::Admin, MemberRole::Client],
        ),
        MemberEntry::new(
            "standby-box",
            *standby_kp.public_key(),
            vec![MemberRole::Worker],
        ),
        MemberEntry::new(
            "standby-box-2",
            *standby2_kp.public_key(),
            vec![MemberRole::Worker],
        ),
    ];
    #[cfg(windows)]
    entries.push(MemberEntry::new(
        "tray-job-box",
        *job_worker_kp.public_key(),
        vec![MemberRole::Worker],
    ));
    let store = MemberStore::from_entries(entries);
    store.set_save_path(Some(old_state.join("members.json")));
    store.set_owner("owner-device").unwrap();
    store.set_owner("owner-device-2").unwrap();
    store.flush_dirty().unwrap();

    let old_port = pick_loopback_port();
    let new_port = pick_loopback_port();
    let third_port = pick_loopback_port();
    let old_addr: SocketAddr = format!("127.0.0.1:{old_port}").parse().unwrap();
    let new_addr: SocketAddr = format!("127.0.0.1:{new_port}").parse().unwrap();
    let third_addr: SocketAddr = format!("127.0.0.1:{third_port}").parse().unwrap();
    let old_port_file = old_home.join("master.port");

    // Configure both owner devices' client TOML to pin the cluster's master public key.
    for home in [&owner_home, &owner2_home] {
        fs::write(
            home.join(".oxideswarm").join("rusty-grid.toml"),
            format!(
                "[client]\nmaster_key = \"{}\"\n\n[submit]\nmaster = \"{old_addr}\"\n",
                master_pub.to_hex()
            ),
        )
        .unwrap();
    }

    // Configure secondary worker homes with pinned master_key.
    fs::write(
        third_home.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[worker]\nmaster = \"{old_addr}\"\nmaster_key = \"{}\"\nname = \"standby-box-2\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();
    #[cfg(windows)]
    fs::write(
        job_home.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[worker]\nmaster = \"{old_addr}\"\nmaster_key = \"{}\"\nname = \"tray-job-box\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();

    // Configure standby machine's worker TOML with pinned master_key.
    fs::write(
        new_home.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[worker]\nmaster = \"{old_addr}\"\nmaster_key = \"{}\"\nname = \"standby-box\"\n",
            master_pub.to_hex()
        ),
    )
    .unwrap();

    // 1. Start old master with --auth members --state-dir.
    let old_stderr_path = old_home.join("old-master.stderr.log");
    let old_stderr_file = fs::File::create(&old_stderr_path).unwrap();
    let old_master = ChildGuard::new(
        "old-master",
        base_cmd(&old_home)
            .args([
                "master",
                "--listen",
                &old_addr.to_string(),
                "--state-dir",
                &old_state.display().to_string(),
                "--auth",
                "members",
                "--port-file",
                &old_port_file.display().to_string(),
                "--dashboard-port",
                "0",
                "--discovery-port",
                "0",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(old_stderr_file))
            .spawn()
            .expect("spawn old master"),
    );
    assert_eq!(
        wait_for_port_file(&old_port_file, Duration::from_secs(20)),
        old_port,
        "old-master stderr: {}",
        fs::read_to_string(&old_stderr_path).unwrap_or_default()
    );

    // 2. Start standby worker with --standby-master + --standby-state-dir + --standby-listen.
    let standby_stderr_path = new_home.join("standby-worker.stderr.log");
    let standby_stderr_file = fs::File::create(&standby_stderr_path).unwrap();
    let standby_worker = ChildGuard::new(
        "standby-worker",
        base_cmd(&new_home)
            .args([
                "worker",
                "--master",
                &old_addr.to_string(),
                "--name",
                "standby-box",
                "--no-portal",
                "--standby-master",
                "--standby-state-dir",
                &new_state.display().to_string(),
                "--standby-listen",
                &new_addr.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(standby_stderr_file))
            .spawn()
            .expect("spawn standby worker"),
    );

    // Wait until standby worker registers with `feat:standby-master`.
    let reg_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(ClientResponse::ClusterStatus { workers, .. }) =
            query_v3_status(old_addr, &owner_kp, &master_pub).await
        {
            if workers.iter().any(|w| {
                w.name == "standby-box"
                    && w.tags
                        .iter()
                        .any(|t| t == rusty_grid_core::placement::FEAT_STANDBY_MASTER_TAG)
            }) {
                break;
            }
        }
        assert!(
            Instant::now() < reg_deadline,
            "timed out waiting for standby-box to register with feat:standby-master; worker stderr={}",
            fs::read_to_string(&standby_stderr_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // 3. Submit a task targeting a non-existent tag so it stays queued across the handover!
    let submit_out = base_cmd(&owner_home)
        .args([
            "submit",
            "--master",
            &old_addr.to_string(),
            "--require-tag",
            "stay-queued-tag",
            "--command",
            "echo",
            "--",
            "survived-remote-handover",
        ])
        .output()
        .expect("submit queued task");
    assert!(
        submit_out.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&submit_out.stderr)
    );

    LiveP13fCluster {
        _root: root,
        _detached_cleanup: detached_cleanup,
        old_stderr_path,
        standby_stderr_path,
        owner_home,
        owner2_home,
        new_home,
        third_home,
        #[cfg(windows)]
        job_home,
        old_state,
        new_state,
        third_state,
        master_pub,
        owner_kp,
        old_addr,
        new_addr,
        third_addr,
        old_master,
        standby_worker,
    }
}

#[tokio::test]
async fn p13f_live_binary_decline_keeps_master_active_and_refuses_second_owner_plan() {
    let cluster = setup_live_p13f_cluster().await;

    // Owner 1 runs `oxideswarm handover give --to standby-box` and DECLINES with `n`.
    let mut decline_child = base_cmd(&cluster.owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "standby-box",
            "--master",
            &cluster.old_addr.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn decline give --to");
    decline_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"n\n")
        .unwrap();
    let decline_out = decline_child.wait_with_output().unwrap();
    assert!(
        decline_out.status.success(),
        "decline failed: {}",
        String::from_utf8_lossy(&decline_out.stderr)
    );
    let decline_stdout = String::from_utf8_lossy(&decline_out.stdout);
    assert!(
        decline_stdout.contains("Handover cancelled; nothing was changed."),
        "stdout={decline_stdout}"
    );
    assert!(
        decline_stdout.contains("without isolation"),
        "expected unisolated target warning in plan prompt: {decline_stdout}"
    );
    assert_eq!(
        HandoverState::load(&cluster.old_state).unwrap().role,
        HandoverRole::Active
    );

    // While Owner 1's 2-minute unconfirmed plan is open, a SECOND owner key is refused.
    let overlap_out = base_cmd(&cluster.owner2_home)
        .args([
            "handover",
            "give",
            "--to",
            "standby-box",
            "--master",
            &cluster.old_addr.to_string(),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("spawn overlap give --to");
    assert!(!overlap_out.status.success());
    let overlap_stderr = String::from_utf8_lossy(&overlap_out.stderr);
    assert!(
        overlap_stderr.contains("another handover plan is already active"),
        "stderr={overlap_stderr}"
    );

    // Meanwhile, Owner 1 (the SAME key) replaces its own unconfirmed plan without a 2-min lockout.
    let mut replace_child = base_cmd(&cluster.owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "standby-box",
            "--master",
            &cluster.old_addr.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn same-owner replacement give --to");
    replace_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"n\n")
        .unwrap();
    let replace_out = replace_child.wait_with_output().unwrap();
    assert!(
        replace_out.status.success(),
        "same owner must be able to replace its own unconfirmed plan: stderr={}",
        String::from_utf8_lossy(&replace_out.stderr)
    );
}

#[tokio::test]
async fn p13f_live_binary_non_empty_target_returns_abort_reason_not_timeout() {
    let cluster = setup_live_p13f_cluster().await;
    // Occupy the standby target's state_dir so `handover take` refuses without --replace.
    fs::create_dir_all(&cluster.new_state).unwrap();
    fs::write(cluster.new_state.join("existing.txt"), b"already-here").unwrap();

    let mut confirm_child = base_cmd(&cluster.owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "standby-box",
            "--master",
            &cluster.old_addr.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn non-empty-target give --to");
    confirm_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"y\n")
        .unwrap();
    let out = confirm_child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "expected refusal on non-empty target dir"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.trim(),
        format!(
            "the folder for the master on this machine is not empty: {}",
            cluster.new_state.display()
        ),
        "owner must see only the single clean target refusal sentence (no nested Error/Configuration wrappers), got stderr={stderr:?}"
    );
    assert!(
        !stderr.contains("--replace"),
        "remote refusal shown to owner must never suggest --replace: stderr={stderr}"
    );
    assert!(
        !stderr.to_lowercase().contains("timed out"),
        "owner must not hit a 60 s timeout on target refusal: stderr={stderr}"
    );
    assert_eq!(
        HandoverState::load(&cluster.old_state).unwrap().role,
        HandoverRole::Active
    );

    // Active plan must have been cleared by the supervisor so a subsequent plan works immediately.
    let mut replan_child = base_cmd(&cluster.owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "standby-box",
            "--master",
            &cluster.old_addr.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn replan after abort");
    replan_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"n\n")
        .unwrap();
    let replan_out = replan_child.wait_with_output().unwrap();
    assert!(
        replan_out.status.success(),
        "master must accept a fresh plan after pre-commit abort: stderr={}",
        String::from_utf8_lossy(&replan_out.stderr)
    );
}

#[tokio::test]
async fn p13f_live_binary_confirm_moves_master_second_move_and_real_reboot_recovers() {
    let mut cluster = setup_live_p13f_cluster().await;

    // Start the second pre-enrolled standby worker (`standby-box-2`) configured via
    // `rusty-grid.toml` pointing at `old_addr`, which stays running through Move 1 -> follows
    // signpost to `new_addr` -> becomes the target of Move 2 (proving live TCP peer IP is used
    // instead of startup master).
    let third_home = cluster.third_home.clone();
    let third_state = cluster.third_state.clone();
    let third_addr = cluster.third_addr;
    let standby2_stderr_path = third_home.join("standby2-worker.stderr.log");
    let standby2_stderr_file = fs::File::create(&standby2_stderr_path).unwrap();
    // Omit `--master` so `[worker].master` comes from `rusty-grid.toml` and handover-follow
    // persists each epoch's new master address into the same config file automatically.
    let mut standby_worker_2 = ChildGuard::new(
        "standby-worker-2",
        base_cmd(&third_home)
            .args([
                "worker",
                "--name",
                "standby-box-2",
                "--no-portal",
                "--standby-master",
                "--standby-state-dir",
                &third_state.display().to_string(),
                "--standby-listen",
                &third_addr.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(standby2_stderr_file))
            .spawn()
            .expect("spawn standby-worker-2"),
    );

    // Wait until standby-box-2 registers on old_addr with `feat:standby-master`.
    let reg2_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(ClientResponse::ClusterStatus { workers, .. }) =
            query_v3_status(cluster.old_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            if workers.iter().any(|w| {
                w.name == "standby-box-2"
                    && w.tags
                        .iter()
                        .any(|t| t == rusty_grid_core::placement::FEAT_STANDBY_MASTER_TAG)
            }) {
                break;
            }
        }
        assert!(
            Instant::now() < reg2_deadline,
            "standby-box-2 did not register on old_addr; stderr={}",
            fs::read_to_string(&standby2_stderr_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Move 1: Owner runs `oxideswarm handover give --to standby-box` and CONFIRMS with `y`.
    let mut confirm_child = base_cmd(&cluster.owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "standby-box",
            "--master",
            &cluster.old_addr.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn confirm give --to");
    confirm_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"y\n")
        .unwrap();
    let confirm_out = confirm_child.wait_with_output().unwrap();
    let confirm_stdout = String::from_utf8_lossy(&confirm_out.stdout);
    let confirm_stderr = String::from_utf8_lossy(&confirm_out.stderr);
    assert!(
        confirm_out.status.success(),
        "confirm give --to failed:\nstdout={confirm_stdout}\nstderr={confirm_stderr}\nold-master stderr={}\nstandby stderr={}",
        fs::read_to_string(&cluster.old_stderr_path).unwrap_or_default(),
        fs::read_to_string(&cluster.standby_stderr_path).unwrap_or_default()
    );
    assert!(
        confirm_stdout.contains("Handover progress:"),
        "expected progress lines in stdout: {confirm_stdout}"
    );

    // Verify old master transitioned to persistent signpost answering `[oxs-moved v1 epoch=1 ...]`.
    let moved_deadline = Instant::now() + Duration::from_secs(20);
    let mut got_moved = false;
    while Instant::now() < moved_deadline {
        if let Some(HandoverNotice::Moved(moved)) =
            probe_v3_moved_notice(cluster.old_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            assert_eq!(moved.epoch, 1);
            assert!(
                moved.to.iter().any(|t| t == &cluster.new_addr.to_string()),
                "to={:?}",
                moved.to
            );
            got_moved = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        got_moved,
        "old master did not transition to moved signpost; old-master stderr={}",
        fs::read_to_string(&cluster.old_stderr_path).unwrap_or_default()
    );

    // Verify new master on `new_addr` serves the queued task, persisted config, and real log file!
    let new_deadline = Instant::now() + Duration::from_secs(20);
    let mut verified_new = false;
    while Instant::now() < new_deadline {
        if let Ok(ClientResponse::ClusterStatus {
            total_tasks,
            pending_tasks,
            workers,
            ..
        }) = query_v3_status(cluster.new_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            let standby2_followed = workers.iter().any(|w| {
                w.name == "standby-box-2"
                    && w.tags
                        .iter()
                        .any(|t| t == rusty_grid_core::placement::FEAT_STANDBY_MASTER_TAG)
            });
            if total_tasks >= 1 && pending_tasks >= 1 && standby2_followed {
                verified_new = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        verified_new,
        "new master did not serve queued task + followed standby-box-2; standby stderr={} standby2 stderr={}",
        fs::read_to_string(&cluster.standby_stderr_path).unwrap_or_default(),
        fs::read_to_string(&standby2_stderr_path).unwrap_or_default()
    );
    assert_eq!(
        HandoverState::load(&cluster.new_state).unwrap().role,
        HandoverRole::Active
    );
    let new_master_log = cluster
        .new_home
        .join(".oxideswarm")
        .join("run")
        .join("master.log");
    assert!(
        new_master_log.is_file() && fs::metadata(&new_master_log).unwrap().len() > 0,
        "promoted master must write logs to {}",
        new_master_log.display()
    );

    // Move 2 while `standby-box-2` is STILL RUNNING (started with `--master old_addr`, followed
    // signpost to `new_addr`): proves target dials live TCP peer (`new_addr`), not `old_addr`!
    let mut move2_child = base_cmd(&cluster.owner_home)
        .args([
            "handover",
            "give",
            "--to",
            "standby-box-2",
            "--master",
            &cluster.new_addr.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn move 2 give --to standby-box-2");
    move2_child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let move2_out = move2_child.wait_with_output().unwrap();
    assert!(
        move2_out.status.success(),
        "second move (A -> W while W still running) failed:\nstdout={}\nstderr={}\nnew_master_log={}\nstandby2_stderr={}",
        String::from_utf8_lossy(&move2_out.stdout),
        String::from_utf8_lossy(&move2_out.stderr),
        fs::read_to_string(&new_master_log).unwrap_or_default(),
        fs::read_to_string(&standby2_stderr_path).unwrap_or_default()
    );

    // Wait until `third_addr` serves queued task + `standby-box-2` registers on `third_addr`.
    let third_deadline = Instant::now() + Duration::from_secs(20);
    let mut verified_third = false;
    while Instant::now() < third_deadline {
        if let Ok(ClientResponse::ClusterStatus {
            total_tasks,
            pending_tasks,
            workers,
            ..
        }) = query_v3_status(third_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            if total_tasks >= 1
                && pending_tasks >= 1
                && workers.iter().any(|w| w.name == "standby-box-2")
            {
                verified_third = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        verified_third,
        "third master did not serve queued task + standby-box-2 after second move"
    );
    assert_eq!(HandoverState::load(&third_state).unwrap().epoch, 2);
    let third_master_log = third_home
        .join(".oxideswarm")
        .join("run")
        .join("master.log");
    assert!(
        third_master_log.is_file() && fs::metadata(&third_master_log).unwrap().len() > 0,
        "second promoted master must write logs to {}",
        third_master_log.display()
    );

    // Real reboot recovery using the EXACT `third_home`, `third_state`, and persisted
    // `third_home/.oxideswarm/rusty-grid.toml` produced by Move 2 (no synthetic dir/config!).
    cluster.old_master.kill_and_wait();
    cluster.standby_worker.kill_and_wait();
    standby_worker_2.kill_and_wait();
    kill_processes_matching(&cluster.new_state.display().to_string());
    kill_processes_matching(&third_state.display().to_string());

    // Wait until the detached master on `third_state` actually released `store.lock`.
    let lock_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(Some(guard)) = rusty_grid_master::store::try_acquire_state_dir_lock(&third_state)
        {
            drop(guard);
            break;
        }
        assert!(
            Instant::now() < lock_deadline,
            "detached master on third_state did not exit before reboot test"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Check that Move 2 really persisted `[master].state_dir` and `[master].listen` into
    // `third_home/.oxideswarm/rusty-grid.toml`!
    let persisted_toml =
        fs::read_to_string(third_home.join(".oxideswarm").join("rusty-grid.toml")).unwrap();
    assert!(
        persisted_toml.contains("[master]") && persisted_toml.contains(&third_addr.to_string()),
        "Move 2 must persist [master] state_dir and listen in rusty-grid.toml: {persisted_toml}"
    );

    // Simulate reboot: start ONLY `oxideswarm worker --standby-master --no-portal` with
    // `third_home` (ZERO `--master` / `--standby-state-dir` / `--standby-listen` overrides —
    // relying strictly on the real `rusty-grid.toml` & `third_state` produced by Move 2!).
    let reboot_stderr_path = third_home.join("reboot-worker.stderr.log");
    let reboot_stderr_file = fs::File::create(&reboot_stderr_path).unwrap();
    let mut reboot_worker = ChildGuard::new(
        "reboot-standby-worker",
        base_cmd(&third_home)
            .args(["worker", "--standby-master", "--no-portal"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(reboot_stderr_file))
            .spawn()
            .expect("spawn reboot standby worker"),
    );

    let reboot_deadline = Instant::now() + Duration::from_secs(20);
    let mut reboot_master_up = false;
    while Instant::now() < reboot_deadline {
        if let Ok(ClientResponse::ClusterStatus {
            total_tasks,
            pending_tasks,
            workers,
            ..
        }) = query_v3_status(third_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            if total_tasks >= 1 && pending_tasks >= 1 && !workers.is_empty() {
                reboot_master_up = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        reboot_master_up,
        "standby worker did not auto-start active master from real handover state after reboot; worker stderr={}\nmaster.log={}",
        fs::read_to_string(&reboot_stderr_path).unwrap_or_default(),
        fs::read_to_string(&third_master_log).unwrap_or_default()
    );
    reboot_worker.kill_and_wait();
}

#[cfg(windows)]
#[tokio::test]
async fn p13f_windows_kill_on_job_close_disables_standby_master() {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;

    let cluster = setup_live_p13f_cluster().await;
    let job_home = cluster.job_home.clone();

    let job_stderr_path = job_home.join("job-worker.stderr.log");
    let job_stderr_file = fs::File::create(&job_stderr_path).unwrap();
    let mut cmd = base_cmd(&job_home);
    cmd.env_remove("RUSTY_GRID_TEST_ALLOW_STANDBY_IN_JOB")
        .args([
            "worker",
            "--master",
            &cluster.old_addr.to_string(),
            "--name",
            "tray-job-box",
            "--no-portal",
            "--standby-master",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(job_stderr_file))
        .creation_flags(rusty_grid_core::capabilities::WINDOWS_CREATE_SUSPENDED);
    let child = cmd.spawn().expect("spawn suspended worker");
    let job = rusty_grid_core::capabilities::attach_suspended_process_to_kill_on_close_job(
        child.as_raw_handle(),
    )
    .expect("attach kill-on-close job");
    let _worker_guard = ChildGuard::new("tray-job-worker", child);

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut registered = false;
    while Instant::now() < deadline {
        if let Ok(ClientResponse::ClusterStatus { workers, .. }) =
            query_v3_status(cluster.old_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            if let Some(w) = workers.iter().find(|w| w.name == "tray-job-box") {
                assert!(
                    !w.tags
                        .iter()
                        .any(|t| t == rusty_grid_core::placement::FEAT_STANDBY_MASTER_TAG),
                    "worker inside KILL_ON_JOB_CLOSE job must NOT advertise feat:standby-master: {:?}",
                    w.tags
                );
                registered = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    rusty_grid_core::capabilities::terminate_job_object(job);
    rusty_grid_core::capabilities::close_job_object(job);

    assert!(registered, "tray-job-box did not register");
    let stderr = fs::read_to_string(&job_stderr_path).unwrap_or_default();
    assert!(
        stderr.contains("KILL_ON_JOB_CLOSE") && stderr.contains("--standby-master disabled"),
        "expected one-line KILL_ON_JOB_CLOSE warning in worker stderr, got: {stderr}"
    );
}
