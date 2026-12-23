//! Process-wide macOS spawn serialization (`BUG-35`) and fork atfork priming (`BUG-45`).
//!
//! On macOS (`#[cfg(target_os = "macos")]`), there is no `pipe2(O_CLOEXEC)` syscall: Rust's
//! standard library creates both its internal exec-status `output_pipe` and any `Stdio::piped()`
//! descriptors with `pipe()` followed by `fcntl(F_SETFD, FD_CLOEXEC)`. If a second thread runs
//! `fork()` or `posix_spawn()` inside that non-atomic window, the unrelated child inherits the
//! write end of those descriptors without `FD_CLOEXEC`, blocking `Command::spawn()` (waiting on
//! `output_pipe`) or `Child::wait_with_output()` (waiting for `stdout`/`stderr` EOF) until the
//! unrelated child exits.
//!
//! In addition, any `Command::pre_exec` hook forces Rust's standard library on macOS to fall back
//! from `posix_spawn()` to `fork()`. During `fork()`, `libSystem_atfork_child` invokes
//! `_notify_fork_child`, which calls `_os_alloc_once` for `libsystem_notify`. If a sibling thread
//! in the parent process is concurrently performing `libsystem_notify`'s first `_os_alloc_once`
//! initialization, the forked child inherits an in-progress `os_once_t` carrying the parent
//! thread's Mach port and aborts pre-exec with `SIGKILL` (`BUG IN CLIENT OF LIBPLATFORM:
//! os_once_t is corrupt`). Priming `libsystem_notify` once in the parent before the first spawn
//! completes `_os_alloc_once` (`DLOCK_ONCE_DONE`) so `_notify_fork_child` always takes the
//! lock-free fast path (`BUG-45`).
//!
//! Linux (`pipe2(O_CLOEXEC)` atomic in the kernel) and Windows (explicit handle inheritance and
//! `WINDOWS_SPAWN_LOCK`) do not share this macOS `pipe()` + `FD_CLOEXEC` window or macOS atfork
//! hazard, so all functions in this module bypass the lock and primer there and keep today's
//! direct path.
//!
//! The mutex is held **only** across descriptor setup and `Command::spawn()` (never across
//! `wait()`, `wait_with_output()`, or output reading) so short spawns never block on child run
//! duration once `exec`/`posix_spawn` returns cleanly.

use std::io;
#[cfg(target_os = "macos")]
use std::process::Stdio;
use std::process::{Child, Command, ExitStatus, Output};
use std::time::Duration;

/// Maximum retry attempts after an initial transient Linux `ETXTBSY` ("Text file busy") spawn
/// failure (`10 ms`, `20 ms`, `40 ms`, `80 ms`, `160 ms` backoff).
pub const ETXTBSY_MAX_RETRIES: u32 = 5;

