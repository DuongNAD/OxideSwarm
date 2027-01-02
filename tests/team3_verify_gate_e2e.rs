//! Integration tests for TEAM-3 verify gate (`oxideswarm verify --task <id>` & MCP `verify`,
//! design 0111 D4 / T3).

use std::path::Path;
use std::process::Command;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use tempfile::TempDir;
#[cfg(unix)]
use tokio::sync::watch;

use rusty_grid_cli::blobs::WorkspaceLimits;
#[cfg(unix)]
use rusty_grid_cli::mcp::{call_tool_with_context, McpState, ToolCallContext, ToolContent};
use rusty_grid_cli::verify_gate::run_verify_gate;
#[cfg(unix)]
use rusty_grid_cli::verify_gate::{
    VerifyFailureKind, MAX_VERIFY_JSON_BYTES, VERIFY_RECORD_REL_DIR,
};
#[cfg(unix)]
use rusty_grid_master::reaper::ReaperConfig;
#[cfg(unix)]
use rusty_grid_master::registry::WorkerStatus;
#[cfg(unix)]
use rusty_grid_master::scheduler::SchedulerConfig;
#[cfg(unix)]
use rusty_grid_master::server::{MasterHandle, MasterServer, ServerConfig};
#[cfg(unix)]
use rusty_grid_worker::client::{WorkerClient, WorkerConfig};

#[cfg(unix)]
struct VerifyCluster {
    master: MasterHandle,
    addr: String,
    workers: Vec<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    _dirs: Vec<TempDir>,
}

#[cfg(unix)]
impl VerifyCluster {
    async fn new() -> Self {
        let blob_dir = tempfile::tempdir().expect("blob dir");
        let master = MasterServer::spawn_with_config(
            ServerConfig::new("127.0.0.1:0".parse().unwrap())
                .with_blob_store(blob_dir.path(), 64 * 1024 * 1024),
            SchedulerConfig::default().without_host_cpu_backpressure(),
            ReaperConfig::default(),
        )
        .await
        .expect("master starts");
        let addr = master.server_addr().to_string();
        Self {
            master,
            addr,
            workers: Vec::new(),
            _dirs: vec![blob_dir],
        }
    }

    fn spawn_workspace_worker(&mut self, name: &str) -> uuid::Uuid {
        self.spawn_workspace_worker_with_cores(name, 2)
    }

    fn spawn_workspace_worker_with_cores(&mut self, name: &str, cores: usize) -> uuid::Uuid {
        let dir = tempfile::tempdir().expect("sandbox dir");
        let ws_root = dir.path().join("workspaces");
        std::fs::create_dir_all(&ws_root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ws_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = WorkerConfig::new(self.addr.clone())
            .with_no_battery(true)
            .with_name(name)
            .with_cores(cores)
            .with_ram_mb(2048)
            .with_sandbox_base_dir(dir.path())
            .with_workspaces(true)
            .with_workspace_root(Some(ws_root))
            .with_redirection_portal(false);
        self._dirs.push(dir);
        let mut client = WorkerClient::new(config);
        let id = client.worker_id();
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let _ = client.run(rx).await;
        });
        self.workers.push((tx, handle));
        id
    }

    async fn wait_for_workers(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(workers) = self.master.list_workers().await {
                if workers
                    .iter()
                    .filter(|w| w.status != WorkerStatus::Disconnected)
                    .count()
                    >= count
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{count} workers did not register");
    }
}

#[cfg(unix)]
impl Drop for VerifyCluster {
    fn drop(&mut self) {
        for (tx, handle) in &self.workers {
            let _ = tx.send(true);
            handle.abort();
        }
    }
}

fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

fn commit_all(dir: &Path, msg: &str) {
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["add", "-A"])
        .output()
        .unwrap();
    assert!(git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["commit", "-m", msg])
        .output()
        .unwrap()
        .status
        .success());
}

