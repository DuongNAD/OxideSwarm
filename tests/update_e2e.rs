//! Offline end-to-end tests for `oxideswarm update` (`UPD-1`, `design 0118`).
//!
//! Every test points `OXIDESWARM_UPDATE_BASE_URL` at an in-process loopback [`FakeReleaseServer`]
//! with an ephemeral ed25519 keypair; no test ever contacts real GitHub.

use rusty_grid_cli::update::test_server::{
    fake_unix_binary_bytes, FakeReleaseConfig, FakeReleaseServer, FaultMode,
};
use rusty_grid_cli::update::{
    run_update_with_options, UpdateArgs, UpdateOptions, UPDATE_AVAILABLE_EXIT_CODE,
    UPDATE_NETWORK_ERROR_EXIT_CODE, UPDATE_VERIFY_ERROR_EXIT_CODE,
};

fn base_args() -> UpdateArgs {
    UpdateArgs {
        check: false,
        version: None,
        yes: true,
        rollback: false,
        no_restart: true,
        json: true,
    }
}

#[tokio::test]
async fn update_check_reports_available_exit_10_and_up_to_date_exit_0() {
    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "9.9.9",
        fake_unix_binary_bytes("9.9.9"),
    ))
    .await;

    let mut args = base_args();
    args.check = true;
    let (report, code) = run_update_with_options(UpdateOptions {
        args: args.clone(),
        current_version: "0.4.8".into(),
        current_exe: None,
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("check should succeed");
    assert_eq!(code, UPDATE_AVAILABLE_EXIT_CODE);
    assert!(report.update_available);
    assert_eq!(report.target_version.as_deref(), Some("9.9.9"));

    let (report_same, code_same) = run_update_with_options(UpdateOptions {
        args,
        current_version: "9.9.9".into(),
        current_exe: None,
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("equal-version check should succeed");
    assert_eq!(code_same, 0);
    assert!(!report_same.update_available);
}

#[tokio::test]
async fn update_refuses_downgrade_even_with_explicit_version() {
    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "0.4.7",
        fake_unix_binary_bytes("0.4.7"),
    ))
    .await;

    let mut args = base_args();
    args.version = Some("0.4.7".into());
    let err = run_update_with_options(UpdateOptions {
        args,
        current_version: "0.4.8".into(),
        current_exe: None,
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect_err("downgrade must be refused");
    assert_eq!(err.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
}

#[tokio::test]
async fn update_refuses_tampered_signature_missing_signature_and_hash_mismatch() {
    for fault in [
        FaultMode::TamperedSignature,
        FaultMode::MissingSignature,
        FaultMode::TamperedArchiveHash,
    ] {
        let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
        cfg.fault = fault.clone();
        let srv = FakeReleaseServer::start(cfg).await;

        let err = run_update_with_options(UpdateOptions {
            args: base_args(),
            current_version: "0.4.8".into(),
            current_exe: None,
            base_url_override: Some(srv.base_url()),
            pubkey_override: Some(srv.pubkey()),
        })
        .await
        .expect_err(&format!("fault {fault:?} must fail closed"));
        assert_eq!(
            err.exit_code(),
            UPDATE_VERIFY_ERROR_EXIT_CODE,
            "fault {fault:?} returned unexpected exit code: {err}"
        );
    }
}

#[tokio::test]
async fn update_refuses_cross_host_redirect_and_oversized_asset() {
    for fault in [
        FaultMode::CrossHostRedirect {
            target_url: "https://evil.example.invalid/oxideswarm.tar.gz".into(),
        },
        FaultMode::OversizedAsset,
    ] {
        let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
        cfg.fault = fault.clone();
        let srv = FakeReleaseServer::start(cfg).await;

        let err = run_update_with_options(UpdateOptions {
            args: base_args(),
            current_version: "0.4.8".into(),
            current_exe: None,
            base_url_override: Some(srv.base_url()),
            pubkey_override: Some(srv.pubkey()),
        })
        .await
        .expect_err(&format!("fault {fault:?} must fail closed"));
        assert_eq!(
            err.exit_code(),
            UPDATE_VERIFY_ERROR_EXIT_CODE,
            "fault {fault:?}: {err}"
        );
    }
}

#[tokio::test]
async fn update_returns_exit_20_on_http_500_network_error() {
    let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
    cfg.fault = FaultMode::Http500;
    let srv = FakeReleaseServer::start(cfg).await;

    let mut args = base_args();
    args.check = true;
    let err = run_update_with_options(UpdateOptions {
        args,
        current_version: "0.4.8".into(),
        current_exe: None,
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect_err("HTTP 500 must fail as network error");
    assert_eq!(err.exit_code(), UPDATE_NETWORK_ERROR_EXIT_CODE);
}

#[tokio::test]
async fn update_refuses_unconfigured_placeholder_public_key() {
    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "9.9.9",
        fake_unix_binary_bytes("9.9.9"),
    ))
    .await;

    let err = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: None,
        base_url_override: Some(srv.base_url()),
        pubkey_override: None,
    })
    .await
    .expect_err("all-zero placeholder pubkey must fail closed");
    assert_eq!(err.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
}

#[tokio::test]
async fn update_refuses_archive_path_traversal_and_symlinks() {
    for fault in [FaultMode::ArchivePathTraversal, FaultMode::ArchiveSymlink] {
        let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
        cfg.fault = fault.clone();
        let srv = FakeReleaseServer::start(cfg).await;

        let err = run_update_with_options(UpdateOptions {
            args: base_args(),
            current_version: "0.4.8".into(),
            current_exe: None,
            base_url_override: Some(srv.base_url()),
            pubkey_override: Some(srv.pubkey()),
        })
        .await
        .expect_err(&format!("unsafe archive {fault:?} must be refused"));
        assert_eq!(
            err.exit_code(),
            UPDATE_VERIFY_ERROR_EXIT_CODE,
            "fault {fault:?}: {err}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn update_unix_applies_verified_swap_and_rolls_back_cleanly() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let exe_path = dir.path().join("oxideswarm");
    let old_bytes = fake_unix_binary_bytes("0.4.8");
    std::fs::write(&exe_path, &old_bytes).expect("write fake old binary");
    std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod old binary");

    let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
    cfg.fault = FaultMode::SameHostRedirect;
    cfg.hex_signature = true;
    let srv = FakeReleaseServer::start(cfg).await;

    let (report, code) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("happy-path update should succeed");
    assert_eq!(code, 0);
    assert_eq!(report.action, "updated");

    let prev_path = dir.path().join("oxideswarm.previous");
    assert!(prev_path.exists(), ".previous backup must exist");
    assert_eq!(std::fs::read(&prev_path).unwrap(), old_bytes);
    let out_new = std::process::Command::new(&exe_path)
        .arg("--version")
        .output()
        .expect("run updated binary");
    assert!(String::from_utf8_lossy(&out_new.stdout).contains("9.9.9"));

    // Now test --rollback restores the exact old binary.
    let mut rb_args = base_args();
    rb_args.rollback = true;
    let (rb_report, rb_code) = run_update_with_options(UpdateOptions {
        args: rb_args,
        current_version: "9.9.9".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: None,
        pubkey_override: None,
    })
    .await
    .expect("rollback should succeed");
    assert_eq!(rb_code, 0);
    assert_eq!(rb_report.action, "rolled_back");

    let out_rb = std::process::Command::new(&exe_path)
        .arg("--version")
        .output()
        .expect("run rolled-back binary");
    assert!(String::from_utf8_lossy(&out_rb.stdout).contains("0.4.8"));
}

#[cfg(unix)]
#[tokio::test]
async fn update_unix_refuses_symlink_exe_and_previous_backup() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().expect("tempdir");
    let real_bin = dir.path().join("real-oxideswarm");
    let link_bin = dir.path().join("oxideswarm-link");
    std::fs::write(&real_bin, fake_unix_binary_bytes("0.4.8")).unwrap();
    std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&real_bin, &link_bin).unwrap();

    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "9.9.9",
        fake_unix_binary_bytes("9.9.9"),
    ))
    .await;

    let err = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(link_bin),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect_err("symlink current_exe must be refused");
    assert_eq!(err.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);

    // Regular current_exe with a symlinked `.previous` must also fail closed.
    let prev_link = dir.path().join("real-oxideswarm.previous");
    symlink(dir.path().join("nonexistent-target"), &prev_link).unwrap();
    let err_prev = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(real_bin),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect_err("symlink .previous backup must be refused");
    assert_eq!(err_prev.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
}

#[tokio::test]
async fn update_cli_binary_check_and_non_interactive_guards() {
    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "9.9.9",
        fake_unix_binary_bytes("9.9.9"),
    ))
    .await;

    let home = tempfile::tempdir().expect("temp home");
    let bin = env!("CARGO_BIN_EXE_oxideswarm");

    // `oxideswarm update --check --json` against loopback fake server must exit 10.
    let out = tokio::process::Command::new(bin)
        .args(["update", "--check", "--json"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("OXIDESWARM_HOME", home.path().join(".oxideswarm"))
        .env("OXIDESWARM_UPDATE_BASE_URL", srv.base_url())
        .env("OXIDESWARM_UPDATE_TEST_PUBKEY", srv.pubkey_hex())
        .output()
        .await
        .expect("run oxideswarm update --check");
    assert_eq!(
        out.status.code(),
        Some(i32::from(UPDATE_AVAILABLE_EXIT_CODE)),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON report");
    assert_eq!(parsed["update_available"], true);
    assert_eq!(parsed["target_version"], "9.9.9");

    // Without `--yes` on non-interactive stdin, `oxideswarm update` refuses with exit 1.
    let out_no_yes = tokio::process::Command::new(bin)
        .args(["update", "--json"])
        .stdin(std::process::Stdio::null())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("OXIDESWARM_HOME", home.path().join(".oxideswarm"))
        .env("OXIDESWARM_UPDATE_BASE_URL", srv.base_url())
        .env("OXIDESWARM_UPDATE_TEST_PUBKEY", srv.pubkey_hex())
        .output()
        .await
        .expect("run oxideswarm update without --yes");
    assert_eq!(out_no_yes.status.code(), Some(1));
}
