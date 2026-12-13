//! Real-Cargo end-to-end integration tests for `AX-2` native Rust `--build-once` mode
//! (`docs/design/0103-ax2-sharded-runs.md`): builds a real multi-crate Rust workspace ONCE on one
//! worker with standard `cargo` (no `cargo-nextest` required), ships only the compiled test
//! binaries as content-addressed blobs, and shards their enumerated test lists across a loopback
//! cluster.

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::watch;

use rusty_grid_core::capabilities::MobileCapabilities;
use rusty_grid_master::registry::WorkerStatus;
use rusty_grid_master::scheduler::SchedulerConfig;
use rusty_grid_master::server::{
    MasterHandle, MasterServer, ServerConfig, DEFAULT_MASTER_MAX_BATCH_SIZE,
};
use rusty_grid_master::ReaperConfig;
use rusty_grid_worker::client::{WorkerClient, WorkerConfig};
use rusty_grid_worker::MobileTelemetryHandle;

const BIN: &str = env!("CARGO_BIN_EXE_oxideswarm");

struct LoopbackCargoCluster {
    _master: MasterHandle,
    addr: String,
    workers: Vec<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    _dirs: Vec<TempDir>,
    home: TempDir,
}

impl LoopbackCargoCluster {
    async fn start(worker_names: &[&str]) -> Self {
        let store = tempfile::tempdir().unwrap();
        let config = ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_discovery_port(0)
            .with_blob_store(store.path(), 256 * 1024 * 1024);
        let sched_cfg = SchedulerConfig::default()
            .with_max_batch_size(DEFAULT_MASTER_MAX_BATCH_SIZE)
            .without_host_cpu_backpressure();
        let master = MasterServer::spawn_with_config(config, sched_cfg, ReaperConfig::default())
            .await
            .expect("master starts");
        let addr = master.server_addr().to_string();
        let home = tempfile::tempdir().unwrap();

        let mut cluster = Self {
            _master: master,
            addr,
            workers: Vec::new(),
            _dirs: vec![store],
            home,
        };
        for name in worker_names {
            cluster.add_worker(name);
        }
        cluster.wait_for_workers(worker_names.len()).await;
        cluster
    }

    fn add_worker(&mut self, name: &str) {
        let sandbox = tempfile::tempdir().unwrap();
        let ws_root = sandbox.path().join("workspaces");
        let config = WorkerConfig::new(self.addr.clone())
            .with_no_battery(true)
            .with_name(name)
            .with_cores(2)
            .with_ram_mb(4096)
            .with_max_concurrency(2)
            .with_no_gpu(true)
            .with_no_blender(true)
            .with_no_cuda(true)
            .with_sandbox_base_dir(sandbox.path().join("sandboxes"))
            .with_workspaces(true)
            .with_workspace_root(Some(ws_root))
            .with_mobile_telemetry(MobileTelemetryHandle::new(Some(MobileCapabilities {
                battery_pct: Some(100),
                is_charging: Some(true),
                ..MobileCapabilities::default()
            })))
            .with_redirection_portal(false);
        self._dirs.push(sandbox);

        let worker_name = name.to_string();
        let mut client = WorkerClient::new(config);
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            if let Err(e) = client.run(rx).await {
                eprintln!("worker {worker_name} failed: {e}");
            }
        });
        self.workers.push((tx, handle));
    }

    async fn wait_for_workers(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let workers = self._master.list_workers().await.unwrap_or_default();
            if workers
                .iter()
                .filter(|w| w.status != WorkerStatus::Disconnected)
                .count()
                >= count
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("{count} worker(s) did not register");
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env("OXIDESWARM_HOME", self.home.path())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env_remove("RUSTY_GRID_SECRET")
            .env_remove("RUSTY_GRID_SECRET_FILE")
            .env_remove("RUSTY_GRID_MASTER");
        cmd
    }
}

impl Drop for LoopbackCargoCluster {
    fn drop(&mut self) {
        for (tx, handle) in &self.workers {
            let _ = tx.send(true);
            handle.abort();
        }
    }
}