fn init_test_repo(dir: &Path) {
    assert!(git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["init", "-b", "master"])
        .output()
        .unwrap()
        .status
        .success());
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["config", "user.email", "test@example.com"])
        .output()
        .unwrap();
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["config", "user.name", "Test"])
        .output()
        .unwrap();

    std::fs::create_dir_all(dir.join(".oxideswarm")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join(".oxideswarm/plan.toml"),
        r#"[project]
base = "master"

[profile.unit]
command = ["sh", "src/run_check.sh"]

[[task]]
id = "T-1"
title = "Sample check task"
status = "open"
owned_paths = ["src/**"]
verify = ["unit"]
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/run_check.sh"),
        "cat <<'EOF'\nrunning 1 test\ntest queue::tests::cancel_counts ... FAILED\n\nfailures:\n\n---- queue::tests::cancel_counts stdout ----\nthread 'queue::tests::cancel_counts' panicked at src/queue.rs:42:5:\nassertion `left == right` failed\n  left: 2\n right: 1\nEOF\nexit 101\n",
    )
    .unwrap();
    std::fs::write(dir.join("README.md"), "# initial\n").unwrap();

    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["add", "-A"])
        .output()
        .unwrap();
    assert!(git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["commit", "-m", "initial"])
        .output()
        .unwrap()
        .status
        .success());
}

#[cfg(unix)]
#[tokio::test]
async fn t3_verify_gate_failing_and_passing_task_on_loopback_cluster() {
    let mut cluster = VerifyCluster::new().await;
    let worker_id = cluster.spawn_workspace_worker("ws-worker");
    cluster.wait_for_workers(1).await;

    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());

    // 1. Failing worktree returns <= 4 KiB failure JSON with worker, link, exit=101, and parsed test failure.
    let (report, compact_json) = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        None,
        &cluster.addr,
        None,
        Duration::from_secs(30),
        WorkspaceLimits::default(),
    )
    .await
    .expect("verify gate executes");

    assert!(compact_json.len() <= MAX_VERIFY_JSON_BYTES);
    assert!(!report.ok);
    assert_eq!(report.task, "T-1");
    assert_eq!(report.cells.len(), 1);
    let cell = &report.cells[0];
    assert_eq!(cell.profile, "unit");
    assert_eq!(
        cell.worker.as_deref(),
        Some("ws-worker"),
        "report={compact_json}"
    );
    assert_eq!(
        cell.worker_id.as_deref(),
        Some(worker_id.to_string().as_str())
    );
    assert_eq!(cell.link.as_deref(), Some("tcp"));
    assert_eq!(cell.exit, 101);
    assert!(cell.task_id.is_some());
    assert_eq!(cell.failures.len(), 1);
    assert_eq!(cell.failures[0].kind, VerifyFailureKind::Test);
    assert_eq!(
        cell.failures[0].name.as_deref(),
        Some("queue::tests::cancel_counts")
    );
    assert_eq!(cell.failures[0].file.as_deref(), Some("src/queue.rs"));
    assert_eq!(cell.failures[0].line, Some(42));

    let record_file = repo_dir.path().join(VERIFY_RECORD_REL_DIR).join("T-1.json");
    assert!(record_file.is_file());
    let rec_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record_file).unwrap()).unwrap();
    assert_eq!(rec_val["ok"], false);
    assert!(rec_val["first_fingerprint"].is_string());

    // 2. Fix inside owned_paths (`src/run_check.sh`) without committing: worktree syncs dirty fix & passes.
    std::fs::write(
        repo_dir.path().join("src/run_check.sh"),
        "echo all green\nexit 0\n",
    )
    .unwrap();
    let (pass_report, pass_json) = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        None,
        &cluster.addr,
        None,
        Duration::from_secs(30),
        WorkspaceLimits::default(),
    )
    .await
    .expect("verify gate re-runs dirty worktree");
    assert!(pass_json.len() <= MAX_VERIFY_JSON_BYTES);
    assert!(pass_report.ok);
    assert!(pass_report.commit.contains("+dirty-"));
    assert_eq!(pass_report.cells[0].exit, 0);
    assert!(pass_report.cells[0].failures.is_empty());

    // 3. MCP `verify` tool also executes cleanly via McpState against a repo subdirectory.
    let parent = repo_dir.path().parent().unwrap();
    let rel_repo = repo_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let state = McpState::new(cluster.addr.clone(), None);
    let mut ctx = ToolCallContext::default();
    let args = serde_json::json!({
        "task": "T-1",
        "repo_dir": rel_repo,
    });
    // Temporarily invoke helper directly on `parent` so cwd confinement checks `repo_dir`.
    let orig_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(parent).unwrap();
    let mcp_res = call_tool_with_context(&state, "verify", &args, &mut ctx).await;
    std::env::set_current_dir(orig_cwd).unwrap();
    assert!(!mcp_res.is_error, "{mcp_res:?}");
    let ToolContent::Text { text } = &mcp_res.content[0];
    let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["ok"], true);
    assert!(text.len() <= MAX_VERIFY_JSON_BYTES);
}

