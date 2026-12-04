//! Hostile-input, size-cap, git-ref and base-branch tests for the shared plan (design 0111 D1, D1.1,
//! D2; review of pull request 475).

use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use chrono::Utc;

use super::*;

fn chain_plan(tasks: usize) -> String {
    let mut s = String::from("[project]\nbase = \"master\"\n");
    for i in 0..tasks {
        let _ = write!(
            s,
            "\n[[task]]\nid = \"t{i}\"\ntitle = \"T\"\nstatus = \"open\"\n"
        );
        if i > 0 {
            let _ = writeln!(s, "depends_on = [\"t{}\"]", i - 1);
        }
    }
    s
}

fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn ten_thousand_task_chain_is_refused_by_the_size_cap() {
    let text = chain_plan(10_000);
    assert!(text.len() > MAX_PLAN_BYTES);
    let err = parse_plan(&text).expect_err("oversize plan must be refused");
    assert!(err.contains("256 KiB"), "{err}");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plan.toml");
    std::fs::write(&path, &text).unwrap();
    let err = load_plan(&path).expect_err("oversize file must be refused");
    assert!(err.contains("256 KiB"), "{err}");
}

#[test]
fn more_than_the_task_cap_is_a_diagnostic_not_a_crash() {
    let plan = parse_plan(&chain_plan(MAX_PLAN_TASKS + 1)).expect("fits the byte cap");
    let diags = validate_plan(&plan);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].kind, PlanDiagnosticKind::PlanTooLarge);
    assert!(diags[0].message.contains("200"), "{}", diags[0].message);
}

#[test]
fn task_cap_chain_is_checked_without_recursion_on_a_small_stack() {
    let plan = parse_plan(&chain_plan(MAX_PLAN_TASKS)).expect("within caps");
    let handle = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut plan = plan;
            let clean = validate_plan(&plan);
            // Close the chain into one cycle: t0 depends on the last task.
            plan.tasks[0].depends_on = vec![format!("t{}", MAX_PLAN_TASKS - 1)];
            (clean, validate_plan(&plan))
        })
        .unwrap();
    let (clean, cyclic) = handle.join().expect("no stack overflow");
    assert!(clean.is_empty(), "{clean:?}");
    assert_eq!(
        cyclic
            .iter()
            .filter(|d| d.kind == PlanDiagnosticKind::DependencyCycle)
            .count(),
        1,
        "{cyclic:?}"
    );
}

#[test]
fn dependency_ordered_tasks_may_share_paths_but_unordered_ones_may_not() {
    let src = r#"
[project]
base = "master"
[[task]]
id = "a"
title = "A"
status = "open"
owned_paths = ["docs/x.md"]
[[task]]
id = "b"
title = "B"
status = "open"
depends_on = ["c"]
owned_paths = ["docs/x.md"]
[[task]]
id = "c"
title = "C"
status = "open"
depends_on = ["a"]
owned_paths = ["src/c.rs"]
[[task]]
id = "d"
title = "D"
status = "open"
owned_paths = ["docs/x.md"]
"#;
    let diags = validate_plan(&parse_plan(src).unwrap());
    let overlaps: Vec<_> = diags
        .iter()
        .filter(|d| d.kind == PlanDiagnosticKind::OverlappingOwnedPaths)
        .map(|d| d.message.as_str())
        .collect();
    // a-b is ordered through c, a-d / b-d are not.
    assert_eq!(overlaps.len(), 2, "{overlaps:?}");
    assert!(overlaps.iter().all(|m| m.contains("'d'")), "{overlaps:?}");
}

#[test]
fn load_plan_refuses_symlink_directory_and_oversize_file() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.toml");
    std::fs::write(&real, "[project]\nbase = \"master\"\n").unwrap();
    assert!(load_plan(&real).is_ok());

    let big = dir.path().join("big.toml");
    std::fs::write(&big, vec![b'#'; MAX_PLAN_BYTES + 1]).unwrap();
    let err = load_plan_typed(&big).expect_err("oversize");
    assert_eq!(err.kind, PlanDiagnosticKind::PlanTooLarge);

    let err = load_plan_typed(dir.path()).expect_err("directory");
    assert_eq!(err.kind, PlanDiagnosticKind::PlanUnreadable);

    let missing = load_plan_typed(&dir.path().join("none.toml")).expect_err("missing");
    assert_eq!(missing.kind, PlanDiagnosticKind::PlanUnreadable);

    let bad = dir.path().join("bad.toml");
    std::fs::write(&bad, "not = [toml").unwrap();
    let err = load_plan_typed(&bad).expect_err("bad toml");
    assert_eq!(err.kind, PlanDiagnosticKind::PlanInvalidToml);

    #[cfg(unix)]
    {
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = load_plan_typed(&link).expect_err("symlink");
        assert_eq!(err.kind, PlanDiagnosticKind::PlanUnreadable);
        assert!(err.message.contains("symbolic link"), "{}", err.message);
    }
}

