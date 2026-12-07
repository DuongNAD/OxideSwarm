//! Binary entrypoint for `oxideswarm-tray` (`TRAY-1`, `TRAY-4`).

#![deny(unsafe_code)]

use clap::Parser;
use oxideswarm_tray::control::{default_log_dir, resolve_oxideswarm_home, ControlClient};
use oxideswarm_tray::fullscreen::DEFAULT_RESUME_DELAY;
use oxideswarm_tray::join::{
    default_usb_mount_roots, detect_membership_in, discover_usb_kit_sources,
    read_join_token_from_reader, read_passphrase_from_reader,
    run_join_from_usb_source_with_confirm, run_join_with_token_and_confirm, JoinConfirmMode,
    JoinExecConfig, MembershipStatus, UsbKitSourceKind,
};
use oxideswarm_tray::launchd::{
    install_and_start as launchd_install, start as launchd_start, status as launchd_status,
    stop as launchd_stop, uninstall as launchd_uninstall, LaunchdConfig, DEFAULT_LAUNCHD_LABEL,
};
use oxideswarm_tray::platform::{run_app, TrayAppConfig};
use oxideswarm_tray::state::{derive_view, ControlPollState, SupervisorPhase};
use oxideswarm_tray::supervisor::SupervisorConfig;
use oxideswarm_tray::update::{apply_verified_update, check_for_updates, UpdateExecConfig};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "oxideswarm-tray",
    version,
    about = "OxideSwarm contributor tray app (starts and watches the background worker)"
)]
struct Cli {
    /// Path to the `oxideswarm` executable (defaults to sibling `oxideswarm` binary).
    #[arg(long, value_name = "PATH")]
    worker_bin: Option<PathBuf>,

    /// Attach to an already-running worker instead of starting and supervising one.
    #[arg(long)]
    no_spawn: bool,

    /// Worker instance name (`--name`), shared between the tray control poll and worker child.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,

    /// Explicit worker control pipe name or Unix domain socket path.
    #[arg(long, value_name = "PATH_OR_PIPE")]
    control_socket: Option<PathBuf>,

    /// Directory opened by "Open logs" and used for supervised worker logs.
    #[arg(long, value_name = "DIR")]
    log_dir: Option<PathBuf>,

    /// Worker status poll interval in milliseconds (default: 2000 ms per design 0112).
    #[arg(long, default_value_t = 2000)]
    poll_interval_ms: u64,

    /// Disable automatic pause while a full-screen application runs (TRAY-4).
    #[arg(long)]
    no_fullscreen_pause: bool,

    /// Seconds to wait after a full-screen program closes before resuming (default: 60 s).
    #[arg(long, default_value_t = DEFAULT_RESUME_DELAY.as_secs())]
    fullscreen_resume_delay_secs: u64,

    /// Query the running worker once and print status (useful on headless Linux), then exit.
    #[arg(long)]
    status: bool,

    /// Print `--status`, `--launchd-*`, `--membership-status`, `--join-*`, or `--*-update*` output as JSON.
    #[arg(long)]
    json: bool,

    /// Install per-user macOS LaunchAgent plist and start it via `launchctl`.
    #[arg(long, group = "launchd_action")]
    launchd_install: bool,

    /// Stop and remove the per-user macOS LaunchAgent plist.
    #[arg(long, group = "launchd_action")]
    launchd_uninstall: bool,

    /// Start or kickstart the installed per-user macOS LaunchAgent.
    #[arg(long, group = "launchd_action")]
    launchd_start: bool,

    /// Stop the running per-user macOS LaunchAgent via `launchctl bootout`.
    #[arg(long, group = "launchd_action")]
    launchd_stop: bool,

    /// Query installation and `launchctl` status of the macOS LaunchAgent.
    #[arg(long, group = "launchd_action")]
    launchd_status: bool,

    /// Custom macOS LaunchAgent label (default: `com.oxideswarm.tray`).
    #[arg(long, default_value = DEFAULT_LAUNCHD_LABEL, value_name = "LABEL")]
    launchd_label: String,

    /// Override LaunchAgents directory for `--launchd-*` commands and plist tests.
    #[arg(long, value_name = "DIR")]
    launchd_plist_dir: Option<PathBuf>,

    /// Check whether this machine holds local cluster membership credentials and discovered USB kits.
    #[arg(long, group = "join_action")]
    membership_status: bool,

