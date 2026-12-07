//! Cross-platform tray runner, native menu wiring (`tray-icon` + `muda`), and backend loop.

use crate::control::ControlClient;
use crate::fullscreen::{
    probe_fullscreen, FullscreenAction, FullscreenGuard, FULLSCREEN_PAUSE_REASON,
};
use crate::join::{
    default_usb_mount_roots, detect_membership_in, discover_usb_kit_sources,
    prompt_hidden_passphrase_dialog, prompt_hidden_token_dialog,
    run_join_from_usb_source_with_confirm, run_join_with_token_and_confirm, JoinConfirmMode,
    JoinExecConfig, UsbKitSourceKind,
};
use crate::launchd::LaunchdConfig;
use crate::state::{
    check_first_task_notice, derive_view, pause_until_1h_ms, validate_dashboard_url,
    ControlPollState, MenuViewModel, SupervisorPhase,
};
use crate::supervisor::{SupervisorConfig, WorkerSupervisor};
use crate::update::{
    run_update_apply, run_update_check, TrayUpdateApplyOutcome, TrayUpdateCheckOutcome,
    TrayUpdateState, UpdateExecConfig,
};
use rusty_grid_worker::control::{WorkerControlState, WorkerLimitsConfig};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc as tokio_mpsc;

const LEGACY_CONTROL_GRACE: Duration = Duration::from_secs(10);
const RELEASES_URL: &str = "https://github.com/DuongNAD/OxideSwarm/releases";

/// Runtime configuration for the tray application.
#[derive(Debug, Clone)]
pub struct TrayAppConfig {
    pub supervisor: Option<SupervisorConfig>,
    pub control_endpoint: Option<ControlClient>,
    pub log_dir: PathBuf,
    pub poll_interval: Duration,
    pub fullscreen_guard_enabled: bool,
    pub fullscreen_resume_delay: Duration,
    pub launchd: Option<LaunchdConfig>,
    pub join: Option<JoinExecConfig>,
    pub update: Option<UpdateExecConfig>,
    pub usb_search_roots: Vec<PathBuf>,
    pub initial_joined: bool,
}

/// User-initiated command sent from the native tray menu to the backend loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    PauseFor1h,
    PauseUntilResume,
    Resume,
    SetLimit { key: String, value: String },
    ToggleFullscreenGuard,
    ToggleLaunchAtLogin,
    JoinFromUsbKit,
    JoinWithTokenDialog,
    OpenDashboard,
    OpenLogs,
    CheckUpdates,
    Quit,
}

/// Safely opens an `http://` or `https://` URL using the OS default browser without a shell.
pub fn open_url(raw: &str) -> Result<(), String> {
    let url = validate_dashboard_url(raw)
        .ok_or_else(|| format!("refusing non-http(s) or malformed URL '{raw}'"))?;
    launch_os_open(&url)
}

/// Safely opens a local directory path in the system file manager without a shell.
pub fn open_path(path: &Path) -> Result<(), String> {
    if let Err(err) = std::fs::create_dir_all(path) {
        tracing::debug!("create_dir_all({}) skipped: {err}", path.display());
    }
    let target = path.to_string_lossy().into_owned();
    launch_os_open(&target)
}

fn launch_os_open(arg: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let program = "explorer.exe";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let program = "xdg-open";

    Command::new(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch '{program}': {e}"))
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Returns `true` when disabling the fullscreen guard should immediately resume the worker
/// because the worker is currently paused by the fullscreen guard (never resumes manual pauses
/// or automatic contributor-limit holds).
pub fn should_resume_on_guard_disable(
    poll_state: &ControlPollState,
    legacy_fallback: bool,
) -> bool {
    if legacy_fallback {
        return false;
    }
    matches!(
        poll_state,
        ControlPollState::Connected(snap)
            if snap.state == WorkerControlState::Paused
                && snap.reason.as_deref() == Some(FULLSCREEN_PAUSE_REASON)
    )
}

/// Returns whether a tray Limits submenu preset choice matches the worker's active limits.
pub fn limit_choice_is_checked(choice_id: &str, limits: &WorkerLimitsConfig) -> bool {
    match choice_id {
        "cpu_none" => limits.local_max_cpu_pct.is_none(),
        "cpu_25" => limits.local_max_cpu_pct == Some(25),
        "cpu_50" => limits.local_max_cpu_pct == Some(50),
        "cpu_75" => limits.local_max_cpu_pct == Some(75),
        "cpu_90" => limits.local_max_cpu_pct == Some(90),
        "hours_all" => limits.hours.is_none(),
        "hours_night" => limits.hours.as_deref() == Some("22:00-07:00"),
        "hours_offwork" => limits.hours.as_deref() == Some("18:00-08:00"),
        "hours_day" => limits.hours.as_deref() == Some("09:00-17:00"),
        "cap_none" => limits.max_task_hours_per_day.is_none(),
        "cap_2" => limits
            .max_task_hours_per_day
            .is_some_and(|h| (h - 2.0).abs() < 1e-6),
        "cap_4" => limits
            .max_task_hours_per_day
            .is_some_and(|h| (h - 4.0).abs() < 1e-6),
        "cap_8" => limits
            .max_task_hours_per_day
            .is_some_and(|h| (h - 8.0).abs() < 1e-6),
        "cap_12" => limits
            .max_task_hours_per_day
            .is_some_and(|h| (h - 12.0).abs() < 1e-6),
        _ => false,
    }
}

/// Runs the tray app until the user quits or an interrupt signal arrives.
pub fn run_app(config: TrayAppConfig) -> Result<(), String> {
    let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<TrayCommand>();
    let (view_tx, view_rx) = mpsc::channel::<MenuViewModel>();
    let log_dir = config.log_dir.clone();

    let mut initial_view = derive_view(
        &ControlPollState::Pending,
        if config.supervisor.is_some() {
            if config.initial_joined {
                &SupervisorPhase::Starting
            } else {
                &SupervisorPhase::NotJoined
            }
        } else {
            &SupervisorPhase::External
        },
        config.fullscreen_guard_enabled,
        false,
    );
    initial_view.launch_at_login = probe_launch_at_login(config.launchd.as_ref());

    let backend_handle = std::thread::Builder::new()
        .name("oxideswarm-tray-backend".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    tracing::error!("failed to build tokio runtime for tray backend: {err}");
                    return;
                }
            };
            rt.block_on(run_backend_loop(config, cmd_rx, view_tx));
        })
        .map_err(|e| format!("failed to spawn tray backend thread: {e}"))?;

    let ui_res = run_platform_ui(initial_view, log_dir, cmd_tx.clone(), view_rx);
    let _ = cmd_tx.send(TrayCommand::Quit);
    let backend_panicked = backend_handle.join().is_err();
    if backend_panicked {
        tracing::error!("tray backend thread panicked");
        if ui_res.is_ok() {
            return Err("tray backend thread panicked".to_string());
        }
    }
    ui_res
}

