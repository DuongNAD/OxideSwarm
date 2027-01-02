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
        let Ok(mut sys) = sysinfo::System::new() else {
            return;
        };
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let own_pid = std::process::id();
        for (pid, proc_info) in sys.processes() {
            if pid.as_u32() == own_pid {
                continue;
            }
            let matches_root = proc_info
                .cmd()
                .iter()
                .any(|arg| arg.to_string_lossy().contains(&self.needle));
            if matches_root {
                let _ = proc_info.kill();
            }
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
        .env("RUSTY_GRID_DISCOVERY_PORT", "0");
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
    root: tempfile::TempDir,
    _detached_cleanup: DetachedDirGuard,
    old_stderr_path: PathBuf,
    standby_stderr_path: PathBuf,
    owner_home: PathBuf,
    old_state: PathBuf,
    new_state: PathBuf,
    master_kp: NodeKeypair,
    master_pub: PublicKey,
    owner_kp: NodeKeypair,
    standby_kp: NodeKeypair,
    old_addr: SocketAddr,
    new_addr: SocketAddr,
    old_master: ChildGuard,
    standby_worker: ChildGuard,
}

async fn setup_live_p13f_cluster() -> LiveP13fCluster {
    let root = tempfile::tempdir().expect("tempdir");
    let detached_cleanup = DetachedDirGuard::new(root.path());
    let old_home = root.path().join("old-home");
    let new_home = root.path().join("new-home");
    let owner_home = root.path().join("owner-home");
    for d in [&old_home, &new_home, &owner_home] {
        fs::create_dir_all(d.join(".oxideswarm")).unwrap();
    }

    let old_state = old_home.join("master-state");
    let new_state = new_home.join("master-state");
    fs::create_dir_all(&old_state).unwrap();

    // Pre-generate v3 cluster keys & members.json (old master, owner device, standby worker).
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

    let standby_kp = NodeKeypair::generate().unwrap();
    standby_kp
        .save_file(&new_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();

    let store = MemberStore::from_entries(vec![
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
            "standby-box",
            *standby_kp.public_key(),
            vec![MemberRole::Worker],
        ),
    ]);
    store.set_save_path(Some(old_state.join("members.json")));
    store.set_owner("owner-device").unwrap();
    store.flush_dirty().unwrap();

    let old_port = pick_loopback_port();
    let new_port = pick_loopback_port();
    let old_addr: SocketAddr = format!("127.0.0.1:{old_port}").parse().unwrap();
    let new_addr: SocketAddr = format!("127.0.0.1:{new_port}").parse().unwrap();
    let old_port_file = old_home.join("master.port");

    // Configure owner device's client TOML to pin the cluster's master public key.
    fs::write(
        owner_home.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[client]\nmaster_key = \"{}\"\n\n[submit]\nmaster = \"{old_addr}\"\n",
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
        root,
        _detached_cleanup: detached_cleanup,
        old_stderr_path,
        standby_stderr_path,
        owner_home,
        old_state,
        new_state,
        master_kp,
        master_pub,
        owner_kp,
        standby_kp,
        old_addr,
        new_addr,
        old_master,
        standby_worker,
    }
}

#[tokio::test]
async fn p13f_live_binary_decline_keeps_master_active_and_refuses_second_plan() {
    let cluster = setup_live_p13f_cluster().await;

    // Owner runs `oxideswarm handover give --to standby-box` and DECLINES with `n`.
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

    // While the 2-minute plan window is still open, a second overlapping plan must be refused.
    let overlap_out = base_cmd(&cluster.owner_home)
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
}

