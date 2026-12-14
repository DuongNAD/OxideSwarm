//! macOS `launchd` LaunchAgent lifecycle management (`TRAY-2`, `TRAY-3`, `design 0112`).
//!
//! Renders per-user `~/Library/LaunchAgents/<label>.plist` manifests, validates labels, and manages
//! start-at-login / bootout / kickstart via `/bin/launchctl` without shell invocation or elevation.

use serde::Serialize;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

/// Default launchd LaunchAgent label for the contributor menu-bar tray app.
pub const DEFAULT_LAUNCHD_LABEL: &str = "com.oxideswarm.tray";

/// Validates that a launchd agent label is safe to use as both a service identifier and `<label>.plist`.
pub fn validate_launchd_label(label: &str) -> Result<(), String> {
    if label.is_empty() || label.len() > 128 {
        return Err(format!(
            "launchd label must be 1..=128 characters (got {})",
            label.len()
        ));
    }
    if label.contains("..") || label.contains('/') || label.contains('\\') {
        return Err(format!(
            "launchd label '{label}' cannot contain '..' or path separators"
        ));
    }
    let mut chars = label.chars();
    let Some(first) = chars.next() else {
        return Err("launchd label cannot be empty".to_string());
    };
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "launchd label '{label}' must start with an ASCII alphanumeric character"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
        return Err(format!(
            "launchd label '{label}' may contain only ASCII letters, digits, '.', '-', and '_'"
        ));
    }
    Ok(())
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Configuration used to render and manage the per-user macOS LaunchAgent plist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchdConfig {
    pub label: String,
    pub tray_bin: PathBuf,
    pub worker_bin: Option<PathBuf>,
    pub worker_name: Option<String>,
    pub control_socket: Option<PathBuf>,
    pub log_dir: PathBuf,
    pub oxideswarm_home: Option<PathBuf>,
    pub worker_args: Vec<String>,
    pub plist_dir: Option<PathBuf>,
}

impl LaunchdConfig {
    /// Returns `<plist_dir or $HOME/Library/LaunchAgents>/<label>.plist` after validating `label`.
    pub fn plist_path(&self) -> Result<PathBuf, String> {
        validate_launchd_label(&self.label)?;
        let dir = if let Some(custom) = &self.plist_dir {
            custom.clone()
        } else {
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "cannot resolve launchd agent dir without HOME".to_string())?;
            PathBuf::from(home).join("Library").join("LaunchAgents")
        };
        Ok(dir.join(format!("{}.plist", self.label)))
    }
}

/// Builds the `ProgramArguments` vector written into the LaunchAgent plist.
pub fn build_program_arguments(cfg: &LaunchdConfig) -> Vec<String> {
    let mut args = vec![cfg.tray_bin.to_string_lossy().into_owned()];
    if let Some(worker_bin) = &cfg.worker_bin {
        args.push("--worker-bin".to_string());
        args.push(worker_bin.to_string_lossy().into_owned());
    }
    if let Some(name) = cfg
        .worker_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--name".to_string());
        args.push(name.to_string());
    }
    if let Some(sock) = &cfg.control_socket {
        args.push("--control-socket".to_string());
        args.push(sock.to_string_lossy().into_owned());
    }
    args.push("--log-dir".to_string());
    args.push(cfg.log_dir.to_string_lossy().into_owned());
    if !cfg.worker_args.is_empty() {
        args.push("--".to_string());
        args.extend(cfg.worker_args.iter().cloned());
    }
    args
}