fn probe_launch_at_login(cfg: Option<&LaunchdConfig>) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let cfg = cfg?;
        let installed = cfg.plist_path().ok().is_some_and(|p| p.is_file());
        Some(installed)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        None
    }
}

struct BackendState<'a> {
    config: &'a TrayAppConfig,
    supervisor: Option<WorkerSupervisor>,
    sup_phase: SupervisorPhase,
    sup_running_since: Option<Instant>,
    poll_state: ControlPollState,
    guard: FullscreenGuard,
    first_task_notified: bool,
    legacy_fallback: bool,
    launch_at_login: Option<bool>,
    update_state: TrayUpdateState,
    last_view: Option<MenuViewModel>,
}

impl<'a> BackendState<'a> {
    fn new(config: &'a TrayAppConfig, supervisor: Option<WorkerSupervisor>) -> Self {
        let sup_phase = if supervisor.is_some() {
            if config.initial_joined {
                SupervisorPhase::Starting
            } else {
                SupervisorPhase::NotJoined
            }
        } else {
            SupervisorPhase::External
        };
        Self {
            config,
            supervisor,
            sup_phase,
            sup_running_since: None,
            poll_state: ControlPollState::Pending,
            guard: FullscreenGuard::new(
                config.fullscreen_guard_enabled,
                config.fullscreen_resume_delay,
            ),
            first_task_notified: false,
            legacy_fallback: false,
            launch_at_login: probe_launch_at_login(config.launchd.as_ref()),
            update_state: TrayUpdateState::Idle,
            last_view: None,
        }
    }