/// Returns `true` when `err` is a transient Unix `ETXTBSY` (`os error 26`) spawn failure caused
/// by a sibling thread forking while a freshly-written executable's writable descriptor was open.
pub fn is_etxtbsy(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.kind() == io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(libc::ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

/// Exponential backoff duration for `ETXTBSY` retry `attempt` (`0..ETXTBSY_MAX_RETRIES`).
pub fn etxtbsy_backoff(attempt: u32) -> Duration {
    Duration::from_millis(10u64 << attempt.min(4))
}

/// Runs `op`, retrying up to [`ETXTBSY_MAX_RETRIES`] times on transient `ETXTBSY` errors using
/// `sleep_fn` between attempts. Non-`ETXTBSY` errors return immediately without sleeping.
pub fn retry_etxtbsy_with_sleep<T>(
    mut op: impl FnMut() -> io::Result<T>,
    mut sleep_fn: impl FnMut(Duration),
) -> io::Result<T> {
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if is_etxtbsy(&err) && attempt < ETXTBSY_MAX_RETRIES => {
                sleep_fn(etxtbsy_backoff(attempt));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(target_os = "macos")]
static MACOS_SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(target_os = "macos", not(miri)))]
static MACOS_NOTIFY_PRIMED: std::sync::Once = std::sync::Once::new();

#[cfg(all(target_os = "macos", not(miri)))]
#[allow(unsafe_code)]
fn prime_macos_notify_once() {
    MACOS_NOTIFY_PRIMED.call_once(|| {
        extern "C" {
            fn notify_is_valid_token(val: libc::c_int) -> bool;
        }
        // SAFETY: `notify_is_valid_token(0)` is a read-only `libsystem_notify` C query taking an
        // integer value and performing no pointer dereferences. Calling it once in the parent
        // before spawning completes `libsystem_notify`'s shared `_os_alloc_once` initialization so
        // concurrent sibling threads cannot leave its `os_once_t` mid-initialization across
        // `fork()` -> `libSystem_atfork_child` -> `_notify_fork_child`.
        let _ = unsafe { notify_is_valid_token(0) };
    });
}

/// Runs `f` while holding the process-wide macOS spawn serialization lock on macOS.
///
/// On non-macOS targets (Linux uses atomic `pipe2(O_CLOEXEC)`; Windows uses handle inheritance
/// rules outside this POSIX descriptor race), this executes `f()` directly with no lock.
pub fn with_macos_spawn_lock<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(all(target_os = "macos", not(miri)))]
    prime_macos_notify_once();
    #[cfg(target_os = "macos")]
    let _guard = MACOS_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f()
}

/// Spawns `cmd` (`std::process::Command`) under the process-wide macOS spawn lock on macOS.
///
/// Linux and Windows keep today's direct `cmd.spawn()` path without locking.
pub fn spawn_std(cmd: &mut Command) -> io::Result<Child> {
    with_macos_spawn_lock(|| cmd.spawn())
}

/// Captures stdout and stderr of `cmd` (`std::process::Command`), holding the macOS spawn lock
/// strictly around `spawn()` and dropping it before waiting for the child or reading its pipes.
///
/// On macOS, this configures `stdin(Stdio::null())`, `stdout(Stdio::piped())`, and
/// `stderr(Stdio::piped())` to match [`Command::output()`]'s default behavior (since
/// `Command::spawn()` otherwise defaults stdin to inherit). Callers needing a custom stdin should
/// configure it on `cmd` and call [`spawn_std`] followed by `child.wait_with_output()`.
///
/// Linux and Windows keep today's direct `cmd.output()` path without locking.
pub fn output_std(cmd: &mut Command) -> io::Result<Output> {
    #[cfg(target_os = "macos")]
    {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = spawn_std(cmd)?;
        child.wait_with_output()
    }
    #[cfg(not(target_os = "macos"))]
    {
        cmd.output()
    }
}

/// Captures stdout and stderr of `cmd` (`std::process::Command`), retrying transient Unix
/// `ETXTBSY` spawn failures up to [`ETXTBSY_MAX_RETRIES`] times.
pub fn output_std_retry_etxtbsy(cmd: &mut Command) -> io::Result<Output> {
    retry_etxtbsy_with_sleep(|| output_std(cmd), std::thread::sleep)
}

/// Runs `cmd` (`std::process::Command`) to completion and returns its exit status, holding the
/// macOS spawn lock strictly around `spawn()` and dropping it before waiting.
///
/// Linux and Windows keep today's direct `cmd.status()` path without locking.
pub fn status_std(cmd: &mut Command) -> io::Result<ExitStatus> {
    #[cfg(target_os = "macos")]
    {
        let mut child = spawn_std(cmd)?;
        child.wait()
    }
    #[cfg(not(target_os = "macos"))]
    {
        cmd.status()
    }
}

/// Spawns `cmd` (`tokio::process::Command`) under the process-wide macOS spawn lock on macOS.
///
/// Linux and Windows keep today's direct `cmd.spawn()` path without locking.
pub fn spawn_tokio(cmd: &mut tokio::process::Command) -> io::Result<tokio::process::Child> {
    with_macos_spawn_lock(|| cmd.spawn())
}