/// Renders an XML `PropertyList-1.0` manifest for a per-user interactive macOS GUI LaunchAgent.
pub fn render_launchd_plist(cfg: &LaunchdConfig) -> Result<String, String> {
    validate_launchd_label(&cfg.label)?;
    let program_args = build_program_arguments(cfg);
    let stdout_log = cfg.log_dir.join("tray.stdout.log");
    let stderr_log = cfg.log_dir.join("tray.stderr.log");

    let mut plist = String::new();
    plist.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    plist.push_str(
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
    );
    plist.push_str("<plist version=\"1.0\">\n<dict>\n");
    plist.push_str("  <key>Label</key>\n");
    plist.push_str(&format!("  <string>{}</string>\n", xml_escape(&cfg.label)));
    plist.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for arg in &program_args {
        plist.push_str(&format!("    <string>{}</string>\n", xml_escape(arg)));
    }
    plist.push_str("  </array>\n");
    plist.push_str("  <key>RunAtLoad</key>\n  <true/>\n");
    plist.push_str(
        "  <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n",
    );
    plist.push_str("  <key>ProcessType</key>\n  <string>Interactive</string>\n");
    plist.push_str("  <key>LimitLoadToSessionType</key>\n  <string>Aqua</string>\n");
    plist.push_str("  <key>StandardOutPath</key>\n");
    plist.push_str(&format!(
        "  <string>{}</string>\n",
        xml_escape(&stdout_log.to_string_lossy())
    ));
    plist.push_str("  <key>StandardErrorPath</key>\n");
    plist.push_str(&format!(
        "  <string>{}</string>\n",
        xml_escape(&stderr_log.to_string_lossy())
    ));
    if let Some(ox_home) = &cfg.oxideswarm_home {
        plist.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        plist.push_str("    <key>OXIDESWARM_HOME</key>\n");
        plist.push_str(&format!(
            "    <string>{}</string>\n",
            xml_escape(&ox_home.to_string_lossy())
        ));
        plist.push_str("  </dict>\n");
    }
    plist.push_str("</dict>\n</plist>\n");
    Ok(plist)
}

/// Lifecycle state of the tray LaunchAgent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LaunchdStatus {
    NotInstalled {
        plist_path: PathBuf,
    },
    InstalledNotLoaded {
        plist_path: PathBuf,
    },
    Loaded {
        plist_path: PathBuf,
        pid: Option<u32>,
        domain_target: String,
    },
}

/// Extracts `pid = <N>` from `launchctl print gui/<uid>/<label>` output.
pub fn parse_launchctl_print_pid(output: &str) -> Option<u32> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pid = ") {
            let digits: String = rest
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(pid) = digits.parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

/// Captured result of running a `launchctl` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Abstraction over `/bin/launchctl` so unit tests can exercise lifecycle transitions portably.
pub trait LaunchdRunner {
    fn gui_domain(&self) -> Result<String, String>;
    fn run_launchctl(&self, args: &[&str]) -> Result<LaunchctlOutput, String>;
}

/// Live macOS runner invoking `id -u` and `launchctl`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemLaunchdRunner;