#[tokio::test]
async fn t3_verify_gate_refuses_changes_outside_owned_paths() {
    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());
    std::fs::write(
        repo_dir.path().join("README.md"),
        "# modified out of scope\n",
    )
    .unwrap();

    let err = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        None,
        "127.0.0.1:1",
        None,
        Duration::from_secs(10),
        WorkspaceLimits::default(),
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("outside task owned_paths") && err.contains("README.md"),
        "{err}"
    );
}

#[tokio::test]
async fn t3_task_without_verify_profiles_is_not_a_pass() {
    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());
    let plan = std::fs::read_to_string(repo_dir.path().join(".oxideswarm/plan.toml")).unwrap();
    std::fs::write(
        repo_dir.path().join(".oxideswarm/plan.toml"),
        plan.replace("verify = [\"unit\"]", "verify = []"),
    )
    .unwrap();
    commit_all(repo_dir.path(), "empty verify");

    // No cluster is needed: nothing is run, and nothing may read as verified.
    let (report, json) = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        None,
        "127.0.0.1:1",
        None,
        Duration::from_secs(10),
        WorkspaceLimits::default(),
    )
    .await
    .expect("empty verify list reports instead of erroring");
    assert!(!report.ok, "{json}");
    assert_eq!(report.reason.as_deref(), Some("no_verify_profiles"));
    assert_eq!(report.plan_source, "base");
    assert!(report.cells.is_empty());
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["reason"], "no_verify_profiles");
}

#[tokio::test]
async fn t3_verify_gate_refuses_a_worktree_plan_that_diverges_from_base() {
    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());
    // The agent swaps its own verify command for `true` in the worktree.
    let plan = std::fs::read_to_string(repo_dir.path().join(".oxideswarm/plan.toml")).unwrap();
    std::fs::write(
        repo_dir.path().join(".oxideswarm/plan.toml"),
        plan.replace("[\"sh\", \"src/run_check.sh\"]", "[\"true\"]"),
    )
    .unwrap();
    let err = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        None,
        "127.0.0.1:1",
        None,
        Duration::from_secs(10),
        WorkspaceLimits::default(),
    )
    .await
    .unwrap_err();
    assert!(err.contains("differs between the base plan"), "{err}");
}

#[tokio::test]
async fn t3_verify_gate_fails_on_unresolvable_or_option_like_base() {
    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());
    let victim = repo_dir.path().join("injected.txt");
    for base in [
        "no-such-base".to_string(),
        format!("--output={}", victim.display()),
    ] {
        let err = run_verify_gate(
            repo_dir.path(),
            None,
            "T-1",
            &[],
            Some(&base),
            "127.0.0.1:1",
            None,
            Duration::from_secs(10),
            WorkspaceLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("base ref") || err.contains("cannot resolve"),
            "{err}"
        );
    }
    assert!(!victim.exists());
}