fn create_sample_workspace(root: &Path, include_failing_test: bool) {
    let alpha = root.join("crates").join("alpha");
    let beta = root.join("crates").join("beta");
    std::fs::create_dir_all(alpha.join("src")).unwrap();
    std::fs::create_dir_all(alpha.join("fixtures")).unwrap();
    std::fs::create_dir_all(beta.join("src")).unwrap();
    std::fs::create_dir_all(beta.join("tests")).unwrap();
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(root.join("target").join("stale.bin"), b"do-not-upload").unwrap();

    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\"]\nresolver = \"2\"\n",
    )
    .unwrap();

    std::fs::write(
        alpha.join("Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        alpha.join("fixtures").join("expected.txt"),
        "ox-fixture-ok\n",
    )
    .unwrap();
    std::fs::write(
        alpha.join("src").join("lib.rs"),
        r#"
pub fn add(a: i32, b: i32) -> i32 { a + b }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_one() { assert_eq!(add(1, 2), 3); }

    #[test]
    fn alpha_two() { assert_eq!(add(10, 20), 30); }

    #[test]
    fn alpha_three() { assert_eq!(add(-5, 5), 0); }

    #[test]
    fn alpha_reads_manifest_fixture() {
        let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set");
        let text = std::fs::read_to_string(std::path::Path::new(&dir).join("fixtures/expected.txt"))
            .expect("read fixture via CARGO_MANIFEST_DIR");
        assert_eq!(text.trim(), "ox-fixture-ok");
    }
}
"#,
    )
    .unwrap();

    std::fs::write(
        beta.join("Cargo.toml"),
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let fail_test = if include_failing_test {
        "#[test]\n    fn beta_intentional_fail() { assert_eq!(2 + 2, 5, \"expected failure\"); }\n"
    } else {
        ""
    };
    std::fs::write(
        beta.join("src").join("lib.rs"),
        format!(
            r#"
pub fn mul(a: i32, b: i32) -> i32 {{ a * b }}

#[cfg(test)]
mod tests {{
    use super::*;

    #[test]
    fn beta_one() {{ assert_eq!(mul(2, 3), 6); }}

    #[test]
    fn beta_two() {{ assert_eq!(mul(7, 8), 56); }}

    #[test]
    fn beta_three() {{ assert_eq!(mul(0, 99), 0); }}

    #[test]
    fn beta_four() {{ assert_eq!(mul(-3, 4), -12); }}
    {fail_test}
}}
"#
        ),
    )
    .unwrap();
    std::fs::write(
        beta.join("tests").join("beta_int.rs"),
        r#"
#[test]
fn beta_integration_check() {
    assert_eq!(beta::mul(9, 9), 81);
}
"#,
    )
    .unwrap();
}