/// Spawns `cmd` (`tokio::process::Command`), retrying transient Unix `ETXTBSY` spawn failures
/// asynchronously up to [`ETXTBSY_MAX_RETRIES`] times without blocking the executor thread.
pub async fn spawn_tokio_retry_etxtbsy(
    cmd: &mut tokio::process::Command,
) -> io::Result<tokio::process::Child> {
    let mut attempt = 0u32;
    loop {
        match spawn_tokio(cmd) {
            Ok(child) => return Ok(child),
            Err(err) if is_etxtbsy(&err) && attempt < ETXTBSY_MAX_RETRIES => {
                tokio::time::sleep(etxtbsy_backoff(attempt)).await;
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Captures stdout and stderr of `cmd` (`tokio::process::Command`), holding the macOS spawn lock
/// strictly around `spawn()` and dropping it before awaiting child completion or reading pipes.
///
/// On macOS, this configures `stdin(Stdio::null())`, `stdout(Stdio::piped())`, and
/// `stderr(Stdio::piped())` to match `tokio::process::Command::output()`'s default behavior
/// (since `Command::spawn()` otherwise defaults stdin to inherit). Callers needing a custom stdin
/// should configure it on `cmd` and call [`spawn_tokio`] followed by `child.wait_with_output().await`.
///
/// Linux and Windows keep today's direct `cmd.output().await` path without locking.
pub async fn output_tokio(cmd: &mut tokio::process::Command) -> io::Result<Output> {
    #[cfg(target_os = "macos")]
    {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = spawn_tokio(cmd)?;
        child.wait_with_output().await
    }
    #[cfg(not(target_os = "macos"))]
    {
        cmd.output().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns a process")]
    fn spawn_and_output_preserve_enoent_and_output() {
        let mut missing_cmd = Command::new("/nonexistent-oxideswarm-bug35-probe");
        let err = spawn_std(&mut missing_cmd).expect_err("nonexistent binary must fail spawn");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let mut ok_cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo bug35-ok"]);
            c
        } else {
            let mut c = Command::new("/bin/echo");
            c.arg("bug35-ok");
            c
        };
        let out = output_std(&mut ok_cmd).expect("echo must succeed");
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("bug35-ok"));

        #[cfg(unix)]
        {
            let mut cat_cmd = Command::new("/bin/cat");
            let cat_out = output_std(&mut cat_cmd).expect("cat with default null stdin must exit");
            assert!(cat_out.status.success());
            assert!(cat_out.stdout.is_empty());
        }
    }

    #[test]
    fn test122_etxtbsy_retry_recovers_within_budget_and_propagates_other_errors() {
        assert_eq!(etxtbsy_backoff(0), Duration::from_millis(10));
        assert_eq!(etxtbsy_backoff(1), Duration::from_millis(20));
        assert_eq!(etxtbsy_backoff(2), Duration::from_millis(40));
        assert_eq!(etxtbsy_backoff(3), Duration::from_millis(80));
        assert_eq!(etxtbsy_backoff(4), Duration::from_millis(160));
        assert_eq!(etxtbsy_backoff(99), Duration::from_millis(160));

        // Non-ETXTBSY errors fail immediately with zero retries and zero sleeps.
        let mut sleeps = Vec::new();
        let mut calls = 0u32;
        let err = retry_etxtbsy_with_sleep(
            || -> io::Result<()> {
                calls += 1;
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            },
            |d| sleeps.push(d),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(calls, 1);
        assert!(sleeps.is_empty());

        #[cfg(unix)]
        {
            assert!(is_etxtbsy(&io::Error::from_raw_os_error(libc::ETXTBSY)));
            assert!(is_etxtbsy(&io::Error::new(
                io::ErrorKind::ExecutableFileBusy,
                "busy"
            )));
            assert!(!is_etxtbsy(&io::Error::new(
                io::ErrorKind::PermissionDenied,
                "eacces"
            )));

            // Succeeds after 3 transient ETXTBSY errors.
            let mut sleeps = Vec::new();
            let mut calls = 0u32;
            let val = retry_etxtbsy_with_sleep(
                || {
                    calls += 1;
                    if calls <= 3 {
                        Err(io::Error::from_raw_os_error(libc::ETXTBSY))
                    } else {
                        Ok(42u32)
                    }
                },
                |d| sleeps.push(d),
            )
            .expect("must recover after transient ETXTBSY");
            assert_eq!(val, 42);
            assert_eq!(calls, 4);
            assert_eq!(
                sleeps,
                vec![
                    Duration::from_millis(10),
                    Duration::from_millis(20),
                    Duration::from_millis(40),
                ]
            );

            // Exhausting retry budget surfaces the final ETXTBSY cleanly.
            let mut sleeps = Vec::new();
            let mut calls = 0u32;
            let err = retry_etxtbsy_with_sleep(
                || -> io::Result<()> {
                    calls += 1;
                    Err(io::Error::from_raw_os_error(libc::ETXTBSY))
                },
                |d| sleeps.push(d),
            )
            .unwrap_err();
            assert!(is_etxtbsy(&err));
            assert_eq!(calls, ETXTBSY_MAX_RETRIES + 1);
            assert_eq!(sleeps.len(), ETXTBSY_MAX_RETRIES as usize);
        }
    }

    #[cfg(target_os = "macos")]
    mod macos_repro {
        use super::*;
        use std::os::unix::process::CommandExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier, Mutex};
        use std::thread;
        use std::time::{Duration, Instant};

        struct ChildGuard(Vec<Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                for c in &mut self.0 {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }

        pub(super) fn run_concurrent_gate_ordering_check(use_lock: bool, rounds: usize) -> usize {
            let mut stalled_rounds = 0usize;
            let long_threads = 4;
            let short_threads = 4;
            let long_spawns_per_thread = 25;
            let short_spawns_per_thread = 150;

            for _round in 0..rounds {
                let (gate_r, gate_w) = std::io::pipe().expect("create safe gate pipe");
                let gate_r = Arc::new(gate_r);
                let gate_w = Arc::new(Mutex::new(Some(gate_w)));
                let stop = Arc::new(AtomicBool::new(false));
                let long_children = Arc::new(Mutex::new(ChildGuard(Vec::new())));
                let short_done_count = Arc::new(AtomicUsize::new(0));
                let barrier = Arc::new(Barrier::new(long_threads + short_threads));
                let mut handles = Vec::with_capacity(long_threads + short_threads);

                for _ in 0..long_threads {
                    let b = Arc::clone(&barrier);
                    let s = Arc::clone(&stop);
                    let lc = Arc::clone(&long_children);
                    let gr = Arc::clone(&gate_r);
                    handles.push(thread::spawn(move || {
                        b.wait();
                        for _ in 0..long_spawns_per_thread {
                            if s.load(Ordering::Relaxed) {
                                break;
                            }
                            let stdin_pipe = gr.try_clone().expect("clone gate read pipe");
                            let mut cmd = Command::new("/bin/cat");
                            cmd.stdin(Stdio::from(stdin_pipe))
                                .stdout(Stdio::piped())
                                .stderr(Stdio::null());
                            cmd.process_group(0);
                            let child = if use_lock {
                                spawn_std(&mut cmd).expect("spawn gated /bin/cat")
                            } else {
                                cmd.spawn().expect("spawn gated /bin/cat")
                            };
                            lc.lock().unwrap().0.push(child);
                        }
                    }));
                }

                for _ in 0..short_threads {
                    let b = Arc::clone(&barrier);
                    let s = Arc::clone(&stop);
                    let done = Arc::clone(&short_done_count);
                    handles.push(thread::spawn(move || {
                        b.wait();
                        for _ in 0..short_spawns_per_thread {
                            if s.load(Ordering::Relaxed) {
                                break;
                            }
                            let mut cmd = Command::new("/bin/echo");
                            cmd.arg("ok").stdin(Stdio::null());
                            cmd.process_group(0);
                            let out = if use_lock {
                                output_std(&mut cmd).expect("short output_std")
                            } else {
                                cmd.output().expect("short cmd.output")
                            };
                            assert!(out.status.success());
                        }
                        done.fetch_add(1, Ordering::SeqCst);
                    }));
                }

                // Purely a deadlock-breaker guard so an actual regression fails cleanly instead of
                // wedging CI forever: every short thread must reach `short_done_count` BEFORE `gate_w`
                // is released below.
                let watchdog = Instant::now() + Duration::from_secs(60);
                while short_done_count.load(Ordering::SeqCst) < short_threads
                    && Instant::now() < watchdog
                {
                    thread::sleep(Duration::from_millis(10));
                }

                let finished_before_gate = short_done_count.load(Ordering::SeqCst) == short_threads;
                if !finished_before_gate {
                    stalled_rounds += 1;
                }

                stop.store(true, Ordering::SeqCst);
                drop(gate_w.lock().unwrap().take());
                drop(gate_r);
                for h in handles {
                    h.join().expect("join worker thread");
                }
                drop(long_children);

                if !finished_before_gate && !use_lock {
                    break;
                }
            }

            stalled_rounds
        }

        #[test]
        #[cfg_attr(miri, ignore = "Miri: spawns a process")]
        fn test_macos_concurrent_spawns_do_not_inherit_unrelated_pipes() {
            let stalled = run_concurrent_gate_ordering_check(true, 10);
            assert_eq!(
                stalled, 0,
                "short spawns must all complete before the long gate opens (observed {stalled} stalls)"
            );
        }

        #[cfg(not(miri))]
        #[allow(unsafe_code)]
        #[test]
        #[ignore]
        fn macos_pre_exec_notify_race_child() {
            use std::os::unix::process::ExitStatusExt;

            // `libsystem_notify` initializes its per-process global state lazily via `_os_alloc_once`.
            extern "C" {
                fn notify_is_valid_token(val: libc::c_int) -> bool;
            }

            let spin_iters: usize = std::env::var("OXIDESWARM_NOTIFY_RACE_SPIN")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);

            let spawners = 4usize;
            let barrier = Arc::new(Barrier::new(spawners + 1));
            let mut handles = Vec::with_capacity(spawners + 1);

            let notifier_barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                notifier_barrier.wait();
                for _ in 0..spin_iters {
                    std::hint::spin_loop();
                }
                // SAFETY: `notify_is_valid_token(0)` is a read-only `libsystem_notify` FFI query
                // that triggers first-time `_os_alloc_once` initialization when uninitialized.
                let _ = unsafe { notify_is_valid_token(0) };
            }));

            for _ in 0..spawners {
                let b = Arc::clone(&barrier);
                handles.push(thread::spawn(move || {
                    let mut cmd = Command::new("/usr/bin/true");
                    cmd.stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    // SAFETY: no-op `pre_exec` closure allocates nothing and forces macOS
                    // `Command::spawn` down the `fork()` + `libSystem_atfork_child` path.
                    unsafe {
                        cmd.pre_exec(|| Ok(()));
                    }
                    b.wait();
                    let mut child = spawn_std(&mut cmd).expect("spawn /usr/bin/true with pre_exec");
                    let status = child.wait().expect("wait /usr/bin/true");
                    assert!(
                        status.success(),
                        "pre_exec child failed (code={:?}, signal={:?})",
                        status.code(),
                        status.signal()
                    );
                }));
            }

            for h in handles {
                h.join().expect("join race thread");
            }
        }

        #[cfg(not(miri))]
        #[test]
        fn test_macos_pre_exec_fork_does_not_crash_racing_libsystem_notify() {
            let exe = std::env::current_exe().expect("locate test binary");
            let rounds = 80usize;
            for round in 0..rounds {
                let mut cmd = Command::new(&exe);
                cmd.args([
                    "--exact",
                    "process_spawn::tests::macos_repro::macos_pre_exec_notify_race_child",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("OXIDESWARM_NOTIFY_RACE_SPIN", (round * 25).to_string());
                let out = output_std(&mut cmd).expect("run child notify race test");
                assert!(
                    out.status.success(),
                    "round {round} failed with status={:?}\nstdout:\n{}\nstderr:\n{}",
                    out.status,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                );
            }
        }
    }
}