impl LaunchdRunner for SystemLaunchdRunner {
    fn gui_domain(&self) -> Result<String, String> {
        #[cfg(target_os = "macos")]
        {
            let out = Command::new("id")
                .arg("-u")
                .output()
                .map_err(|e| format!("failed to run `id -u`: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "`id -u` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
                return Err(format!("unexpected uid from `id -u`: '{uid}'"));
            }
            Ok(format!("gui/{uid}"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("launchd control is only supported on macOS".to_string())
        }
    }

    fn run_launchctl(&self, args: &[&str]) -> Result<LaunchctlOutput, String> {
        #[cfg(target_os = "macos")]
        {
            let out = Command::new("launchctl")
                .args(args)
                .output()
                .map_err(|e| format!("failed to run `launchctl`: {e}"))?;
            Ok(LaunchctlOutput {
                success: out.status.success(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = args;
            Err("launchd control is only supported on macOS".to_string())
        }
    }
}

fn format_launchctl_failure(verb: &str, out: &LaunchctlOutput) -> String {
    let err = out.stderr.trim();
    let msg = if err.is_empty() {
        out.stdout.trim()
    } else {
        err
    };
    if msg.is_empty() {
        format!("`launchctl {verb}` failed")
    } else {
        format!("`launchctl {verb}` failed: {msg}")
    }
}

fn best_effort_bootout(runner: &dyn LaunchdRunner, domain: &str, label: &str, plist_path: &Path) {
    let domain_target = format!("{domain}/{label}");
    let first = runner.run_launchctl(&["bootout", &domain_target]);
    if !matches!(first, Ok(ref out) if out.success) {
        let plist_str = plist_path.to_string_lossy();
        let _ = runner.run_launchctl(&["bootout", domain, plist_str.as_ref()]);
    }
}

static PLIST_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn is_link_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn normalize_path_for_lstat(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_normal_or_parent = false;
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir if has_normal_or_parent => {}
            std::path::Component::Normal(_) | std::path::Component::ParentDir => {
                has_normal_or_parent = true;
                out.push(comp);
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn ensure_real_dir_not_link(dir: &Path, label: &str) -> Result<(), String> {
    let normalized = normalize_path_for_lstat(dir);
    match std::fs::symlink_metadata(&normalized) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) {
                return Err(format!(
                    "refusing symbolic link or reparse-point {label} {}",
                    dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!("{label} {} is not a directory", dir.display()));
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("failed to inspect {label} {}: {e}", dir.display())),
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create {label} {}: {e}", dir.display()))?;
    let meta = std::fs::symlink_metadata(&normalized)
        .map_err(|e| format!("failed to inspect {label} {}: {e}", dir.display()))?;
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return Err(format!(
            "refusing symbolic link, reparse-point, or non-directory {label} {}",
            dir.display()
        ));
    }
    Ok(())
}

fn inspect_plist_file(plist_path: &Path) -> Result<bool, String> {
    let normalized = normalize_path_for_lstat(plist_path);
    match std::fs::symlink_metadata(&normalized) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) {
                return Err(format!(
                    "refusing symbolic link or reparse-point launchd plist {}",
                    plist_path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "launchd plist path {} is not a regular file",
                    plist_path.display()
                ));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!(
            "failed to inspect plist {}: {e}",
            plist_path.display()
        )),
    }
}

fn write_plist_atomic_private(plist_path: &Path, body: &str) -> Result<(), String> {
    use std::io::Write;

    let _ = inspect_plist_file(plist_path)?;
    let parent = plist_path.parent().ok_or_else(|| {
        format!(
            "launchd plist path {} has no parent directory",
            plist_path.display()
        )
    })?;
    let mut created: Option<(PathBuf, std::fs::File)> = None;
    for _ in 0..8 {
        let seq = PLIST_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = parent.join(format!(".plist.{}.{seq}.tmp", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(f) => {
                created = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to write plist {}: {e}",
                    plist_path.display()
                ));
            }
        }
    }
    let (tmp, mut file) = created.ok_or_else(|| {
        format!(
            "failed to write plist {}: exhausted unique temp file attempts",
            plist_path.display()
        )
    })?;
    let write_res = file
        .write_all(body.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "failed to write plist {}: {e}",
            plist_path.display()
        ));
    }
    if let Err(e) = std::fs::rename(&tmp, plist_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "failed to write plist {}: {e}",
            plist_path.display()
        ));
    }
    Ok(())
}

/// Writes the plist manifest, reloads it into the user GUI launchd domain, and returns status.
pub fn install_and_start_with(
    cfg: &LaunchdConfig,
    runner: &dyn LaunchdRunner,
) -> Result<LaunchdStatus, String> {
    let plist_path = cfg.plist_path()?;
    let domain = runner.gui_domain()?;
    if let Some(parent) = plist_path.parent() {
        ensure_real_dir_not_link(parent, "LaunchAgents dir")?;
    }
    ensure_real_dir_not_link(&cfg.log_dir, "tray log dir")?;
    let _ = inspect_plist_file(&plist_path)?;

    let plist_body = render_launchd_plist(cfg)?;
    best_effort_bootout(runner, &domain, &cfg.label, &plist_path);
    write_plist_atomic_private(&plist_path, &plist_body)?;

    let plist_str = plist_path.to_string_lossy();
    let boot = runner.run_launchctl(&["bootstrap", &domain, plist_str.as_ref()])?;
    if !boot.success {
        return Err(format_launchctl_failure("bootstrap", &boot));
    }
    status_with(cfg, runner)
}