fn describe(out: &Output) -> String {
    format!(
        "status={:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax2_native_cargo_build_once_builds_once_and_shards_across_cluster() {
    let cluster = LoopbackCargoCluster::start(&["cargo-bo-w1", "cargo-bo-w2"]).await;
    let ws = cluster.home.path().join("sample-ws");
    create_sample_workspace(&ws, false);

    let junit_out = cluster.home.path().join("cargo-bo-junit.xml");
    let out = cluster
        .cli()
        .args([
            "shard",
            "--master",
            &cluster.addr,
            "--count",
            "3",
            "--build-once",
            "--build-once-mode",
            "cargo",
            "--build-source",
            ws.to_str().unwrap(),
            "--junit-out",
            junit_out.to_str().unwrap(),
            "--json",
            "--",
            "--workspace",
        ])
        .output()
        .expect("run oxideswarm shard");
    assert!(out.status.success(), "{}", describe(&out));

    let body: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {}", describe(&out)));
    assert_eq!(body["status"], "completed", "{body}");
    assert_eq!(body["completed_shards"], 3, "{body}");
    assert_eq!(body["failed_shards"], 0, "{body}");
    assert_eq!(
        body["machines"], 2,
        "expected shards spread across 2 workers: {body}"
    );

    let bo = body["build_once"].as_array().expect("build_once array");
    assert_eq!(bo.len(), 1, "expected exactly 1 builder task: {bo:?}");
    assert_eq!(bo[0]["backend"], "cargo", "{bo:?}");
    assert_eq!(bo[0]["test_binaries_count"], 3, "{bo:?}");
    assert_eq!(bo[0]["total_tests"], 9, "{bo:?}");

    assert_eq!(
        body["junit"]["tests"], 9,
        "every test across 3 binaries must run once: {body}"
    );
    assert_eq!(body["junit"]["failures"], 0, "{body}");
    assert_eq!(body["junit"]["errors"], 0, "{body}");

    let xml = std::fs::read_to_string(&junit_out).expect("merged JUnit XML written");
    for expected in [
        "alpha_one",
        "alpha_two",
        "alpha_three",
        "alpha_reads_manifest_fixture",
        "beta_one",
        "beta_two",
        "beta_three",
        "beta_four",
        "beta_integration_check",
    ] {
        assert!(
            xml.contains(expected),
            "missing {expected} in JUnit XML:\n{xml}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax2_native_cargo_build_once_auto_selects_cargo_and_reports_failures() {
    let cluster = LoopbackCargoCluster::start(&["cargo-auto-w1", "cargo-auto-w2"]).await;
    let ws = cluster.home.path().join("sample-ws-fail");
    create_sample_workspace(&ws, true);

    let junit_out = cluster.home.path().join("cargo-bo-fail-junit.xml");
    // Omit --build-once-mode so default `auto` selects native `cargo` when workers lack `cargo-nextest`.
    let out = cluster
        .cli()
        .args([
            "shard",
            "--master",
            &cluster.addr,
            "--count",
            "3",
            "--build-once",
            "--build-source",
            ws.to_str().unwrap(),
            "--junit-out",
            junit_out.to_str().unwrap(),
            "--json",
            "--",
            "--workspace",
        ])
        .output()
        .expect("run oxideswarm shard");
    assert!(
        !out.status.success(),
        "expected non-zero exit when a sharded test fails: {}",
        describe(&out)
    );

    let body: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {}", describe(&out)));
    assert_eq!(body["status"], "failed", "{body}");
    assert_eq!(body["build_once"][0]["backend"], "cargo", "{body}");
    assert_eq!(body["build_once"][0]["total_tests"], 10, "{body}");
    assert_eq!(body["junit"]["tests"], 10, "{body}");
    assert_eq!(body["junit"]["failures"], 1, "{body}");

    let xml = std::fs::read_to_string(&junit_out).expect("merged JUnit XML written");
    assert!(xml.contains("beta_intentional_fail"), "{xml}");
    assert!(xml.contains("<failure"), "{xml}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ax2_native_cargo_build_once_package_filter_should_panic_and_cli_validation() {
    let cluster = LoopbackCargoCluster::start(&["cargo-flt-w1", "cargo-flt-w2"]).await;
    let ws = cluster.home.path().join("sample-ws-flt");
    create_sample_workspace(&ws, false);

    // Add a #[should_panic] test in alpha to verify libtest " - should panic ... ok" parsing.
    let alpha_lib = ws.join("crates/alpha/src/lib.rs");
    let mut src = std::fs::read_to_string(&alpha_lib).unwrap();
    let idx = src.rfind('}').expect("closing brace of mod tests");
    src.insert_str(
        idx,
        "\n    #[test]\n    #[should_panic(expected = \"boom\")]\n    fn alpha_panics_ok() { panic!(\"boom\"); }\n",
    );
    std::fs::write(&alpha_lib, src).unwrap();

    // Offline CLI validation: --build-once-mode without --build-once fails, bogus mode fails.
    let bad_no_bo = cluster
        .cli()
        .args([
            "shard",
            "--count",
            "2",
            "--build-once-mode",
            "cargo",
            "--",
            "echo",
            "hi",
        ])
        .output()
        .expect("run oxideswarm");
    assert!(!bad_no_bo.status.success(), "{}", describe(&bad_no_bo));
    assert!(
        String::from_utf8_lossy(&bad_no_bo.stderr)
            .contains("--build-once-mode requires --build-once"),
        "{}",
        describe(&bad_no_bo)
    );

    let bad_mode = cluster
        .cli()
        .args([
            "shard",
            "--count",
            "2",
            "--build-once",
            "--build-once-mode",
            "bogus",
            "--build-source",
            ws.to_str().unwrap(),
        ])
        .output()
        .expect("run oxideswarm");
    assert!(!bad_mode.status.success(), "{}", describe(&bad_mode));
    assert!(
        String::from_utf8_lossy(&bad_mode.stderr).contains("--build-once-mode: invalid value"),
        "{}",
        describe(&bad_mode)
    );

    // Pass Cargo build flags (-p alpha) and libtest filter (alpha_) separated by `--`:
    // builds ONLY package `alpha` (1 binary) and runs ONLY tests matching `alpha_` (5 tests,
    // including `alpha_panics_ok` with #[should_panic]).
    let junit_out = cluster.home.path().join("cargo-flt-junit.xml");
    let out = cluster
        .cli()
        .args([
            "shard",
            "--master",
            &cluster.addr,
            "--count",
            "2",
            "--build-once",
            "--build-once-mode",
            "cargo",
            "--build-source",
            ws.to_str().unwrap(),
            "--junit-out",
            junit_out.to_str().unwrap(),
            "--json",
            "--",
            "-p",
            "alpha",
            "--",
            "alpha_",
        ])
        .output()
        .expect("run oxideswarm shard");
    assert!(out.status.success(), "{}", describe(&out));

    let body: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {}", describe(&out)));
    assert_eq!(body["status"], "completed", "{body}");
    assert_eq!(body["build_once"][0]["backend"], "cargo", "{body}");
    assert_eq!(body["build_once"][0]["test_binaries_count"], 1, "{body}");
    assert_eq!(body["build_once"][0]["total_tests"], 5, "{body}");
    assert_eq!(body["junit"]["tests"], 5, "{body}");
    assert_eq!(body["junit"]["failures"], 0, "{body}");

    let xml = std::fs::read_to_string(&junit_out).expect("merged JUnit XML written");
    assert!(xml.contains("alpha_panics_ok"), "{xml}");
    assert!(
        !xml.contains("beta_one"),
        "beta should not be built/run:\n{xml}"
    );
}
