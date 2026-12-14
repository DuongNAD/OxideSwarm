//! Child-process supervisor for `oxideswarm worker` (`TRAY-1`, backoff + clean quit).

use crate::state::SupervisorPhase;
use rusty_grid_core::fs_safety::is_link_or_reparse;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

#[cfg(windows)]
use rusty_grid_core::capabilities::{
    attach_suspended_process_to_kill_on_close_job, close_job_object, terminate_job_object,
    WINDOWS_CREATE_NO_WINDOW, WINDOWS_CREATE_SUSPENDED,
};

/// Owns a Windows `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` handle bound to the supervised worker child.
///
/// Closing this handle (explicitly on stop, on supervisor drop, or by the Windows kernel when
/// `oxideswarm-tray.exe` exits abnormally or is terminated via Task Manager) immediately ends the
/// worker child and any grandchildren so no invisible orphan worker stays behind (`BUG-51`).
#[cfg(windows)]
struct WindowsChildJob(isize);

#[cfg(windows)]
impl WindowsChildJob {
    fn attach(child: &Child) -> Option<Self> {
        let handle = child.raw_handle()?;
        attach_suspended_process_to_kill_on_close_job(handle).map(Self)
    }

    fn terminate(&self) {
        terminate_job_object(self.0);
    }
}

#[cfg(windows)]
impl Drop for WindowsChildJob {
    fn drop(&mut self) {
        close_job_object(self.0);
    }
}

/// Configuration for the supervised worker child process.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub prepend_worker_subcommand: bool,
    pub extra_env: Vec<(String, String)>,
    pub log_file: Option<PathBuf>,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub stable_reset_after: Duration,
}

impl SupervisorConfig {
    /// Creates defaults matching `design 0112 D1.1` (1s initial backoff capped at 30s).
    pub fn new(program: PathBuf, args: Vec<String>) -> Self {
        Self {
            program,
            args,
            prepend_worker_subcommand: true,
            extra_env: Vec::new(),
            log_file: None,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            stable_reset_after: Duration::from_secs(30),
        }
    }
}

/// Computes bounded exponential backoff (`initial * 2^(attempt - 1)` clamped to `max`).
pub fn compute_backoff(attempt: u32, initial: Duration, max: Duration) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    initial.saturating_mul(factor).min(max)
}

/// Normalizes CLI arguments so `oxideswarm` runs the `worker` subcommand unless disabled.
pub fn build_worker_args(config: &SupervisorConfig) -> Vec<String> {
    if !config.prepend_worker_subcommand {
        return config.args.clone();
    }
    if config.args.first().map(String::as_str) == Some("worker") {
        return config.args.clone();
    }
    let mut full = Vec::with_capacity(config.args.len() + 1);
    full.push("worker".to_string());
    full.extend(config.args.iter().cloned());
    full
}

/// Manages a single `oxideswarm worker` child process started by the tray.
pub struct WorkerSupervisor {
    config: SupervisorConfig,
    child: Option<Child>,
    #[cfg(windows)]
    child_job: Option<WindowsChildJob>,
    started_at: Option<Instant>,
    consecutive_failures: u32,
    next_restart_at: Option<Instant>,
    last_exit_code: Option<i32>,
    stopped_by_user: bool,
}

fn open_worker_log_nofollow(log_path: &Path) -> io::Result<File> {
    if let Some(parent) = log_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                if is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing worker log directory that is a symlink, reparse point, or non-directory: {}",
                            parent.display()
                        ),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(parent)?;
                let meta = fs::symlink_metadata(parent)?;
                if is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing worker log directory that is a symlink, reparse point, or non-directory: {}",
                            parent.display()
                        ),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }

    match fs::symlink_metadata(log_path) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing worker log path that is a symlink, reparse point, or non-regular file: {}",
                        log_path.display()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT = 0x0020_0000
        opts.custom_flags(0x0020_0000);
    }
    let file = opts.open(log_path)?;
    let meta = file.metadata()?;
    if is_link_or_reparse(&meta) || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing opened worker log handle that is a reparse point or non-regular file: {}",
                log_path.display()
            ),
        ));
    }
    Ok(file)
}

