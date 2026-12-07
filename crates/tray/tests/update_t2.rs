//! T2 integration tests for tray verified updates (`TRAY-2`, `design 0112` D2.2, `design 0118` `UPD-1`).

use oxideswarm_tray::update::{
    apply_verified_update, check_for_updates, validate_target_version, UpdateApplyOutcome,
    UpdateCheckOutcome, UpdateExecConfig, UPDATE_AVAILABLE_EXIT_CODE,
    UPDATE_NETWORK_ERROR_EXIT_CODE, UPDATE_VERIFY_ERROR_EXIT_CODE,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ox_tray_upd_{prefix}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const FAKE_UPDATE_MODE_ENV: &str = "OXIDESWARM_TRAY_FAKE_UPDATE_MODE";
const FAKE_UPDATE_ARGS_FILE_ENV: &str = "OXIDESWARM_TRAY_FAKE_UPDATE_ARGS_FILE";

/// Helper test invoked as a fake `oxideswarm` CLI when `OXIDESWARM_TRAY_FAKE_UPDATE_MODE` is set.
#[test]
fn fake_update_helper() {
    let Ok(mode) = std::env::var(FAKE_UPDATE_MODE_ENV) else {
        return;
    };
    let args: Vec<String> = std::env::args().collect();
    if let Ok(args_file) = std::env::var(FAKE_UPDATE_ARGS_FILE_ENV) {
        fs::write(args_file, args.join("\n")).expect("write args file");
    }

    match mode.as_str() {
        "check_up_to_date" => {
            println!(
                "{}",
                serde_json::json!({
                    "action": "check",
                    "current_version": "0.4.9",
                    "target_version": "0.4.9",
                    "update_available": false,
                    "asset_name": null,
                    "installed_path": null,
                    "previous_path": null,
                    "message": "Already up to date (0.4.9)."
                })
            );
            std::process::exit(0);
        }
        "check_available" => {
            println!(
                "{}",
                serde_json::json!({
                    "action": "check",
                    "current_version": "0.4.8",
                    "target_version": "0.4.9",
                    "update_available": true,
                    "asset_name": "oxideswarm-0.4.9-x86_64-pc-windows-msvc.zip",
                    "installed_path": null,
                    "previous_path": null,
                    "message": "Update available: 0.4.8 -> 0.4.9."
                })
            );
            std::process::exit(i32::from(UPDATE_AVAILABLE_EXIT_CODE));
        }
        "check_available_missing_target" => {
            println!(
                "{}",
                serde_json::json!({
                    "action": "check",
                    "current_version": "0.4.8",
                    "target_version": null,
                    "update_available": true,
                    "asset_name": null,
                    "installed_path": null,
                    "previous_path": null,
                    "message": "Malformed check report missing target version."
                })
            );
            std::process::exit(i32::from(UPDATE_AVAILABLE_EXIT_CODE));
        }
        "network_error" => {
            println!(
                "{}",
                serde_json::json!({
                    "action": "error",
                    "exit_code": UPDATE_NETWORK_ERROR_EXIT_CODE,
                    "error": "network error fetching GitHub release metadata: connection timed out"
                })
            );
            std::process::exit(i32::from(UPDATE_NETWORK_ERROR_EXIT_CODE));
        }
        "verify_failed" => {
            println!(
                "{}",
                serde_json::json!({
                    "action": "error",
                    "exit_code": UPDATE_VERIFY_ERROR_EXIT_CODE,
                    "error": "SHA256SUMS.sig ed25519 signature verification failed"
                })
            );
            std::process::exit(i32::from(UPDATE_VERIFY_ERROR_EXIT_CODE));
        }
        "apply_ok" => {
            let ox_home = std::env::var("OXIDESWARM_HOME").unwrap_or_default();
            let prev = PathBuf::from(&ox_home).join("oxideswarm.exe.previous");
            println!(
                "{}",
                serde_json::json!({
                    "action": "update",
                    "current_version": "0.4.8",
                    "target_version": "0.4.9",
                    "update_available": true,
                    "asset_name": "oxideswarm-0.4.9-x86_64-pc-windows-msvc.zip",
                    "installed_path": PathBuf::from(&ox_home).join("oxideswarm.exe"),
                    "previous_path": prev,
                    "message": "Updated OxideSwarm from 0.4.8 to 0.4.9."
                })
            );
            std::process::exit(0);
        }
        "apply_already_current" => {
            println!(
                "{}",
                serde_json::json!({
                    "action": "check",
                    "current_version": "0.4.9",
                    "target_version": "0.4.9",
                    "update_available": false,
                    "asset_name": null,
                    "installed_path": null,
                    "previous_path": null,
                    "message": "Already up to date (0.4.9)."
                })
            );
            std::process::exit(0);
        }
        "hang_forever" => {
            std::thread::sleep(Duration::from_secs(30));
            std::process::exit(0);
        }
        "oversized_stdout" => {
            let chunk = "x".repeat(64 * 1024);
            for _ in 0..8 {
                print!("{chunk}");
            }
            std::process::exit(0);
        }
        other => {
            eprintln!("unknown fake update mode: {other}");
            std::process::exit(99);
        }
    }
}

fn fake_cfg(dir: &Path, mode: &str, args_file: &Path) -> UpdateExecConfig {
    let mut cfg = UpdateExecConfig::for_cli(
        std::env::current_exe().expect("current test exe"),
        Some(dir.join("ox-home")),
    );
    cfg.extra_args_prefix = vec![
        "--exact".to_string(),
        "fake_update_helper".to_string(),
        "--nocapture".to_string(),
        "--".to_string(),
    ];
    cfg.extra_env = vec![
        (FAKE_UPDATE_MODE_ENV.to_string(), mode.to_string()),
        (
            FAKE_UPDATE_ARGS_FILE_ENV.to_string(),
            args_file.display().to_string(),
        ),
    ];
    cfg
}

#[test]
fn validate_target_version_accepts_semver_and_rejects_flag_injection() {
    assert_eq!(validate_target_version("0.4.9").unwrap(), "0.4.9");
    assert_eq!(
        validate_target_version("  0.5.0-rc.1  ").unwrap(),
        "0.5.0-rc.1"
    );
    assert!(validate_target_version("").is_err());
    assert!(validate_target_version("   ").is_err());
    assert!(validate_target_version("--rollback").is_err());
    assert!(validate_target_version("-v").is_err());
    assert!(validate_target_version("0.4.9 --yes").is_err());
    assert!(validate_target_version("0.4.9\n0.5.0").is_err());
    assert!(validate_target_version("not-a-version").is_err());
    assert!(validate_target_version("0.4").is_err());
    assert!(validate_target_version(&"1".repeat(65)).is_err());
}

#[test]
fn check_for_updates_handles_up_to_date_available_network_and_verify_fail_closed() {
    let dir = TestTempDir::new("check");
    let args_file = dir.path().join("args.txt");

    // 1. Up to date (exit 0).
    let up_to_date = check_for_updates(&fake_cfg(dir.path(), "check_up_to_date", &args_file));
    assert_eq!(
        up_to_date,
        UpdateCheckOutcome::UpToDate {
            current_version: "0.4.9".into(),
            target_version: Some("0.4.9".into()),
            message: "Already up to date (0.4.9).".into(),
        }
    );
    assert_eq!(up_to_date.exit_code(), 0);
    let recorded = fs::read_to_string(&args_file).unwrap();
    assert!(recorded.contains("update"));
    assert!(recorded.contains("--check"));
    assert!(recorded.contains("--json"));
    assert!(
        !recorded.contains("--yes"),
        "check must never pass --yes to download or swap binaries"
    );

    // 2. Update available (exit 10).
    let avail = check_for_updates(&fake_cfg(dir.path(), "check_available", &args_file));
    assert_eq!(
        avail,
        UpdateCheckOutcome::Available {
            current_version: "0.4.8".into(),
            target_version: "0.4.9".into(),
            asset_name: Some("oxideswarm-0.4.9-x86_64-pc-windows-msvc.zip".into()),
            message: "Update available: 0.4.8 -> 0.4.9.".into(),
        }
    );
    assert_eq!(avail.exit_code(), UPDATE_AVAILABLE_EXIT_CODE);

    // 3. Exit 10 without target_version fails closed (Failed, never Available).
    let bad_avail = check_for_updates(&fake_cfg(
        dir.path(),
        "check_available_missing_target",
        &args_file,
    ));
    assert!(matches!(bad_avail, UpdateCheckOutcome::Failed { .. }));
    assert_eq!(bad_avail.exit_code(), 1);

    // 4. Network error (exit 20).
    let net = check_for_updates(&fake_cfg(dir.path(), "network_error", &args_file));
    assert!(
        matches!(net, UpdateCheckOutcome::NetworkError { ref message } if message.contains("timed out"))
    );
    assert_eq!(net.exit_code(), UPDATE_NETWORK_ERROR_EXIT_CODE);

    // 5. Verification failure (exit 21) fails closed.
    let ver = check_for_updates(&fake_cfg(dir.path(), "verify_failed", &args_file));
    assert!(
        matches!(ver, UpdateCheckOutcome::VerifyFailed { ref message } if message.contains("ed25519"))
    );
    assert_eq!(ver.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
}

#[test]
fn apply_verified_update_passes_no_restart_json_and_fails_closed_on_verify_error() {
    let dir = TestTempDir::new("check");
    let args_file = dir.path().join("args_apply.txt");

    // 1. Flag-injection version rejected before spawning subprocess.
    let bad_cfg = fake_cfg(dir.path(), "apply_ok", &args_file);
    let rej = apply_verified_update(&bad_cfg, Some("--rollback"));
    assert!(matches!(rej, UpdateApplyOutcome::Failed { .. }));
    assert!(!rej.should_restart_worker());
    assert!(
        !args_file.exists(),
        "invalid target version must be rejected without spawning oxideswarm"
    );

    // 2. Successful verified apply passes --yes --no-restart --json --version 0.4.9.
    let ok = apply_verified_update(&fake_cfg(dir.path(), "apply_ok", &args_file), Some("0.4.9"));
    assert!(ok.should_restart_worker());
    assert_eq!(ok.exit_code(), 0);
    match ok {
        UpdateApplyOutcome::Applied {
            current_version,
            target_version,
            previous_path,
            ..
        } => {
            assert_eq!(current_version, "0.4.8");
            assert_eq!(target_version, "0.4.9");
            assert!(previous_path.is_some());
        }
        other => panic!("expected Applied, got {other:?}"),
    }
    let recorded = fs::read_to_string(&args_file).unwrap();
    assert!(recorded.contains("update"));
    assert!(recorded.contains("--yes"));
    assert!(recorded.contains("--no-restart"));
    assert!(recorded.contains("--json"));
    assert!(recorded.contains("--version"));
    assert!(recorded.contains("0.4.9"));

    // 3. Already current does NOT trigger worker restart.
    let current = apply_verified_update(
        &fake_cfg(dir.path(), "apply_already_current", &args_file),
        None,
    );
    assert!(matches!(current, UpdateApplyOutcome::UpToDate { .. }));
    assert!(!current.should_restart_worker());
    assert_eq!(current.exit_code(), 0);

    // 4. Exit 21 signature/hash failure fails closed and does NOT restart worker.
    let fail21 = apply_verified_update(
        &fake_cfg(dir.path(), "verify_failed", &args_file),
        Some("0.4.9"),
    );
    assert!(matches!(fail21, UpdateApplyOutcome::VerifyFailed { .. }));
    assert!(!fail21.should_restart_worker());
    assert_eq!(fail21.exit_code(), UPDATE_VERIFY_ERROR_EXIT_CODE);
}

#[test]
fn update_child_timeout_and_oversized_stdout_fail_safely() {
    let dir = TestTempDir::new("check");
    let args_file = dir.path().join("args_bounds.txt");

    let mut timeout_cfg = fake_cfg(dir.path(), "hang_forever", &args_file);
    timeout_cfg.check_timeout = Duration::from_millis(250);
    let timed_out = check_for_updates(&timeout_cfg);
    assert!(
        matches!(timed_out, UpdateCheckOutcome::Failed { ref message, .. } if message.contains("timed out")),
        "expected timeout failure, got {timed_out:?}"
    );

    let big_cfg = fake_cfg(dir.path(), "oversized_stdout", &args_file);
    let oversized = check_for_updates(&big_cfg);
    assert!(
        matches!(oversized, UpdateCheckOutcome::Failed { .. }),
        "oversized non-JSON stdout must fail closed cleanly, got {oversized:?}"
    );
}
