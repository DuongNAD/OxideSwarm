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
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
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
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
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
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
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
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
async fn update_refuses_untrusted_signer_under_compiled_key_and_zero_override() {
    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "9.9.9",
        fake_unix_binary_bytes("9.9.9"),
    ))
    .await;

    // Without a loopback test pubkey override, the compiled-in production release key must reject
    // a signature produced by the ephemeral test server keypair.
    let err = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: None,
        base_url_override: Some(srv.base_url()),
        pubkey_override: None,
    })
    .await
    .expect_err("compiled production pubkey must reject untrusted test-server signature");
    assert_eq!(err.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);

    // Explicit all-zero key override must also fail closed.
    let zero_err = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: None,
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some([0u8; 32]),
    })
    .await
    .expect_err("all-zero pubkey override must fail closed");
    assert_eq!(zero_err.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
}

#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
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

/// Retries an operation on transient Linux `ETXTBSY` (`ExecutableFileBusy`) errors that occur
/// when a parallel test thread `fork()`s while another thread is closing a writable fd to a
/// freshly written fake shell binary (TEST-117). Non-`ExecutableFileBusy` errors return immediately.
#[cfg(unix)]
fn retry_on_executable_file_busy<T>(
    max_attempts: usize,
    delay: std::time::Duration,
    mut op: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match op() {
            Ok(v) => return Ok(v),
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < max_attempts =>
            {
                std::thread::sleep(delay);
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(unix)]
fn run_unix_version(exe_path: &std::path::Path, context: &str) -> std::process::Output {
    retry_on_executable_file_busy(20, std::time::Duration::from_millis(25), || {
        std::process::Command::new(exe_path)
            .arg("--version")
            .output()
    })
    .expect(context)
}

#[cfg(unix)]
#[test]
fn retry_on_executable_file_busy_retries_etxtbsy_and_propagates_other_errors() {
    let mut attempts = 0usize;
    let val = retry_on_executable_file_busy(5, std::time::Duration::ZERO, || {
        attempts += 1;
        if attempts < 3 {
            Err(std::io::Error::new(
                std::io::ErrorKind::ExecutableFileBusy,
                "Text file busy",
            ))
        } else {
            Ok("ok")
        }
    })
    .expect("third attempt should succeed");
    assert_eq!(val, "ok");
    assert_eq!(attempts, 3);

    let mut other_attempts = 0usize;
    let err = retry_on_executable_file_busy::<()>(5, std::time::Duration::ZERO, || {
        other_attempts += 1;
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
    })
    .expect_err("non-ETXTBSY errors must not retry");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(other_attempts, 1);

    let mut exhausted = 0usize;
    let err2 = retry_on_executable_file_busy::<()>(3, std::time::Duration::ZERO, || {
        exhausted += 1;
        Err(std::io::Error::new(
            std::io::ErrorKind::ExecutableFileBusy,
            "still busy",
        ))
    })
    .expect_err("persistent ETXTBSY must fail after max_attempts");
    assert_eq!(err2.kind(), std::io::ErrorKind::ExecutableFileBusy);
    assert_eq!(exhausted, 3);
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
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
    let out_new = run_unix_version(&exe_path, "run updated binary");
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

    let out_rb = run_unix_version(&exe_path, "run rolled-back binary");
    assert!(String::from_utf8_lossy(&out_rb.stdout).contains("0.4.8"));
}

/// An install holds `oxideswarm`, `rusty-grid` and `ox-mode`; an update must not leave one behind.
#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
async fn update_unix_also_replaces_the_programs_beside_it() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = |name: &str| dir.path().join(name);
    let install = |name: &str| {
        std::fs::write(path(name), fake_unix_binary_bytes("0.4.8")).unwrap();
        std::fs::set_permissions(path(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let is_version = |name: &str, version: &str| {
        std::fs::read(path(name)).unwrap() == fake_unix_binary_bytes(version)
    };
    let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
    cfg.extra_programs = ["rusty-grid", "ox-mode"]
        .map(|name| (name.to_string(), fake_unix_binary_bytes("9.9.9")))
        .to_vec();
    let srv = FakeReleaseServer::start(cfg).await;
    let run = |exe: std::path::PathBuf, rollback: bool| {
        let mut args = base_args();
        args.rollback = rollback;
        run_update_with_options(UpdateOptions {
            args,
            current_version: "0.4.8".into(),
            current_exe: Some(exe),
            base_url_override: Some(srv.base_url()),
            pubkey_override: Some(srv.pubkey()),
        })
    };

    // `ox-mode` is not installed here, so the update does not add it.
    install("oxideswarm");
    install("rusty-grid");
    let (report, _) = run(path("oxideswarm"), false).await.expect("update");
    assert!(is_version("oxideswarm", "9.9.9"));
    assert!(is_version("rusty-grid", "9.9.9"));
    assert!(is_version("rusty-grid.previous", "0.4.8"));
    assert!(!path("ox-mode").exists());
    assert!(
        report.message.contains("Also updated: rusty-grid."),
        "{}",
        report.message
    );

    let (report, _) = run(path("oxideswarm"), true).await.expect("rollback");
    assert!(is_version("oxideswarm", "0.4.8"));
    assert!(is_version("rusty-grid", "0.4.8"));
    assert!(
        report.message.contains("Also rolled back: rusty-grid."),
        "{}",
        report.message
    );

    // `rusty-grid` was not replaced by the last update, so its backup is older than the main one.
    install("oxideswarm");
    install("rusty-grid");
    std::fs::write(path("rusty-grid.previous"), fake_unix_binary_bytes("0.4.7")).unwrap();
    std::fs::write(path("oxideswarm.previous"), fake_unix_binary_bytes("0.4.6")).unwrap();
    let (report, _) = run(path("oxideswarm"), true).await.expect("rollback");
    assert!(is_version("oxideswarm", "0.4.6"));
    assert!(is_version("rusty-grid", "0.4.8"));
    assert!(
        report
            .message
            .contains("Not rolled back: rusty-grid (no backup of the same version)."),
        "{}",
        report.message
    );
    install("oxideswarm");

    // The alias updates `oxideswarm` as well. A linked `ox-mode` is left alone.
    symlink(path("oxideswarm"), path("ox-mode")).unwrap();
    run(path("rusty-grid"), false).await.expect("alias update");
    assert!(is_version("rusty-grid", "9.9.9"));
    assert!(is_version("oxideswarm", "9.9.9"));
    assert!(path("ox-mode").is_symlink());

    // The program is current, but `rusty-grid` was left behind by an older updater.
    install("rusty-grid");
    let mut args = base_args();
    args.rollback = false;
    let (report, _) = run_update_with_options(UpdateOptions {
        args,
        current_version: "9.9.9".into(),
        current_exe: Some(path("oxideswarm")),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("up to date");
    assert_eq!(report.action, "up_to_date");
    assert!(
        report.message.contains("beside it: rusty-grid 0.4.8."),
        "{}",
        report.message
    );

    // The main program cannot be replaced (its backup is a link): the others go back too.
    install("oxideswarm");
    install("rusty-grid");
    std::fs::remove_file(path("oxideswarm.previous")).unwrap();
    symlink(path("nowhere"), path("oxideswarm.previous")).unwrap();
    run(path("oxideswarm"), false).await.expect_err("refused");
    assert!(is_version("oxideswarm", "0.4.8"));
    assert!(is_version("rusty-grid", "0.4.8"));
}

/// BUG-180 (JU14): an installed `0.5.1` (`rusty-grid 0.5.1` output) updates cleanly to a release
/// whose `oxideswarm` prints `oxideswarm <ver>` and `rusty-grid` prints `rusty-grid <ver>`, and
/// rollback works in both directions.
#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
async fn bug180_update_from_051_accepts_oxideswarm_version_text_and_rolls_back() {
    use std::os::unix::fs::PermissionsExt;

    let fake_named = |program: &str, version: &str| -> Vec<u8> {
        format!("#!/bin/sh\necho \"{program} {version}\"\n").into_bytes()
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let path = |name: &str| dir.path().join(name);
    for name in ["oxideswarm", "rusty-grid"] {
        // Both binaries in 0.5.1 printed `rusty-grid 0.5.1`.
        std::fs::write(path(name), fake_named("rusty-grid", "0.5.1")).unwrap();
        std::fs::set_permissions(path(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_named("oxideswarm", "9.9.9"));
    cfg.extra_programs = vec![("rusty-grid".to_string(), fake_named("rusty-grid", "9.9.9"))];
    let srv = FakeReleaseServer::start(cfg).await;

    // 1. Update installed 0.5.1 (`rusty-grid 0.5.1`) to 9.9.9 (`oxideswarm 9.9.9` + `rusty-grid 9.9.9`).
    let (report, _) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.5.1".into(),
        current_exe: Some(path("oxideswarm")),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("0.5.1 -> oxideswarm 9.9.9 update must succeed");
    assert_eq!(report.action, "updated");
    assert!(
        report.message.contains("Also updated: rusty-grid."),
        "{}",
        report.message
    );
    let ox_out = run_unix_version(&path("oxideswarm"), "run updated oxideswarm");
    assert_eq!(
        String::from_utf8_lossy(&ox_out.stdout).trim(),
        "oxideswarm 9.9.9"
    );
    let rg_out = run_unix_version(&path("rusty-grid"), "run updated rusty-grid");
    assert_eq!(
        String::from_utf8_lossy(&rg_out.stdout).trim(),
        "rusty-grid 9.9.9"
    );

    // 2. Roll back from 9.9.9 (`oxideswarm 9.9.9`) to 0.5.1 (`rusty-grid 0.5.1`).
    let mut rb_args = base_args();
    rb_args.rollback = true;
    let (rb_report, _) = run_update_with_options(UpdateOptions {
        args: rb_args,
        current_version: "9.9.9".into(),
        current_exe: Some(path("oxideswarm")),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("rollback from oxideswarm 9.9.9 to rusty-grid 0.5.1 must succeed");
    assert_eq!(rb_report.action, "rolled_back");
    assert!(
        rb_report.message.contains("Also rolled back: rusty-grid."),
        "{}",
        rb_report.message
    );
    let ox_rb = run_unix_version(&path("oxideswarm"), "run rolled-back oxideswarm");
    assert_eq!(
        String::from_utf8_lossy(&ox_rb.stdout).trim(),
        "rusty-grid 0.5.1"
    );
    let rg_rb = run_unix_version(&path("rusty-grid"), "run rolled-back rusty-grid");
    assert_eq!(
        String::from_utf8_lossy(&rg_rb.stdout).trim(),
        "rusty-grid 0.5.1"
    );

    // 3. Re-update to 9.9.9, then update to 9.9.10 so `.previous` prints `oxideswarm 9.9.9`, and roll back.
    run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.5.1".into(),
        current_exe: Some(path("oxideswarm")),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("re-update to 9.9.9");

    let mut cfg2 = FakeReleaseConfig::for_host("9.9.10", fake_named("oxideswarm", "9.9.10"));
    cfg2.extra_programs = vec![("rusty-grid".to_string(), fake_named("rusty-grid", "9.9.10"))];
    let srv2 = FakeReleaseServer::start(cfg2).await;
    run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "9.9.9".into(),
        current_exe: Some(path("oxideswarm")),
        base_url_override: Some(srv2.base_url()),
        pubkey_override: Some(srv2.pubkey()),
    })
    .await
    .expect("9.9.9 -> 9.9.10 update");

    let mut rb_args2 = base_args();
    rb_args2.rollback = true;
    let (rb_report2, _) = run_update_with_options(UpdateOptions {
        args: rb_args2,
        current_version: "9.9.10".into(),
        current_exe: Some(path("oxideswarm")),
        base_url_override: Some(srv2.base_url()),
        pubkey_override: Some(srv2.pubkey()),
    })
    .await
    .expect("rollback to oxideswarm 9.9.9 backup must succeed");
    assert_eq!(rb_report2.action, "rolled_back");
    assert!(
        rb_report2.message.contains("Also rolled back: rusty-grid."),
        "{}",
        rb_report2.message
    );
    let ox_rb2 = run_unix_version(&path("oxideswarm"), "run rolled-back oxideswarm 9.9.9");
    assert_eq!(
        String::from_utf8_lossy(&ox_rb2.stdout).trim(),
        "oxideswarm 9.9.9"
    );
}

/// A user's own file with one of the names is not touched.
#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
async fn update_unix_leaves_a_foreign_program_with_the_same_name() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let wrapper = b"#!/bin/sh\necho my own wrapper\n".to_vec();
    for (name, bytes) in [
        ("oxideswarm", fake_unix_binary_bytes("0.4.8")),
        ("ox-mode", wrapper.clone()),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
    cfg.extra_programs = vec![("ox-mode".into(), fake_unix_binary_bytes("9.9.9"))];
    let srv = FakeReleaseServer::start(cfg).await;
    let (report, _) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(dir.path().join("oxideswarm")),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("update");
    assert!(
        report.message.contains("Not updated: ox-mode ("),
        "{}",
        report.message
    );
    assert_eq!(std::fs::read(dir.path().join("ox-mode")).unwrap(), wrapper);
    assert!(!dir.path().join("ox-mode.previous").exists());
}

/// A program that cannot be replaced is named, and the update itself still succeeds.
#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
async fn update_unix_names_a_program_it_could_not_replace() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["oxideswarm", "rusty-grid"] {
        let path = dir.path().join(name);
        std::fs::write(&path, fake_unix_binary_bytes("0.4.8")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // This archive has no `rusty-grid`.
    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "9.9.9",
        fake_unix_binary_bytes("9.9.9"),
    ))
    .await;
    let (report, code) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(dir.path().join("oxideswarm")),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("the update itself succeeds");
    assert_eq!(code, 0);
    assert!(
        report.message.contains("Not updated: rusty-grid ("),
        "{}",
        report.message
    );
    assert_eq!(
        std::fs::read(dir.path().join("rusty-grid")).unwrap(),
        fake_unix_binary_bytes("0.4.8")
    );
}

#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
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
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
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

#[cfg(windows)]
fn build_test_windows_exe(version: &str) -> Vec<u8> {
    build_test_windows_program_exe("rusty-grid", version)
}

#[cfg(windows)]
fn build_test_windows_program_exe(program: &str, version: &str) -> Vec<u8> {
    let build_dir = tempfile::tempdir().expect("tempdir for test PE helper");
    let src_path = build_dir.path().join("fake_oxideswarm.rs");
    let exe_path = build_dir.path().join("fake_oxideswarm.exe");
    let src = format!(
        r#"use std::io::{{self, BufRead, Write}};
fn main() {{
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {{
        Some("--version") => println!("{program} {version}"),
        Some("--hold-lock") => {{
            println!("LOCKED");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let _ = io::stdin().lock().read_line(&mut line);
        }}
        _ => println!("{program} {version}"),
    }}
}}
"#
    );
    std::fs::write(&src_path, src).expect("write fake helper .rs");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = std::process::Command::new(rustc)
        .arg(&src_path)
        .arg("--edition=2021")
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("invoke rustc to build fake Windows PE helper");
    assert!(
        out.status.success(),
        "rustc failed building fake helper: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(&exe_path).expect("read compiled fake PE helper")
}

#[cfg(windows)]
struct HeldLockChild(Option<std::process::Child>);

#[cfg(windows)]
impl HeldLockChild {
    fn is_running(&mut self) -> bool {
        self.0
            .as_mut()
            .and_then(|c| c.try_wait().ok())
            .is_some_and(|st| st.is_none())
    }

    fn release(mut self) {
        if let Some(mut child) = self.0.take() {
            drop(child.stdin.take());
            let status = child.wait().expect("wait for held child to exit");
            assert!(status.success(), "held child exited with {status}");
        }
    }
}

#[cfg(windows)]
impl Drop for HeldLockChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
fn spawn_holding_lock(exe_path: &std::path::Path) -> HeldLockChild {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let mut child = std::process::Command::new(exe_path)
        .arg("--hold-lock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn running Windows exe to hold image lock");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read LOCKED readiness marker");
    assert_eq!(
        line.trim(),
        "LOCKED",
        "helper process did not report LOCKED"
    );
    HeldLockChild(Some(child))
}

#[cfg(windows)]
fn create_ntfs_junction(link: &std::path::Path, target: &std::path::Path) {
    let out = std::process::Command::new("cmd.exe")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("run cmd.exe mklink /J");
    assert!(
        out.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(windows)]
#[tokio::test]
async fn update_windows_applies_verified_swap_while_running_and_rolls_back_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let exe_path = dir.path().join("oxideswarm.exe");

    let v048 = build_test_windows_exe("0.4.8");
    let v999 = build_test_windows_exe("9.9.9");
    let v9910 = build_test_windows_exe("9.9.10");
    std::fs::write(&exe_path, &v048).expect("write initial 0.4.8 PE binary");
    // `rusty-grid.exe` is the same program and runs as well, as a service may do.
    let alias_path = dir.path().join("rusty-grid.exe");
    std::fs::write(&alias_path, &v048).expect("write initial rusty-grid.exe");
    let mut proc_alias = spawn_holding_lock(&alias_path);

    // 1. Lock the running 0.4.8 executable image and verify direct overwrite is blocked by Windows.
    let mut proc_048 = spawn_holding_lock(&exe_path);
    assert!(
        std::fs::write(&exe_path, b"should-fail").is_err(),
        "running Windows .exe must refuse direct overwrite"
    );

    let mut cfg1 = FakeReleaseConfig::for_host("9.9.9", v999.clone());
    cfg1.fault = FaultMode::SameHostRedirect;
    cfg1.hex_signature = true;
    cfg1.extra_programs = vec![("rusty-grid.exe".to_string(), v999.clone())];
    let srv1 = FakeReleaseServer::start(cfg1).await;

    let (report1, code1) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv1.base_url()),
        pubkey_override: Some(srv1.pubkey()),
    })
    .await
    .expect("Windows swap of actively running .exe should succeed");
    assert_eq!(code1, 0);
    assert_eq!(report1.action, "updated");

    let prev_path = dir.path().join("oxideswarm.exe.previous");
    assert!(prev_path.exists(), ".previous backup must exist");
    assert_eq!(std::fs::read(&prev_path).unwrap(), v048);
    assert_eq!(std::fs::read(&alias_path).unwrap(), v999);
    assert_eq!(
        std::fs::read(dir.path().join("rusty-grid.exe.previous")).unwrap(),
        v048
    );
    assert!(
        report1.message.contains("Also updated: rusty-grid.exe."),
        "{}",
        report1.message
    );
    assert!(proc_alias.is_running());
    assert!(
        proc_048.is_running(),
        "original 0.4.8 process should still be alive while running from .previous"
    );

    let out_999 = std::process::Command::new(&exe_path)
        .arg("--version")
        .output()
        .expect("run updated 9.9.9 binary");
    assert!(out_999.status.success());
    assert!(
        String::from_utf8_lossy(&out_999.stdout).contains("9.9.9"),
        "expected 9.9.9, got {}",
        String::from_utf8_lossy(&out_999.stdout)
    );

    // 2. Double update while BOTH .previous (0.4.8) AND current (9.9.9) are actively running/locked.
    let mut proc_999 = spawn_holding_lock(&exe_path);
    let srv2 = FakeReleaseServer::start(FakeReleaseConfig::for_host("9.9.10", v9910.clone())).await;
    let (report2, code2) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "9.9.9".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv2.base_url()),
        pubkey_override: Some(srv2.pubkey()),
    })
    .await
    .expect("second Windows swap with locked .previous and locked current .exe should succeed");
    assert_eq!(code2, 0);
    assert_eq!(report2.action, "updated");
    assert_eq!(std::fs::read(&prev_path).unwrap(), v999);

    let out_9910 = std::process::Command::new(&exe_path)
        .arg("--version")
        .output()
        .expect("run updated 9.9.10 binary");
    assert!(out_9910.status.success());
    assert!(String::from_utf8_lossy(&out_9910.stdout).contains("9.9.10"));
    assert!(proc_048.is_running());
    assert!(proc_999.is_running());

    // 3. Rollback while 9.9.10 is actively running/locked must restore 9.9.9 cleanly.
    let proc_9910 = spawn_holding_lock(&exe_path);
    let mut rb_args = base_args();
    rb_args.rollback = true;
    let (rb_report, rb_code) = run_update_with_options(UpdateOptions {
        args: rb_args,
        current_version: "9.9.10".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: None,
        pubkey_override: None,
    })
    .await
    .expect("Windows rollback of actively running .exe should succeed");
    assert_eq!(rb_code, 0);
    assert_eq!(rb_report.action, "rolled_back");

    let out_rb = std::process::Command::new(&exe_path)
        .arg("--version")
        .output()
        .expect("run rolled-back 9.9.9 binary");
    assert!(out_rb.status.success());
    assert!(String::from_utf8_lossy(&out_rb.stdout).contains("9.9.9"));

    // Cleanly release all held processes so tempdir cleanup succeeds.
    proc_alias.release();
    proc_048.release();
    proc_999.release();
    proc_9910.release();
}

#[cfg(windows)]
#[tokio::test]
async fn update_windows_refuses_reparse_point_parent_exe_and_previous_backup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real_bin_dir = dir.path().join("real-bin");
    std::fs::create_dir(&real_bin_dir).expect("create real-bin");
    let real_exe = real_bin_dir.join("oxideswarm.exe");

    let v048 = build_test_windows_exe("0.4.8");
    let v999 = build_test_windows_exe("9.9.9");
    std::fs::write(&real_exe, &v048).expect("write real 0.4.8 binary");

    let srv = FakeReleaseServer::start(FakeReleaseConfig::for_host("9.9.9", v999)).await;

    // 1. Parent directory is an NTFS junction (reparse point): must fail closed with exit 21.
    let junction_dir = dir.path().join("junction-bin");
    create_ntfs_junction(&junction_dir, &real_bin_dir);
    let err_parent = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(junction_dir.join("oxideswarm.exe")),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect_err("NTFS junction parent dir must be refused");
    assert_eq!(
        err_parent.exit_code(),
        UPDATE_VERIFY_ERROR_EXIT_CODE,
        "unexpected error for junction parent: {err_parent}"
    );
    let _ = std::fs::remove_dir(&junction_dir);

    // 2. `.previous` backup path is an NTFS junction: both update and rollback must fail with exit 21.
    let dummy_target = dir.path().join("dummy-target");
    std::fs::create_dir(&dummy_target).expect("create dummy-target");
    let prev_junction = real_bin_dir.join("oxideswarm.exe.previous");
    create_ntfs_junction(&prev_junction, &dummy_target);

    let err_prev = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(real_exe.clone()),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect_err("NTFS junction .previous must be refused on update");
    assert_eq!(
        err_prev.exit_code(),
        UPDATE_VERIFY_ERROR_EXIT_CODE,
        "unexpected error for junction .previous: {err_prev}"
    );

    let mut rb_args = base_args();
    rb_args.rollback = true;
    let err_rb_prev = run_update_with_options(UpdateOptions {
        args: rb_args,
        current_version: "0.4.8".into(),
        current_exe: Some(real_exe.clone()),
        base_url_override: None,
        pubkey_override: None,
    })
    .await
    .expect_err("NTFS junction .previous must be refused on rollback");
    assert_eq!(
        err_rb_prev.exit_code(),
        UPDATE_VERIFY_ERROR_EXIT_CODE,
        "unexpected error for junction .previous on rollback: {err_rb_prev}"
    );
    let _ = std::fs::remove_dir(&prev_junction);

    // 3. If file symlinks are permitted on this Windows host (Developer Mode / CI runner),
    // verify symlinked `current_exe` is also refused with exit 21.
    let sym_exe = real_bin_dir.join("oxideswarm-sym.exe");
    if std::os::windows::fs::symlink_file(&real_exe, &sym_exe).is_ok() {
        let err_sym = run_update_with_options(UpdateOptions {
            args: base_args(),
            current_version: "0.4.8".into(),
            current_exe: Some(sym_exe.clone()),
            base_url_override: Some(srv.base_url()),
            pubkey_override: Some(srv.pubkey()),
        })
        .await
        .expect_err("file symlink current_exe must be refused");
        assert_eq!(err_sym.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
        let _ = std::fs::remove_file(&sym_exe);
    }
}

#[cfg(windows)]
#[tokio::test]
async fn update_windows_replaces_rolls_back_and_explains_locked_tray_companion() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let exe_path = dir.path().join("oxideswarm.exe");
    let tray_path = dir.path().join("oxideswarm-tray.exe");

    let cli_048 = build_test_windows_exe("0.4.8");
    let cli_999 = build_test_windows_exe("9.9.9");
    let tray_048 = build_test_windows_program_exe("oxideswarm-tray", "0.4.8");
    let tray_999 = build_test_windows_program_exe("oxideswarm-tray", "9.9.9");

    std::fs::write(&exe_path, &cli_048).expect("write initial oxideswarm.exe");
    std::fs::write(&tray_path, &tray_048).expect("write initial oxideswarm-tray.exe");

    // 1. Update and rollback with `oxideswarm-tray.exe` beside `oxideswarm.exe`.
    let mut cfg = FakeReleaseConfig::for_host("9.9.9", cli_999.clone());
    cfg.extra_programs = vec![("oxideswarm-tray.exe".to_string(), tray_999.clone())];
    let srv = FakeReleaseServer::start(cfg).await;

    let (report, code) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("Windows update with tray companion should succeed");
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(&tray_path).unwrap(), tray_999);
    assert_eq!(
        std::fs::read(dir.path().join("oxideswarm-tray.exe.previous")).unwrap(),
        tray_048
    );
    assert!(
        report
            .message
            .contains("Also updated: oxideswarm-tray.exe.")
            && report
                .message
                .contains("close it and start it again to use the updated binary."),
        "{}",
        report.message
    );

    // 2. Rollback blocked by a non-delete-shared handle on `oxideswarm-tray.exe` (FILE_SHARE_READ
    // only, no FILE_SHARE_DELETE: `--version` runs, while `fs::rename` gets sharing violation).
    // Main binary still rolls back cleanly, and the message tells the user to close the tray first.
    let tray_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ (excludes FILE_SHARE_DELETE)
        .open(&tray_path)
        .expect("open oxideswarm-tray.exe without delete sharing");
    let mut rb_args = base_args();
    rb_args.rollback = true;
    let (rb_locked_report, rb_locked_code) = run_update_with_options(UpdateOptions {
        args: rb_args.clone(),
        current_version: "9.9.9".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: None,
        pubkey_override: None,
    })
    .await
    .expect("rollback of main binary succeeds even when tray rename is blocked");
    assert_eq!(rb_locked_code, 0);
    assert_eq!(std::fs::read(&exe_path).unwrap(), cli_048);
    assert_eq!(std::fs::read(&tray_path).unwrap(), tray_999);
    assert!(
        rb_locked_report.message.contains(
            "Not rolled back: oxideswarm-tray.exe (close the running tray app first, then run `oxideswarm update --rollback` again:"
        ),
        "{}",
        rb_locked_report.message
    );
    drop(tray_lock);

    // 2b. Verify the rollback advice actually works once the lock is released: `.previous` files
    // stayed intact, so running `oxideswarm update --rollback` again restores the tray companion.
    let (rb_retry_report, rb_retry_code) = run_update_with_options(UpdateOptions {
        args: rb_args.clone(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: None,
        pubkey_override: None,
    })
    .await
    .expect("re-running rollback after releasing tray lock should restore tray");
    assert_eq!(rb_retry_code, 0);
    assert_eq!(std::fs::read(&exe_path).unwrap(), cli_048);
    assert_eq!(std::fs::read(&tray_path).unwrap(), tray_048);
    assert!(
        rb_retry_report
            .message
            .contains("Also rolled back: oxideswarm-tray.exe."),
        "{}",
        rb_retry_report.message
    );

    // 3. Hold the same non-delete lock during `update`: main binary still updates to 9.9.9,
    // and the message tells the user to close the tray and run the installer again (not
    // `oxideswarm update`, which would report "Already up to date" and leave the stale tray).
    let tray_lock_upd = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&tray_path)
        .expect("open oxideswarm-tray.exe without delete sharing for update");
    let (upd_locked_report, upd_locked_code) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("update of main binary succeeds even when tray rename is blocked");
    assert_eq!(upd_locked_code, 0);
    assert_eq!(std::fs::read(&exe_path).unwrap(), cli_999);
    assert_eq!(std::fs::read(&tray_path).unwrap(), tray_048);
    assert!(
        upd_locked_report.message.contains(
            "Not updated: oxideswarm-tray.exe (close the running tray app first, then run the installer again to replace it:"
        ) && !upd_locked_report.message.contains("`oxideswarm update`"),
        "{}",
        upd_locked_report.message
    );
    drop(tray_lock_upd);

    // 3b. Once the lock is released, `oxideswarm update` at 9.9.9 reports already up to date and
    // repeats the same working installer advice for the stale tray beside it.
    let (up_to_date_report, up_to_date_code) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "9.9.9".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("follow-up update reports up to date with stale tray note");
    assert_eq!(up_to_date_code, 0);
    assert_eq!(std::fs::read(&tray_path).unwrap(), tray_048);
    assert!(
        up_to_date_report
            .message
            .contains("Already up to date (9.9.9).")
            && up_to_date_report.message.contains(
                "Another version stands beside it: oxideswarm-tray.exe 0.4.8. Run the installer again to replace it."
            ),
        "{}",
        up_to_date_report.message
    );

    // 4. After releasing the lock, a fresh update + rollback replaces and restores both binaries.
    std::fs::write(&exe_path, &cli_048).expect("reset oxideswarm to 0.4.8");
    let (_, code_re) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("clean update after tray closed");
    assert_eq!(code_re, 0);
    assert_eq!(std::fs::read(&tray_path).unwrap(), tray_999);

    let (rb_ok_report, rb_ok_code) = run_update_with_options(UpdateOptions {
        args: rb_args,
        current_version: "9.9.9".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: None,
        pubkey_override: None,
    })
    .await
    .expect("clean rollback after tray closed");
    assert_eq!(rb_ok_code, 0);
    assert_eq!(std::fs::read(&exe_path).unwrap(), cli_048);
    assert_eq!(std::fs::read(&tray_path).unwrap(), tray_048);
    assert!(
        rb_ok_report
            .message
            .contains("Also rolled back: oxideswarm-tray.exe."),
        "{}",
        rb_ok_report.message
    );
}

/// `oxideswarm-tray` standing beside `oxideswarm` updates, rolls back, and survives archives that lack it.
#[cfg(unix)]
#[tokio::test]
#[cfg_attr(
    all(target_os = "linux", not(target_arch = "x86_64")),
    ignore = "skipped: no release archive for this platform"
)]
async fn update_unix_replaces_and_rolls_back_tray_companion_and_handles_older_archives() {
    use std::os::unix::fs::PermissionsExt;

    let fake_tray =
        |version: &str| format!("#!/bin/sh\necho \"oxideswarm-tray {version}\"\n").into_bytes();

    let dir = tempfile::tempdir().expect("tempdir");
    let exe_path = dir.path().join("oxideswarm");
    let tray_path = dir.path().join("oxideswarm-tray");
    std::fs::write(&exe_path, fake_unix_binary_bytes("0.4.8")).unwrap();
    std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&tray_path, fake_tray("0.4.8")).unwrap();
    std::fs::set_permissions(&tray_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Archive with `oxideswarm-tray` replaces and backs up the tray companion.
    let mut cfg = FakeReleaseConfig::for_host("9.9.9", fake_unix_binary_bytes("9.9.9"));
    cfg.extra_programs = vec![("oxideswarm-tray".to_string(), fake_tray("9.9.9"))];
    let srv = FakeReleaseServer::start(cfg).await;

    let (report, code) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv.base_url()),
        pubkey_override: Some(srv.pubkey()),
    })
    .await
    .expect("update with tray companion");
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(&tray_path).unwrap(), fake_tray("9.9.9"));
    assert_eq!(
        std::fs::read(dir.path().join("oxideswarm-tray.previous")).unwrap(),
        fake_tray("0.4.8")
    );
    assert!(
        report.message.contains("Also updated: oxideswarm-tray.")
            && report
                .message
                .contains("close it and start it again to use the updated binary."),
        "{}",
        report.message
    );

    // 2. Rollback restores `oxideswarm-tray` alongside `oxideswarm`.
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
    .expect("rollback with tray companion");
    assert_eq!(rb_code, 0);
    assert_eq!(std::fs::read(&tray_path).unwrap(), fake_tray("0.4.8"));
    assert!(
        rb_report
            .message
            .contains("Also rolled back: oxideswarm-tray.")
            && rb_report
                .message
                .contains("close it and start it again to use the restored binary."),
        "{}",
        rb_report.message
    );

    // 3. Archive without `oxideswarm-tray` still updates `oxideswarm` without blaming a running tray.
    let srv_no_tray = FakeReleaseServer::start(FakeReleaseConfig::for_host(
        "9.9.9",
        fake_unix_binary_bytes("9.9.9"),
    ))
    .await;
    let (report_no_tray, code_no_tray) = run_update_with_options(UpdateOptions {
        args: base_args(),
        current_version: "0.4.8".into(),
        current_exe: Some(exe_path.clone()),
        base_url_override: Some(srv_no_tray.base_url()),
        pubkey_override: Some(srv_no_tray.pubkey()),
    })
    .await
    .expect("update succeeds when archive lacks tray");
    assert_eq!(code_no_tray, 0);
    assert_eq!(std::fs::read(&tray_path).unwrap(), fake_tray("0.4.8"));
    assert!(
        report_no_tray
            .message
            .contains("Not updated: oxideswarm-tray (")
            && !report_no_tray
                .message
                .contains("close the running tray app first"),
        "{}",
        report_no_tray.message
    );
}