impl WorkerSupervisor {
    /// Constructs a supervisor that starts on the first [`WorkerSupervisor::step`] tick.
    pub fn new(config: SupervisorConfig) -> Self {
        Self {
            config,
            child: None,
            #[cfg(windows)]
            child_job: None,
            started_at: None,
            consecutive_failures: 0,
            next_restart_at: None,
            last_exit_code: None,
            stopped_by_user: false,
        }
    }

    /// Returns whether the supervisor currently tracks an active child handle.
    pub fn has_child(&self) -> bool {
        self.child.is_some()
    }

    /// Returns whether a Windows kill-on-close Job Object is currently attached to the child.
    #[cfg(windows)]
    pub fn has_windows_job_object(&self) -> bool {
        self.child_job.is_some()
    }

    /// Clears a user pause/stop request so the worker restarts cleanly.
    pub fn start_if_stopped(&mut self) {
        self.stopped_by_user = false;
        self.consecutive_failures = 0;
        self.next_restart_at = None;
    }

    /// Advances child lifecycle once: detects crashes, applies backoff, and spawns when ready.
    pub fn step(&mut self, now: Instant) -> SupervisorPhase {
        if self.stopped_by_user {
            return SupervisorPhase::StoppedByUser;
        }

        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(None) => {
                    let pid = child.id().unwrap_or(0);
                    let uptime = self
                        .started_at
                        .map(|t| now.saturating_duration_since(t))
                        .unwrap_or_default();
                    if uptime >= self.config.stable_reset_after {
                        self.consecutive_failures = 0;
                    }
                    return SupervisorPhase::Running {
                        pid,
                        uptime_secs: uptime.as_secs(),
                    };
                }
                Ok(Some(status)) => {
                    self.child = None;
                    #[cfg(windows)]
                    {
                        self.child_job = None;
                    }
                    let ran_long_enough = self
                        .started_at
                        .map(|t| now.saturating_duration_since(t) >= self.config.stable_reset_after)
                        .unwrap_or(false);
                    self.started_at = None;
                    if ran_long_enough {
                        self.consecutive_failures = 1;
                    } else {
                        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    }
                    self.last_exit_code = status.code();
                    let delay = compute_backoff(
                        self.consecutive_failures,
                        self.config.initial_backoff,
                        self.config.max_backoff,
                    );
                    self.next_restart_at = Some(now + delay);
                    tracing::warn!(
                        exit_code = ?self.last_exit_code,
                        attempt = self.consecutive_failures,
                        delay_ms = delay.as_millis() as u64,
                        "worker process exited unexpectedly; scheduling restart"
                    );
                    return SupervisorPhase::Backoff {
                        attempt: self.consecutive_failures,
                        next_delay_secs: delay.as_secs().max(u64::from(!delay.is_zero())),
                        last_exit: self.last_exit_code,
                    };
                }
                Err(err) => {
                    tracing::warn!("try_wait failed on worker child: {err}");
                }
            }
        }

        if let Some(deadline) = self.next_restart_at {
            if now < deadline {
                let rem = deadline.saturating_duration_since(now);
                return SupervisorPhase::Backoff {
                    attempt: self.consecutive_failures,
                    next_delay_secs: rem.as_secs().max(u64::from(!rem.is_zero())),
                    last_exit: self.last_exit_code,
                };
            }
        }

        match self.spawn_and_attach_child() {
            Ok(child) => {
                let pid = child.id().unwrap_or(0);
                self.child = Some(child);
                self.started_at = Some(now);
                self.next_restart_at = None;
                tracing::info!(pid, program = %self.config.program.display(), "started worker child");
                SupervisorPhase::Running {
                    pid,
                    uptime_secs: 0,
                }
            }
            Err(err) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.last_exit_code = None;
                let delay = compute_backoff(
                    self.consecutive_failures,
                    self.config.initial_backoff,
                    self.config.max_backoff,
                );
                self.next_restart_at = Some(now + delay);
                tracing::error!(
                    attempt = self.consecutive_failures,
                    delay_ms = delay.as_millis() as u64,
                    "failed to spawn worker child: {err}"
                );
                SupervisorPhase::Backoff {
                    attempt: self.consecutive_failures,
                    next_delay_secs: delay.as_secs().max(u64::from(!delay.is_zero())),
                    last_exit: None,
                }
            }
        }
    }

    fn spawn_and_attach_child(&mut self) -> std::io::Result<Child> {
        let child = self.spawn_child_inner()?;
        #[cfg(windows)]
        {
            let job = WindowsChildJob::attach(&child);
            if job.is_none() {
                tracing::warn!(
                    pid = child.id(),
                    "could not attach supervised worker to Windows kill-on-close Job Object"
                );
            }
            self.child_job = job;
        }
        Ok(child)
    }

    fn spawn_child_inner(&self) -> std::io::Result<Child> {
        let mut cmd = Command::new(&self.config.program);
        cmd.args(build_worker_args(&self.config));
        cmd.stdin(Stdio::null());
        cmd.kill_on_drop(true);

        if let Some(log_path) = &self.config.log_file {
            match open_worker_log_nofollow(log_path) {
                Ok(out) => match out.try_clone() {
                    Ok(err) => {
                        cmd.stdout(Stdio::from(out));
                        cmd.stderr(Stdio::from(err));
                    }
                    Err(_) => {
                        cmd.stdout(Stdio::from(out));
                        cmd.stderr(Stdio::null());
                    }
                },
                Err(e) => {
                    tracing::warn!("could not open worker log file {}: {e}", log_path.display());
                    cmd.stdout(Stdio::null());
                    cmd.stderr(Stdio::null());
                }
            }
        } else {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }

        for (k, v) in &self.config.extra_env {
            cmd.env(k, v);
        }

        #[cfg(windows)]
        {
            // Never open a console window when launched from a GUI/logon tray session, and start
            // suspended so the worker is atomically assigned to a kill-on-close Job Object before
            // its main thread runs (`BUG-51`).
            cmd.creation_flags(WINDOWS_CREATE_SUSPENDED | WINDOWS_CREATE_NO_WINDOW);
        }

        cmd.spawn()
    }

    /// Terminates ONLY the worker child process spawned by this supervisor and waits for exit.
    pub async fn stop_and_wait(&mut self) {
        self.stopped_by_user = true;
        self.next_restart_at = None;
        self.started_at = None;
        #[cfg(windows)]
        let job = self.child_job.take();
        let Some(mut child) = self.child.take() else {
            return;
        };
        let pid = child.id();
        #[cfg(windows)]
        if let Some(ref job) = job {
            job.terminate();
        }
        if let Err(err) = child.start_kill() {
            tracing::debug!(?pid, "worker child start_kill returned: {err}");
        }
        match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
            Ok(Ok(status)) => {
                tracing::info!(?pid, ?status, "stopped supervised worker child");
            }
            Ok(Err(err)) => {
                tracing::warn!(?pid, "error awaiting stopped worker child: {err}");
            }
            Err(_) => {
                tracing::warn!(?pid, "timed out waiting for stopped worker child to exit");
            }
        }
        #[cfg(windows)]
        drop(job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_backoff_doubles_and_caps() {
        let init = Duration::from_secs(1);
        let max = Duration::from_secs(30);
        assert_eq!(compute_backoff(1, init, max), Duration::from_secs(1));
        assert_eq!(compute_backoff(2, init, max), Duration::from_secs(2));
        assert_eq!(compute_backoff(3, init, max), Duration::from_secs(4));
        assert_eq!(compute_backoff(5, init, max), Duration::from_secs(16));
        assert_eq!(compute_backoff(6, init, max), Duration::from_secs(30));
        assert_eq!(compute_backoff(20, init, max), Duration::from_secs(30));
    }

    #[test]
    fn build_worker_args_prepends_worker_once() {
        let mut cfg = SupervisorConfig::new(
            PathBuf::from("oxideswarm"),
            vec!["--name".into(), "rig1".into()],
        );
        assert_eq!(build_worker_args(&cfg), vec!["worker", "--name", "rig1"]);

        cfg.args = vec!["worker".into(), "--no-gpu".into()];
        assert_eq!(build_worker_args(&cfg), vec!["worker", "--no-gpu"]);

        cfg.prepend_worker_subcommand = false;
        cfg.args = vec!["--exact".into()];
        assert_eq!(build_worker_args(&cfg), vec!["--exact"]);
    }

    #[cfg(windows)]
    fn pid_is_running_windows(pid: u32) -> bool {
        let Ok(out) = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
        else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout.contains(&format!("\"{pid}\""))
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_supervisor_drop_kills_child_without_orphaning() {
        struct PidCleanup(u32);
        impl Drop for PidCleanup {
            fn drop(&mut self) {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &self.0.to_string(), "/F", "/T"])
                    .output();
            }
        }

        let mut cfg = SupervisorConfig::new(
            PathBuf::from("ping.exe"),
            vec!["-n".into(), "60".into(), "127.0.0.1".into()],
        );
        cfg.prepend_worker_subcommand = false;

        let mut sup = WorkerSupervisor::new(cfg);
        let phase = sup.step(Instant::now());
        let pid = match phase {
            SupervisorPhase::Running { pid, .. } if pid > 0 => pid,
            other => panic!("expected running child, got {other:?}"),
        };
        let _cleanup = PidCleanup(pid);
        assert!(
            sup.has_windows_job_object(),
            "BUG-51: Windows supervisor must attach a kill-on-close Job Object to the child"
        );
        assert!(
            pid_is_running_windows(pid),
            "spawned child pid {pid} should be running before supervisor drop"
        );

        // Simulate abnormal tray exit / panic drop where `stop_and_wait()` did not run.
        drop(sup);

        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_is_running_windows(pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !pid_is_running_windows(pid),
            "BUG-51: supervised child pid {pid} stayed orphaned after supervisor dropped"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_supervisor_stop_and_wait_clears_job_and_restarts_cleanly() {
        let mut cfg = SupervisorConfig::new(
            PathBuf::from("ping.exe"),
            vec!["-n".into(), "60".into(), "127.0.0.1".into()],
        );
        cfg.prepend_worker_subcommand = false;

        let mut sup = WorkerSupervisor::new(cfg);
        let first_pid = match sup.step(Instant::now()) {
            SupervisorPhase::Running { pid, .. } if pid > 0 => pid,
            other => panic!("expected first running child, got {other:?}"),
        };
        assert!(sup.has_windows_job_object());

        sup.stop_and_wait().await;
        assert!(!sup.has_child());
        assert!(!sup.has_windows_job_object());
        assert!(!pid_is_running_windows(first_pid));

        sup.start_if_stopped();
        let second_pid = match sup.step(Instant::now()) {
            SupervisorPhase::Running { pid, .. } if pid > 0 => pid,
            other => panic!("expected restarted child, got {other:?}"),
        };
        assert_ne!(first_pid, second_pid);
        assert!(sup.has_windows_job_object());
        sup.stop_and_wait().await;
        assert!(!sup.has_windows_job_object());
        assert!(!pid_is_running_windows(second_pid));
    }

    #[tokio::test]
    async fn bug78_supervisor_refuses_linked_log_dir_without_creating_target_file() {
        let base = std::env::temp_dir().join(format!("ox-tray-bug78-sup-{}", uuid::Uuid::new_v4()));
        let real_dir = base.join("real_logs");
        std::fs::create_dir_all(&real_dir).unwrap();
        let linked_dir = base.join("linked_logs");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &linked_dir).expect("symlink log dir");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd.exe")
                .args(["/C", "mklink", "/J"])
                .arg(&linked_dir)
                .arg(&real_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("mklink /J");
            assert!(status.success(), "mklink /J failed: {status:?}");
        }

        #[cfg(windows)]
        let mut cfg = SupervisorConfig::new(
            PathBuf::from("cmd.exe"),
            vec!["/C".into(), "echo hello".into()],
        );
        #[cfg(not(windows))]
        let mut cfg = SupervisorConfig::new(PathBuf::from("true"), Vec::new());
        cfg.prepend_worker_subcommand = false;
        cfg.log_file = Some(linked_dir.join("worker.log"));

        let mut sup = WorkerSupervisor::new(cfg);
        let _ = sup.step(Instant::now());
        sup.stop_and_wait().await;

        let target_created = real_dir.join("worker.log").exists();
        #[cfg(unix)]
        {
            let plain_dir = base.join("plain_logs");
            std::fs::create_dir_all(&plain_dir).unwrap();
            let outside = base.join("outside.log");
            std::fs::write(&outside, "keep-me").unwrap();
            let linked_file = plain_dir.join("worker.log");
            std::os::unix::fs::symlink(&outside, &linked_file).unwrap();
            assert!(
                open_worker_log_nofollow(&linked_file).is_err(),
                "open_worker_log_nofollow must refuse symlinked log file"
            );
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep-me");
        }
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            !target_created,
            "supervisor must not open or create worker.log through a linked log directory"
        );
    }
}