/// Starts or kickstarts an already-installed LaunchAgent.
pub fn start_with(
    cfg: &LaunchdConfig,
    runner: &dyn LaunchdRunner,
) -> Result<LaunchdStatus, String> {
    let plist_path = cfg.plist_path()?;
    if !inspect_plist_file(&plist_path)? {
        return Err(format!(
            "launchd plist {} is not installed (run with --launchd-install first)",
            plist_path.display()
        ));
    }
    let domain = runner.gui_domain()?;
    let domain_target = format!("{domain}/{}", cfg.label);
    let already_loaded = matches!(status_with(cfg, runner)?, LaunchdStatus::Loaded { .. });
    if already_loaded {
        let kick = runner.run_launchctl(&["kickstart", "-k", &domain_target])?;
        if !kick.success {
            return Err(format_launchctl_failure("kickstart", &kick));
        }
    } else {
        let plist_str = plist_path.to_string_lossy();
        let boot = runner.run_launchctl(&["bootstrap", &domain, plist_str.as_ref()])?;
        if !boot.success {
            return Err(format_launchctl_failure("bootstrap", &boot));
        }
    }
    status_with(cfg, runner)
}

/// Stops a loaded LaunchAgent cleanly via `launchctl bootout`.
pub fn stop_with(cfg: &LaunchdConfig, runner: &dyn LaunchdRunner) -> Result<LaunchdStatus, String> {
    let plist_path = cfg.plist_path()?;
    let domain = runner.gui_domain()?;
    best_effort_bootout(runner, &domain, &cfg.label, &plist_path);
    status_with(cfg, runner)
}

/// Boots out the LaunchAgent if loaded and removes its `.plist` file.
pub fn uninstall_with(
    cfg: &LaunchdConfig,
    runner: &dyn LaunchdRunner,
) -> Result<LaunchdStatus, String> {
    let plist_path = cfg.plist_path()?;
    let installed = inspect_plist_file(&plist_path)?;
    if let Ok(domain) = runner.gui_domain() {
        best_effort_bootout(runner, &domain, &cfg.label, &plist_path);
    }
    if installed {
        std::fs::remove_file(&plist_path)
            .map_err(|e| format!("failed to remove plist {}: {e}", plist_path.display()))?;
    }
    Ok(LaunchdStatus::NotInstalled { plist_path })
}

/// Queries whether the LaunchAgent plist exists and is loaded in `gui/<uid>`.
pub fn status_with(
    cfg: &LaunchdConfig,
    runner: &dyn LaunchdRunner,
) -> Result<LaunchdStatus, String> {
    let plist_path = cfg.plist_path()?;
    if !inspect_plist_file(&plist_path)? {
        return Ok(LaunchdStatus::NotInstalled { plist_path });
    }
    let domain = runner.gui_domain()?;
    let domain_target = format!("{domain}/{}", cfg.label);
    let printed = runner.run_launchctl(&["print", &domain_target])?;
    if printed.success {
        let pid = parse_launchctl_print_pid(&printed.stdout);
        Ok(LaunchdStatus::Loaded {
            plist_path,
            pid,
            domain_target,
        })
    } else {
        Ok(LaunchdStatus::InstalledNotLoaded { plist_path })
    }
}

/// Installs and starts `cfg` using the host macOS `launchctl`.
pub fn install_and_start(cfg: &LaunchdConfig) -> Result<LaunchdStatus, String> {
    install_and_start_with(cfg, &SystemLaunchdRunner)
}

/// Starts or kickstarts `cfg` using the host macOS `launchctl`.
pub fn start(cfg: &LaunchdConfig) -> Result<LaunchdStatus, String> {
    start_with(cfg, &SystemLaunchdRunner)
}

