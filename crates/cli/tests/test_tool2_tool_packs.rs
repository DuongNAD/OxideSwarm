//! End-to-end tests for `TOOL-2`: portable tool packs as content-addressed cached blobs
//! (`docs/design/0110-tools-on-kit-machines.md` D7).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(any(unix, target_os = "windows"))]
use std::process::Child;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crc32fast::Hasher as Crc32Hasher;
use flate2::write::DeflateEncoder;
#[cfg(unix)]
use flate2::write::GzEncoder;
use flate2::Compression;
use rusty_grid_core::capabilities::MobileCapabilities;
use rusty_grid_core::protocol::{
    MasterMessage, MessageTransport, ProtocolCapabilities, WorkerMessage, PROTOCOL_VERSION_CURRENT,
};
use rusty_grid_core::WorkerCapabilities;
use rusty_grid_master::registry::WorkerStatus;
use rusty_grid_master::scheduler::SchedulerConfig;
use rusty_grid_master::server::{
    MasterHandle, MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE,
};
use rusty_grid_master::ReaperConfig;
use rusty_grid_worker::client::{WorkerClient, WorkerConfig};
#[cfg(any(unix, target_os = "windows"))]
use rusty_grid_worker::tool_packs::READY_MARKER_NAME;
use rusty_grid_worker::MobileTelemetryHandle;
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::watch;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_oxideswarm");

#[cfg(any(unix, target_os = "windows"))]
struct ChildGuard(Child);

#[cfg(any(unix, target_os = "windows"))]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn build_zip(entries: &[(&str, &[u8], bool, u32, bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    struct CdRec {
        name: Vec<u8>,
        crc: u32,
        comp_len: u32,
        uncomp_len: u32,
        method: u16,
        offset: u32,
        ext_attr: u32,
    }
    let mut cd_recs = Vec::new();

    for &(name, data, deflate, unix_mode, is_dir) in entries {
        let offset = out.len() as u32;
        let mut crc_h = Crc32Hasher::new();
        crc_h.update(data);
        let crc = crc_h.finalize();
        let comp = if deflate && !is_dir {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        } else {
            data.to_vec()
        };
        let method: u16 = if deflate && !is_dir { 8 } else { 0 };
        let name_bytes = name.as_bytes();
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&comp);

        let ext_attr = unix_mode << 16;
        cd_recs.push(CdRec {
            name: name_bytes.to_vec(),
            crc,
            comp_len: comp.len() as u32,
            uncomp_len: data.len() as u32,
            method,
            offset,
            ext_attr,
        });
    }

    let cd_offset = out.len() as u32;
    for r in &cd_recs {
        out.extend_from_slice(b"PK\x01\x02");
        out.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&r.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&r.crc.to_le_bytes());
        out.extend_from_slice(&r.comp_len.to_le_bytes());
        out.extend_from_slice(&r.uncomp_len.to_le_bytes());
        out.extend_from_slice(&(r.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&r.ext_attr.to_le_bytes());
        out.extend_from_slice(&r.offset.to_le_bytes());
        out.extend_from_slice(&r.name);
    }
    let cd_size = (out.len() as u32) - cd_offset;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(cd_recs.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd_recs.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(unix)]
