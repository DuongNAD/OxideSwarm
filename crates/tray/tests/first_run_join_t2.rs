//! T2 integration tests for first-run join from token, invite, or USB kit (`TRAY-2`/`TRAY-3`, `design 0112` D2.1).

use oxideswarm_tray::join::{
    detect_membership_in, discover_usb_kit_sources, run_join_from_usb_source,
    run_join_from_usb_source_with_confirm, run_join_with_token, run_join_with_token_and_confirm,
    JoinConfirmMode, JoinExecConfig, JoinInputError, JoinInputKind, RedactedPassphrase,
    RedactedToken, UsbKitSourceKind, EXPLICIT_AUTH_ENV_VARS, MAX_JOIN_TOKEN_BYTES,
    MAX_PASSPHRASE_BYTES,
};
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

const FAKE_JOIN_MODE_ENV: &str = "OXIDESWARM_TRAY_FAKE_JOIN_MODE";
const FAKE_JOIN_ARGS_FILE_ENV: &str = "OXIDESWARM_TRAY_FAKE_JOIN_ARGS_FILE";
const FAKE_JOIN_STDIN_FILE_ENV: &str = "OXIDESWARM_TRAY_FAKE_JOIN_STDIN_FILE";

/// Helper test invoked as a fake `oxideswarm` CLI when `OXIDESWARM_TRAY_FAKE_JOIN_MODE` is set.
#[test]
fn fake_join_helper() {
    let Ok(mode) = std::env::var(FAKE_JOIN_MODE_ENV) else {
        return;
    };
    let args: Vec<String> = std::env::args().collect();
    if let Ok(args_file) = std::env::var(FAKE_JOIN_ARGS_FILE_ENV) {
        fs::write(args_file, args.join("\n")).expect("write args file");
    }
    if mode == "v3_confirm_unparseable_prompt" {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let mut line1 = String::new();
        let _ = reader.read_line(&mut line1);
        print!("Unexpected confirmation prompt without fingerprint [y/N]: ");
        let _ = std::io::stdout().flush();
        let mut line2 = String::new();
        let n = reader.read_line(&mut line2).unwrap_or(0);
        if n > 0 && line2.trim().eq_ignore_ascii_case("y") {
            let ox_home = PathBuf::from(
                std::env::var("OXIDESWARM_HOME").expect("OXIDESWARM_HOME must be set"),
            );
            fs::create_dir_all(&ox_home).expect("create ox_home");
            fs::write(ox_home.join("node.key"), "should-not-be-written\n").expect("write node.key");
            std::process::exit(0);
        }
        eprintln!("Unrecognized prompt declined cleanly.");
        std::process::exit(1);
    }
    if mode == "v3_confirm_prompt" {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let mut line1 = String::new();
        let _ = reader.read_line(&mut line1);
        if let Ok(stdin_file) = std::env::var(FAKE_JOIN_STDIN_FILE_ENV) {
            fs::write(stdin_file, &line1).expect("write stdin file");
        }
        if line1.trim().is_empty() {
            eprintln!("Failed to read credential");
            std::process::exit(1);
        }
        println!("Master key fingerprint: 03bb-5a72-005f-b1e0");
        print!(
            "Confirm that this master key fingerprint (03bb-5a72-005f-b1e0) matches the cluster you intend to join [y/N]: "
        );
        let _ = std::io::stdout().flush();
        let mut line2 = String::new();
        let n = reader.read_line(&mut line2).unwrap_or(0);
        if n > 0 && line2.trim().eq_ignore_ascii_case("y") {
            let ox_home = PathBuf::from(
                std::env::var("OXIDESWARM_HOME").expect("OXIDESWARM_HOME must be set"),
            );
            fs::create_dir_all(&ox_home).expect("create ox_home");
            fs::write(ox_home.join("node.key"), "fake-v3-node-key\n").expect("write node.key");
            println!("Enrolled via v3 confirmation.");
            std::process::exit(0);
        }
        eprintln!("Confirmation declined; nothing was written.");
        std::process::exit(1);
    }
    let mut stdin_buf = String::new();
    if mode == "invite_file_ok" || mode == "echo_token_and_fail" {
        let _ = std::io::stdin().lock().read_line(&mut stdin_buf);
    } else {
        let _ = std::io::stdin().read_to_string(&mut stdin_buf);
    }
    if let Ok(stdin_file) = std::env::var(FAKE_JOIN_STDIN_FILE_ENV) {
        fs::write(stdin_file, &stdin_buf).expect("write stdin file");
    }

    match mode.as_str() {
        "write_secret_ok" => {
            let ox_home = PathBuf::from(
                std::env::var("OXIDESWARM_HOME").expect("OXIDESWARM_HOME must be set"),
            );
            fs::create_dir_all(&ox_home).expect("create ox_home");
            fs::write(ox_home.join("cluster.secret"), "fake-cluster-secret-hex\n")
                .expect("write cluster.secret");
            println!("Joined cluster successfully.");
            std::process::exit(0);
        }
        "invite_file_ok" => {
            if stdin_buf.trim().is_empty() {
                eprintln!("Failed to read USB kit passphrase: passphrase cannot be empty");
                std::process::exit(1);
            }
            let ox_home = PathBuf::from(
                std::env::var("OXIDESWARM_HOME").expect("OXIDESWARM_HOME must be set"),
            );
            fs::create_dir_all(&ox_home).expect("create ox_home");
            fs::write(ox_home.join("node.key"), "fake-node-key\n").expect("write node.key");
            println!("Enrolled via encrypted USB invite.");
            std::process::exit(0);
        }
        "echo_token_and_fail" => {
            eprintln!("bad secret echoed accidentally: {}", stdin_buf.trim());
            std::process::exit(2);
        }
        other => {
            eprintln!("unknown fake join mode: {other}");
            std::process::exit(99);
        }
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create tempdir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fake_join_exec_config(
    ox_home: &Path,
    mode: &str,
    args_out: &Path,
    stdin_out: &Path,
) -> JoinExecConfig {
    let exe = std::env::current_exe().expect("current test binary");
    JoinExecConfig {
        cli_bin: exe,
        prepend_join_subcommand: false,
        extra_prefix_args: vec![
            "--exact".to_string(),
            "fake_join_helper".to_string(),
            "--nocapture".to_string(),
        ],
        extra_env: vec![
            (FAKE_JOIN_MODE_ENV.to_string(), mode.to_string()),
            (
                FAKE_JOIN_ARGS_FILE_ENV.to_string(),
                args_out.to_string_lossy().into_owned(),
            ),
            (
                FAKE_JOIN_STDIN_FILE_ENV.to_string(),
                stdin_out.to_string_lossy().into_owned(),
            ),
        ],
        oxideswarm_home: Some(ox_home.to_path_buf()),
        no_doctor: true,
        replace_secret: false,
        replace_master: false,
    }
}

#[test]
fn membership_detection_checks_secret_node_key_overrides_and_refuses_symlinks() {
    let tmp = TempDirGuard::new("oxideswarm_tray_join_mem_");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let empty = detect_membership_in(Some(&home), &[], false);
    assert!(!empty.joined);
    assert!(!empty.has_cluster_secret);
    assert!(!empty.has_node_key);

    // Explicit worker CLI secret override counts as joined even without home files.
    let explicit = detect_membership_in(
        Some(&home),
        &["--secret-file".to_string(), "/tmp/s".to_string()],
        false,
    );
    assert!(explicit.joined);
    assert!(explicit.explicit_worker_override);

    // Empty cluster.secret does not count as joined.
    fs::write(home.join("cluster.secret"), "").unwrap();
    assert!(!detect_membership_in(Some(&home), &[], false).joined);

    // Non-empty regular cluster.secret counts as joined.
    fs::write(home.join("cluster.secret"), "abcd1234\n").unwrap();
    let with_secret = detect_membership_in(Some(&home), &[], false);
    assert!(with_secret.joined);
    assert!(with_secret.has_cluster_secret);

    // Symlinked node.key must be ignored (fail closed).
    fs::remove_file(home.join("cluster.secret")).unwrap();
    #[cfg(unix)]
    {
        let target = tmp.path().join("outside.key");
        fs::write(&target, "not-a-real-key").unwrap();
        std::os::unix::fs::symlink(&target, home.join("node.key")).unwrap();
        let sym = detect_membership_in(Some(&home), &[], false);
        assert!(
            !sym.joined,
            "symlinked node.key must not satisfy membership"
        );
        assert!(!sym.has_node_key);
    }
}

#[test]
fn redacted_token_never_leaks_secret_in_debug_or_errors() {
    let raw_join = "oxs1-join:SUPER_SECRET_PAYLOAD_998877.deadbeef";
    let (tok, kind) = RedactedToken::parse(raw_join).expect("valid join token");
    assert_eq!(kind, JoinInputKind::JoinToken);
    let dbg = format!("{tok:?}");
    assert!(dbg.contains("<redacted>"));
    assert!(!dbg.contains("SUPER_SECRET_PAYLOAD_998877"));

    let raw_invite = "  oxs1-invite:INVITE_SECRET_445566.cafebabe \n";
    let (inv, inv_kind) = RedactedToken::parse(raw_invite).expect("valid invite");
    assert_eq!(inv_kind, JoinInputKind::Invite);
    assert!(!format!("{inv:?}").contains("INVITE_SECRET_445566"));

    let bad = "SECRET_SHOULD_NOT_APPEAR_ANYWHERE";
    let err = RedactedToken::parse(bad).unwrap_err();
    assert_eq!(err, JoinInputError::UnrecognizedPrefix);
    assert!(!err.to_string().contains("SECRET_SHOULD_NOT_APPEAR"));

    let too_long = format!("oxs1-join:{}", "a".repeat(MAX_JOIN_TOKEN_BYTES + 10));
    assert_eq!(
        RedactedToken::parse(&too_long).unwrap_err(),
        JoinInputError::TooLong
    );

    assert_eq!(
        RedactedToken::parse("oxs1-join:has space.1234").unwrap_err(),
        JoinInputError::ContainsWhitespace
    );
}

#[test]
fn usb_kit_discovery_prefers_invite_oxs_and_rejects_symlinks_and_oversized_files() {
    let tmp = TempDirGuard::new("oxideswarm_tray_join_usb_");
    let vol_a = tmp.path().join("vol_a");
    let vol_b = tmp.path().join("vol_b");
    let vol_bad = tmp.path().join("vol_bad");
    fs::create_dir_all(&vol_a).unwrap();
    fs::create_dir_all(&vol_b).unwrap();
    fs::create_dir_all(&vol_bad).unwrap();

    // vol_a has both invite.oxs and join.token -> invite.oxs comes first.
    fs::write(vol_a.join("invite.oxs"), b"encrypted-invite-bytes").unwrap();
    fs::write(vol_a.join("join.token"), "oxs1-join:abc.123\n").unwrap();

    // vol_b has only join.token.
    fs::write(vol_b.join("join.token"), "oxs1-join:def.456\n").unwrap();

    // vol_bad has an oversized join.token (> 8 KiB) -> ignored.
    fs::write(
        vol_bad.join("join.token"),
        format!("oxs1-join:{}", "x".repeat(MAX_JOIN_TOKEN_BYTES + 128)),
    )
    .unwrap();

    #[cfg(unix)]
    {
        let real = tmp.path().join("real_token");
        fs::write(&real, "oxs1-join:symlinked.999\n").unwrap();
        let vol_sym = tmp.path().join("vol_sym");
        fs::create_dir_all(&vol_sym).unwrap();
        std::os::unix::fs::symlink(&real, vol_sym.join("join.token")).unwrap();
    }

    let found = discover_usb_kit_sources(&[tmp.path().to_path_buf()]);
    assert!(
        found
            .iter()
            .any(|s| s.kind == UsbKitSourceKind::EncryptedInviteFile
                && s.path == vol_a.join("invite.oxs")),
        "expected invite.oxs in vol_a, got {found:?}"
    );
    assert!(
        found.iter().any(
            |s| s.kind == UsbKitSourceKind::JoinTokenFile && s.path == vol_b.join("join.token")
        ),
        "expected join.token in vol_b, got {found:?}"
    );
    assert!(
        !found.iter().any(|s| s.path.starts_with(&vol_bad)),
        "oversized join.token must be rejected: {found:?}"
    );
    #[cfg(unix)]
    assert!(
        !found
            .iter()
            .any(|s| s.path.to_string_lossy().contains("vol_sym")),
        "symlinked join.token must be rejected: {found:?}"
    );
    // Encrypted invite should sort ahead of plaintext join.token.
    assert_eq!(found[0].kind, UsbKitSourceKind::EncryptedInviteFile);
}

#[test]
fn first_run_join_pipes_token_via_stdin_never_argv_and_scrubs_echoed_error() {
    let tmp = TempDirGuard::new("oxideswarm_tray_join_exec_");
    let ox_home = tmp.path().join("oxhome");
    let args_out = tmp.path().join("argv.txt");
    let stdin_out = tmp.path().join("stdin.txt");

    let secret_str = "oxs1-join:TOP_SECRET_DO_NOT_LOG_123456.aabbccdd";
    let (tok, _) = RedactedToken::parse(secret_str).unwrap();

    let cfg = fake_join_exec_config(&ox_home, "write_secret_ok", &args_out, &stdin_out);
    assert!(!detect_membership_in(Some(&ox_home), &[], false).joined);

    let outcome = run_join_with_token(&cfg, &tok).expect("join should succeed");
    assert_eq!(outcome.kind, JoinInputKind::JoinToken);
    assert!(detect_membership_in(Some(&ox_home), &[], false).joined);

    // Token MUST appear on stdin and MUST NEVER appear in argv.
    let argv_recorded = fs::read_to_string(&args_out).unwrap();
    assert!(
        !argv_recorded.contains("TOP_SECRET_DO_NOT_LOG_123456"),
        "token leaked into child argv: {argv_recorded}"
    );
    let stdin_recorded = fs::read_to_string(&stdin_out).unwrap();
    assert_eq!(stdin_recorded.trim(), secret_str);

    // If a child accidentally echoes the token on stderr and fails, tray scrubs it out.
    let fail_cfg = fake_join_exec_config(&ox_home, "echo_token_and_fail", &args_out, &stdin_out);
    let err = run_join_with_token(&fail_cfg, &tok).unwrap_err();
    assert!(
        !err.contains("TOP_SECRET_DO_NOT_LOG_123456"),
        "token leaked into returned error: {err}"
    );
    assert!(err.contains("<redacted>"));
}

#[test]
fn first_run_join_from_usb_source_handles_join_token_and_invite_oxs() {
    let tmp = TempDirGuard::new("oxideswarm_tray_join_usb_exec_");
    let ox_home_1 = tmp.path().join("oxhome_tok");
    let ox_home_2 = tmp.path().join("oxhome_inv");
    let args_out = tmp.path().join("argv.txt");
    let stdin_out = tmp.path().join("stdin.txt");

    let kit_tok_dir = tmp.path().join("kit_tok");
    fs::create_dir_all(&kit_tok_dir).unwrap();
    fs::write(
        kit_tok_dir.join("join.token"),
        "oxs1-join:USB_KIT_TOKEN_777.00112233\n",
    )
    .unwrap();
    let tok_sources = discover_usb_kit_sources(std::slice::from_ref(&kit_tok_dir));
    assert_eq!(tok_sources.len(), 1);
    let cfg_tok = fake_join_exec_config(&ox_home_1, "write_secret_ok", &args_out, &stdin_out);
    run_join_from_usb_source(&cfg_tok, &tok_sources[0], None)
        .expect("usb join.token should succeed");
    assert!(detect_membership_in(Some(&ox_home_1), &[], false).joined);
    assert!(!fs::read_to_string(&args_out)
        .unwrap()
        .contains("USB_KIT_TOKEN_777"));

    let kit_inv_dir = tmp.path().join("kit_inv");
    fs::create_dir_all(&kit_inv_dir).unwrap();
    let invite_file = kit_inv_dir.join("invite.oxs");
    fs::write(&invite_file, b"encrypted-usb-invite-blob").unwrap();
    let inv_sources = discover_usb_kit_sources(std::slice::from_ref(&kit_inv_dir));
    assert_eq!(inv_sources.len(), 1);
    assert_eq!(inv_sources[0].kind, UsbKitSourceKind::EncryptedInviteFile);
    let pass_secret = "amber-cedar-falcon-quartz-9988";
    let pass = RedactedPassphrase::parse(pass_secret).expect("valid passphrase");
    assert!(!format!("{pass:?}").contains(pass_secret));
    let cfg_inv = fake_join_exec_config(&ox_home_2, "invite_file_ok", &args_out, &stdin_out);
    run_join_from_usb_source(&cfg_inv, &inv_sources[0], Some(&pass))
        .expect("usb invite.oxs should succeed");
    assert!(detect_membership_in(Some(&ox_home_2), &[], false).joined);
    let inv_argv = fs::read_to_string(&args_out).unwrap();
    assert!(inv_argv.contains("--invite-file"));
    assert!(inv_argv.contains("invite.oxs"));
    assert!(
        !inv_argv.contains(pass_secret),
        "passphrase leaked into child argv: {inv_argv}"
    );
    assert_eq!(fs::read_to_string(&stdin_out).unwrap().trim(), pass_secret);

    // Accidental passphrase echo on stderr must be scrubbed before returning an error.
    let fail_inv = fake_join_exec_config(&ox_home_2, "echo_token_and_fail", &args_out, &stdin_out);
    let err = run_join_from_usb_source(&fail_inv, &inv_sources[0], Some(&pass)).unwrap_err();
    assert!(
        !err.contains(pass_secret),
        "passphrase leaked into error message: {err}"
    );
    assert!(err.contains("<redacted>"));

    // Passphrase validation rejects empty, multiline, and oversized inputs without echoing.
    assert!(RedactedPassphrase::parse("").is_err());
    assert!(RedactedPassphrase::parse("line1\nline2").is_err());
    let huge = "p".repeat(MAX_PASSPHRASE_BYTES + 1);
    let huge_err = RedactedPassphrase::parse(&huge).unwrap_err();
    assert!(!huge_err.contains("pppp"));

    // Explicit auth env var list matches the real CLI (`OXIDESWARM_SECRET[_FILE]`).
    assert_eq!(
        EXPLICIT_AUTH_ENV_VARS,
        &["OXIDESWARM_SECRET", "OXIDESWARM_SECRET_FILE"]
    );
}

#[test]
fn v3_usb_kit_streams_fingerprint_confirmation_when_expected_fingerprint_matches() {
    let tmp = TempDirGuard::new("oxideswarm_tray_join_v3_confirm_");
    let ox_home_decline = tmp.path().join("oxhome_decline");
    let ox_home_mismatch = tmp.path().join("oxhome_mismatch");
    let ox_home_ok = tmp.path().join("oxhome_ok");
    let ox_home_invite = tmp.path().join("oxhome_invite");
    let args_out = tmp.path().join("argv.txt");
    let stdin_out = tmp.path().join("stdin.txt");
    let kit_dir = tmp.path().join("kit");
    fs::create_dir_all(&kit_dir).unwrap();
    fs::write(kit_dir.join("invite.oxs"), b"encrypted-v3-invite").unwrap();
    let sources = discover_usb_kit_sources(std::slice::from_ref(&kit_dir));
    let pass = RedactedPassphrase::parse("amber-cedar-v3-pass").unwrap();

    // 1. Default non-interactive mode declines cleanly without hanging and names the fingerprint.
    let cfg_decline =
        fake_join_exec_config(&ox_home_decline, "v3_confirm_prompt", &args_out, &stdin_out);
    let err = run_join_from_usb_source(&cfg_decline, &sources[0], Some(&pass)).unwrap_err();
    assert!(
        err.contains("03bb-5a72-005f-b1e0"),
        "expected observed fingerprint in decline error: {err}"
    );
    assert!(!detect_membership_in(Some(&ox_home_decline), &[], false).joined);

    // 2. Wrong pinned fingerprint declines cleanly and writes nothing.
    let cfg_mismatch = fake_join_exec_config(
        &ox_home_mismatch,
        "v3_confirm_prompt",
        &args_out,
        &stdin_out,
    );
    let err = run_join_from_usb_source_with_confirm(
        &cfg_mismatch,
        &sources[0],
        Some(&pass),
        &JoinConfirmMode::ExpectedFingerprint("ffff-ffff-ffff-ffff".to_string()),
    )
    .unwrap_err();
    assert!(
        err.contains("mismatch"),
        "expected mismatch error, got: {err}"
    );
    assert!(!detect_membership_in(Some(&ox_home_mismatch), &[], false).joined);

    // 3. Matching pinned fingerprint approves and completes encrypted USB invite join.
    let cfg_ok = fake_join_exec_config(&ox_home_ok, "v3_confirm_prompt", &args_out, &stdin_out);
    run_join_from_usb_source_with_confirm(
        &cfg_ok,
        &sources[0],
        Some(&pass),
        &JoinConfirmMode::ExpectedFingerprint("03BB-5A72-005F-B1E0".to_string()),
    )
    .expect("v3 USB invite confirmation must succeed when fingerprint matches");
    assert!(detect_membership_in(Some(&ox_home_ok), &[], false).joined);

    // 4. Matching pinned fingerprint also approves piped oxs1-invite:... tokens.
    let (inv_tok, _) = RedactedToken::parse("oxs1-invite:V3_TEST_SECRET.deadbeef").unwrap();
    let cfg_inv =
        fake_join_exec_config(&ox_home_invite, "v3_confirm_prompt", &args_out, &stdin_out);
    let outcome = run_join_with_token_and_confirm(
        &cfg_inv,
        &inv_tok,
        &JoinConfirmMode::ExpectedFingerprint("03bb-5a72-005f-b1e0".to_string()),
    )
    .expect("v3 stdin invite confirmation must succeed when fingerprint matches");
    assert_eq!(outcome.kind, JoinInputKind::Invite);
    assert!(detect_membership_in(Some(&ox_home_invite), &[], false).joined);
}

#[test]
fn v3_unrecognized_confirmation_prompt_declines_without_deadlock() {
    let tmp = TempDirGuard::new("oxideswarm_tray_join_v3_unparseable_");
    let ox_home = tmp.path().join("oxhome");
    let args_out = tmp.path().join("argv.txt");
    let stdin_out = tmp.path().join("stdin.txt");
    let (inv_tok, _) = RedactedToken::parse("oxs1-invite:V3_TEST_SECRET.deadbeef").unwrap();
    let cfg = fake_join_exec_config(
        &ox_home,
        "v3_confirm_unparseable_prompt",
        &args_out,
        &stdin_out,
    );
    let err = run_join_with_token_and_confirm(
        &cfg,
        &inv_tok,
        &JoinConfirmMode::ExpectedFingerprint("03bb-5a72-005f-b1e0".to_string()),
    )
    .unwrap_err();
    assert!(
        err.contains("unrecognized `[y/N]:` prompt"),
        "expected fail-closed unrecognized-prompt error, got: {err}"
    );
    assert!(
        !detect_membership_in(Some(&ox_home), &[], false).joined,
        "declined unrecognized prompt must not write cluster credentials"
    );
}