    async fn handle_command(&mut self, cmd: TrayCommand) -> bool {
        match cmd {
            TrayCommand::Quit => return false,
            TrayCommand::PauseFor1h => {
                if self.legacy_fallback {
                    self.stop_supervised_for_pause().await;
                } else if let Some(client) = &self.config.control_endpoint {
                    let until = pause_until_1h_ms(current_epoch_ms());
                    match client
                        .pause(Some(until), Some("contributor paused worker (1h)".into()))
                        .await
                    {
                        Ok(snap) => self.poll_state = ControlPollState::Connected(Box::new(snap)),
                        Err(err) => tracing::warn!("pause (1h) failed: {err}"),
                    }
                }
            }
            TrayCommand::PauseUntilResume => {
                if self.legacy_fallback {
                    self.stop_supervised_for_pause().await;
                } else if let Some(client) = &self.config.control_endpoint {
                    match client
                        .pause(None, Some("contributor paused worker".into()))
                        .await
                    {
                        Ok(snap) => self.poll_state = ControlPollState::Connected(Box::new(snap)),
                        Err(err) => tracing::warn!("pause failed: {err}"),
                    }
                }
            }
            TrayCommand::Resume => {
                if self.sup_phase == SupervisorPhase::StoppedByUser {
                    if let Some(sup) = self.supervisor.as_mut() {
                        sup.start_if_stopped();
                        self.sup_phase = sup.step(Instant::now());
                        if matches!(self.sup_phase, SupervisorPhase::Running { .. }) {
                            self.sup_running_since = Some(Instant::now());
                        }
                    }
                } else if let Some(client) = &self.config.control_endpoint {
                    match client.resume().await {
                        Ok(snap) => self.poll_state = ControlPollState::Connected(Box::new(snap)),
                        Err(err) => tracing::warn!("resume failed: {err}"),
                    }
                }
            }
            TrayCommand::SetLimit { key, value } => {
                if let Some(client) = &self.config.control_endpoint {
                    match client.limits_set(&key, &value).await {
                        Ok(_) => {
                            if let Ok(snap) = client.poll_status().await {
                                self.poll_state = ControlPollState::Connected(Box::new(snap));
                            }
                        }
                        Err(err) => tracing::warn!("limits_set({key}={value}) failed: {err}"),
                    }
                }
            }
            TrayCommand::ToggleFullscreenGuard => {
                self.guard.enabled = !self.guard.enabled;
                if !self.guard.enabled {
                    self.guard.reset();
                    if should_resume_on_guard_disable(&self.poll_state, self.legacy_fallback) {
                        if let Some(client) = &self.config.control_endpoint {
                            match client.resume().await {
                                Ok(snap) => {
                                    self.poll_state = ControlPollState::Connected(Box::new(snap));
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        "resume after disabling fullscreen guard failed: {err}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            TrayCommand::ToggleLaunchAtLogin => {
                #[cfg(target_os = "macos")]
                if let Some(cfg) = &self.config.launchd {
                    let enabled = self.launch_at_login.unwrap_or(false);
                    let res = if enabled {
                        crate::launchd::uninstall(cfg).map(|st| {
                            !matches!(st, crate::launchd::LaunchdStatus::NotInstalled { .. })
                        })
                    } else {
                        crate::launchd::install_and_start(cfg).map(|_| true)
                    };
                    match res {
                        Ok(now_enabled) => self.launch_at_login = Some(now_enabled),
                        Err(err) => tracing::warn!("failed toggling Start at Login: {err}"),
                    }
                }
                #[cfg(not(target_os = "macos"))]
                tracing::info!("Start at Login toggle is only available on macOS");
            }
            TrayCommand::JoinFromUsbKit => {
                if let Some(join_cfg) = &self.config.join {
                    let roots = if self.config.usb_search_roots.is_empty() {
                        default_usb_mount_roots()
                    } else {
                        self.config.usb_search_roots.clone()
                    };
                    let sources = discover_usb_kit_sources(&roots);
                    match sources.first() {
                        Some(source) => {
                            let res = match source.kind {
                                UsbKitSourceKind::EncryptedInviteFile => {
                                    match prompt_hidden_passphrase_dialog() {
                                        Ok(Some(pass)) => Some(
                                            run_join_from_usb_source_with_confirm(
                                                join_cfg,
                                                source,
                                                Some(&pass),
                                                &JoinConfirmMode::GuiPrompt,
                                            ),
                                        ),
                                        Ok(None) => {
                                            tracing::debug!(
                                                "USB setup kit passphrase dialog cancelled by user"
                                            );
                                            None
                                        }
                                        Err(err) => Some(Err(err)),
                                    }
                                }
                                UsbKitSourceKind::JoinTokenFile => Some(
                                    run_join_from_usb_source_with_confirm(
                                        join_cfg,
                                        source,
                                        None,
                                        &JoinConfirmMode::GuiPrompt,
                                    ),
                                ),
                            };
                            if let Some(outcome_res) = res {
                                match outcome_res {
                                    Ok(outcome) => {
                                        tracing::info!(
                                            "joined cluster from USB kit ({:?}): {}",
                                            outcome.kind,
                                            outcome.summary
                                        );
                                        self.activate_after_join();
                                    }
                                    Err(err) => tracing::warn!("USB kit join failed: {err}"),
                                }
                            }
                        }
                        None => tracing::warn!(
                            "no USB setup kit (`invite.oxs` or `join.token`) found on mounted drives"
                        ),
                    }
                }
            }
            TrayCommand::JoinWithTokenDialog => {
                if let Some(join_cfg) = &self.config.join {
                    match prompt_hidden_token_dialog() {
                        Ok(Some((token, _))) => match run_join_with_token_and_confirm(
                            join_cfg,
                            &token,
                            &JoinConfirmMode::GuiPrompt,
                        ) {
                            Ok(outcome) => {
                                tracing::info!(
                                    "joined cluster from pasted credential ({:?}): {}",
                                    outcome.kind,
                                    outcome.summary
                                );
                                self.activate_after_join();
                            }
                            Err(err) => tracing::warn!("cluster join failed: {err}"),
                        },
                        Ok(None) => tracing::debug!("cluster join dialog cancelled by user"),
                        Err(err) => tracing::warn!("{err}"),
                    }
                }
            }
            TrayCommand::OpenDashboard => {
                let url = self
                    .last_view
                    .as_ref()
                    .and_then(|v| v.dashboard_url.as_deref());
                if let Some(url) = url {
                    if let Err(err) = open_url(url) {
                        tracing::warn!("{err}");
                    }
                }
            }
            TrayCommand::OpenLogs => {
                if let Err(err) = open_path(&self.config.log_dir) {
                    tracing::warn!("{err}");
                }
            }
            TrayCommand::CheckUpdates => {
                if let Some(update_cfg) = self.config.update.clone() {
                    if let Some(target_ver) = self
                        .update_state
                        .pending_install_version()
                        .map(str::to_string)
                    {
                        self.update_state = TrayUpdateState::Installing {
                            target_version: target_ver.clone(),
                        };
                        let res = tokio::task::spawn_blocking(move || {
                            run_update_apply(&update_cfg, &target_ver)
                        })
                        .await;
                        match res {
                            Ok(Ok(TrayUpdateApplyOutcome::Applied {
                                target_version,
                                message,
                                ..
                            })) => {
                                tracing::info!("tray update applied: {message}");
                                self.update_state = TrayUpdateState::Installed { target_version };
                                // Cleanly restart the supervised worker on the newly verified binary.
                                if let Some(sup) = self.supervisor.as_mut() {
                                    sup.stop_and_wait().await;
                                    self.sup_running_since = None;
                                    if self.sup_phase != SupervisorPhase::NotJoined
                                        && self.sup_phase != SupervisorPhase::StoppedByUser
                                    {
                                        sup.start_if_stopped();
                                        self.sup_phase = sup.step(Instant::now());
                                        if matches!(self.sup_phase, SupervisorPhase::Running { .. })
                                        {
                                            self.sup_running_since = Some(Instant::now());
                                        }
                                    }
                                }
                            }
                            Ok(Ok(TrayUpdateApplyOutcome::AlreadyUpToDate {
                                current_version,
                                message,
                            })) => {
                                tracing::info!("tray update apply: {message}");
                                self.update_state = TrayUpdateState::UpToDate { current_version };
                            }
                            Ok(Ok(TrayUpdateApplyOutcome::NetworkUnavailable(msg))) => {
                                tracing::warn!("tray update network error: {msg}");
                                self.update_state = TrayUpdateState::Error(msg);
                            }
                            Ok(Ok(TrayUpdateApplyOutcome::VerificationRefused(msg))) => {
                                tracing::error!("tray update verification refused: {msg}");
                                self.update_state = TrayUpdateState::Error(msg);
                            }
                            Ok(Err(err)) => {
                                tracing::warn!("tray update apply failed: {err}");
                                self.update_state = TrayUpdateState::Error(err);
                            }
                            Err(err) => {
                                tracing::warn!("tray update task failed: {err}");
                                self.update_state = TrayUpdateState::Error(err.to_string());
                            }
                        }
                    } else {
                        self.update_state = TrayUpdateState::Checking;
                        let res =
                            tokio::task::spawn_blocking(move || run_update_check(&update_cfg))
                                .await;
                        match res {
                            Ok(Ok(TrayUpdateCheckOutcome::UpToDate {
                                current_version,
                                message,
                            })) => {
                                tracing::info!("tray update check: {message}");
                                self.update_state = TrayUpdateState::UpToDate { current_version };
                            }
                            Ok(Ok(TrayUpdateCheckOutcome::UpdateAvailable {
                                current_version,
                                target_version,
                                asset_name,
                                message,
                            })) => {
                                tracing::info!("tray update check: {message}");
                                self.update_state = TrayUpdateState::Available {
                                    current_version,
                                    target_version,
                                    asset_name,
                                };
                            }
                            Ok(Ok(TrayUpdateCheckOutcome::NetworkUnavailable(msg))) => {
                                tracing::warn!("tray update check network error: {msg}");
                                self.update_state = TrayUpdateState::Error(msg);
                            }
                            Ok(Ok(TrayUpdateCheckOutcome::VerificationRefused(msg))) => {
                                tracing::error!("tray update check verification refused: {msg}");
                                self.update_state = TrayUpdateState::Error(msg);
                            }
                            Ok(Err(err)) => {
                                tracing::warn!("tray update check failed: {err}");
                                self.update_state = TrayUpdateState::Error(err);
                            }
                            Err(err) => {
                                tracing::warn!("tray update check task failed: {err}");
                                self.update_state = TrayUpdateState::Error(err.to_string());
                            }
                        }
                    }
                } else if let Err(err) = open_url(RELEASES_URL) {
                    tracing::warn!("{err}");
                }
            }
        }
        true
    }

    fn activate_after_join(&mut self) {
        if self.sup_phase == SupervisorPhase::NotJoined {
            self.sup_phase = SupervisorPhase::Starting;
            if let Some(sup) = self.supervisor.as_mut() {
                sup.start_if_stopped();
                self.sup_phase = sup.step(Instant::now());
                if matches!(self.sup_phase, SupervisorPhase::Running { .. }) {
                    self.sup_running_since = Some(Instant::now());
                }
            }
        }
    }

    async fn stop_supervised_for_pause(&mut self) {
        if let Some(sup) = self.supervisor.as_mut() {
            sup.stop_and_wait().await;
            self.sup_phase = SupervisorPhase::StoppedByUser;
            self.sup_running_since = None;
        }
    }

    async fn tick(&mut self) {
        let now = Instant::now();
        if self.sup_phase == SupervisorPhase::NotJoined {
            if let Some(join_cfg) = &self.config.join {
                let status = detect_membership_in(join_cfg.oxideswarm_home.as_deref(), &[], true);
                if status.joined {
                    tracing::info!("cluster membership detected; starting supervised worker");
                    self.activate_after_join();
                }
            }
            if self.sup_phase == SupervisorPhase::NotJoined {
                self.guard.evaluate(now, false, None);
                return;
            }
        }
        if let Some(sup) = self.supervisor.as_mut() {
            self.sup_phase = sup.step(now);
            match self.sup_phase {
                SupervisorPhase::Running { .. } => {
                    self.sup_running_since.get_or_insert(now);
                }
                _ => {
                    self.sup_running_since = None;
                }
            }
        }

        let can_poll = !matches!(
            self.sup_phase,
            SupervisorPhase::NotJoined
                | SupervisorPhase::Backoff { .. }
                | SupervisorPhase::StoppedByUser
        );
        if !can_poll {
            self.guard.evaluate(now, false, None);
            return;
        }

        let Some(client) = &self.config.control_endpoint else {
            return;
        };

        match client.poll_status().await {
            Ok(snap) => {
                self.legacy_fallback = false;
                if let Some(notice) = check_first_task_notice(self.first_task_notified, &snap) {
                    tracing::info!("{notice}");
                    self.first_task_notified = true;
                }
                let fs_active = if self.guard.enabled {
                    probe_fullscreen().is_active()
                } else {
                    false
                };
                match self.guard.evaluate(now, fs_active, Some(&snap)) {
                    FullscreenAction::Pause { reason } => {
                        tracing::info!("full-screen activity detected; pausing worker");
                        match client.pause(None, Some(reason)).await {
                            Ok(updated) => {
                                self.poll_state = ControlPollState::Connected(Box::new(updated));
                                return;
                            }
                            Err(err) => tracing::warn!("fullscreen pause failed: {err}"),
                        }
                    }
                    FullscreenAction::Resume => {
                        tracing::info!(
                            "full-screen cooldown elapsed; resuming fullscreen-paused worker"
                        );
                        match client.resume().await {
                            Ok(updated) => {
                                self.poll_state = ControlPollState::Connected(Box::new(updated));
                                return;
                            }
                            Err(err) => tracing::warn!("fullscreen resume failed: {err}"),
                        }
                    }
                    FullscreenAction::None => {}
                }
                self.poll_state = ControlPollState::Connected(Box::new(snap));
            }
            Err(err) => {
                self.guard.evaluate(now, false, None);
                self.poll_state = ControlPollState::Unavailable(err);
                if self
                    .sup_running_since
                    .is_some_and(|t| t.elapsed() >= LEGACY_CONTROL_GRACE)
                {
                    self.legacy_fallback = true;
                }
            }
        }
    }

    fn push_view(&mut self, view_tx: &mpsc::Sender<MenuViewModel>) {
        let mut view = derive_view(
            &self.poll_state,
            &self.sup_phase,
            self.guard.enabled,
            self.legacy_fallback,
        );
        view.launch_at_login = self.launch_at_login;
        view.update_label = self.update_state.menu_label();
        view.update_enabled = self.update_state.is_clickable();
        if self.last_view.as_ref() != Some(&view) {
            self.last_view = Some(view.clone());
            let _ = view_tx.send(view);
        }
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
                return;
            }
            Err(err) => {
                tracing::debug!("failed to register SIGTERM handler: {err}");
            }
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn run_backend_loop(
    config: TrayAppConfig,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<TrayCommand>,
    view_tx: mpsc::Sender<MenuViewModel>,
) {
    let supervisor = config.supervisor.clone().map(WorkerSupervisor::new);
    let mut state = BackendState::new(&config, supervisor);
    let mut interval = tokio::time::interval(config.poll_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                if !state.handle_command(cmd).await {
                    break;
                }
                state.push_view(&view_tx);
            }
            _ = wait_for_shutdown_signal() => {
                tracing::info!("received shutdown signal; stopping worker");
                break;
            }
            _ = interval.tick() => {
                state.tick().await;
                state.push_view(&view_tx);
            }
        }
    }

    if let Some(sup) = state.supervisor.as_mut() {
        sup.stop_and_wait().await;
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn run_platform_ui(
    initial_view: MenuViewModel,
    _log_dir: PathBuf,
    cmd_tx: tokio_mpsc::UnboundedSender<TrayCommand>,
    view_rx: mpsc::Receiver<MenuViewModel>,
) -> Result<(), String> {
    native_ui::run(initial_view, cmd_tx, view_rx)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn run_platform_ui(
    initial_view: MenuViewModel,
    _log_dir: PathBuf,
    _cmd_tx: tokio_mpsc::UnboundedSender<TrayCommand>,
    view_rx: mpsc::Receiver<MenuViewModel>,
) -> Result<(), String> {
    tracing::info!(
        "running in headless tray supervisor mode (use `oxideswarm-tray --status` to inspect state)"
    );
    tracing::info!("{}", initial_view.status_line);
    while let Ok(view) = view_rx.recv() {
        tracing::info!("{} [{}]", view.status_line, view.icon_state.as_str());
    }
    Ok(())
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod native_ui {
    use super::{limit_choice_is_checked, TrayCommand};
    use crate::state::{render_icon_rgba, MenuViewModel, TrayIconState};
    use muda::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use std::sync::mpsc;
    use tokio::sync::mpsc as tokio_mpsc;
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    const ID_STATUS: &str = "status";
    const ID_PAUSE_1H: &str = "pause_1h";
    const ID_PAUSE_INDEF: &str = "pause_indef";
    const ID_RESUME: &str = "resume";
    const ID_ALLOW_GPU: &str = "limit_allow_gpu";
    const ID_FULLSCREEN_PAUSE: &str = "limit_fullscreen_pause";
    const ID_PAUSE_BATTERY: &str = "limit_battery";
    const ID_PAUSE_METERED: &str = "limit_metered";
    const ID_OPEN_DASHBOARD: &str = "open_dashboard";
    const ID_OPEN_LOGS: &str = "open_logs";
    const ID_JOIN_USB: &str = "join_usb_kit";
    const ID_JOIN_TOKEN: &str = "join_token_dialog";
    const ID_LAUNCH_AT_LOGIN: &str = "launch_at_login";
    const ID_CHECK_UPDATES: &str = "check_updates";
    const ID_QUIT: &str = "quit";

    const LIMIT_CHOICES: &[(&str, &str, &str)] = &[
        ("cpu_none", "local_max_cpu_pct", "none"),
        ("cpu_25", "local_max_cpu_pct", "25"),
        ("cpu_50", "local_max_cpu_pct", "50"),
        ("cpu_75", "local_max_cpu_pct", "75"),
        ("cpu_90", "local_max_cpu_pct", "90"),
        ("hours_all", "hours", "none"),
        ("hours_night", "hours", "22:00-07:00"),
        ("hours_offwork", "hours", "18:00-08:00"),
        ("hours_day", "hours", "09:00-17:00"),
        ("cap_none", "max_task_hours_per_day", "none"),
        ("cap_2", "max_task_hours_per_day", "2"),
        ("cap_4", "max_task_hours_per_day", "4"),
        ("cap_8", "max_task_hours_per_day", "8"),
        ("cap_12", "max_task_hours_per_day", "12"),
    ];

    struct MenuHandles {
        status: MenuItem,
        pause_1h: MenuItem,
        pause_indef: MenuItem,
        resume: MenuItem,
        limits_submenu: Submenu,
        allow_gpu: CheckMenuItem,
        fullscreen_pause: CheckMenuItem,
        pause_battery: CheckMenuItem,
        pause_metered: CheckMenuItem,
        limit_choices: Vec<(&'static str, CheckMenuItem)>,
        open_dashboard: MenuItem,
        join_usb: MenuItem,
        #[cfg(target_os = "macos")]
        join_token: MenuItem,
        #[cfg(target_os = "macos")]
        launch_at_login: Option<CheckMenuItem>,
        check_updates: MenuItem,
    }

    fn build_icon(state: TrayIconState) -> Result<Icon, String> {
        let (rgba, w, h) = render_icon_rgba(state);
        Icon::from_rgba(rgba, w, h).map_err(|e| format!("failed to build tray icon: {e}"))
    }

    fn build_menu(initial: &MenuViewModel) -> Result<(Menu, MenuHandles), String> {
        let status = MenuItem::with_id(ID_STATUS, &initial.status_line, false, None);
        let pause_1h = MenuItem::with_id(
            ID_PAUSE_1H,
            format!("Pause for 1 hour{}", initial.pause_label_suffix),
            initial.pause_1h_enabled,
            None,
        );
        let pause_indef = MenuItem::with_id(
            ID_PAUSE_INDEF,
            format!("Pause until I resume{}", initial.pause_label_suffix),
            initial.pause_indef_enabled,
            None,
        );
        let resume = MenuItem::with_id(ID_RESUME, "Resume", initial.resume_enabled, None);

        let allow_gpu = CheckMenuItem::with_id(
            ID_ALLOW_GPU,
            "Allow GPU tasks",
            initial.limits_enabled,
            !initial.limits.no_gpu_tasks,
            None,
        );
        let fullscreen_pause = CheckMenuItem::with_id(
            ID_FULLSCREEN_PAUSE,
            "Pause while full-screen",
            true,
            initial.fullscreen_guard_enabled,
            None,
        );
        let pause_battery = CheckMenuItem::with_id(
            ID_PAUSE_BATTERY,
            "Pause on battery",
            initial.limits_enabled,
            initial.limits.no_tasks_on_battery == Some(true),
            None,
        );
        let pause_metered = CheckMenuItem::with_id(
            ID_PAUSE_METERED,
            "Pause on metered network",
            initial.limits_enabled,
            initial.limits.no_tasks_on_metered == Some(true),
            None,
        );

        let cpu_none = CheckMenuItem::with_id(
            "cpu_none",
            "No limit",
            initial.limits_enabled,
            limit_choice_is_checked("cpu_none", &initial.limits),
            None,
        );
        let cpu_25 = CheckMenuItem::with_id(
            "cpu_25",
            "25%",
            initial.limits_enabled,
            limit_choice_is_checked("cpu_25", &initial.limits),
            None,
        );
        let cpu_50 = CheckMenuItem::with_id(
            "cpu_50",
            "50%",
            initial.limits_enabled,
            limit_choice_is_checked("cpu_50", &initial.limits),
            None,
        );
        let cpu_75 = CheckMenuItem::with_id(
            "cpu_75",
            "75%",
            initial.limits_enabled,
            limit_choice_is_checked("cpu_75", &initial.limits),
            None,
        );
        let cpu_90 = CheckMenuItem::with_id(
            "cpu_90",
            "90%",
            initial.limits_enabled,
            limit_choice_is_checked("cpu_90", &initial.limits),
            None,
        );
        let cpu_menu = Submenu::with_items(
            "CPU limit",
            true,
            &[&cpu_none, &cpu_25, &cpu_50, &cpu_75, &cpu_90],
        )
        .map_err(|e| format!("failed to create CPU limit submenu: {e}"))?;

        let h_all = CheckMenuItem::with_id(
            "hours_all",
            "Always (any hour)",
            initial.limits_enabled,
            limit_choice_is_checked("hours_all", &initial.limits),
            None,
        );
        let h_night = CheckMenuItem::with_id(
            "hours_night",
            "Overnight (22:00-07:00)",
            initial.limits_enabled,
            limit_choice_is_checked("hours_night", &initial.limits),
            None,
        );
        let h_off = CheckMenuItem::with_id(
            "hours_offwork",
            "Off-work (18:00-08:00)",
            initial.limits_enabled,
            limit_choice_is_checked("hours_offwork", &initial.limits),
            None,
        );
        let h_day = CheckMenuItem::with_id(
            "hours_day",
            "Daytime (09:00-17:00)",
            initial.limits_enabled,
            limit_choice_is_checked("hours_day", &initial.limits),
            None,
        );
        let hours_menu =
            Submenu::with_items("Allowed hours", true, &[&h_all, &h_night, &h_off, &h_day])
                .map_err(|e| format!("failed to create Allowed hours submenu: {e}"))?;

        let c_none = CheckMenuItem::with_id(
            "cap_none",
            "Unlimited",
            initial.limits_enabled,
            limit_choice_is_checked("cap_none", &initial.limits),
            None,
        );
        let c_2 = CheckMenuItem::with_id(
            "cap_2",
            "2 hours/day",
            initial.limits_enabled,
            limit_choice_is_checked("cap_2", &initial.limits),
            None,
        );
        let c_4 = CheckMenuItem::with_id(
            "cap_4",
            "4 hours/day",
            initial.limits_enabled,
            limit_choice_is_checked("cap_4", &initial.limits),
            None,
        );
        let c_8 = CheckMenuItem::with_id(
            "cap_8",
            "8 hours/day",
            initial.limits_enabled,
            limit_choice_is_checked("cap_8", &initial.limits),
            None,
        );
        let c_12 = CheckMenuItem::with_id(
            "cap_12",
            "12 hours/day",
            initial.limits_enabled,
            limit_choice_is_checked("cap_12", &initial.limits),
            None,
        );
        let cap_menu =
            Submenu::with_items("Daily task cap", true, &[&c_none, &c_2, &c_4, &c_8, &c_12])
                .map_err(|e| format!("failed to create Daily task cap submenu: {e}"))?;

        let limit_choices = vec![
            ("cpu_none", cpu_none),
            ("cpu_25", cpu_25),
            ("cpu_50", cpu_50),
            ("cpu_75", cpu_75),
            ("cpu_90", cpu_90),
            ("hours_all", h_all),
            ("hours_night", h_night),
            ("hours_offwork", h_off),
            ("hours_day", h_day),
            ("cap_none", c_none),
            ("cap_2", c_2),
            ("cap_4", c_4),
            ("cap_8", c_8),
            ("cap_12", c_12),
        ];

        let sep_limits = PredefinedMenuItem::separator();
        let limits_submenu = Submenu::with_items(
            "Limits",
            initial.limits_enabled,
            &[
                &allow_gpu,
                &fullscreen_pause,
                &sep_limits,
                &pause_battery,
                &pause_metered,
                &cpu_menu,
                &hours_menu,
                &cap_menu,
            ],
        )
        .map_err(|e| format!("failed to create Limits submenu: {e}"))?;

        let open_dashboard = MenuItem::with_id(
            ID_OPEN_DASHBOARD,
            "Open dashboard",
            initial.dashboard_url.is_some(),
            None,
        );
        let open_logs = MenuItem::with_id(ID_OPEN_LOGS, "Open logs", true, None);
        let join_usb =
            MenuItem::with_id(ID_JOIN_USB, "Join from USB kit", initial.not_joined, None);
        #[cfg(target_os = "macos")]
        let join_token = MenuItem::with_id(
            ID_JOIN_TOKEN,
            "Join with token or invite...",
            initial.not_joined,
            None,
        );
        #[cfg(target_os = "macos")]
        let launch_at_login = initial.launch_at_login.map(|checked| {
            CheckMenuItem::with_id(ID_LAUNCH_AT_LOGIN, "Start at Login", true, checked, None)
        });
        let check_updates = MenuItem::with_id(ID_CHECK_UPDATES, "Check for updates", true, None);
        let quit = MenuItem::with_id(ID_QUIT, "Quit", true, None);

        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();
        let sep3 = PredefinedMenuItem::separator();
        let sep4 = PredefinedMenuItem::separator();

        let menu = Menu::new();
        let mut items: Vec<&dyn IsMenuItem> = vec![
            &status,
            &sep1,
            &pause_1h,
            &pause_indef,
            &resume,
            &sep2,
            &limits_submenu,
            &sep3,
            &join_usb,
        ];
        #[cfg(target_os = "macos")]
        items.push(&join_token);
        items.extend_from_slice(&[&open_dashboard, &open_logs]);
        #[cfg(target_os = "macos")]
        if let Some(ref item) = launch_at_login {
            items.push(item);
        }
        items.extend_from_slice(&[&check_updates, &sep4, &quit]);
        menu.append_items(&items)
            .map_err(|e| format!("failed to construct tray menu: {e}"))?;

        Ok((
            menu,
            MenuHandles {
                status,
                pause_1h,
                pause_indef,
                resume,
                limits_submenu,
                allow_gpu,
                fullscreen_pause,
                pause_battery,
                pause_metered,
                limit_choices,
                open_dashboard,
                join_usb,
                #[cfg(target_os = "macos")]
                join_token,
                #[cfg(target_os = "macos")]
                launch_at_login,
                check_updates,
            },
        ))
    }

    fn sync_view(
        handles: &MenuHandles,
        tray: &TrayIcon,
        view: &MenuViewModel,
        last_icon: &mut TrayIconState,
        last_title: &mut String,
    ) {
        handles.status.set_text(&view.status_line);
        handles
            .pause_1h
            .set_text(format!("Pause for 1 hour{}", view.pause_label_suffix));
        handles.pause_1h.set_enabled(view.pause_1h_enabled);
        handles
            .pause_indef
            .set_text(format!("Pause until I resume{}", view.pause_label_suffix));
        handles.pause_indef.set_enabled(view.pause_indef_enabled);
        handles.resume.set_enabled(view.resume_enabled);
        handles.limits_submenu.set_enabled(view.limits_enabled);
        handles.allow_gpu.set_enabled(view.limits_enabled);
        handles.allow_gpu.set_checked(!view.limits.no_gpu_tasks);
        handles
            .fullscreen_pause
            .set_checked(view.fullscreen_guard_enabled);
        handles.pause_battery.set_enabled(view.limits_enabled);
        handles
            .pause_battery
            .set_checked(view.limits.no_tasks_on_battery == Some(true));
        handles.pause_metered.set_enabled(view.limits_enabled);
        handles
            .pause_metered
            .set_checked(view.limits.no_tasks_on_metered == Some(true));
        for (choice_id, item) in &handles.limit_choices {
            item.set_enabled(view.limits_enabled);
            item.set_checked(limit_choice_is_checked(choice_id, &view.limits));
        }
        handles
            .open_dashboard
            .set_enabled(view.dashboard_url.is_some());
        handles.join_usb.set_enabled(view.not_joined);
        #[cfg(target_os = "macos")]
        handles.join_token.set_enabled(view.not_joined);
        #[cfg(target_os = "macos")]
        if let (Some(item), Some(checked)) = (&handles.launch_at_login, view.launch_at_login) {
            item.set_checked(checked);
        }
        handles.check_updates.set_text(&view.update_label);
        handles.check_updates.set_enabled(view.update_enabled);
        if let Err(err) = tray.set_tooltip(Some(&view.tooltip)) {
            tracing::debug!("failed to update tray tooltip: {err}");
        }
        #[cfg(target_os = "macos")]
        if *last_title != view.macos_title {
            tray.set_title(Some(&view.macos_title));
            *last_title = view.macos_title.clone();
        }
        #[cfg(not(target_os = "macos"))]
        let _ = last_title;
        if *last_icon != view.icon_state {
            if let Ok(icon) = build_icon(view.icon_state) {
                if let Err(err) = tray.set_icon(Some(icon)) {
                    tracing::debug!("failed to update tray icon: {err}");
                } else {
                    *last_icon = view.icon_state;
                }
            }
        }
    }

    fn map_menu_event(id: &str, current: &MenuViewModel) -> Option<TrayCommand> {
        match id {
            ID_PAUSE_1H => Some(TrayCommand::PauseFor1h),
            ID_PAUSE_INDEF => Some(TrayCommand::PauseUntilResume),
            ID_RESUME => Some(TrayCommand::Resume),
            ID_ALLOW_GPU => Some(TrayCommand::SetLimit {
                key: "no_gpu_tasks".to_string(),
                value: if current.limits.no_gpu_tasks {
                    "false"
                } else {
                    "true"
                }
                .to_string(),
            }),
            ID_FULLSCREEN_PAUSE => Some(TrayCommand::ToggleFullscreenGuard),
            ID_PAUSE_BATTERY => Some(TrayCommand::SetLimit {
                key: "no_tasks_on_battery".to_string(),
                value: if current.limits.no_tasks_on_battery == Some(true) {
                    "false"
                } else {
                    "true"
                }
                .to_string(),
            }),
            ID_PAUSE_METERED => Some(TrayCommand::SetLimit {
                key: "no_tasks_on_metered".to_string(),
                value: if current.limits.no_tasks_on_metered == Some(true) {
                    "false"
                } else {
                    "true"
                }
                .to_string(),
            }),
            ID_OPEN_DASHBOARD => Some(TrayCommand::OpenDashboard),
            ID_OPEN_LOGS => Some(TrayCommand::OpenLogs),
            ID_JOIN_USB => Some(TrayCommand::JoinFromUsbKit),
            ID_JOIN_TOKEN => Some(TrayCommand::JoinWithTokenDialog),
            ID_LAUNCH_AT_LOGIN => Some(TrayCommand::ToggleLaunchAtLogin),
            ID_CHECK_UPDATES => Some(TrayCommand::CheckUpdates),
            ID_QUIT => Some(TrayCommand::Quit),
            other => LIMIT_CHOICES
                .iter()
                .find(|(choice_id, _, _)| *choice_id == other)
                .map(|(_, key, val)| TrayCommand::SetLimit {
                    key: (*key).to_string(),
                    value: (*val).to_string(),
                }),
        }
    }

    #[cfg(target_os = "windows")]
    mod win_pump {
        #![allow(unsafe_code)]

        use std::mem::zeroed;
        use std::ptr;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG,
            PM_REMOVE, QS_ALLINPUT, WM_QUIT,
        };

        pub fn pump_messages() -> bool {
            // SAFETY: `MSG` is a plain C struct safe to zero-initialize; `PeekMessageW`,
            // `TranslateMessage`, and `DispatchMessageW` operate on the valid stack `msg`.
            unsafe {
                let mut msg: MSG = zeroed();
                while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if msg.message == WM_QUIT {
                        return false;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            true
        }

        pub fn wait_briefly(timeout_ms: u32) {
            // SAFETY: Passing zero wait handles with `pHandles = null` is explicitly permitted
            // by `MsgWaitForMultipleObjects` to wait up to `timeout_ms` for window messages.
            unsafe {
                MsgWaitForMultipleObjects(0, ptr::null(), 0, timeout_ms, QS_ALLINPUT);
            }
        }
    }

    #[cfg(target_os = "macos")]
    mod mac_pump {
        #![allow(unsafe_code)]

        use objc2::rc::Retained;
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
        use objc2_foundation::{NSDate, NSDefaultRunLoopMode};

        pub struct MacApp {
            app: Retained<NSApplication>,
        }

        impl MacApp {
            pub fn init() -> Result<Self, String> {
                let mtm = MainThreadMarker::new().ok_or_else(|| {
                    "oxideswarm-tray must run on the macOS main thread".to_string()
                })?;
                let app = NSApplication::sharedApplication(mtm);
                let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
                app.finishLaunching();
                Ok(Self { app })
            }

            pub fn pump_events(&self, wait_secs: f64) {
                // SAFETY: `NSDefaultRunLoopMode` is an immutable AppKit/Foundation static constant valid for process lifetime.
                let mode = unsafe { NSDefaultRunLoopMode };
                let until = NSDate::dateWithTimeIntervalSinceNow(wait_secs);
                if let Some(ev) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&until),
                    mode,
                    true,
                ) {
                    self.app.sendEvent(&ev);
                }
                let past = NSDate::distantPast();
                while let Some(ev) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&past),
                    mode,
                    true,
                ) {
                    self.app.sendEvent(&ev);
                }
                self.app.updateWindows();
            }
        }
    }

    pub fn run(
        initial_view: MenuViewModel,
        cmd_tx: tokio_mpsc::UnboundedSender<TrayCommand>,
        view_rx: mpsc::Receiver<MenuViewModel>,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        let mac_app = mac_pump::MacApp::init()?;

        let icon = build_icon(initial_view.icon_state)?;
        let (menu, handles) = build_menu(&initial_view)?;
        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(&initial_view.tooltip)
            .with_icon(icon);
        #[cfg(target_os = "macos")]
        let builder = builder.with_title(&initial_view.macos_title);
        let tray = builder
            .build()
            .map_err(|e| format!("failed to create tray icon: {e}"))?;

        let mut current_view = initial_view;
        let mut last_icon = current_view.icon_state;
        let mut last_title = current_view.macos_title.clone();
        let menu_rx = MenuEvent::receiver();

        loop {
            #[cfg(target_os = "windows")]
            if !win_pump::pump_messages() {
                let _ = cmd_tx.send(TrayCommand::Quit);
                return Ok(());
            }

            while let Ok(event) = menu_rx.try_recv() {
                if let Some(cmd) = map_menu_event(event.id().as_ref(), &current_view) {
                    let is_quit = cmd == TrayCommand::Quit;
                    let _ = cmd_tx.send(cmd);
                    if is_quit {
                        return Ok(());
                    }
                }
            }

            loop {
                match view_rx.try_recv() {
                    Ok(updated) => {
                        sync_view(&handles, &tray, &updated, &mut last_icon, &mut last_title);
                        current_view = updated;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }

            #[cfg(target_os = "windows")]
            win_pump::wait_briefly(80);
            #[cfg(target_os = "macos")]
            mac_app.pump_events(0.08);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backend_loop_exits_cleanly_on_quit_command() {
        let cfg = TrayAppConfig {
            supervisor: None,
            control_endpoint: None,
            log_dir: std::env::temp_dir().join("ox-tray-backend-test"),
            poll_interval: Duration::from_secs(60),
            fullscreen_guard_enabled: false,
            fullscreen_resume_delay: Duration::from_secs(60),
            launchd: None,
            join: None,
            update: None,
            usb_search_roots: Vec::new(),
            initial_joined: true,
        };
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let (view_tx, _view_rx) = mpsc::channel();
        cmd_tx.send(TrayCommand::Quit).unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            run_backend_loop(cfg, cmd_rx, view_tx),
        )
        .await
        .expect("backend loop exits promptly on Quit");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_shutdown_signal_handler_registers_cleanly() {
        let sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
        assert!(sig.is_ok(), "SIGTERM handler should register cleanly");
    }

    #[test]
    fn should_resume_on_guard_disable_targets_only_fullscreen_pause() {
        use rusty_grid_worker::control::ControlStatusSnapshot;

        let mk = |state: WorkerControlState, reason: Option<&str>| {
            ControlPollState::Connected(Box::new(ControlStatusSnapshot {
                worker_id: uuid::Uuid::nil(),
                worker_name: "w".to_string(),
                state,
                paused_until_epoch_ms: None,
                reason: reason.map(str::to_string),
                detail: None,
                no_gpu_tasks: false,
                active_tasks: 0,
                limits: WorkerLimitsConfig::default(),
                config_path: None,
                connected: Some(true),
                link_kind: None,
                last_error: None,
                master_addr: None,
                dashboard_url: None,
                tasks_started: 0,
                control_server_error: None,
            }))
        };

        let fs_paused = mk(WorkerControlState::Paused, Some(FULLSCREEN_PAUSE_REASON));
        assert!(should_resume_on_guard_disable(&fs_paused, false));
        assert!(!should_resume_on_guard_disable(&fs_paused, true));

        let manual = mk(
            WorkerControlState::Paused,
            Some("contributor paused worker"),
        );
        assert!(!should_resume_on_guard_disable(&manual, false));

        let held = mk(WorkerControlState::Held, Some("on battery"));
        assert!(!should_resume_on_guard_disable(&held, false));

        let running = mk(WorkerControlState::Running, None);
        assert!(!should_resume_on_guard_disable(&running, false));

        assert!(!should_resume_on_guard_disable(
            &ControlPollState::Pending,
            false
        ));
    }

    #[test]
    fn limit_choice_is_checked_tracks_active_cpu_hours_and_daily_cap() {
        let mut limits = WorkerLimitsConfig::default();
        assert!(limit_choice_is_checked("cpu_none", &limits));
        assert!(!limit_choice_is_checked("cpu_50", &limits));
        assert!(limit_choice_is_checked("hours_all", &limits));
        assert!(!limit_choice_is_checked("hours_night", &limits));
        assert!(limit_choice_is_checked("cap_none", &limits));
        assert!(!limit_choice_is_checked("cap_4", &limits));

        limits.local_max_cpu_pct = Some(50);
        limits.hours = Some("22:00-07:00".to_string());
        limits.max_task_hours_per_day = Some(4.0);
        assert!(!limit_choice_is_checked("cpu_none", &limits));
        assert!(limit_choice_is_checked("cpu_50", &limits));
        assert!(!limit_choice_is_checked("cpu_75", &limits));
        assert!(!limit_choice_is_checked("hours_all", &limits));
        assert!(limit_choice_is_checked("hours_night", &limits));
        assert!(!limit_choice_is_checked("hours_day", &limits));
        assert!(!limit_choice_is_checked("cap_none", &limits));
        assert!(limit_choice_is_checked("cap_4", &limits));
        assert!(!limit_choice_is_checked("cap_8", &limits));

        // Custom values outside preset menu options leave all presets unchecked.
        limits.local_max_cpu_pct = Some(60);
        limits.hours = Some("mon-fri 19:00-06:00".to_string());
        limits.max_task_hours_per_day = Some(3.5);
        for id in [
            "cpu_none",
            "cpu_25",
            "cpu_50",
            "cpu_75",
            "cpu_90",
            "hours_all",
            "hours_night",
            "hours_offwork",
            "hours_day",
            "cap_none",
            "cap_2",
            "cap_4",
            "cap_8",
            "cap_12",
            "unknown_id",
        ] {
            assert!(
                !limit_choice_is_checked(id, &limits),
                "{id} should be false"
            );
        }
    }
}
