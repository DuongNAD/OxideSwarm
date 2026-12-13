//! Cross-Platform Command Execution Engine
//!
//! Provides asynchronous process spawning, stdout/stderr capture,
//! execution duration measurement, timeout safety watchdogs,
//! and native built-in commands (echo, system_info, ping, sha256_verify).

pub use rusty_grid_core::cluster_auth::SECRET_ENV_VARS;
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};
use sysinfo::System;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tracing::{error, warn};

/// Most bytes kept from each of a command's stdout and stderr; the rest is drained and dropped so
/// the child never blocks on a full pipe. The cap keeps a `CommandResponse` (both streams, JSON
/// escaped - worst case six bytes per byte) below the hub's 16 MiB WebSocket message limit.
pub const MAX_CAPTURED_OUTPUT_BYTES: usize = 1024 * 1024;

/// Maximum per-command timeout accepted by [`CommandExecutor`] (24 hours), keeping
/// `tokio::time::timeout` well inside platform `Instant` and timer-wheel bounds.
pub const MAX_COMMAND_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

fn cap_output_text(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let dropped = text.len() - max_bytes;
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(&format!(
        "\n... [output truncated at {} bytes; {} bytes omitted]",
        end, dropped
    ));
    text
}

/// How long to wait for the output readers to finish once a timed-out process tree is dead.
const READER_DRAIN_GRACE: Duration = Duration::from_secs(1);

/// Maximum time to wait for `taskkill.exe /F /T` during Windows timeout cleanup before falling
/// back to verified-identity descendant termination and direct leader kill (`BUG-85`).
#[cfg(target_os = "windows")]
const WINDOWS_TASKKILL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DescendantSnapshot {
    pid: sysinfo::Pid,
    start_time: u64,
    parent: Option<sysinfo::Pid>,
}

/// Confirms a live process still matches the pre-kill descendant snapshot before calling `kill()`,
/// preventing collateral kills when the OS recycles a PID between `killpg`/`taskkill` and the
/// fallback sweep (`BUG-85`).
fn descendant_identity_matches(
    expected_start_time: u64,
    expected_parent: Option<sysinfo::Pid>,
    actual_start_time: u64,
    actual_parent: Option<sysinfo::Pid>,
) -> bool {
    if expected_start_time != 0 {
        actual_start_time == expected_start_time
    } else {
        actual_start_time == 0 && expected_parent.is_some() && actual_parent == expected_parent
    }
}