/// Stops `cfg` using the host macOS `launchctl`.
pub fn stop(cfg: &LaunchdConfig) -> Result<LaunchdStatus, String> {
    stop_with(cfg, &SystemLaunchdRunner)
}

/// Uninstalls `cfg` using the host macOS `launchctl`.
pub fn uninstall(cfg: &LaunchdConfig) -> Result<LaunchdStatus, String> {
    uninstall_with(cfg, &SystemLaunchdRunner)
}

/// Queries the status of `cfg` using the host macOS `launchctl`.
pub fn status(cfg: &LaunchdConfig) -> Result<LaunchdStatus, String> {
    status_with(cfg, &SystemLaunchdRunner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct MockLaunchctl {
        loaded: RefCell<bool>,
        pid: RefCell<Option<u32>>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl MockLaunchctl {
        fn new() -> Self {
            Self {
                loaded: RefCell::new(false),
                pid: RefCell::new(None),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl LaunchdRunner for MockLaunchctl {
        fn gui_domain(&self) -> Result<String, String> {
            Ok("gui/501".to_string())
        }

        fn run_launchctl(&self, args: &[&str]) -> Result<LaunchctlOutput, String> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| (*s).to_string()).collect());
            match args.first().copied() {
                Some("bootstrap") => {
                    *self.loaded.borrow_mut() = true;
                    *self.pid.borrow_mut() = Some(4242);
                    Ok(LaunchctlOutput {
                        success: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                Some("bootout") => {
                    let was_loaded = *self.loaded.borrow();
                    *self.loaded.borrow_mut() = false;
                    *self.pid.borrow_mut() = None;
                    Ok(LaunchctlOutput {
                        success: was_loaded,
                        stdout: String::new(),
                        stderr: if was_loaded {
                            String::new()
                        } else {
                            "Boot-out failed: 3: No such process".to_string()
                        },
                    })
                }
                Some("kickstart") => {
                    *self.loaded.borrow_mut() = true;
                    *self.pid.borrow_mut() = Some(5252);
                    Ok(LaunchctlOutput {
                        success: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
                Some("print") => {
                    if *self.loaded.borrow() {
                        let pid_line = self
                            .pid
                            .borrow()
                            .map(|p| format!("\tpid = {p}\n"))
                            .unwrap_or_default();
                        Ok(LaunchctlOutput {
                            success: true,
                            stdout: format!(
                                "gui/501/com.oxideswarm.tray = {{\n\tstate = running\n{pid_line}}}"
                            ),
                            stderr: String::new(),
                        })
                    } else {
                        Ok(LaunchctlOutput {
                            success: false,
                            stdout: String::new(),
                            stderr: "Could not find service".to_string(),
                        })
                    }
                }
                _ => Ok(LaunchctlOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "unexpected command".to_string(),
                }),
            }
        }
    }

    fn sample_config(root: &Path) -> LaunchdConfig {
        LaunchdConfig {
            label: DEFAULT_LAUNCHD_LABEL.to_string(),
            tray_bin: root.join("oxideswarm-tray"),
            worker_bin: Some(root.join("oxideswarm")),
            worker_name: Some("mac-w1".to_string()),
            control_socket: None,
            log_dir: root.join("logs"),
            oxideswarm_home: Some(root.join("oxhome")),
            worker_args: vec!["--isolation".to_string(), "fs".to_string()],
            plist_dir: Some(root.join("LaunchAgents")),
        }
    }

    #[test]
    fn plist_renders_valid_xml_with_escaping_and_env() {
        let root = TempDirGuard::new("ox-launchd-render");
        let mut cfg = sample_config(&root.0);
        cfg.worker_name = Some("a&b<c>\"d'e".to_string());
        let xml = render_launchd_plist(&cfg).expect("render plist");
        assert!(xml.contains("<key>Label</key>\n  <string>com.oxideswarm.tray</string>"));
        assert!(xml.contains("a&amp;b&lt;c&gt;&quot;d&apos;e"));
        assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(xml.contains("<key>SuccessfulExit</key>\n    <false/>"));
        assert!(xml.contains("<key>LimitLoadToSessionType</key>\n  <string>Aqua</string>"));
        assert!(xml.contains("<key>OXIDESWARM_HOME</key>"));
        assert!(xml.contains("<string>--</string>\n    <string>--isolation</string>"));
    }

    #[test]
    fn validate_label_rejects_path_traversal_and_spaces() {
        assert!(validate_launchd_label(DEFAULT_LAUNCHD_LABEL).is_ok());
        assert!(validate_launchd_label("com.oxideswarm.tray_1-test").is_ok());
        for bad in [
            "",
            "../evil",
            "a/b",
            "com.oxideswarm tray",
            ".leadingdot",
            "-leadingdash",
        ] {
            assert!(validate_launchd_label(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parse_launchctl_print_pid_extracts_running_pid_or_none() {
        let sample = "gui/501/com.oxideswarm.tray = {\n\tactive count = 1\n\tpid = 48120\n}";
        assert_eq!(parse_launchctl_print_pid(sample), Some(48120));
        assert_eq!(
            parse_launchctl_print_pid("gui/501/com.oxideswarm.tray = {\n\tstate = waiting\n}"),
            None
        );
    }

    #[test]
    fn lifecycle_install_status_stop_start_uninstall_with_mock_runner() {
        let root = TempDirGuard::new("ox-launchd-life");
        let cfg = sample_config(&root.0);
        let mock = MockLaunchctl::new();
        let expected_plist = cfg.plist_path().unwrap();

        assert_eq!(
            status_with(&cfg, &mock).unwrap(),
            LaunchdStatus::NotInstalled {
                plist_path: expected_plist.clone()
            }
        );

        let installed = install_and_start_with(&cfg, &mock).unwrap();
        assert!(expected_plist.is_file());
        assert_eq!(
            installed,
            LaunchdStatus::Loaded {
                plist_path: expected_plist.clone(),
                pid: Some(4242),
                domain_target: "gui/501/com.oxideswarm.tray".to_string(),
            }
        );

        let kicked = start_with(&cfg, &mock).unwrap();
        assert_eq!(
            kicked,
            LaunchdStatus::Loaded {
                plist_path: expected_plist.clone(),
                pid: Some(5252),
                domain_target: "gui/501/com.oxideswarm.tray".to_string(),
            }
        );

        let stopped = stop_with(&cfg, &mock).unwrap();
        assert_eq!(
            stopped,
            LaunchdStatus::InstalledNotLoaded {
                plist_path: expected_plist.clone()
            }
        );

        let restarted = start_with(&cfg, &mock).unwrap();
        assert_eq!(
            restarted,
            LaunchdStatus::Loaded {
                plist_path: expected_plist.clone(),
                pid: Some(4242),
                domain_target: "gui/501/com.oxideswarm.tray".to_string(),
            }
        );

        let removed = uninstall_with(&cfg, &mock).unwrap();
        assert_eq!(
            removed,
            LaunchdStatus::NotInstalled {
                plist_path: expected_plist.clone()
            }
        );
        assert!(!expected_plist.exists());

        let verbs: Vec<String> = mock
            .calls
            .borrow()
            .iter()
            .filter_map(|c| c.first().cloned())
            .collect();
        assert!(verbs.contains(&"bootstrap".to_string()));
        assert!(verbs.contains(&"kickstart".to_string()));
        assert!(verbs.contains(&"bootout".to_string()));
        assert!(verbs.contains(&"print".to_string()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rendered_plist_passes_macos_plutil_lint() {
        let root = TempDirGuard::new("ox-launchd-plutil");
        let cfg = sample_config(&root.0);
        let plist = render_launchd_plist(&cfg).unwrap();
        let plist_path = root.0.join("com.oxideswarm.tray.plist");
        std::fs::write(&plist_path, plist).unwrap();
        let out = Command::new("plutil")
            .args(["-lint", &plist_path.to_string_lossy()])
            .output()
            .expect("run plutil");
        assert!(
            out.status.success(),
            "plutil -lint failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn bug99_launchd_refuses_symlinked_plist_and_dirs_and_writes_private() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDirGuard::new("ox-launchd-bug99");
        let cfg = sample_config(&root.0);
        let plist_path = cfg.plist_path().unwrap();
        std::fs::create_dir_all(plist_path.parent().unwrap()).unwrap();

        // 1. Live symlink at plist_path is refused by install, start, status, and uninstall.
        let outside = root.0.join("outside-sentinel.txt");
        std::fs::write(&outside, b"DO NOT OVERWRITE").unwrap();
        std::os::unix::fs::symlink(&outside, &plist_path).unwrap();

        let mock = MockLaunchctl::new();
        for op in [
            install_and_start_with(&cfg, &mock),
            start_with(&cfg, &mock),
            status_with(&cfg, &mock),
            uninstall_with(&cfg, &mock),
        ] {
            let err = op.expect_err("symlinked plist must be rejected");
            assert!(
                err.contains("symbolic link") || err.contains("reparse"),
                "unexpected symlink error: {err}"
            );
        }
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"DO NOT OVERWRITE",
            "symlink target must remain untouched"
        );
        std::fs::remove_file(&plist_path).unwrap();

        // 2. Dangling symlink at plist_path is also refused.
        std::os::unix::fs::symlink(root.0.join("missing.plist"), &plist_path).unwrap();
        assert!(install_and_start_with(&cfg, &mock).is_err());
        assert!(uninstall_with(&cfg, &mock).is_err());
        std::fs::remove_file(&plist_path).unwrap();

        // 3. Symlinked log_dir and LaunchAgents dir (including trailing slash) are refused.
        let real_dir = root.0.join("real-dir");
        std::fs::create_dir(&real_dir).unwrap();
        let mut linked_log_cfg = cfg.clone();
        let linked_log = root.0.join("linked-logs");
        std::os::unix::fs::symlink(&real_dir, &linked_log).unwrap();
        linked_log_cfg.log_dir = PathBuf::from(format!("{}/", linked_log.display()));
        let err = install_and_start_with(&linked_log_cfg, &mock)
            .expect_err("symlinked log_dir must be rejected");
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected linked log_dir error: {err}"
        );

        let mut linked_agents_cfg = cfg.clone();
        let linked_agents = root.0.join("linked-agents");
        std::os::unix::fs::symlink(&real_dir, &linked_agents).unwrap();
        linked_agents_cfg.plist_dir = Some(PathBuf::from(format!("{}/", linked_agents.display())));
        let err = install_and_start_with(&linked_agents_cfg, &mock)
            .expect_err("symlinked LaunchAgents dir must be rejected");
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected linked LaunchAgents error: {err}"
        );

        // 4. Normal install writes plist atomically with 0600 permissions.
        install_and_start_with(&cfg, &mock).expect("normal install succeeds");
        let mode = std::fs::symlink_metadata(&plist_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "installed plist must have 0600 permissions");
    }

    #[cfg(windows)]
    #[test]
    fn bug99_launchd_refuses_windows_reparse_point_dirs() {
        let root = TempDirGuard::new("ox-launchd-bug99-win");
        let real_dir = root.0.join("real-dir");
        std::fs::create_dir(&real_dir).unwrap();
        let junction = root.0.join("linked-logs");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&real_dir)
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J failed: {status:?}");

        let mut cfg = sample_config(&root.0);
        cfg.log_dir = junction;
        let mock = MockLaunchctl::new();
        let err = install_and_start_with(&cfg, &mock)
            .expect_err("reparse-point log_dir must be rejected");
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "unexpected reparse-point error: {err}"
        );
    }
}