#[cfg(unix)]
fn add_lint_profile(dir: &Path) {
    let plan = std::fs::read_to_string(dir.join(".oxideswarm/plan.toml")).unwrap();
    let plan = plan
        .replace(
            "[[task]]",
            "[profile.lint]\ncommand = [\"sh\", \"src/lint.sh\"]\n\n[[task]]",
        )
        .replace("verify = [\"unit\"]", "verify = [\"unit\", \"lint\"]");
    std::fs::write(dir.join(".oxideswarm/plan.toml"), plan).unwrap();
    std::fs::write(dir.join("src/lint.sh"), "echo lint ok\nexit 0\n").unwrap();
    std::fs::write(dir.join("src/run_check.sh"), "echo ok\nexit 0\n").unwrap();
    commit_all(dir, "two profiles");
}

#[cfg(unix)]
#[tokio::test]
async fn t3_subset_run_is_partial_and_label_names_the_uploaded_tree() {
    let mut cluster = VerifyCluster::new().await;
    cluster.spawn_workspace_worker("ws-worker");
    cluster.wait_for_workers(1).await;
    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());
    add_lint_profile(repo_dir.path());

    // An untracked file inside a new directory: the old `git status --porcelain` hash missed it.
    std::fs::create_dir_all(repo_dir.path().join("src/newdir")).unwrap();
    std::fs::write(repo_dir.path().join("src/newdir/x.txt"), "x\n").unwrap();
    let scan =
        rusty_grid_cli::blobs::scan_workspace_source(repo_dir.path(), WorkspaceLimits::default())
            .unwrap();
    let tree_prefix = scan.manifest_id.to_hex()[..12].to_string();

    let (report, json) = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &["unit".to_string()],
        None,
        &cluster.addr,
        None,
        Duration::from_secs(30),
        WorkspaceLimits::default(),
    )
    .await
    .expect("subset run executes");
    assert!(report.ok, "{json}");
    assert!(report.partial, "{json}");
    assert_eq!(report.skipped_profiles, vec!["lint".to_string()]);
    assert_eq!(report.plan_source, "base");
    assert!(
        report.commit.ends_with(&format!("+dirty-{tree_prefix}")),
        "commit {} vs tree {tree_prefix}",
        report.commit
    );
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["partial"], true);

    // Persisted .oxideswarm/verify/T-1.json must retain `base` and `skipped_profiles`
    // so `oxideswarm plan pr-body` renders skipped profiles and checks staleness against
    // the exact base commit verified (rather than guessing via `git merge-base`).
    let persisted_raw =
        std::fs::read_to_string(repo_dir.path().join(".oxideswarm/verify/T-1.json"))
            .expect("verify record written");
    let persisted: serde_json::Value =
        serde_json::from_str(&persisted_raw).expect("valid verify record JSON");
    assert_eq!(
        persisted["base"].as_str(),
        report.base.as_deref(),
        "persisted verify record must include base commit: {persisted_raw}"
    );
    assert_eq!(
        persisted["skipped_profiles"],
        serde_json::json!(["lint"]),
        "persisted verify record must include skipped_profiles: {persisted_raw}"
    );

    let pr_out = rusty_grid_cli::pr_body::build_plan_pr_body(
        repo_dir.path(),
        &rusty_grid_cli::pr_body::PlanPrBodyOptions {
            task_id: "T-1".to_string(),
            plan_path: None,
            base: None,
            remote: "origin".to_string(),
            record_paths: Vec::new(),
            branch: Some("team/T-1".to_string()),
            summary: None,
            require_fresh: true,
        },
    )
    .expect("pr-body builds from persisted verify record");
    assert!(
        pr_out.markdown.contains("; skipped `lint`"),
        "pr-body partial banner must list skipped profiles from persisted record:\n{}",
        pr_out.markdown
    );
    assert_eq!(
        pr_out.verified_base_commit,
        report.base.clone().unwrap(),
        "pr-body must use persisted base commit"
    );

    // The full run is not partial.
    let (full, _) = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        None,
        &cluster.addr,
        None,
        Duration::from_secs(30),
        WorkspaceLimits::default(),
    )
    .await
    .expect("full run executes");
    assert!(full.ok);
    assert!(!full.partial);
    assert!(full.skipped_profiles.is_empty());
    assert_eq!(full.cells.len(), 2);

    let full_persisted_raw =
        std::fs::read_to_string(repo_dir.path().join(".oxideswarm/verify/T-1.json"))
            .expect("full verify record written");
    let full_persisted: serde_json::Value =
        serde_json::from_str(&full_persisted_raw).expect("valid full verify record JSON");
    assert_eq!(full_persisted["base"].as_str(), full.base.as_deref());
    assert!(
        full_persisted.get("skipped_profiles").is_none(),
        "non-partial persisted record omits empty skipped_profiles: {full_persisted_raw}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn t3_persisted_base_flags_stale_pr_body_even_when_branch_contains_newer_base() {
    let mut cluster = VerifyCluster::new().await;
    cluster.spawn_workspace_worker("ws-worker");
    cluster.wait_for_workers(1).await;
    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());
    std::fs::write(
        repo_dir.path().join("src/run_check.sh"),
        "echo ok\nexit 0\n",
    )
    .unwrap();
    commit_all(repo_dir.path(), "passing base B1");

    // Record base B1, then advance master to B2 (so HEAD == B2 while we verify against --base B1).
    let base_b1 = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo_dir.path())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::fs::write(repo_dir.path().join("src/extra.txt"), "b2\n").unwrap();
    commit_all(repo_dir.path(), "advance master to B2");

    let (report, json) = run_verify_gate(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        Some(&base_b1),
        &cluster.addr,
        None,
        Duration::from_secs(30),
        WorkspaceLimits::default(),
    )
    .await
    .expect("verify against B1 executes");
    assert!(report.ok, "{json}");
    assert_eq!(report.base.as_deref(), Some(&base_b1[..12]));

    // HEAD is already B2, so `git merge-base HEAD master` == B2; only the persisted `base` (B1)
    // lets `plan pr-body` detect that the verify record is STALE against current master (B2).
    let pr_out = rusty_grid_cli::pr_body::build_plan_pr_body(
        repo_dir.path(),
        &rusty_grid_cli::pr_body::PlanPrBodyOptions {
            task_id: "T-1".to_string(),
            plan_path: None,
            base: None,
            remote: "origin".to_string(),
            record_paths: Vec::new(),
            branch: Some("team/T-1".to_string()),
            summary: None,
            require_fresh: true,
        },
    )
    .expect("pr-body builds");
    assert!(
        pr_out.stale && pr_out.status == "STALE",
        "expected STALE when verified against B1 ({}) while master is B2: {pr_out:?}",
        &base_b1[..12]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn t3_cancelled_run_stops_instead_of_reporting() {
    let mut cluster = VerifyCluster::new().await;
    cluster.spawn_workspace_worker("ws-worker");
    cluster.wait_for_workers(1).await;
    let repo_dir = tempfile::tempdir().expect("repo dir");
    init_test_repo(repo_dir.path());
    let (tx, rx) = watch::channel(false);
    tx.send(true).unwrap();
    let err = rusty_grid_cli::verify_gate::run_verify_gate_cancellable(
        repo_dir.path(),
        None,
        "T-1",
        &[],
        None,
        &cluster.addr,
        None,
        Duration::from_secs(30),
        WorkspaceLimits::default(),
        Some(rx),
    )
    .await
    .unwrap_err();
    assert!(err.contains("cancelled"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn t3_verify_two_profiles_single_slot_uses_wait_budget_not_single_task_timeout() {
    let mut cluster = VerifyCluster::new().await;
    cluster.spawn_workspace_worker_with_cores("ws-single-slot", 1);
    cluster.wait_for_workers(1).await;

    let repo_dir = tempfile::tempdir().expect("repo dir");
    let dir = repo_dir.path();
    assert!(git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["init", "-b", "master"])
        .output()
        .unwrap()
        .status
        .success());
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["config", "user.email", "test@example.com"])
        .output()
        .unwrap();
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["config", "user.name", "Test"])
        .output()
        .unwrap();

    std::fs::create_dir_all(dir.join(".oxideswarm")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join(".oxideswarm/plan.toml"),
        r#"[project]
base = "master"

[profile.first]
command = ["sh", "-c", "sleep 3; echo first-ok"]

[profile.second]
command = ["sh", "-c", "sleep 3; echo second-ok"]

[[task]]
id = "T-WAIT"
title = "Queued two-profile verify"
status = "open"
owned_paths = ["src/**"]
verify = ["first", "second"]
"#,
    )
    .unwrap();
    std::fs::write(dir.join("README.md"), "# wait budget test\n").unwrap();
    commit_all(dir, "initial");

    // Per-task timeout is 5s, so each 3s profile succeeds individually, but queued back-to-back
    // on one slot they take ~6s total and exceed a single-task whole-run deadline.
    let (report, compact_json) = run_verify_gate(
        dir,
        None,
        "T-WAIT",
        &[],
        None,
        &cluster.addr,
        None,
        Duration::from_secs(5),
        WorkspaceLimits::default(),
    )
    .await
    .expect("verify gate executes");

    assert!(
        report.ok,
        "both profiles should pass within whole-run wait budget: {compact_json}"
    );
    assert_eq!(report.cells.len(), 2, "{compact_json}");
    assert!(
        report.cells.iter().all(|c| c.exit == 0),
        "all cells must exit 0: {compact_json}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn t3_verify_explicit_wait_secs_bounds_run_and_persists_record() {
    use rusty_grid_cli::verify_gate::{run_verify_gate_with_options, VerifyGateOptions};

    let mut cluster = VerifyCluster::new().await;
    cluster.spawn_workspace_worker_with_cores("ws-wait-bound", 1);
    cluster.wait_for_workers(1).await;

    let repo_dir = tempfile::tempdir().expect("repo dir");
    let dir = repo_dir.path();
    assert!(git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["init", "-b", "master"])
        .output()
        .unwrap()
        .status
        .success());
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["config", "user.email", "test@example.com"])
        .output()
        .unwrap();
    git_cmd()
        .arg("-C")
        .arg(dir)
        .args(["config", "user.name", "Test"])
        .output()
        .unwrap();

    std::fs::create_dir_all(dir.join(".oxideswarm")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join(".oxideswarm/plan.toml"),
        r#"[project]
base = "master"

[profile.slow]
command = ["sh", "-c", "sleep 6; echo slow-ok"]

[[task]]
id = "T-WAIT-CAP"
title = "Explicit wait_secs cap"
status = "open"
owned_paths = ["src/**"]
verify = ["slow"]
"#,
    )
    .unwrap();
    std::fs::write(dir.join("README.md"), "# explicit wait cap test\n").unwrap();
    commit_all(dir, "initial");

    // Explicit wait_secs (2s) is shorter than per-task timeout (10s) and command sleep (6s).
    let (report, compact_json) = run_verify_gate_with_options(
        dir,
        None,
        "T-WAIT-CAP",
        &[],
        None,
        &cluster.addr,
        None,
        Duration::from_secs(10),
        WorkspaceLimits::default(),
        VerifyGateOptions {
            wait_secs: Some(2),
            ..Default::default()
        },
    )
    .await
    .expect("verify gate executes and returns fail-closed report");

    assert!(
        !report.ok,
        "explicit wait_secs should fail closed: {compact_json}"
    );
    assert_eq!(report.cells.len(), 1, "{compact_json}");
    assert_ne!(report.cells[0].exit, 0, "{compact_json}");
    assert!(
        dir.join(VERIFY_RECORD_REL_DIR)
            .join("T-WAIT-CAP.json")
            .is_file(),
        "verify record must be persisted on wait_secs timeout"
    );
}