#[tokio::test]
async fn p13f_live_binary_confirm_moves_master_and_standby_reboot_recovers() {
    let mut cluster = setup_live_p13f_cluster().await;

    // Owner runs `oxideswarm handover give --to standby-box` and CONFIRMS with `y`.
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

    // Verify new master on `new_addr` serves the queued task & persists state_dir/listen!
    let new_deadline = Instant::now() + Duration::from_secs(20);
    let mut verified_new = false;
    while Instant::now() < new_deadline {
        if let Ok(ClientResponse::ClusterStatus {
            total_tasks,
            pending_tasks,
            ..
        }) = query_v3_status(cluster.new_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            if total_tasks >= 1 && pending_tasks >= 1 {
                verified_new = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        verified_new,
        "new master did not serve the queued task; standby stderr={}",
        fs::read_to_string(&cluster.standby_stderr_path).unwrap_or_default()
    );
    assert_eq!(
        HandoverState::load(&cluster.new_state).unwrap().role,
        HandoverRole::Active
    );

    // Clean up old master & initial standby worker before testing reboot recovery.
    cluster.old_master.kill_and_wait();
    cluster.standby_worker.kill_and_wait();

    // Test reboot recovery on a fresh active state_dir with free store.lock on its own port.
    let reboot_home = cluster.root.path().join("reboot-home");
    fs::create_dir_all(reboot_home.join(".oxideswarm")).unwrap();
    let reboot_state = reboot_home.join("master-state");
    fs::create_dir_all(&reboot_state).unwrap();
    let reboot_port = pick_loopback_port();
    let reboot_addr: SocketAddr = format!("127.0.0.1:{reboot_port}").parse().unwrap();
    cluster
        .master_kp
        .save_file(&reboot_state.join("master_noise.key"), false)
        .unwrap();
    cluster
        .standby_kp
        .save_file(&reboot_home.join(".oxideswarm").join("node.key"), false)
        .unwrap();
    let reboot_members = MemberStore::from_entries(vec![
        MemberEntry::new(
            "owner-device",
            *cluster.owner_kp.public_key(),
            vec![MemberRole::Admin, MemberRole::Client],
        ),
        MemberEntry::new(
            "standby-box",
            *cluster.standby_kp.public_key(),
            vec![MemberRole::Worker],
        ),
    ]);
    reboot_members.set_save_path(Some(reboot_state.join("members.json")));
    reboot_members.set_owner("owner-device").unwrap();
    reboot_members.flush_dirty().unwrap();
    assert!(reboot_state.join("members.json").is_file());
    HandoverState::active(1, 1_700_000_000)
        .save(&reboot_state)
        .unwrap();
    fs::write(
        reboot_home.join(".oxideswarm").join("rusty-grid.toml"),
        format!(
            "[master]\nstate_dir = \"{}\"\nlisten = \"{reboot_addr}\"\nauth = \"members\"\ndashboard_port = 0\ndiscovery_port = 0\n\n\
             [worker]\nmaster = \"{reboot_addr}\"\nmaster_key = \"{}\"\nstandby_master = true\n",
            reboot_state.display().to_string().replace('\\', "\\\\"),
            cluster.master_pub.to_hex()
        ),
    )
    .unwrap();

    // Simulate reboot: start ONLY `oxideswarm worker --standby-master`; it must detect
    // `handover.json = active` + free `store.lock` and automatically spawn `oxideswarm master`!
    let reboot_stderr_path = reboot_home.join("reboot-worker.stderr.log");
    let reboot_stderr_file = fs::File::create(&reboot_stderr_path).unwrap();
    let mut reboot_worker = ChildGuard::new(
        "reboot-standby-worker",
        base_cmd(&reboot_home)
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
        if let Ok(ClientResponse::ClusterStatus { workers, .. }) =
            query_v3_status(reboot_addr, &cluster.owner_kp, &cluster.master_pub).await
        {
            if !workers.is_empty() {
                reboot_master_up = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        reboot_master_up,
        "standby worker did not auto-start active master after simulated reboot; stderr={}",
        fs::read_to_string(&reboot_stderr_path).unwrap_or_default()
    );
    reboot_worker.kill_and_wait();
}
