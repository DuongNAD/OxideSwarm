//! Binary entrypoint for `oxideswarm-tray` (`TRAY-1`, `TRAY-4`).

#![deny(unsafe_code)]

use clap::Parser;
use oxideswarm_tray::control::{default_log_dir, resolve_oxideswarm_home, ControlClient};
use oxideswarm_tray::fullscreen::DEFAULT_RESUME_DELAY;
use oxideswarm_tray::launchd::{
    install_and_start as launchd_install, start as launchd_start, status as launchd_status,
    stop as launchd_stop, uninstall as launchd_uninstall, LaunchdConfig, DEFAULT_LAUNCHD_LABEL,
};
use oxideswarm_tray::platform::{run_app, TrayAppConfig};
use oxideswarm_tray::state::{derive_view, ControlPollState, SupervisorPhase};
use oxideswarm_tray::supervisor::SupervisorConfig;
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

    /// Print `--status` or `--launchd-*` output as JSON.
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

fn build_status_payload(
    snap: &rusty_grid_worker::control::ControlStatusSnapshot,
    fullscreen_guard_enabled: bool,
) -> (oxideswarm_tray::state::MenuViewModel, serde_json::Value) {
    let view = derive_view(
        &ControlPollState::Connected(Box::new(snap.clone())),
        &SupervisorPhase::External,
        fullscreen_guard_enabled,
        false,
    );
    let mut payload = serde_json::to_value(snap).unwrap_or_default();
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
    (view, payload)
}

fn run_status_once(
    client: Option<&ControlClient>,
    json_out: bool,
    fullscreen_guard_enabled: bool,
) -> ExitCode {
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
            let (view, payload) = build_status_payload(&snap, fullscreen_guard_enabled);
            if json_out {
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

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let cli = Cli::parse();
    let log_dir = cli.log_dir.clone().unwrap_or_else(default_log_dir);
    let tray_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("oxideswarm-tray"));
    let launchd_cfg = LaunchdConfig {
        label: cli.launchd_label.clone(),
        tray_bin,
        worker_bin: cli.worker_bin.clone(),
        worker_name: cli.name.clone(),
        control_socket: cli.control_socket.clone(),
        log_dir: log_dir.clone(),
        oxideswarm_home: resolve_oxideswarm_home(),
        worker_args: cli.worker_args.clone(),
        plist_dir: cli.launchd_plist_dir.clone(),
    };

    if let Some(code) = run_launchd_cli(&cli, &launchd_cfg) {
        return code;
    }

    let client = ControlClient::resolve(cli.control_socket.as_deref(), cli.name.as_deref());

    if cli.status {
        return run_status_once(client.as_ref(), cli.json, !cli.no_fullscreen_pause);
    }

    let supervisor = if cli.no_spawn {
        None
    } else {
        let bin = cli.worker_bin.unwrap_or_else(resolve_default_worker_bin);
        let mut args = cli.worker_args;
        forward_control_flags(
            &mut args,
            cli.name.as_deref(),
            cli.control_socket.as_deref(),
        );
        let mut cfg = SupervisorConfig::new(bin, args);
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
    fn status_payload_reflects_fullscreen_guard_flag() {
        use rusty_grid_worker::control::{
            ControlStatusSnapshot, WorkerControlState, WorkerLimitsConfig,
        };
        let snap = ControlStatusSnapshot {
            worker_id: uuid::Uuid::nil(),
            worker_name: "win2-tray".to_string(),
            state: WorkerControlState::Running,
            paused_until_epoch_ms: None,
            reason: None,
            detail: None,
            no_gpu_tasks: false,
            active_tasks: 0,
            limits: WorkerLimitsConfig::default(),
            config_path: None,
            connected: Some(true),
            link_kind: None,
            last_error: None,
            master_addr: Some("127.0.0.1:8088".to_string()),
            dashboard_url: Some("http://127.0.0.1:8080".to_string()),
            tasks_started: 0,
            control_server_error: None,
        };

        let (view_on, payload_on) = build_status_payload(&snap, true);
        assert!(view_on.fullscreen_guard_enabled);
        assert_eq!(payload_on["view"]["fullscreen_guard_enabled"], true);

        let (view_off, payload_off) = build_status_payload(&snap, false);
        assert!(!view_off.fullscreen_guard_enabled);
        assert_eq!(payload_off["view"]["fullscreen_guard_enabled"], false);
    }
}