#[cfg(unix)]
#[test]
fn load_plan_refuses_a_fifo_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("plan.toml");
    let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(status.success(), "mkfifo failed");
    let err = load_plan_typed(&fifo).expect_err("fifo");
    assert_eq!(err.kind, PlanDiagnosticKind::PlanUnreadable);
    assert!(
        err.message.contains("not a regular file"),
        "{}",
        err.message
    );
}

#[test]
fn default_plan_that_is_a_symlink_is_refused_by_snapshot() {
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.toml");
        std::fs::write(&outside, "[project]\nbase = \"master\"\n").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".oxideswarm")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join(DEFAULT_PLAN_PATH)).unwrap();
        let err = build_snapshot(&repo, None, None, Utc::now()).expect_err("symlinked plan");
        assert!(err.contains("symbolic link"), "{err}");
    }
}

#[test]
fn task_ids_must_be_valid_git_ref_components_and_unique_ignoring_case() {
    for bad in ["a..b", "x.lock", "x.", "..", "a.b.", "v1.lock"] {
        assert!(validate_task_id(bad).is_err(), "{bad} must be refused");
    }
    for good in ["T-12", "a.b", "x_lock", "lock", "a.locked", "v1.2"] {
        assert!(validate_task_id(good).is_ok(), "{good} must be accepted");
    }

    let src = r#"
[project]
base = "master"
[[task]]
id = "Team-1"
title = "A"
status = "open"
[[task]]
id = "team-1"
title = "B"
status = "open"
"#;
    let diags = validate_plan(&parse_plan(src).unwrap());
    assert!(
        diags
            .iter()
            .any(|d| d.kind == PlanDiagnosticKind::DuplicateTaskId
                && d.message.contains("differ only by ASCII case")),
        "{diags:?}"
    );
}

#[test]
fn snapshot_bounds_every_free_text_field_and_the_task_count() {
    let huge = "x".repeat(5_000);
    let mut src = String::from("[project]\nbase = \"master\"\n");
    for i in 0..(MAX_PLAN_TASKS + 20) {
        let _ = write!(
            src,
            "\n[[task]]\nid = \"t{i}\"\ntitle = \"{}\"\nstatus = \"open\"\n",
            if i == 0 { huge.as_str() } else { "T" }
        );
    }
    // The byte cap would refuse this many long tasks only if they were long; keep it within.
    assert!(src.len() < MAX_PLAN_BYTES);
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".oxideswarm")).unwrap();
    std::fs::write(dir.path().join(DEFAULT_PLAN_PATH), &src).unwrap();
    let snap = build_snapshot(dir.path(), None, None, Utc::now()).unwrap();
    assert_eq!(snap.tasks.len(), MAX_PLAN_TASKS);
    for t in &snap.tasks {
        assert!(t.summary.chars().count() <= MAX_SNAPSHOT_FIELD_CHARS);
        assert!(t.id.chars().count() <= MAX_SNAPSHOT_FIELD_CHARS);
    }
    assert!(snap.tasks[0].summary.ends_with("..."));
}