fn build_targz(entries: &[(&str, &[u8], u8, u32)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for &(name, data, typeflag, mode) in entries {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        hdr[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        hdr[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
        hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar.resize(tar.len() + (512 - rem), 0);
        }
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

#[cfg(unix)]
fn build_minimal_host_bin() -> TempDir {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    for tool in [
        "sh", "ls", "cat", "rm", "cp", "chmod", "echo", "sysctl", "uname",
    ] {
        for base in ["/bin", "/usr/bin", "/usr/sbin"] {
            let p = Path::new(base).join(tool);
            if p.exists() {
                let _ = symlink(&p, dir.path().join(tool));
                break;
            }
        }
    }
    dir
}

fn new_cli(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("OXIDESWARM_HOME", home.join(".oxideswarm"))
        .env("RUSTY_GRID_DISABLE_DISCOVERY", "1")
        .env("RUSTY_GRID_NO_BATTERY", "1")
        .env("RUSTY_GRID_DISABLE_WEB_UI", "1")
        .env_remove("OXIDESWARM_SECRET")
        .env_remove("OXIDESWARM_SECRET_FILE")
        .env_remove("RUSTY_GRID_SECRET")
        .env_remove("RUSTY_GRID_CONFIG")
        .env_remove("RUSTY_GRID_MASTER")
        .env_remove("RUSTY_GRID_MASTER_ADDR")
        .env_remove("RUSTY_GRID_INSECURE")
        .env_remove("RUSTY_GRID_TOKEN")
        .env_remove("RUSTY_GRID_ACL_GRANT_LOG")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    cmd
}

async fn run_cli(mut cmd: Command) -> std::process::Output {
    tokio::task::spawn_blocking(move || cmd.output().expect("run oxideswarm CLI"))
        .await
        .expect("join CLI task")
}

async fn start_master() -> (MasterHandle, TempDir) {
    let store = tempfile::tempdir().unwrap();
    let config = ServerConfig::new("127.0.0.1:0".parse().unwrap())
        .with_discovery_port(0)
        .with_blob_store(store.path(), 64 * 1024 * 1024);
    let sched_cfg = SchedulerConfig::default()
        .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
        .without_host_cpu_backpressure();
    let master = MasterServer::spawn_with_config(config, sched_cfg, ReaperConfig::default())
        .await
        .expect("master starts");
    (master, store)
}

async fn wait_for_workers(master: &MasterHandle, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let workers = master.list_workers().await.unwrap_or_default();
        if workers
            .iter()
            .filter(|w| w.status != WorkerStatus::Disconnected)
            .count()
            >= count
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{count} worker(s) did not register");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zip_and_targz_packs_satisfy_missing_tools_and_hit_cache() {
    let (master, _store_dir) = start_master().await;
    let addr = master.server_addr().to_string();
    let home = tempfile::tempdir().unwrap();
    let worker_sb_root = tempfile::tempdir().unwrap();
    let worker_sb = worker_sb_root.path().join("sandboxes");
    let host_bin = build_minimal_host_bin();
    let worker_log = home.path().join("worker.stderr");
    let log_file = fs::File::create(&worker_log).unwrap();

    let mut worker_cmd = new_cli(home.path());
    worker_cmd
        .args([
            "worker",
            "--master",
            &addr,
            "--name",
            "kit-no-tools",
            "--sandbox-base-dir",
            worker_sb.to_str().unwrap(),
            "--no-portal",
            "--insecure",
        ])
        .env("PATH", host_bin.path())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    let _worker = ChildGuard(worker_cmd.spawn().expect("spawn worker"));
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if master
            .list_workers()
            .await
            .unwrap_or_default()
            .iter()
            .any(|w| w.status != WorkerStatus::Disconnected)
        {
            break;
        }
        if Instant::now() >= deadline {
            let err_text = fs::read_to_string(&worker_log).unwrap_or_default();
            panic!("worker did not register within 15s; stderr:\n{err_text}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let workers = master.list_workers().await.unwrap();
    assert_eq!(workers.len(), 1);
    assert!(
        !workers[0]
            .capabilities
            .tags
            .iter()
            .any(|t| t == "tool:python" || t == "tool:cargo"),
        "stripped-PATH worker must not advertise host python or cargo: {:?}",
        workers[0].capabilities.tags
    );
    assert!(
        workers[0]
            .capabilities
            .tags
            .iter()
            .any(|t| t == "opt:tool-packs"),
        "worker must advertise opt:tool-packs"
    );

    let pack_dir = tempfile::tempdir().unwrap();
    let py_zip = build_zip(&[
        ("bin/", b"", false, 0o040755, true),
        (
            "bin/python3",
            b"#!/bin/sh\necho \"PACK_PY_3_12_8:$*\"\n",
            true,
            0o100755,
            false,
        ),
    ]);
    let py_id = rusty_grid_core::blob::BlobId::of(&py_zip);
    let py_zip_path = pack_dir.path().join("python-3.12.8.zip");
    fs::write(&py_zip_path, &py_zip).unwrap();

    // Run 1: uploads Python pack, satisfies --require-tool python, runs packed python3.
    let mut submit1 = new_cli(home.path());
    submit1.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--require-tool",
        "python",
        "--tool-pack",
        &format!("python@3.12.8={}", py_zip_path.display()),
        "--wait",
        "--",
        "python3",
        "--version",
    ]);
    let out1 = run_cli(submit1).await;
    assert!(
        out1.status.success(),
        "run 1 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(String::from_utf8_lossy(&out1.stdout).contains("PACK_PY_3_12_8:--version"));
    assert!(String::from_utf8_lossy(&out1.stderr).contains("sent 1 of 1 blobs"));

    let unpacked_py_dir = worker_sb.join("cache/tools").join(py_id.to_hex());
    let ready_marker = unpacked_py_dir.join(READY_MARKER_NAME);
    assert!(ready_marker.is_file());
    let mtime1 = fs::metadata(&ready_marker).unwrap().modified().unwrap();

    // Verify unpacked tool file is read-only.
    assert!(
        fs::write(unpacked_py_dir.join("bin/python3"), b"tamper").is_err(),
        "unpacked tool binary must be read-only"
    );

    // Run 2: same archive uploads 0 bytes and hits worker's already-unpacked dir without re-unpacking.
    std::thread::sleep(Duration::from_millis(25));
    let mut submit2 = new_cli(home.path());
    submit2.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--tool-pack",
        &format!("python@3.12.8={}", py_zip_path.display()),
        "--wait",
        "--",
        "python3",
        "-c",
        "ok",
    ]);
    let out2 = run_cli(submit2).await;
    assert!(
        out2.status.success(),
        "run 2 failed: stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(String::from_utf8_lossy(&out2.stdout).contains("PACK_PY_3_12_8:-c ok"));
    assert!(
        String::from_utf8_lossy(&out2.stderr)
            .contains("0 of 1 blobs (0 B), 1 already on the master"),
        "unexpected run 2 stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let mtime2 = fs::metadata(&ready_marker).unwrap().modified().unwrap();
    assert_eq!(
        mtime1, mtime2,
        "run 2 must reuse unpacked pack without re-extracting"
    );

    // Rust tar.gz pack with nested single top-level directory also satisfies --require-tool cargo.
    let rust_tgz = build_targz(&[
        ("rust-1.85.0/", b"", b'5', 0o755),
        ("rust-1.85.0/bin/", b"", b'5', 0o755),
        (
            "rust-1.85.0/bin/cargo",
            b"#!/bin/sh\necho \"PACK_CARGO_1_85_0:$*\"\n",
            b'0',
            0o755,
        ),
    ]);
    let rust_tgz_path = pack_dir.path().join("rust-1.85.0.tar.gz");
    fs::write(&rust_tgz_path, &rust_tgz).unwrap();

    let mut submit3 = new_cli(home.path());
    submit3.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--require-tool",
        "cargo",
        "--tool-pack",
        &format!("rust@1.85.0={}", rust_tgz_path.display()),
        "--wait",
        "--",
        "cargo",
        "--version",
    ]);
    let out3 = run_cli(submit3).await;
    assert!(
        out3.status.success(),
        "rust pack failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out3.stdout),
        String::from_utf8_lossy(&out3.stderr)
    );
    assert!(String::from_utf8_lossy(&out3.stdout).contains("PACK_CARGO_1_85_0:--version"));
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn macos_isolation_allows_tool_pack_read_exec_and_denies_write_and_blobs() {
    let (master, _store_dir) = start_master().await;
    let addr = master.server_addr().to_string();
    let home = tempfile::tempdir().unwrap();
    let worker_sb_root = tempfile::tempdir().unwrap();
    let worker_sb = worker_sb_root.path().join("sandboxes");

    let mut worker_cmd = new_cli(home.path());
    worker_cmd
        .args([
            "worker",
            "--master",
            &addr,
            "--name",
            "iso-worker",
            "--sandbox-base-dir",
            worker_sb.to_str().unwrap(),
            "--isolation",
            "fs",
            "--no-portal",
            "--insecure",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _worker = ChildGuard(worker_cmd.spawn().expect("spawn isolated worker"));
    wait_for_workers(&master, 1).await;

    let pack_dir = tempfile::tempdir().unwrap();
    let zip = build_zip(&[
        ("bin/", b"", false, 0o040755, true),
        (
            "bin/probe_tool",
            b"#!/bin/sh\necho \"ISO_PACK_OK\"\n",
            true,
            0o100755,
            false,
        ),
        ("share/info.txt", b"readonly-data", false, 0o100444, false),
    ]);
    let pack_id = rusty_grid_core::blob::BlobId::of(&zip);
    let zip_path = pack_dir.path().join("probe.zip");
    fs::write(&zip_path, &zip).unwrap();

    let unpacked_dir = worker_sb.join("cache/tools").join(pack_id.to_hex());
    let blobs_dir = worker_sb.join("cache/blobs");
    let script = format!(
        "set -e\n\
         probe_tool\n\
         cat \"{}/share/info.txt\"\n\
         echo \"\"\n\
         if touch \"{}/tamper\" 2>/dev/null; then echo \"ERR_WRITABLE\"; exit 11; fi\n\
         if ls \"{}\" >/dev/null 2>&1; then echo \"ERR_BLOBS_READABLE\"; exit 12; fi\n\
         echo \"ISO_GUARDS_OK\"\n",
        unpacked_dir.display(),
        unpacked_dir.display(),
        blobs_dir.display()
    );

    let mut submit = new_cli(home.path());
    submit.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--require-isolation",
        "fs",
        "--tool-pack",
        &format!("probe={}", zip_path.display()),
        "--wait",
        "--type",
        "shell",
        "--command",
        &script,
    ]);
    let out = run_cli(submit).await;
    assert!(
        out.status.success(),
        "isolated tool pack task failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ISO_PACK_OK"), "{stdout}");
    assert!(stdout.contains("readonly-data"), "{stdout}");
    assert!(stdout.contains("ISO_GUARDS_OK"), "{stdout}");
}

#[cfg(target_os = "windows")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn windows_isolation_allows_tool_pack_read_exec_and_denies_write_and_blobs() {
    let (master, _store_dir) = start_master().await;
    let addr = master.server_addr().to_string();
    let home = tempfile::tempdir().unwrap();
    let worker_sb_root = tempfile::tempdir().unwrap();
    let worker_sb = worker_sb_root.path().join("sandboxes");
    let worker_log = home.path().join("worker.stderr");
    let log_file = fs::File::create(&worker_log).unwrap();

    let mut worker_cmd = new_cli(home.path());
    worker_cmd
        .args([
            "worker",
            "--master",
            &addr,
            "--name",
            "iso-win-worker",
            "--sandbox-base-dir",
            worker_sb.to_str().unwrap(),
            "--isolation",
            "fs",
            "--no-portal",
            "--insecure",
        ])
        .env("CARGO_HOME", home.path().join(".cargo"))
        .env("RUSTUP_HOME", home.path().join(".rustup"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    let _worker = ChildGuard(worker_cmd.spawn().expect("spawn isolated worker"));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if master
            .list_workers()
            .await
            .unwrap_or_default()
            .iter()
            .any(|w| w.status != WorkerStatus::Disconnected)
        {
            break;
        }
        if Instant::now() >= deadline {
            let err_text = fs::read_to_string(&worker_log).unwrap_or_default();
            panic!("isolated windows worker did not register within 30s; stderr:\n{err_text}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let pack_dir = tempfile::tempdir().unwrap();
    let zip = build_zip(&[
        ("bin/", b"", false, 0o040755, true),
        (
            "bin/probe_tool.cmd",
            b"@echo ISO_PACK_OK\r\n",
            true,
            0o100644,
            false,
        ),
        ("share/info.txt", b"readonly-data", false, 0o100444, false),
    ]);
    let pack_id = rusty_grid_core::blob::BlobId::of(&zip);
    let zip_path = pack_dir.path().join("probe.zip");
    fs::write(&zip_path, &zip).unwrap();

    let unpacked_dir = worker_sb.join("cache").join("tools").join(pack_id.to_hex());
    let blobs_dir = worker_sb.join("cache").join("blobs");

    // 1. Direct packed executable on first run (exercises Requirement 4 `in_tool_pack` before grants exist).
    let mut submit1 = new_cli(home.path());
    submit1.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--require-isolation",
        "fs",
        "--tool-pack",
        &format!("probe={}", zip_path.display()),
        "--wait",
        "--",
        "probe_tool",
    ]);
    let out1 = run_cli(submit1).await;
    assert!(
        out1.status.success(),
        "isolated windows tool pack direct exec failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(stdout1.contains("ISO_PACK_OK"), "{stdout1}");
    assert!(unpacked_dir.join(READY_MARKER_NAME).is_file());
    assert!(blobs_dir.is_dir());

    // 2. Reading unpacked data files from AppContainer succeeds.
    let info_path = unpacked_dir.join("share").join("info.txt");
    let mut submit2 = new_cli(home.path());
    submit2.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--require-isolation",
        "fs",
        "--tool-pack",
        &format!("probe={}", zip_path.display()),
        "--env",
        &format!("INFO_FILE={}", info_path.display()),
        "--wait",
        "--",
        "cmd.exe",
        "/C",
        "type \"%INFO_FILE%\"",
    ]);
    let out2 = run_cli(submit2).await;
    assert!(
        out2.status.success(),
        "isolated windows tool pack data read failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout2.contains("readonly-data"), "{stdout2}");

    // 3. Writing into unpacked tool pack directory from AppContainer is denied.
    let tamper_path = unpacked_dir.join("tamper");
    let mut submit3 = new_cli(home.path());
    submit3.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--require-isolation",
        "fs",
        "--tool-pack",
        &format!("probe={}", zip_path.display()),
        "--env",
        &format!("TAMPER_FILE={}", tamper_path.display()),
        "--wait",
        "--",
        "cmd.exe",
        "/C",
        "echo x > \"%TAMPER_FILE%\"",
    ]);
    let out3 = run_cli(submit3).await;
    assert!(
        !out3.status.success(),
        "writing to unpacked tool pack dir inside AppContainer must fail: stdout={}",
        String::from_utf8_lossy(&out3.stdout)
    );
    assert!(!tamper_path.exists());

    // 4. Listing cache/blobs from AppContainer is denied.
    let mut submit4 = new_cli(home.path());
    submit4.args([
        "submit",
        "--master",
        &addr,
        "--insecure",
        "--require-isolation",
        "fs",
        "--tool-pack",
        &format!("probe={}", zip_path.display()),
        "--env",
        &format!("BLOBS_DIR={}", blobs_dir.display()),
        "--wait",
        "--",
        "cmd.exe",
        "/C",
        "dir /b \"%BLOBS_DIR%\"",
    ]);
    let out4 = run_cli(submit4).await;
    assert!(
        !out4.status.success(),
        "listing cache/blobs inside AppContainer must fail: stdout={}",
        String::from_utf8_lossy(&out4.stdout)
    );

    drop(_worker);
    rusty_grid_worker::tool_packs::remove_readonly_tree(&unpacked_dir)
        .expect("cleanup unpacked tool pack tree on windows");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn placement_skips_worker_without_opt_tool_packs() {
    let (master, _store_dir) = start_master().await;
    let addr = master.server_addr();

    // 1. Register a raw legacy worker WITHOUT `opt:tool-packs`, even though it advertises `tool:python`.
    let legacy_id = Uuid::new_v4();
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut wt = MessageTransport::new(stream);
    let mut legacy_caps = WorkerCapabilities::new("legacy-no-packs", 4, 8192, false, false, None);
    legacy_caps.tags = vec![
        format!("os:{}", std::env::consts::OS),
        format!("arch:{}", std::env::consts::ARCH),
        "tool:python".to_string(),
        "name:legacy-no-packs".to_string(),
    ];
    wt.send_msg(&WorkerMessage::Register {
        worker_id: legacy_id,
        capabilities: legacy_caps,
        protocol_version: PROTOCOL_VERSION_CURRENT,
        features: ProtocolCapabilities::all_supported(),
    })
    .await
    .unwrap();
    match wt.recv_msg::<MasterMessage>().await.unwrap() {
        Some(MasterMessage::RegisterAck { accepted: true, .. }) => {}
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    let legacy_assigned = Arc::new(AtomicUsize::new(0));
    let legacy_assigned_ref = Arc::clone(&legacy_assigned);
    let (legacy_tx, mut legacy_rx) = watch::channel(false);
    let legacy_handle = tokio::spawn(async move {
        let mut hb = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                _ = legacy_rx.changed() => {
                    if *legacy_rx.borrow() { break; }
                }
                _ = hb.tick() => {
                    let _ = wt.send_msg(&WorkerMessage::Heartbeat {
                        worker_id: legacy_id,
                        timestamp: 0,
                        active_tasks: 0,
                        cpu_usage_pct: 0.0,
                        ram_available_mb: 8192,
                    }).await;
                }
                msg = wt.recv_msg::<MasterMessage>() => {
                    match msg {
                        Ok(Some(MasterMessage::AssignTask { .. })) => {
                            legacy_assigned_ref.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok(Some(_)) => {}
                        _ => break,
                    }
                }
            }
        }
    });

    // 2. Register a second real WorkerClient that advertises `opt:tool-packs`.
    let cap_sb = tempfile::tempdir().unwrap();
    let mut cfg = WorkerConfig::new(addr.to_string())
        .with_name("capable-worker")
        .with_cores(2)
        .with_ram_mb(4096)
        .with_no_gpu(true)
        .with_no_blender(true)
        .with_no_cuda(true)
        .with_no_battery(true)
        .with_sandbox_base_dir(cap_sb.path().join("sandboxes"))
        .with_mobile_telemetry(MobileTelemetryHandle::new(Some(MobileCapabilities {
            battery_pct: Some(100),
            is_charging: Some(true),
            ..MobileCapabilities::default()
        })))
        .with_redirection_portal(false);
    cfg.tags = vec!["pool:capable".to_string()];
    let mut client = WorkerClient::new(cfg);
    let (cap_tx, cap_rx) = watch::channel(false);
    let cap_handle = tokio::spawn(async move {
        let _ = client.run(cap_rx).await;
    });

    wait_for_workers(&master, 2).await;

    let home = tempfile::tempdir().unwrap();
    let pack_dir = tempfile::tempdir().unwrap();
    let py_zip = build_zip(&[
        (
            "pycheck",
            b"#!/bin/sh\necho \"LANDED_ON_CAPABLE\"\n",
            false,
            0o100755,
            false,
        ),
        (
            "pycheck.cmd",
            b"@echo LANDED_ON_CAPABLE\r\n",
            false,
            0o100644,
            false,
        ),
    ]);
    let py_zip_path: PathBuf = pack_dir.path().join("py.zip");
    fs::write(&py_zip_path, &py_zip).unwrap();

    let mut submit = new_cli(home.path());
    submit.args([
        "submit",
        "--master",
        &addr.to_string(),
        "--insecure",
        "--tool-pack",
        &format!("python={}", py_zip_path.display()),
        "--wait",
        "--",
        "pycheck",
    ]);
    let out = run_cli(submit).await;
    assert!(
        out.status.success(),
        "submit failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("LANDED_ON_CAPABLE"));
    assert_eq!(
        legacy_assigned.load(Ordering::SeqCst),
        0,
        "master scheduler must never assign a tool-pack task to a worker lacking opt:tool-packs"
    );

    let _ = legacy_tx.send(true);
    let _ = cap_tx.send(true);
    legacy_handle.abort();
    cap_handle.abort();
}
