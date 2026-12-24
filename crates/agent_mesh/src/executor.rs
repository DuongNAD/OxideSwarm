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
                let sys = System::new_all().ok().map(|mut s| {
                    s.refresh_all();
                    s
                });

                let info = serde_json::json!({
                    "os_name": System::name().unwrap_or_else(|_| std::env::consts::OS.to_string()),
                    "os_version": System::os_version().unwrap_or_default(),
                    "kernel_version": System::kernel_version().unwrap_or_default(),
                    "host_name": System::host_name().unwrap_or_default(),
                    "arch": std::env::consts::ARCH,
                    "cpus": sys.as_ref().map_or(0, |s| s.cpus().len()),
                    "total_memory_mb": sys.as_ref().map_or(0, |s| s.total_memory() / (1024 * 1024)),
                    "free_memory_mb": sys.as_ref().map_or(0, |s| s.free_memory() / (1024 * 1024)),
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
                let fail = |msg: String| CommandExecutionResult {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: msg,
                    duration_ms: start.elapsed().as_millis() as u64,
                    status: "failed".to_string(),
                };
                let Some(obj) = args.as_object() else {
                    return fail("sha256_verify arguments must be a JSON object".to_string());
                };
                let Some(data) = obj.get("data").and_then(|v| v.as_str()) else {
                    return fail("sha256_verify requires string 'data'".to_string());
                };
                let Some(expected_raw) = obj.get("expected").and_then(|v| v.as_str()) else {
                    return fail(
                        "sha256_verify requires 64-char hex string 'expected'".to_string(),
                    );
                };
                let expected = expected_raw.trim();
                if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return fail(
                        "sha256_verify 'expected' must be a 64-character hex SHA-256 digest"
                            .to_string(),
                    );
                }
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
            let cmd_str = match parse_shell_command_str(args) {
                Ok(s) => s,
                Err(msg) => {
                    return CommandExecutionResult {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: msg,
                        duration_ms: start.elapsed().as_millis() as u64,
                        status: "failed".to_string(),
                    };
                }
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
            if cwd.trim().is_empty() || cwd.contains('\0') {
                return CommandExecutionResult {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "Working directory ('cwd') must be a non-empty path without NUL bytes"
                        .to_string(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    status: "failed".to_string(),
                };
            }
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

        if let Some(env_val) = args.get("env").filter(|v| !v.is_null()) {
            let Some(env_map) = env_val.as_object() else {
                return CommandExecutionResult {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "Command 'env' must be a JSON object".to_string(),
                    duration_ms: start.elapsed().as_millis() as u64,
                    status: "failed".to_string(),
                };
            };
            for (k, v) in env_map {
                if k.is_empty() || k.contains('=') || k.contains('\0') {
                    return CommandExecutionResult {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!(
                            "Invalid 'env' variable name '{}': must be non-empty without '=' or NUL bytes",
                            k
                        ),
                        duration_ms: start.elapsed().as_millis() as u64,
                        status: "failed".to_string(),
                    };
                }
                let val = v
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| v.to_string());
                if val.contains('\0') {
                    return CommandExecutionResult {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!(
                            "Invalid 'env' value for '{}': must not contain NUL bytes",
                            k
                        ),
                        duration_ms: start.elapsed().as_millis() as u64,
                        status: "failed".to_string(),
                    };
                }
                cmd.env(k, val);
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
            // is only valid while the leader is unreaped (`live_leader`).
            let _ = process_group_id;
            if let Some(pid) = live_leader {
                let _ = Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .output()
                    .await;
            }
        }

        #[cfg(not(any(unix, target_os = "windows")))]
        {
            let _ = process_group_id;
        }

        kill_survivors(&escaped);

        // Leader last (tokio ignores this if it is already gone), then reap it.
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }

    /// Every transitive child of `root`, from a fresh process snapshot. Only call this while
    /// `root` is a live (unreaped) child of ours, so the PID cannot belong to someone else.
    fn collect_descendants(root: u32) -> Vec<Descendant> {
        let Ok(mut sys) = System::new() else {
            return Vec::new();
        };
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

        let mut found: Vec<Descendant> = Vec::new();
        let mut queue = vec![sysinfo::Pid::from(root as usize)];

        while let Some(parent) = queue.pop() {
            for (&p, proc) in sys.processes() {
                if proc.parent() == Some(parent) && !found.iter().any(|&(q, _)| q == p) {
                    found.push((p, proc.start_time()));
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
            // `cmd.exe` does not parse the MSVCRT escaping that `Command::arg` applies (it turns
            // every `"` into `\"`), so the line is passed verbatim: `/S` strips only the outer
            // quotes added here, and `/D` skips the AutoRun registry commands.
            let mut c = Command::new("cmd.exe");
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

/// A descendant seen before the kill: its PID and its start time, which together name it.
type Descendant = (sysinfo::Pid, u64);

/// Kills the descendants that are still running. A PID whose start time changed since the
/// snapshot was reused by the OS for another process, which is left alone.
fn kill_survivors(snapshot: &[Descendant]) {
    if snapshot.is_empty() {
        return;
    }
    let Ok(mut sys) = System::new() else {
        tracing::warn!("cannot read the process list; descendants of the command may survive");
        return;
    };
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    for &(pid, start_time) in snapshot {
        if let Some(proc) = sys.process(pid) {
            if proc.start_time() == start_time {
                let _ = proc.kill();
            }
        }
    }
}

/// Extracts and validates the shell command string from `shell_exec` `args`.
fn parse_shell_command_str(args: &Value) -> Result<String, String> {
    let cmd_str = match args {
        Value::Object(obj) => {
            let s = obj
                .get("cmd")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "shell_exec requires a non-empty string 'cmd'".to_string())?;
            s.to_string()
        }
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            if arr.is_empty() {
                return Err("shell_exec command array must not be empty".to_string());
            }
            let mut parts = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    "shell_exec command array elements must be strings".to_string()
                })?;
                if s.contains('\0') {
                    return Err("shell_exec command must not contain NUL bytes".to_string());
                }
                parts.push(s);
            }
            parts.join(" ")
        }
        _ => {
            return Err(
                "shell_exec command must be a string, string array, or object with string 'cmd'"
                    .to_string(),
            );
        }
    };
    if cmd_str.trim().is_empty() {
        return Err("shell_exec 'cmd' must not be empty".to_string());
    }
    if cmd_str.contains('\0') {
        return Err("shell_exec 'cmd' must not contain NUL bytes".to_string());
    }
    Ok(cmd_str)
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
        let mut sys = System::new().expect("sysinfo::System::new");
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

    #[tokio::test]
    async fn bug168_shell_exec_rejects_missing_non_string_empty_and_nul_cmd() {
        let bad_cases = [
            serde_json::json!({ "cwd": "." }),
            serde_json::json!({ "cmd": 123 }),
            serde_json::json!({ "cmd": "   " }),
            serde_json::json!({ "cmd": "echo hi\0bad" }),
            serde_json::json!(123),
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!(["echo", 42]),
            serde_json::json!(""),
            serde_json::json!("echo\0hi"),
        ];

        for bad in bad_cases {
            let res = CommandExecutor::execute("shell_exec", &bad, Some(2000)).await;
            assert_eq!(res.status, "failed", "bad args={bad} got {res:?}");
            assert_eq!(res.exit_code, 1, "bad args={bad} got {res:?}");
            assert!(
                res.stdout.is_empty(),
                "must not spawn shell for {bad}: stdout={:?}",
                res.stdout
            );
            assert!(
                res.stderr.contains("cmd") || res.stderr.contains("command"),
                "expected clear command validation error for {bad}, got: {}",
                res.stderr
            );
        }
    }

    #[tokio::test]
    async fn bug168_shell_exec_rejects_malformed_env_and_invalid_env_or_cwd() {
        let bad_env_cases = [
            serde_json::json!({ "cmd": "echo should_not_run", "env": "FOO=BAR" }),
            serde_json::json!({ "cmd": "echo should_not_run", "env": ["FOO=BAR"] }),
            serde_json::json!({ "cmd": "echo should_not_run", "env": { "": "v" } }),
            serde_json::json!({ "cmd": "echo should_not_run", "env": { "A=B": "v" } }),
            serde_json::json!({ "cmd": "echo should_not_run", "env": { "K\0": "v" } }),
            serde_json::json!({ "cmd": "echo should_not_run", "env": { "K": "v\0bad" } }),
        ];

        for bad in bad_env_cases {
            let res = CommandExecutor::execute("shell_exec", &bad, Some(2000)).await;
            assert_eq!(res.status, "failed", "bad env={bad} got {res:?}");
            assert_eq!(res.exit_code, 1);
            assert!(
                res.stdout.is_empty(),
                "must not execute command with invalid env {bad}: stdout={:?}",
                res.stdout
            );
            assert!(
                res.stderr.contains("env"),
                "expected env validation error for {bad}, got: {}",
                res.stderr
            );
        }

        for bad_cwd in ["", "   ", "dir\0bad"] {
            let res = CommandExecutor::execute(
                "shell_exec",
                &serde_json::json!({ "cmd": "echo should_not_run", "cwd": bad_cwd }),
                Some(2000),
            )
            .await;
            assert_eq!(res.status, "failed", "bad_cwd={bad_cwd:?}");
            assert!(res.stdout.is_empty());
            assert!(
                res.stderr.contains("cwd") || res.stderr.contains("Working directory"),
                "unexpected stderr for {bad_cwd:?}: {}",
                res.stderr
            );
        }

        let ok = CommandExecutor::execute(
            "shell_exec",
            &serde_json::json!({ "cmd": "echo ok_env", "env": { "OX_BUG168": "yes" } }),
            Some(3000),
        )
        .await;
        assert_eq!(ok.status, "success", "{ok:?}");
        assert!(ok.stdout.contains("ok_env"));
    }

    #[tokio::test]
    async fn bug168_sha256_verify_requires_string_data_and_valid_64_hex_expected() {
        let empty_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

        // Non-string `data` must NEVER silently default to "" and return VERIFIED_MATCH.
        let bad_data = CommandExecutor::execute(
            "sha256_verify",
            &serde_json::json!({ "data": 123, "expected": empty_sha256 }),
            Some(1000),
        )
        .await;
        assert_eq!(bad_data.status, "failed", "{bad_data:?}");
        assert_eq!(bad_data.exit_code, 1);
        assert_ne!(bad_data.stdout, "VERIFIED_MATCH");
        assert!(bad_data.stderr.contains("data"), "{}", bad_data.stderr);

        let missing_data = CommandExecutor::execute(
            "sha256_verify",
            &serde_json::json!({ "expected": empty_sha256 }),
            Some(1000),
        )
        .await;
        assert_eq!(missing_data.status, "failed");
        assert!(missing_data.stderr.contains("data"));

        for bad_expected in [
            serde_json::json!({ "data": "hello", "expected": 123 }),
            serde_json::json!({ "data": "hello", "expected": "not-64-hex" }),
            serde_json::json!({ "data": "hello" }),
        ] {
            let res = CommandExecutor::execute("sha256_verify", &bad_expected, Some(1000)).await;
            assert_eq!(res.status, "failed", "{bad_expected}");
            assert!(res.stderr.contains("expected"), "{}", res.stderr);
        }

        let non_obj = CommandExecutor::execute(
            "sha256_verify",
            &serde_json::json!("not-an-object"),
            Some(1000),
        )
        .await;
        assert_eq!(non_obj.status, "failed");
        assert!(non_obj.stderr.contains("object"));

        let hello_sha256 = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let ok = CommandExecutor::execute(
            "sha256_verify",
            &serde_json::json!({ "data": "hello", "expected": hello_sha256.to_ascii_uppercase() }),
            Some(1000),
        )
        .await;
        assert_eq!(ok.status, "success");
        assert_eq!(ok.exit_code, 0);
        assert_eq!(ok.stdout, "VERIFIED_MATCH");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn bug85_windows_shell_exec_preserves_quotes_and_quoted_executable() {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let cases = [
            (r#"echo "hello world""#.to_string(), r#""hello world""#),
            (
                format!(r#""{sys_root}\System32\cmd.exe" /D /C echo quoted_exe_ok"#),
                "quoted_exe_ok",
            ),
            (
                r"echo C:\trailing\slash\".to_string(),
                r"C:\trailing\slash\",
            ),
        ];
        for (cmd, expected) in cases {
            let res = CommandExecutor::execute(
                "shell_exec",
                &serde_json::json!({ "cmd": cmd }),
                Some(30_000),
            )
            .await;
            assert_eq!(res.status, "success", "{cmd}: {res:?}");
            assert_eq!(res.stdout.trim(), expected, "{cmd}: {res:?}");
        }
    }

    #[tokio::test]
    async fn bug85_descendant_sweep_spares_a_reused_pid() {
        #[cfg(target_os = "windows")]
        let mut cmd = {
            let mut c = Command::new("ping.exe");
            c.args(["-n", "60", "127.0.0.1"]);
            c
        };
        #[cfg(not(target_os = "windows"))]
        let mut cmd = {
            let mut c = Command::new("sleep");
            c.arg("60");
            c
        };
        cmd.stdout(std::process::Stdio::null()).kill_on_drop(true);
        let mut child = cmd.spawn().expect("spawn long-running child");
        let pid = sysinfo::Pid::from(child.id().expect("live child") as usize);
        let mut sys = System::new().expect("sysinfo::System::new");
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let started = sys.process(pid).expect("child is listed").start_time();

        // Another start time: the PID now names a process that was not in the snapshot.
        kill_survivors(&[(pid, started + 1)]);
        let early = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
        assert!(early.is_err(), "a reused PID must not be killed: {early:?}");

        kill_survivors(&[(pid, started)]);
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the snapshotted process is killed")
            .expect("reap child");
    }
}