    /// Read a join token or invite from standard input and run `oxideswarm join` (never logged).
    #[arg(long, group = "join_action")]
    join_stdin: bool,

    /// Scan `<DIR>` for an OxideSwarm USB setup kit (`invite.oxs` or `join.token`) and join.
    #[arg(long, value_name = "DIR", group = "join_action")]
    join_usb_dir: Option<PathBuf>,

    /// Pass `--no-doctor` to `oxideswarm join` during `--join-stdin` or `--join-usb-dir`.
    #[arg(long)]
    join_no_doctor: bool,

    /// Pass `--replace-secret` to `oxideswarm join` during `--join-stdin` or `--join-usb-dir`.
    #[arg(long)]
    join_replace_secret: bool,

    /// Pass `--replace-master` to `oxideswarm join` during `--join-stdin` or `--join-usb-dir`.
    #[arg(long)]
    join_replace_master: bool,

    /// Approve a `--no-approval` v3 invite non-interactively ONLY if the live master fingerprint matches.
    #[arg(long, value_name = "FINGERPRINT")]
    join_confirm_fingerprint: Option<String>,

    /// Check for a newer verified OxideSwarm release without downloading (`oxideswarm update --check`).
    #[arg(long, group = "update_action")]
    check_updates: bool,

    /// Download, verify (`SHA256SUMS.sig` + SHA-256), and swap to a newer release via `oxideswarm update`.
    #[arg(long, group = "update_action")]
    apply_update: bool,

    /// Target release version passed to `--apply-update` (never downgrades).
    #[arg(long, value_name = "VERSION")]
    update_version: Option<String>,

    /// Extra arguments forwarded verbatim to `oxideswarm worker ...`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    worker_args: Vec<String>,
}