#[test]
fn lease_fields_are_bounded() {
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path();
    git_in(repo, &["init", "-b", "master"]);
    std::fs::create_dir_all(repo.join(".oxideswarm")).unwrap();
    std::fs::write(
        repo.join(DEFAULT_PLAN_PATH),
        "[project]\nbase = \"master\"\n\n[[task]]\nid = \"T-1\"\ntitle = \"One\"\nstatus = \"open\"\n",
    )
    .unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", "plan"]);
    let tree = git_in(repo, &["rev-parse", "HEAD^{tree}"]);
    let lease = toml::to_string(&LeaseRecord {
        task_id: "T-1".into(),
        holder: "h".repeat(3_000),
        person: Some("p".repeat(3_000)),
        branch: None,
        owned_paths: vec!["a".repeat(3_000); 200],
        expires_at: "2099-01-01T00:00:00Z".into(),
        blocked: false,
        verify_attempts: 1,
        verify_failures: 1,
        last_failure: Some("f".repeat(3_000)),
        last_fingerprint: None,
    })
    .unwrap();
    // 200 paths of 3000 bytes exceed the lease body cap, so use fewer for the bounded case.
    assert!(lease.len() > MAX_LEASE_BODY_BYTES);
    let lease = toml::to_string(&LeaseRecord {
        task_id: "T-1".into(),
        holder: "h".repeat(3_000),
        person: Some("p".repeat(3_000)),
        branch: None,
        owned_paths: vec!["a".repeat(100); 60],
        expires_at: "2099-01-01T00:00:00Z".into(),
        blocked: false,
        verify_attempts: 1,
        verify_failures: 1,
        last_failure: Some("f".repeat(3_000)),
        last_fingerprint: None,
    })
    .unwrap();
    assert!(lease.len() <= MAX_LEASE_BODY_BYTES, "{}", lease.len());
    let c = git_in(repo, &["commit-tree", &tree, "-m", &lease]);
    git_in(repo, &["update-ref", "refs/oxideswarm/lease/T-1", &c]);

    let snap = build_snapshot(repo, None, None, Utc::now()).unwrap();
    assert_eq!(snap.active_leases.len(), 1);
    let l = &snap.active_leases[0];
    assert!(l.holder.chars().count() <= MAX_SNAPSHOT_FIELD_CHARS);
    assert!(l.person.as_ref().unwrap().chars().count() <= MAX_SNAPSHOT_FIELD_CHARS);
    assert!(l.last_failure.as_ref().unwrap().chars().count() <= MAX_SNAPSHOT_FIELD_CHARS);
    assert_eq!(l.owned_paths.len(), MAX_SNAPSHOT_LEASE_PATHS);
    assert!(snap.tasks[0].summary.chars().count() <= MAX_SNAPSHOT_FIELD_CHARS);
}

#[test]
fn snapshot_prefers_the_plan_on_the_base_branch_over_the_working_tree() {
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path();
    git_in(repo, &["init", "-b", "master"]);
    std::fs::create_dir_all(repo.join(".oxideswarm")).unwrap();
    let plan = |id: &str| {
        format!(
            "[project]\nbase = \"master\"\n\n[[task]]\nid = \"{id}\"\ntitle = \"Task {id}\"\nstatus = \"open\"\n"
        )
    };
    std::fs::write(repo.join(DEFAULT_PLAN_PATH), plan("BASE-1")).unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", "plan"]);
    // An uncommitted edit in the working tree must not win over the base branch.
    std::fs::write(repo.join(DEFAULT_PLAN_PATH), plan("WORK-1")).unwrap();

    let snap = build_snapshot(repo, None, None, Utc::now()).unwrap();
    assert!(snap.text.contains("BASE-1"), "{}", snap.text);
    assert!(!snap.text.contains("WORK-1"), "{}", snap.text);
    assert!(
        snap.plan_source.starts_with("base master:"),
        "{}",
        snap.plan_source
    );
}

#[test]
fn snapshot_falls_back_to_the_working_tree_when_the_base_has_no_plan() {
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path();
    git_in(repo, &["init", "-b", "master"]);
    std::fs::write(repo.join("README.md"), "x\n").unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", "no plan yet"]);
    std::fs::create_dir_all(repo.join(".oxideswarm")).unwrap();
    std::fs::write(
        repo.join(DEFAULT_PLAN_PATH),
        "[project]\nbase = \"master\"\n\n[[task]]\nid = \"WORK-1\"\ntitle = \"W\"\nstatus = \"open\"\n",
    )
    .unwrap();
    let snap = build_snapshot(repo, None, None, Utc::now()).unwrap();
    assert!(snap.text.contains("WORK-1"), "{}", snap.text);
    assert!(
        snap.plan_source.starts_with("working tree "),
        "{}",
        snap.plan_source
    );
}

#[test]
fn base_names_that_look_like_options_are_never_passed_to_git() {
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path();
    git_in(repo, &["init", "-b", "master"]);
    assert!(resolve_strict_base_ref(repo, "--output=/tmp/x").is_none());
    assert!(resolve_strict_base_ref(repo, "-h").is_none());
}

#[test]
fn find_repo_root_walks_up_to_the_git_directory_or_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let deep = root.join("a/b/c");
    std::fs::create_dir_all(&deep).unwrap();
    assert_eq!(find_repo_root(&deep), None);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    assert_eq!(find_repo_root(&deep), Some(root.clone()));
    // A linked worktree has a `.git` file.
    let wt = dir.path().join("wt");
    std::fs::create_dir_all(wt.join("sub")).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: elsewhere\n").unwrap();
    assert_eq!(find_repo_root(&wt.join("sub")), Some(wt));
}
