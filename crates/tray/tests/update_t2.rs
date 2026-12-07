//! T2 integration tests for verified tray updates (`TRAY-2`, `design 0112` D2.2, `design 0118`).

use oxideswarm_tray::update::{
    build_apply_args, build_check_args, run_update_apply, run_update_check,
    validate_target_version, TrayUpdateApplyOutcome, TrayUpdateCheckOutcome, TrayUpdateState,
    UpdateExecConfig,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FAKE_UPDATE_MODE_ENV: &str = "OXIDESWARM_TRAY_FAKE_UPDATE_MODE";
const FAKE_UPDATE_ARGS_FILE_ENV: &str = "OXIDESWARM_TRAY_FAKE_UPDATE_ARGS_FILE";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("oxideswarm-tray-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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
                r#"{{"action":"check","current_version":"0.4.8","target_version":"0.4.8","update_available":false,"asset_name":null,"installed_path":null,"previous_path":null,"message":"Already up to date (0.4.8)."}}"#
            );
            std::process::exit(0);
        }
        "check_available" => {
            println!(
                r#"{{"action":"check","current_version":"0.4.8","target_version":"0.4.9","update_available":true,"asset_name":"oxideswarm-0.4.9-aarch64-apple-darwin.tar.gz","installed_path":null,"previous_path":null,"message":"Update available: 0.4.8 -> 0.4.9"}}"#
            );
            std::process::exit(10);
        }
        "check_network_error" => {
            eprintln!("network unreachable: dns lookup failed");
            std::process::exit(20);
        }
        "check_verify_error" => {
            eprintln!("signature verification failed: invalid SHA256SUMS.sig");
            std::process::exit(21);
        }
        "check_malformed_json" => {
            println!("not valid json at all");
            std::process::exit(10);
        }
        "apply_ok" => {
            println!(
                r#"{{"action":"apply","current_version":"0.4.8","target_version":"0.4.9","update_available":true,"asset_name":"oxideswarm-0.4.9-aarch64-apple-darwin.tar.gz","installed_path":"/tmp/oxideswarm","previous_path":"/tmp/oxideswarm.previous","attestation":"gh attestation verified","message":"Updated oxideswarm 0.4.8 -> 0.4.9"}}"#
            );
            std::process::exit(0);
        }
        "apply_verify_refused" => {
            eprintln!("refusing unverified update: ed25519 signature mismatch");
            std::process::exit(21);
        }
        "apply_network_error" => {
            eprintln!("HTTP 503 downloading release archive");
            std::process::exit(20);
        }
        "hang" => {
            std::thread::sleep(Duration::from_secs(30));
            std::process::exit(0);
        }
        other => {
            eprintln!("unknown fake update mode: {other}");
            std::process::exit(2);
        }
    }
}

fn fake_config(mode: &str, args_file: &Path) -> UpdateExecConfig {
    let exe = std::env::current_exe().expect("current test exe");
    let mut cfg = UpdateExecConfig::new(exe);
    cfg.extra_args_prefix = vec![
        "--exact".to_string(),
        "fake_update_helper".to_string(),
        "--nocapture".to_string(),
        "--".to_string(),
    ];
    cfg.extra_env
        .push((FAKE_UPDATE_MODE_ENV.to_string(), mode.to_string()));
    cfg.extra_env.push((
        FAKE_UPDATE_ARGS_FILE_ENV.to_string(),
        args_file.to_string_lossy().into_owned(),
    ));
    cfg.timeout = Duration::from_secs(10);
    cfg
}

#[test]
fn version_validation_and_arg_builders_block_injection() {
    assert_eq!(validate_target_version("0.4.9").unwrap(), "0.4.9");
    assert_eq!(
        validate_target_version("v0.5.0-rc.1").unwrap(),
        "0.5.0-rc.1"
    );
    assert!(validate_target_version("").is_err());
    assert!(validate_target_version("   ").is_err());
    assert!(validate_target_version("--version").is_err());
    assert!(validate_target_version("0.4.9 --rollback").is_err());
    assert!(validate_target_version("../0.4.9").is_err());
    assert!(validate_target_version("0.4.9\n").is_err());

    assert_eq!(build_check_args(), vec!["update", "--check", "--json"]);
    assert_eq!(
        build_apply_args("0.4.9").unwrap(),
        vec![
            "update",
            "--yes",
            "--no-restart",
            "--version",
            "0.4.9",
            "--json"
        ]
    );
    assert!(build_apply_args("--evil").is_err());
}