fn resolve_default_worker_bin() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "oxideswarm.exe"
    } else {
        "oxideswarm"
    };
    if let Ok(self_exe) = std::env::current_exe() {
        if let Some(dir) = self_exe.parent() {
            let sibling = dir.join(exe_name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from(exe_name)
}

fn forward_control_flags(
    args: &mut Vec<String>,
    name: Option<&str>,
    control_socket: Option<&Path>,
) {
    if let Some(worker_name) = name {
        let has_name = args
            .iter()
            .any(|a| a == "--name" || a.starts_with("--name="));
        if !has_name {
            args.push("--name".to_string());
            args.push(worker_name.to_string());
        }
    }
    if let Some(sock) = control_socket {
        let has_sock = args
            .iter()
            .any(|a| a == "--control-socket" || a.starts_with("--control-socket="));
        if !has_sock {
            args.push("--control-socket".to_string());
            args.push(sock.to_string_lossy().into_owned());
        }
    }
}

fn run_status_once(client: Option<&ControlClient>, json_out: bool) -> ExitCode {
    let Some(client) = client else {
        eprintln!("could not resolve local worker control endpoint");
        return ExitCode::from(1);
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("failed to initialize async runtime: {err}");
            return ExitCode::from(1);
        }
    };
    match rt.block_on(client.poll_status()) {
        Ok(snap) => {
            let view = derive_view(
                &ControlPollState::Connected(Box::new(snap.clone())),
                &SupervisorPhase::External,
                false,
                false,
            );
            if json_out {
                let mut payload = serde_json::to_value(&snap).unwrap_or_default();
                if let Some(obj) = payload.as_object_mut() {
                    if let Ok(icon_val) = serde_json::to_value(view.icon_state) {
                        obj.insert("icon_state".to_string(), icon_val);
                    }
                    obj.insert(
                        "macos_title".to_string(),
                        serde_json::Value::String(view.macos_title.clone()),
                    );
                    obj.insert(
                        "status_line".to_string(),
                        serde_json::Value::String(view.status_line.clone()),
                    );
                    if let Ok(view_val) = serde_json::to_value(&view) {
                        obj.insert("view".to_string(), view_val);
                    }
                }
                match serde_json::to_string_pretty(&payload) {
                    Ok(body) => println!("{body}"),
                    Err(err) => {
                        eprintln!("failed to serialize status JSON: {err}");
                        return ExitCode::from(1);
                    }
                }
            } else {
                println!("{}", view.status_line);
                println!("Endpoint: {}", client.display_target());
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if json_out {
                let err_json = serde_json::json!({
                    "error": err,
                    "endpoint": client.display_target(),
                });
                println!("{err_json}");
            } else {
                eprintln!(
                    "worker control unavailable at {}: {err}",
                    client.display_target()
                );
            }
            ExitCode::from(1)
        }
    }
}

fn run_launchd_cli(cli: &Cli, cfg: &LaunchdConfig) -> Option<ExitCode> {
    let res = if cli.launchd_install {
        Some(launchd_install(cfg))
    } else if cli.launchd_uninstall {
        Some(launchd_uninstall(cfg))
    } else if cli.launchd_start {
        Some(launchd_start(cfg))
    } else if cli.launchd_stop {
        Some(launchd_stop(cfg))
    } else if cli.launchd_status {
        Some(launchd_status(cfg))
    } else {
        None
    }?;

    match res {
        Ok(st) => {
            if cli.json {
                match serde_json::to_string_pretty(&st) {
                    Ok(body) => println!("{body}"),
                    Err(err) => {
                        eprintln!("failed to serialize launchd status JSON: {err}");
                        return Some(ExitCode::from(1));
                    }
                }
            } else {
                println!("{st:?}");
            }
            Some(ExitCode::SUCCESS)
        }
        Err(err) => {
            if cli.json {
                println!("{}", serde_json::json!({ "error": err }));
            } else {
                eprintln!("launchd command failed: {err}");
            }
            Some(ExitCode::from(1))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsbInvitePassphraseMode {
    ReadPipedStdin,
    InheritInteractiveTerminal,
}

fn validate_join_stdin_non_tty(stdin_is_terminal: bool) -> Result<(), String> {
    if stdin_is_terminal {
        Err(
            "refusing to read join credential from an interactive terminal because input would echo in plaintext; pipe stdin (for example `oxideswarm-tray --join-stdin < token.file`) or run interactive `oxideswarm join`"
                .to_string(),
        )
    } else {
        Ok(())
    }
}

fn decide_usb_invite_passphrase_mode(
    stdin_is_terminal: bool,
    has_confirm_fingerprint: bool,
) -> Result<UsbInvitePassphraseMode, String> {
    if !stdin_is_terminal {
        Ok(UsbInvitePassphraseMode::ReadPipedStdin)
    } else if has_confirm_fingerprint {
        Err(
            "refusing to read USB kit passphrase from an interactive terminal with `--join-confirm-fingerprint` because input would echo in plaintext; pipe the passphrase on stdin or omit `--join-confirm-fingerprint` to use interactive `oxideswarm join --invite-file`"
                .to_string(),
        )
    } else {
        Ok(UsbInvitePassphraseMode::InheritInteractiveTerminal)
    }
}

fn run_join_cli(
    cli: &Cli,
    join_cfg: &JoinExecConfig,
    membership: &MembershipStatus,
) -> Option<ExitCode> {
    if cli.membership_status {
        let usb_roots = default_usb_mount_roots();
        let usb_sources = discover_usb_kit_sources(&usb_roots);
        if cli.json {
            let payload = serde_json::json!({
                "membership": membership,
                "usb_sources": usb_sources,
            });
            match serde_json::to_string_pretty(&payload) {
                Ok(body) => println!("{body}"),
                Err(err) => {
                    eprintln!("failed to serialize membership status JSON: {err}");
                    return Some(ExitCode::from(1));
                }
            }
        } else {
            println!(
                "Joined: {} (cluster.secret={}, node.key={}, config={}, override={})",
                membership.joined,
                membership.has_cluster_secret,
                membership.has_node_key,
                membership.has_config,
                membership.explicit_worker_override
            );
            println!("USB kit sources found: {}", usb_sources.len());
        }
        return Some(ExitCode::SUCCESS);
    }

    let confirm_mode = match &cli.join_confirm_fingerprint {
        Some(fp) => JoinConfirmMode::ExpectedFingerprint(fp.clone()),
        None => JoinConfirmMode::DeclineNonInteractive,
    };

    if cli.join_stdin {
        let res = validate_join_stdin_non_tty(std::io::stdin().is_terminal()).and_then(|()| {
            read_join_token_from_reader(std::io::stdin().lock()).and_then(|(token, _)| {
                run_join_with_token_and_confirm(join_cfg, &token, &confirm_mode)
            })
        });
        return Some(print_join_result(res, cli.json));
    }

    if let Some(usb_dir) = &cli.join_usb_dir {
        let sources = discover_usb_kit_sources(std::slice::from_ref(usb_dir));
        let res = match sources.first() {
            Some(source) => match source.kind {
                UsbKitSourceKind::EncryptedInviteFile => decide_usb_invite_passphrase_mode(
                    std::io::stdin().is_terminal(),
                    cli.join_confirm_fingerprint.is_some(),
                )
                .and_then(|mode| match mode {
                    UsbInvitePassphraseMode::ReadPipedStdin => {
                        read_passphrase_from_reader(std::io::stdin().lock()).and_then(|pass| {
                            run_join_from_usb_source_with_confirm(
                                join_cfg,
                                source,
                                Some(&pass),
                                &confirm_mode,
                            )
                        })
                    }
                    UsbInvitePassphraseMode::InheritInteractiveTerminal => {
                        run_join_from_usb_source_with_confirm(join_cfg, source, None, &confirm_mode)
                    }
                }),
                UsbKitSourceKind::JoinTokenFile => {
                    run_join_from_usb_source_with_confirm(join_cfg, source, None, &confirm_mode)
                }
            },
            None => Err(format!(
                "no valid `invite.oxs` or `join.token` found in {}",
                usb_dir.display()
            )),
        };
        return Some(print_join_result(res, cli.json));
    }

    None
}

fn print_join_result(
    res: Result<oxideswarm_tray::join::JoinOutcome, String>,
    json_out: bool,
) -> ExitCode {
    match res {
        Ok(outcome) => {
            if json_out {
                match serde_json::to_string_pretty(&outcome) {
                    Ok(body) => println!("{body}"),
                    Err(err) => {
                        eprintln!("failed to serialize join result JSON: {err}");
                        return ExitCode::from(1);
                    }
                }
            } else {
                println!("{} ({:?})", outcome.summary, outcome.kind);
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if json_out {
                println!("{}", serde_json::json!({ "error": err }));
            } else {
                eprintln!("{err}");
            }
            ExitCode::from(1)
        }
    }
}

fn run_update_cli(cli: &Cli, update_cfg: &UpdateExecConfig) -> Option<ExitCode> {
    if cli.check_updates {
        let outcome = check_for_updates(update_cfg);
        let code = ExitCode::from(outcome.exit_code());
        if cli.json {
            match serde_json::to_string_pretty(&outcome) {
                Ok(text) => println!("{text}"),
                Err(err) => {
                    eprintln!("failed to serialize update check outcome: {err}");
                    return Some(ExitCode::from(1));
                }
            }
        } else {
            println!("{}", outcome.summary());
        }
        return Some(code);
    }

    if cli.apply_update {
        let outcome = apply_verified_update(update_cfg, cli.update_version.as_deref());
        let code = ExitCode::from(outcome.exit_code());
        if cli.json {
            match serde_json::to_string_pretty(&outcome) {
                Ok(text) => println!("{text}"),
                Err(err) => {
                    eprintln!("failed to serialize update apply outcome: {err}");
                    return Some(ExitCode::from(1));
                }
            }
        } else {
            println!("{}", outcome.summary());
        }
        return Some(code);
    }

    None
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let cli = Cli::parse();
    let log_dir = cli.log_dir.clone().unwrap_or_else(default_log_dir);
    let tray_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("oxideswarm-tray"));
    let ox_home = resolve_oxideswarm_home();
    let worker_bin_resolved = cli
        .worker_bin
        .clone()
        .unwrap_or_else(resolve_default_worker_bin);
    let mut join_cfg = JoinExecConfig::for_cli(worker_bin_resolved.clone(), ox_home.clone());
    join_cfg.no_doctor = cli.join_no_doctor;
    join_cfg.replace_secret = cli.join_replace_secret;
    join_cfg.replace_master = cli.join_replace_master;
    let update_cfg = UpdateExecConfig::for_cli(worker_bin_resolved.clone(), ox_home.clone());

    let membership = detect_membership_in(ox_home.as_deref(), &cli.worker_args, true);

    let launchd_cfg = LaunchdConfig {
        label: cli.launchd_label.clone(),
        tray_bin,
        worker_bin: cli.worker_bin.clone(),
        worker_name: cli.name.clone(),
        control_socket: cli.control_socket.clone(),
        log_dir: log_dir.clone(),
        oxideswarm_home: ox_home,
        worker_args: cli.worker_args.clone(),
        plist_dir: cli.launchd_plist_dir.clone(),
    };

    if let Some(code) = run_launchd_cli(&cli, &launchd_cfg) {
        return code;
    }

    if let Some(code) = run_join_cli(&cli, &join_cfg, &membership) {
        return code;
    }

    if let Some(code) = run_update_cli(&cli, &update_cfg) {
        return code;
    }

    let client = ControlClient::resolve(cli.control_socket.as_deref(), cli.name.as_deref());

    if cli.status {
        return run_status_once(client.as_ref(), cli.json);
    }

    let supervisor = if cli.no_spawn {
        None
    } else {
        let mut args = cli.worker_args;
        forward_control_flags(
            &mut args,
            cli.name.as_deref(),
            cli.control_socket.as_deref(),
        );
        let mut cfg = SupervisorConfig::new(worker_bin_resolved, args);
        cfg.log_file = Some(log_dir.join("worker.log"));
        Some(cfg)
    };

    let app_cfg = TrayAppConfig {
        supervisor,
        control_endpoint: client,
        log_dir,
        poll_interval: Duration::from_millis(cli.poll_interval_ms.max(200)),
        fullscreen_guard_enabled: !cli.no_fullscreen_pause,
        fullscreen_resume_delay: Duration::from_secs(cli.fullscreen_resume_delay_secs),
        launchd: cfg!(target_os = "macos").then_some(launchd_cfg),
        join: Some(join_cfg),
        update: Some(update_cfg),
        usb_search_roots: Vec::new(),
        initial_joined: membership.joined,
    };

    match run_app(app_cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("oxideswarm-tray failed: {err}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_control_flags_appends_only_when_missing() {
        let mut args = vec!["--isolation".to_string(), "fs".to_string()];
        forward_control_flags(&mut args, Some("rig-1"), Some(Path::new("pipe-a")));
        assert_eq!(
            args,
            vec![
                "--isolation",
                "fs",
                "--name",
                "rig-1",
                "--control-socket",
                "pipe-a"
            ]
        );

        let mut existing = vec!["--name=already".to_string()];
        forward_control_flags(&mut existing, Some("rig-1"), None);
        assert_eq!(existing, vec!["--name=already"]);
    }

    #[test]
    fn join_stdin_and_usb_confirm_fingerprint_refuse_interactive_tty_to_prevent_echo() {
        assert!(validate_join_stdin_non_tty(false).is_ok());
        let tty_err = validate_join_stdin_non_tty(true).unwrap_err();
        assert!(
            tty_err.contains("interactive terminal") && tty_err.contains("echo"),
            "unexpected --join-stdin TTY refusal: {tty_err}"
        );

        assert_eq!(
            decide_usb_invite_passphrase_mode(false, false).unwrap(),
            UsbInvitePassphraseMode::ReadPipedStdin
        );
        assert_eq!(
            decide_usb_invite_passphrase_mode(false, true).unwrap(),
            UsbInvitePassphraseMode::ReadPipedStdin
        );
        assert_eq!(
            decide_usb_invite_passphrase_mode(true, false).unwrap(),
            UsbInvitePassphraseMode::InheritInteractiveTerminal
        );
        let usb_tty_err = decide_usb_invite_passphrase_mode(true, true).unwrap_err();
        assert!(
            usb_tty_err.contains("interactive terminal") && usb_tty_err.contains("echo"),
            "unexpected --join-usb-dir TTY refusal: {usb_tty_err}"
        );
    }

    #[test]
    fn tray_update_cli_flags_parse_and_conflict_cleanly() {
        let check = Cli::try_parse_from(["oxideswarm-tray", "--check-updates", "--json"]).unwrap();
        assert!(check.check_updates);
        assert!(check.json);

        let apply = Cli::try_parse_from([
            "oxideswarm-tray",
            "--apply-update",
            "--update-version",
            "0.4.9",
            "--json",
        ])
        .unwrap();
        assert!(apply.apply_update);
        assert_eq!(apply.update_version.as_deref(), Some("0.4.9"));

        assert!(
            Cli::try_parse_from(["oxideswarm-tray", "--check-updates", "--apply-update"]).is_err(),
            "--check-updates and --apply-update must be mutually exclusive"
        );
    }
}