/// Resolves a Windows system executable (`cmd.exe`, `taskkill.exe`) under `%SystemRoot%\System32`
/// so relative `cwd`/`PATH` entries cannot hijack shell or cleanup spawns (`BUG-85`).
#[cfg(target_os = "windows")]
fn resolve_windows_system_exe(exe_name: &str) -> std::path::PathBuf {
    for var in ["SystemRoot", "WINDIR"] {
        if let Some(root) = std::env::var_os(var) {
            if !root.is_empty() {
                let candidate = std::path::PathBuf::from(root)
                    .join("System32")
                    .join(exe_name);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    std::path::PathBuf::from(exe_name)
}

#[derive(Debug, Clone)]
pub struct CommandExecutionResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub status: String,
}

pub struct CommandExecutor;

impl CommandExecutor {
    /// Dispatches a command request and returns structured execution results.
    pub async fn execute(
        command: &str,
        args: &Value,
        timeout_ms: Option<u64>,
    ) -> CommandExecutionResult {
        Self::execute_guarded(command, args, timeout_ms, false).await
    }

    /// Dispatches a command request, restricting execution to advertised commands and
    /// refusing shell_exec when `no_shell` is true.
    pub async fn execute_guarded(
        command: &str,
        args: &Value,
        timeout_ms: Option<u64>,
        no_shell: bool,
    ) -> CommandExecutionResult {
        let start = Instant::now();
        let timeout_duration =
            Duration::from_millis(timeout_ms.unwrap_or(15000).min(MAX_COMMAND_TIMEOUT_MS));

        // 1. Check for built-in lightweight commands first
        match command {
            "echo" => {
                let msg = if let Some(s) = args.as_str() {
                    s.to_string()
                } else if let Some(m) = args.get("message").and_then(|v| v.as_str()) {
                    m.to_string()
                } else if let Some(m) = args.get("msg").and_then(|v| v.as_str()) {
                    m.to_string()
                } else {
                    args.to_string()
                };

                let duration_ms = start.elapsed().as_millis() as u64;
                CommandExecutionResult {
                    exit_code: 0,
                    stdout: cap_output_text(msg, MAX_CAPTURED_OUTPUT_BYTES),
                    stderr: String::new(),
                    duration_ms,
                    status: "success".to_string(),
                }
            }
            "ping" => {
                let duration_ms = start.elapsed().as_millis() as u64;
                CommandExecutionResult {
                    exit_code: 0,
                    stdout: "pong".to_string(),
                    stderr: String::new(),
                    duration_ms,
                    status: "success".to_string(),
                }
            }
            "system_info" => {
                let mut sys = System::new_all();
                sys.refresh_all();

                let info = serde_json::json!({
                    "os_name": System::name().unwrap_or_else(|| std::env::consts::OS.to_string()),
                    "os_version": System::os_version().unwrap_or_default(),
                    "kernel_version": System::kernel_version().unwrap_or_default(),
                    "host_name": System::host_name().unwrap_or_default(),
                    "arch": std::env::consts::ARCH,
                    "cpus": sys.cpus().len(),
                    "total_memory_mb": sys.total_memory() / (1024 * 1024),
                    "free_memory_mb": sys.free_memory() / (1024 * 1024),
                });

                let duration_ms = start.elapsed().as_millis() as u64;
                CommandExecutionResult {
                    exit_code: 0,
                    stdout: serde_json::to_string_pretty(&info).unwrap_or_default(),
                    stderr: String::new(),
                    duration_ms,
                    status: "success".to_string(),
                }
            }
            "sha256_verify" => {
                let data = args
                    .get("data")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let expected = args
                    .get("expected")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let actual = crate::protocol::compute_sha256(data.as_bytes());
                let matches = actual.eq_ignore_ascii_case(expected);
                let duration_ms = start.elapsed().as_millis() as u64;

                CommandExecutionResult {
                    exit_code: if matches { 0 } else { 1 },
                    stdout: if matches {
                        "VERIFIED_MATCH".to_string()
                    } else {
                        "MISMATCH".to_string()
                    },
                    stderr: if matches {
                        String::new()
                    } else {
                        format!("Calculated {} != expected {}", actual, expected)
                    },
                    duration_ms,
                    status: if matches {
                        "success".to_string()
                    } else {
                        "failed".to_string()
                    },
                }
            }
            "shell_exec" => {
                if no_shell {
                    let duration_ms = start.elapsed().as_millis() as u64;
                    CommandExecutionResult {
                        exit_code: 127,
                        stdout: String::new(),
                        stderr: "shell_exec is disabled by --no-shell".to_string(),
                        duration_ms,
                        status: "failed".to_string(),
                    }
                } else {
                    Self::execute_subprocess(command, args, timeout_duration).await
                }
            }
            unsupported => {
                let duration_ms = start.elapsed().as_millis() as u64;
                CommandExecutionResult {
                    exit_code: 127,
                    stdout: String::new(),
                    stderr: format!("Unsupported command: '{}'", unsupported),
                    duration_ms,
                    status: "failed".to_string(),
                }
            }
        }
    }

    async fn execute_subprocess(
        command: &str,
        args: &Value,
        timeout_duration: Duration,
    ) -> CommandExecutionResult {
        let start = Instant::now();

        // Determine executable and argument list
        let mut cmd = if command == "shell_exec" {
            let cmd_str = if let Some(s) = args.get("cmd").and_then(|v| v.as_str()) {
                s.to_string()
            } else if let Some(s) = args.as_str() {
                s.to_string()
            } else if let Some(arr) = args.as_array() {
                arr.iter()
                    .map(|x| {
                        x.as_str()
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| x.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                args.to_string()
            };

            Self::create_shell_command(&cmd_str)
        } else {
            let duration_ms = start.elapsed().as_millis() as u64;
            return CommandExecutionResult {
                exit_code: 127,
                stdout: String::new(),
                stderr: format!("Unsupported command: '{}'", command),
                duration_ms,
                status: "failed".to_string(),
            };
        };

        // CRITICAL: Ensure Tokio terminates the direct child process upon drop/cancellation
        cmd.kill_on_drop(true);

        // Configure environment and working directory if specified (fail closed on missing/invalid cwd).
        if let Some(cwd_val) = args.get("cwd").filter(|v| !v.is_null()) {
            let Some(cwd) = cwd_val.as_str() else {
                let duration_ms = start.elapsed().as_millis() as u64;
                return CommandExecutionResult {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "Working directory ('cwd') must be a string".to_string(),
                    duration_ms,
                    status: "failed".to_string(),
                };
            };
            if !Path::new(cwd).is_dir() {
                let duration_ms = start.elapsed().as_millis() as u64;
                return CommandExecutionResult {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!(
                        "Working directory '{}' does not exist or is not a directory",
                        cwd
                    ),
                    duration_ms,
                    status: "failed".to_string(),
                };
            }
            cmd.current_dir(cwd);
        }

        // Removed before the command's own `env` is applied, so only what the peer passes
        // explicitly reaches the command.
        for name in SECRET_ENV_VARS {
            cmd.env_remove(name);
        }

        if let Some(env_map) = args.get("env").and_then(|v| v.as_object()) {
            for (k, v) in env_map {
                if let Some(s) = v.as_str() {
                    cmd.env(k, s);
                } else {
                    cmd.env(k, v.to_string());
                }
            }
        }

        // The command gets no stdin (EOF immediately) instead of inheriting the node's own.
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        // Unix: run the command as the leader of its own process group, so a timeout can take the
        // whole tree down with one `killpg` (grandchildren included) without ever naming a PID
        // that may already have been reaped and reused.
        #[cfg(unix)]
        cmd.process_group(0);

        // Spawn process under the shared macOS spawn lock (BUG-35) so concurrent `process_group(0)`
        // + `Stdio::piped()` calls never inherit another thread's pre-CLOEXEC pipes.
        let mut child = match rusty_grid_core::process_spawn::spawn_tokio(&mut cmd) {
            Ok(c) => c,
            Err(e) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                error!("Failed to spawn command '{}': {}", command, e);
                return CommandExecutionResult {
                    exit_code: 127, // Command not found / failed to spawn
                    stdout: String::new(),
                    stderr: format!("Failed to spawn process: {}", e),
                    duration_ms,
                    status: "failed".to_string(),
                };
            }
        };

        // The group id equals the leader's PID because of `process_group(0)`; remember it now,
        // while the PID is certainly ours.
        let process_group_id = child.id();

        // Bounded readers run as their own tasks so a timeout can still collect what they have.
        let mut stdout_reader = child
            .stdout
            .take()
            .map(|pipe| tokio::spawn(read_capped(pipe, MAX_CAPTURED_OUTPUT_BYTES)));
        let mut stderr_reader = child
            .stderr
            .take()
            .map(|pipe| tokio::spawn(read_capped(pipe, MAX_CAPTURED_OUTPUT_BYTES)));

        // Await the process and both streams with timeout safety watchdog. The streams end when
        // every holder of the pipes has exited, so a grandchild keeping a pipe open also times out.
        let finished = tokio::time::timeout(timeout_duration, async {
            let status = child.wait().await;
            let out = join_capture(stdout_reader.as_mut()).await;
            let err = join_capture(stderr_reader.as_mut()).await;
            (status, out, err)
        })
        .await;

        match finished {
            Ok((Ok(status), out, err)) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                let exit_code = status
                    .code()
                    .unwrap_or(if status.success() { 0 } else { 1 });
                let status_str = if status.success() {
                    "success"
                } else {
                    "failed"
                }
                .to_string();

                CommandExecutionResult {
                    exit_code,
                    stdout: render_capture(out),
                    stderr: render_capture(err),
                    duration_ms,
                    status: status_str,
                }
            }
            Ok((Err(e), out, err)) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                error!("I/O error waiting for command '{}': {}", command, e);
                let mut stderr = render_capture(err);
                if !stderr.is_empty() {
                    stderr.insert(0, '\n');
                }
                CommandExecutionResult {
                    exit_code: 1,
                    stdout: render_capture(out),
                    stderr: format!("Execution I/O error: {}{}", e, stderr),
                    duration_ms,
                    status: "failed".to_string(),
                }
            }
            Err(_) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                warn!(
                    "Command execution timed out after {} ms",
                    timeout_duration.as_millis()
                );

                // Take the whole tree down (e.g. the cmd.exe / sh children), then reap the leader.
                Self::terminate_process_tree(&mut child, process_group_id).await;

                // With every holder of the pipes dead the readers reach EOF; keep what they got.
                let out = drain_after_kill(stdout_reader.as_mut()).await;
                let err = drain_after_kill(stderr_reader.as_mut()).await;

                let mut stderr = format!(
                    "Command timed out after {} ms",
                    timeout_duration.as_millis()
                );
                let partial_err = render_capture(err);
                if !partial_err.is_empty() {
                    stderr.push('\n');
                    stderr.push_str(&partial_err);
                }

                CommandExecutionResult {
                    exit_code: 124, // Standard UNIX timeout exit code
                    stdout: render_capture(out),
                    stderr,
                    duration_ms,
                    status: "timeout".to_string(),
                }
            }
        }
    }

    /// Kills the command's whole process tree and reaps the leader.
    ///
    /// `process_group_id` is the PID recorded at spawn time, which is also the command's process
    /// group id on Unix. The group id stays reserved for as long as any member of the group is
    /// alive, so signalling it never hits an unrelated process even when the leader has already
    /// been reaped (e.g. it exited but a grandchild still holds the output pipes).
    async fn terminate_process_tree(child: &mut Child, process_group_id: Option<u32>) {
        // The leader's PID is only trustworthy while it has not been reaped: `Child::id` returns
        // `None` afterwards, so a stale PID is never used for the PID-based paths below.
        let live_leader = child.id();

        // Snapshot descendants first, to also catch processes that left the group (setsid).
        let escaped = live_leader
            .map(Self::collect_descendants)
            .unwrap_or_default();

        #[cfg(unix)]
        {
            if let Some(pgid) = process_group_id.and_then(safe_unix_pgid) {
                // SAFETY: killpg only sends a signal; `safe_unix_pgid` checked `pgid > 0` and
                // fits in `libc::pid_t` for the process group we created.
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            // No process groups here: taskkill /F /T takes the leader and its children, but the PID
            // is only valid while the leader is unreaped (`live_leader`). Resolve from System32 and
            // bound execution so a stalled taskkill cannot wedge timeout cleanup (`BUG-85`).
            let _ = process_group_id;
            if let Some(pid) = live_leader {
                let mut tk = Command::new(resolve_windows_system_exe("taskkill.exe"));
                tk.args(["/F", "/T", "/PID", &pid.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true);
                let _ = tokio::time::timeout(WINDOWS_TASKKILL_TIMEOUT, tk.status()).await;
            }
        }

        #[cfg(not(any(unix, target_os = "windows")))]
        {
            let _ = process_group_id;
        }

        if !escaped.is_empty() {
            let mut sys = System::new();
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            for snap in escaped {
                if let Some(proc) = sys.process(snap.pid) {
                    if descendant_identity_matches(
                        snap.start_time,
                        snap.parent,
                        proc.start_time(),
                        proc.parent(),
                    ) {
                        let _ = proc.kill();
                    }
                }
            }
        }

        // Leader last (tokio ignores this if it is already gone), then reap it.
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }

    /// Every transitive child of `root`, from a fresh process snapshot. Only call this while
    /// `root` is a live (unreaped) child of ours, so the PID cannot belong to someone else.
    fn collect_descendants(root: u32) -> Vec<DescendantSnapshot> {
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

        let mut found: Vec<DescendantSnapshot> = Vec::new();
        let mut queue = vec![sysinfo::Pid::from(root as usize)];

        while let Some(parent) = queue.pop() {
            for (&p, proc) in sys.processes() {
                if proc.parent() == Some(parent) && !found.iter().any(|d| d.pid == p) {
                    found.push(DescendantSnapshot {
                        pid: p,
                        start_time: proc.start_time(),
                        parent: proc.parent(),
                    });
                    queue.push(p);
                }
            }
        }
        found
    }

    /// Selects the optimal shell interpreter depending on host OS (Windows, macOS, Ubuntu, Android)
    fn create_shell_command(cmd_str: &str) -> Command {
        #[cfg(target_os = "windows")]
        {
            // Pass `/D /S /C "<cmd_str>"` via `raw_arg` so Rust's MSVCRT argument escaping never
            // injects literal backslashes before quotes inside `cmd_str`, `/D` disables AutoRun
            // registry hooks, and `/S` strips only the outer quote wrapper verbatim (`BUG-85`).
            let mut c = Command::new(resolve_windows_system_exe("cmd.exe"));
            c.args(["/D", "/S", "/C"]);
            c.raw_arg(format!("\"{cmd_str}\""));
            c
        }

        #[cfg(not(target_os = "windows"))]
        {
            // Android uses /system/bin/sh if /bin/sh is absent
            let shell_path = if Path::new("/bin/sh").exists() {
                "/bin/sh"
            } else if Path::new("/system/bin/sh").exists() {
                "/system/bin/sh"
            } else {
                "sh"
            };

            let mut c = Command::new(shell_path);
            c.args(["-c", cmd_str]);
            c
        }
    }
}

/// Reads `reader` to EOF but keeps at most `cap` bytes. Returns what was kept and whether more
/// was produced (the excess is still drained so the writer never blocks).
async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut scratch = [0u8; 8192];

    loop {
        match reader.read(&mut scratch).await {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                if n <= room {
                    kept.extend_from_slice(&scratch[..n]);
                } else {
                    kept.extend_from_slice(&scratch[..room]);
                    truncated = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (kept, truncated)
}

type Capture = (Vec<u8>, bool);

/// Awaits a reader task; a missing pipe or a panicked task counts as empty output.
async fn join_capture(reader: Option<&mut tokio::task::JoinHandle<Capture>>) -> Capture {
    match reader {
        Some(handle) => handle.await.unwrap_or_default(),
        None => Capture::default(),
    }
}

/// Like `join_capture` for a reader whose writers were just killed: bounded wait, then give up.
async fn drain_after_kill(reader: Option<&mut tokio::task::JoinHandle<Capture>>) -> Capture {
    match reader {
        Some(handle) => match tokio::time::timeout(READER_DRAIN_GRACE, &mut *handle).await {
            Ok(joined) => joined.unwrap_or_default(),
            Err(_) => {
                handle.abort();
                Capture::default()
            }
        },
        None => Capture::default(),
    }
}

/// Lossy UTF-8 text of a capture, with a marker when it hit the size cap.
fn render_capture((bytes, truncated): Capture) -> String {
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str(&format!(
            "\n[agent_mesh: output truncated after {MAX_CAPTURED_OUTPUT_BYTES} bytes]\n"
        ));
    }
    text
}

/// Validates a `u32` process-group id before passing it to `libc::killpg`, rejecting `0`
/// (which targets the caller's own process group) and values above `i32::MAX` (which would
/// wrap to a negative `pid_t`).
#[cfg(any(unix, test))]
fn safe_unix_pgid(pgid: u32) -> Option<i32> {
    i32::try_from(pgid).ok().filter(|&p| p > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_echo_builtin_execution() {
        let res = CommandExecutor::execute(
            "echo",
            &serde_json::json!({"message": "test echo"}),
            Some(1000),
        )
        .await;
        assert_eq!(res.status, "success");
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "test echo");
    }

    #[tokio::test]
    async fn test_ping_builtin_execution() {
        let res = CommandExecutor::execute("ping", &Value::Null, Some(1000)).await;
        assert_eq!(res.status, "success");
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "pong");
    }

    #[tokio::test]
    async fn test_system_info_builtin_execution() {
        let res = CommandExecutor::execute("system_info", &Value::Null, Some(2000)).await;
        assert_eq!(res.status, "success");
        assert_eq!(res.exit_code, 0);
        assert!(res.stdout.contains("os_name"));
    }

    #[tokio::test]
    async fn test_shell_exec_execution() {
        let res = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({"cmd": "echo shell_success"}),
            Some(3000),
        )
        .await;
        assert_eq!(res.status, "success");
        assert_eq!(res.exit_code, 0);
        assert!(res.stdout.contains("shell_success"));
    }

    #[tokio::test]
    async fn test_read_capped_keeps_the_prefix_and_flags_overflow() {
        let (kept, truncated) = read_capped(&b"abcdef"[..], 4).await;
        assert_eq!(kept, b"abcd");
        assert!(truncated);

        let (kept, truncated) = read_capped(&b"abcd"[..], 4).await;
        assert_eq!(kept, b"abcd");
        assert!(!truncated, "output exactly at the cap is not truncated");

        let (kept, truncated) = read_capped(&b""[..], 4).await;
        assert!(kept.is_empty() && !truncated);
    }

    #[cfg(unix)]
    fn process_is_alive(pid: u32) -> bool {
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        sys.process(sysinfo::Pid::from(pid as usize))
            .is_some_and(|p| p.status() != sysinfo::ProcessStatus::Zombie)
    }

    /// Polls until the PID written to `pid_file` is gone (or `within` elapses).
    #[cfg(unix)]
    async fn assert_pid_in_file_dies(pid_file: &Path, within: Duration) {
        let pid: u32 = std::fs::read_to_string(pid_file)
            .expect("the command should have recorded its background PID")
            .trim()
            .parse()
            .expect("PID file should hold a number");
        let deadline = Instant::now() + within;
        while process_is_alive(pid) {
            if Instant::now() > deadline {
                // Do not leave the stray behind even when the assertion fails.
                // SAFETY: plain SIGKILL to a PID this test just proved is its own leftover.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                panic!("background process {pid} survived the timeout kill");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_output_is_capped_on_both_streams() {
        let res = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({
                "cmd": "head -c 3000000 /dev/zero | tr '\\0' x; head -c 3000000 /dev/zero | tr '\\0' y >&2"
            }),
            Some(20_000),
        )
        .await;

        assert_eq!(
            res.status,
            "success",
            "a chatty command must still finish: {:?}",
            res.stderr.len()
        );
        assert_eq!(res.exit_code, 0);
        for (name, text, fill) in [("stdout", &res.stdout, 'x'), ("stderr", &res.stderr, 'y')] {
            assert!(
                text.len() < MAX_CAPTURED_OUTPUT_BYTES + 200,
                "{name} was not capped: {} bytes",
                text.len()
            );
            assert!(
                text.contains("output truncated"),
                "{name} lacks the truncation marker"
            );
            assert!(
                text.starts_with(fill),
                "{name} should keep the head of the output"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_secrets_in_the_nodes_environment_are_not_inherited_by_commands() {
        const SENTINELS: [(&str, &str); 3] = [
            ("OXIDESWARM_SECRET", "sentinel-cluster-secret"),
            ("OXIDESWARM_SECRET_FILE", "/sentinel/secret/file"),
            ("OXIDE_MESH_TOKEN", "sentinel-mesh-token"),
        ];
        // The node's own secrets live in this process's environment; remove them afterwards.
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                for (name, _) in SENTINELS {
                    std::env::remove_var(name);
                }
            }
        }
        let _restore = Restore;
        for (name, value) in SENTINELS {
            std::env::set_var(name, value);
        }

        let probe = "echo \"[${OXIDESWARM_SECRET-unset}][${OXIDESWARM_SECRET_FILE-unset}][${OXIDE_MESH_TOKEN-unset}]\"";
        let res = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": probe }),
            Some(5000),
        )
        .await;
        assert_eq!(res.status, "success");
        assert_eq!(res.stdout.trim(), "[unset][unset][unset]");

        // Unadvertised command directly spawned must be rejected with 127
        let res =
            CommandExecutor::execute("sh", &serde_json::json!(["-c", probe]), Some(5000)).await;
        assert_eq!(res.status, "failed");
        assert_eq!(res.exit_code, 127);
        assert!(res.stderr.contains("Unsupported command"));

        // What the peer passes explicitly is its own business and still arrives.
        let res = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": probe, "env": { "OXIDE_MESH_TOKEN": "given-on-purpose" } }),
            Some(5000),
        )
        .await;
        assert_eq!(res.stdout.trim(), "[unset][unset][given-on-purpose]");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stdin_is_closed_for_commands() {
        // `cat` with no file reads stdin; with stdin=/dev/null it ends at once instead of hanging.
        let res =
            CommandExecutor::execute("shell_exec", &serde_json::json!({"cmd": "cat"}), Some(3000))
                .await;
        assert_eq!(res.status, "success");
        assert!(res.stdout.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_timeout_kills_background_grandchild_and_keeps_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let cmd = format!(
            "echo partial_marker; sleep 60 & echo $! > '{}'; wait",
            pid_file.display()
        );

        let res =
            CommandExecutor::execute("shell_exec", &serde_json::json!({ "cmd": cmd }), Some(800))
                .await;

        assert_eq!(res.status, "timeout");
        assert_eq!(res.exit_code, 124);
        assert!(res.stderr.contains("timed out after 800 ms"));
        assert!(
            res.stdout.contains("partial_marker"),
            "partial output lost: {:?}",
            res.stdout
        );
        assert_pid_in_file_dies(&pid_file, Duration::from_secs(5)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_timeout_kills_group_even_after_the_leader_was_reaped() {
        // The shell exits at once, but its background `sleep` keeps the output pipes open, so the
        // executor times out with the leader already reaped. The old code then signalled a stale
        // PID; the group id recorded at spawn time must still reach the sleeper.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("orphan.pid");
        let cmd = format!("sleep 60 & echo $! > '{}'", pid_file.display());

        let res =
            CommandExecutor::execute("shell_exec", &serde_json::json!({ "cmd": cmd }), Some(800))
                .await;

        assert_eq!(res.status, "timeout");
        assert_eq!(res.exit_code, 124);
        assert_pid_in_file_dies(&pid_file, Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn test_command_timeout_kills_hung_process() {
        #[cfg(target_os = "windows")]
        let (cmd, args) = (
            "shell_exec",
            serde_json::json!({
                "cmd": "powershell -NoProfile -Command Start-Sleep -Seconds 120"
            }),
        );

        #[cfg(not(target_os = "windows"))]
        let (cmd, args) = ("shell_exec", serde_json::json!({"cmd": "sleep 120"}));

        let start = std::time::Instant::now();
        let res = CommandExecutor::execute(cmd, &args, Some(1000)).await;
        let elapsed = start.elapsed();
        println!("test_command_timeout_kills_hung_process finished in {elapsed:?}");

        assert_eq!(res.status, "timeout");
        assert_eq!(res.exit_code, 124);
        assert!(res.stderr.contains("timed out after 1000 ms"));
        assert!(
            elapsed >= std::time::Duration::from_millis(950)
                && elapsed < std::time::Duration::from_secs(60),
            "Expected timeout after ~1000ms (0.95..60s), elapsed: {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_unadvertised_command_rejected_with_127() {
        let res = CommandExecutor::execute("/bin/ls", &Value::Null, None).await;
        assert_eq!(res.status, "failed");
        assert_eq!(res.exit_code, 127);
        assert!(res.stderr.contains("Unsupported command: '/bin/ls'"));
    }

    #[tokio::test]
    async fn test_no_shell_refuses_shell_exec_with_127() {
        let res = CommandExecutor::execute_guarded(
            "shell_exec",
            &serde_json::json!({"cmd": "echo hello"}),
            None,
            true,
        )
        .await;
        assert_eq!(res.status, "failed");
        assert_eq!(res.exit_code, 127);
        assert_eq!(res.stderr, "shell_exec is disabled by --no-shell");

        // Built-ins still succeed under no_shell
        let res =
            CommandExecutor::execute_guarded("echo", &serde_json::json!("hello"), None, true).await;
        assert_eq!(res.status, "success");
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "hello");
    }

    #[test]
    fn test_safe_unix_pgid_rejects_zero_and_i32_overflow() {
        assert_eq!(safe_unix_pgid(0), None);
        assert_eq!(safe_unix_pgid(1), Some(1));
        assert_eq!(safe_unix_pgid(i32::MAX as u32), Some(i32::MAX));
        assert_eq!(safe_unix_pgid((i32::MAX as u32) + 1), None);
        assert_eq!(safe_unix_pgid(u32::MAX), None);
    }

    #[tokio::test]
    async fn test_shell_exec_rejects_missing_cwd_bounds_echo_and_handles_max_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist-cwd");
        let res = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": "echo ran", "cwd": missing.display().to_string() }),
            Some(3000),
        )
        .await;
        assert_eq!(
            res.status, "failed",
            "missing cwd must fail closed instead of running in node's own cwd: {:?}",
            res
        );
        assert!(res.stdout.is_empty());
        assert!(res.stderr.contains("Working directory"), "{}", res.stderr);

        // `echo` must respect MAX_CAPTURED_OUTPUT_BYTES so huge replies cannot blow up hub frames.
        let huge = "a".repeat(MAX_CAPTURED_OUTPUT_BYTES + 1024);
        let echo_res =
            CommandExecutor::execute("echo", &serde_json::json!({ "message": huge }), None).await;
        assert_eq!(echo_res.status, "success");
        assert!(
            echo_res.stdout.len() <= MAX_CAPTURED_OUTPUT_BYTES + 128,
            "echo output exceeded cap: {} bytes",
            echo_res.stdout.len()
        );
        assert!(echo_res.stdout.contains("truncated"));

        // `timeout_ms = Some(u64::MAX)` must clamp cleanly without panicking Tokio timers.
        let max_to = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": "echo ok_max_timeout" }),
            Some(u64::MAX),
        )
        .await;
        assert_eq!(max_to.status, "success", "{:?}", max_to);
        assert!(max_to.stdout.contains("ok_max_timeout"));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn test_bug85_windows_shell_exec_preserves_quotes_and_quoted_executable() {
        let res = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": r#"echo "hello world""# }),
            Some(5000),
        )
        .await;
        assert_eq!(res.status, "success", "{res:?}");
        assert_eq!(
            res.stdout.trim(),
            r#""hello world""#,
            "cmd.exe /C must not inject MSVCRT backslashes before quotes: {:?}",
            res.stdout
        );

        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let cmd_exe = std::path::PathBuf::from(sys_root)
            .join("System32")
            .join("cmd.exe");
        let quoted_cmd = format!(r#""{}" /D /C echo quoted_exe_ok"#, cmd_exe.display());
        let res2 = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": quoted_cmd }),
            Some(5000),
        )
        .await;
        assert_eq!(res2.status, "success", "{res2:?}");
        assert_eq!(res2.exit_code, 0, "{res2:?}");
        assert_eq!(res2.stdout.trim(), "quoted_exe_ok", "{res2:?}");

        let res3 = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": r"echo C:\trailing\slash\" }),
            Some(5000),
        )
        .await;
        assert_eq!(res3.status, "success", "{res3:?}");
        assert_eq!(res3.stdout.trim(), r"C:\trailing\slash\", "{res3:?}");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn test_bug85_windows_system32_exe_resolution() {
        for exe in ["cmd.exe", "taskkill.exe"] {
            let resolved = resolve_windows_system_exe(exe);
            assert!(
                resolved.is_absolute() && resolved.is_file(),
                "{exe} should resolve to an existing System32 executable: {resolved:?}"
            );
            assert!(
                resolved
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(&format!(r"\system32\{exe}")),
                "unexpected path for {exe}: {resolved:?}"
            );
        }
    }

    #[test]
    fn test_bug85_descendant_identity_guards_against_pid_reuse() {
        let p1 = Some(sysinfo::Pid::from(100));
        let p2 = Some(sysinfo::Pid::from(200));
        // Matching non-zero start_time passes even after reparenting (e.g. setsid / orphan).
        assert!(descendant_identity_matches(12345, p1, 12345, p2));
        // Recycled PID with a different start_time must NOT be killed.
        assert!(!descendant_identity_matches(12345, p1, 12346, p1));
        assert!(!descendant_identity_matches(12345, p1, 0, p1));
        // Zero start_time fallback requires matching non-None parent and zero start_time.
        assert!(descendant_identity_matches(0, p1, 0, p1));
        assert!(!descendant_identity_matches(0, p1, 0, p2));
        assert!(!descendant_identity_matches(0, None, 0, None));
        assert!(!descendant_identity_matches(0, p1, 99, p1));
    }
}