#[test]
fn check_classifies_up_to_date_available_network_verify_and_malformed() {
    let tmp = TempDir::new("check");
    let args_file = tmp.path().join("args.txt");

    let res = run_update_check(&fake_config("check_up_to_date", &args_file)).unwrap();
    assert_eq!(
        res,
        TrayUpdateCheckOutcome::UpToDate {
            current_version: "0.4.8".to_string(),
            message: "Already up to date (0.4.8).".to_string(),
        }
    );
    let recorded = fs::read_to_string(&args_file).unwrap();
    assert!(recorded.contains("\nupdate\n--check\n--json"), "{recorded}");

    let avail = run_update_check(&fake_config("check_available", &args_file)).unwrap();
    assert_eq!(
        avail,
        TrayUpdateCheckOutcome::UpdateAvailable {
            current_version: "0.4.8".to_string(),
            target_version: "0.4.9".to_string(),
            asset_name: Some("oxideswarm-0.4.9-aarch64-apple-darwin.tar.gz".to_string()),
            message: "Update available: 0.4.8 -> 0.4.9".to_string(),
        }
    );

    let net = run_update_check(&fake_config("check_network_error", &args_file)).unwrap();
    assert!(
        matches!(net, TrayUpdateCheckOutcome::NetworkUnavailable(ref m) if m.contains("dns lookup failed")),
        "{net:?}"
    );

    let ver = run_update_check(&fake_config("check_verify_error", &args_file)).unwrap();
    assert!(
        matches!(ver, TrayUpdateCheckOutcome::VerificationRefused(ref m) if m.contains("SHA256SUMS.sig")),
        "{ver:?}"
    );

    let bad = run_update_check(&fake_config("check_malformed_json", &args_file));
    assert!(bad.is_err(), "malformed JSON must fail closed: {bad:?}");
}

#[test]
fn apply_pins_version_passes_no_restart_and_fails_closed_on_verify_error() {
    let tmp = TempDir::new("check");
    let args_file = tmp.path().join("apply_args.txt");

    let ok = run_update_apply(&fake_config("apply_ok", &args_file), "0.4.9").unwrap();
    assert_eq!(
        ok,
        TrayUpdateApplyOutcome::Applied {
            current_version: "0.4.8".to_string(),
            target_version: "0.4.9".to_string(),
            installed_path: Some(PathBuf::from("/tmp/oxideswarm")),
            previous_path: Some(PathBuf::from("/tmp/oxideswarm.previous")),
            attestation: Some("gh attestation verified".to_string()),
            message: "Updated oxideswarm 0.4.8 -> 0.4.9".to_string(),
        }
    );
    let recorded = fs::read_to_string(&args_file).unwrap();
    assert!(
        recorded.contains("\nupdate\n--yes\n--no-restart\n--version\n0.4.9\n--json"),
        "{recorded}"
    );

    let ver = run_update_apply(&fake_config("apply_verify_refused", &args_file), "0.4.9").unwrap();
    assert!(
        matches!(ver, TrayUpdateApplyOutcome::VerificationRefused(ref m) if m.contains("ed25519")),
        "{ver:?}"
    );

    let net = run_update_apply(&fake_config("apply_network_error", &args_file), "0.4.9").unwrap();
    assert!(
        matches!(net, TrayUpdateApplyOutcome::NetworkUnavailable(ref m) if m.contains("503")),
        "{net:?}"
    );

    assert!(run_update_apply(&fake_config("apply_ok", &args_file), "../bad").is_err());
}

#[test]
fn update_child_timeout_kills_hung_process_cleanly() {
    let tmp = TempDir::new("check");
    let args_file = tmp.path().join("hang_args.txt");
    let mut cfg = fake_config("hang", &args_file);
    cfg.timeout = Duration::from_millis(250);
    let err = run_update_check(&cfg).unwrap_err();
    assert!(
        err.contains("timed out"),
        "expected timeout error, got: {err}"
    );
}

#[test]
fn update_state_labels_enforce_two_step_click_flow() {
    assert_eq!(TrayUpdateState::Idle.menu_label(), "Check for updates...");
    assert_eq!(
        TrayUpdateState::Checking.menu_label(),
        "Checking for updates..."
    );
    assert_eq!(
        TrayUpdateState::UpToDate {
            current_version: "0.4.8".to_string(),
        }
        .menu_label(),
        "Up to date (v0.4.8) — Check again"
    );
    let avail = TrayUpdateState::Available {
        current_version: "0.4.8".to_string(),
        target_version: "0.4.9".to_string(),
        asset_name: None,
    };
    assert_eq!(avail.menu_label(), "Install update v0.4.9...");
    assert_eq!(avail.pending_install_version(), Some("0.4.9"));
    assert_eq!(TrayUpdateState::Idle.pending_install_version(), None);
}
