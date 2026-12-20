//! Shared transient Unix `ETXTBSY` ("Text file busy") retry helpers (`TEST-120`).
//!
//! Kept pure-`std` so both `rusty_grid_cli` (`mod etxtbsy_retry;`) and the standalone
//! `CARGO_BUILD_ONCE_HELPER_RS` source string (`include_str!("etxtbsy_retry.rs")`)
//! compile the exact same retry policy with zero duplication.

/// Maximum number of retries after an initial `ExecutableFileBusy` (`ETXTBSY`) failure
/// (up to 6 total attempts: 10 ms, 20 ms, 40 ms, 80 ms, 160 ms exponential backoff).
pub(crate) const ETXTBSY_MAX_RETRIES: u32 = 5;

/// Exponential backoff delay before retry `attempt` (`0`-indexed: 10 ms .. 160 ms).
pub(crate) fn etxtbsy_backoff(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_millis(10u64 << attempt)
}

/// Returns `true` when `err` is a transient `ETXTBSY` (`ExecutableFileBusy`) error.
pub(crate) fn is_etxtbsy(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ExecutableFileBusy
}

/// Retries a synchronous fallible operation on transient `ExecutableFileBusy` (`ETXTBSY`)
/// up to [`ETXTBSY_MAX_RETRIES`] times using [`etxtbsy_backoff`].
#[allow(dead_code)]
pub(crate) fn retry_etxtbsy_with_sleep<T, F, S>(mut op: F, mut sleep_fn: S) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
    S: FnMut(std::time::Duration),
{
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(e) if is_etxtbsy(&e) && attempt < ETXTBSY_MAX_RETRIES => {
                sleep_fn(etxtbsy_backoff(attempt));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Runs `cmd.output()`, retrying transient `ExecutableFileBusy` (`ETXTBSY`) errors.
#[allow(dead_code)]
pub(crate) fn run_output_retry_etxtbsy(
    cmd: &mut std::process::Command,
) -> std::io::Result<std::process::Output> {
    retry_etxtbsy_with_sleep(|| cmd.output(), std::thread::sleep)
}
