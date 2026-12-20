//! OS system sleep/wake notification stream for worker pre-sleep drain (`design 0121` D4, `PWR-3`).
//!
//! Subscribes to unprivileged OS power notifications (starting with Windows
//! `PowerRegisterSuspendResumeNotification`) without changing power plans, wake timers,
//! or the Protocol 10 wire format. When the host is about to suspend, the worker receives
//! [`SystemPowerEvent::WillSleep`], drains active tasks within [`PRESLEEP_DRAIN_BUDGET`],
//! flushes queued checkpoints, sends `WorkerMessage::Disconnecting { reason: "system sleep" }`,
//! and drops [`PowerAckGuard`] within [`PRESLEEP_ACK_HARD_DEADLINE`] so the OS can suspend
//! immediately without stalling.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

mod keep_awake;

// LV-4: macOS `IOKit` / `CoreFoundation` FFI for `IORegisterForSystemPower` and
// `IOAllowPowerChange`.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;

// LV-4: Linux `systemd-logind` D-Bus `SCM_RIGHTS` FD-passing and `poll(2)` / `pipe2(2)` syscalls.
// Compiled on all Unix targets under `#[cfg(test)]` so the D-Bus wire codec and FakeLogindBus
// tests also run on macOS CI.
#[cfg(any(target_os = "linux", all(unix, test)))]
#[allow(unsafe_code)]
mod linux;

// LV-4: Windows `PowerRegisterSuspendResumeNotification` / `PowerUnregisterSuspendResumeNotification`
// and `SetThreadExecutionState` / `GetSystemPowerStatus` FFI calls.
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;

pub use keep_awake::{
    classify_windows_power_source, KeepAwakeBackend, KeepAwakeController, NoopKeepAwakeBackend,
    NoopPowerSourceProbe, PowerSource, PowerSourceProbe, SystemPowerSourceProbe,
    KEEP_AWAKE_ASSERTION_REASON,
};

/// Static disconnect reason sent in `WorkerMessage::Disconnecting` before system sleep.
/// No host power-plan details, battery serial numbers, or user activity data cross the wire.
pub const SYSTEM_SLEEP_DISCONNECT_REASON: &str = "system sleep";

/// Maximum time allowed for active tasks to emit final checkpoints and exit on pre-sleep notice.
pub const PRESLEEP_DRAIN_BUDGET: Duration = Duration::from_secs(2);

/// Maximum time spent flushing queued data frames (such as checkpoints) after draining tasks
/// before sending `WorkerMessage::Disconnecting`.
pub const PRESLEEP_FLUSH_BUDGET: Duration = Duration::from_millis(500);

/// Hard upper bound before releasing the OS pre-sleep acknowledgment so a stalled master socket
/// or slow task teardown can never hang OS suspend.
pub const PRESLEEP_ACK_HARD_DEADLINE: Duration = Duration::from_secs(3);

/// Safety fallback wait while the worker believes the host is sleeping, in case the OS omits
/// a resume callback.
pub const SLEEP_WAIT_SAFETY_TIMEOUT: Duration = Duration::from_secs(60);

/// Deduplication window for back-to-back OS wake callbacks (such as Windows delivering
/// `PBT_APMRESUMEAUTOMATIC` followed immediately by `PBT_APMRESUMESUSPEND` on an attended wake).
pub const RESUME_DEDUP_WINDOW: Duration = Duration::from_secs(5);

/// Capacity of the internal OS power notification channel.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
const POWER_EVENT_CHANNEL_CAPACITY: usize = 16;

/// RAII acknowledgment guard delivered inside [`SystemPowerEvent::WillSleep`].
///
/// Dropping this guard notifies the OS power callback thread that pre-sleep drain and farewell
/// finished (or hit [`PRESLEEP_ACK_HARD_DEADLINE`]) so the OS may proceed with suspend.
pub struct PowerAckGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl PowerAckGuard {
    /// Creates a paired `(PowerAckGuard, PowerAckWaiter)` for platform listeners and tests.
    pub fn pair() -> (Self, PowerAckWaiter) {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        (
            Self {
                state: Arc::clone(&state),
            },
            PowerAckWaiter { state },
        )
    }

    /// Explicitly acknowledges pre-sleep cleanup (equivalent to dropping `self`).
    pub fn acknowledge(self) {}
}

impl Drop for PowerAckGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cvar.notify_all();
    }
}

/// Upper bound on [`PowerAckWaiter::wait_timeout`] horizon (`1` year) so huge timeouts
/// (e.g. `Duration::MAX`) cannot overflow `Instant::add`.
const MAX_ACK_WAIT_HORIZON: Duration = Duration::from_secs(365 * 24 * 3600);

/// Maximum single `Condvar::wait_timeout` slice (`1` hour) so Windows `SleepConditionVariableSRW`
/// millisecond bounds (`u32::MAX` ms) can never truncate long waits prematurely.
const MAX_ACK_CVAR_SLICE: Duration = Duration::from_secs(3600);

impl std::fmt::Debug for PowerAckGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let acknowledged = *self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("PowerAckGuard")
            .field("acknowledged", &acknowledged)
            .finish()
    }
}

/// Waiter paired with a [`PowerAckGuard`].
pub struct PowerAckWaiter {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl PowerAckWaiter {
    /// Blocks up to `timeout` waiting for the paired [`PowerAckGuard`] to be dropped.
    /// Returns `true` if acknowledged before the deadline, or `false` on timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.state;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let now = Instant::now();
        let deadline = now
            .checked_add(timeout)
            .or_else(|| now.checked_add(MAX_ACK_WAIT_HORIZON))
            .unwrap_or(now);
        while !*done {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return *done;
            };
            if remaining.is_zero() {
                return *done;
            }
            let slice = remaining.min(MAX_ACK_CVAR_SLICE);
            let (guard, wait_res) = cvar
                .wait_timeout(done, slice)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if wait_res.timed_out() && Instant::now() >= deadline {
                return *done;
            }
        }
        true
    }

    /// Returns `true` if the paired [`PowerAckGuard`] has already been dropped.
    pub fn is_acknowledged(&self) -> bool {
        *self.state.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Cross-platform OS power transition event consumed by [`crate::WorkerClient`].
#[derive(Debug)]
pub enum SystemPowerEvent {
    /// OS is about to suspend; dropping `ack` notifies the OS that cleanup finished.
    WillSleep { ack: Option<PowerAckGuard> },
    /// OS cancelled a pending sleep transition before suspending.
    SleepCancelled,
    /// OS has resumed from sleep.
    DidWake,
}

/// Collapses duplicate OS resume notifications into a single [`SystemPowerEvent::DidWake`].
///
/// On Windows, every resume emits `PBT_APMRESUMEAUTOMATIC` (`18`), and attended resumes also
/// emit `PBT_APMRESUMESUSPEND` (`7`) either milliseconds later or minutes later when the user
/// first interacts after an unattended wake. Tracking both `woke_since_suspend` and a short
/// deduplication window guarantees:
/// - `SUSPEND` -> `RESUMEAUTOMATIC` + `RESUMESUSPEND` produces exactly one `DidWake`;
/// - `SUSPEND` -> `RESUMEAUTOMATIC` -> (minutes later) `RESUMESUSPEND` does **not** emit a
///   spurious mid-session wake drop;
/// - `RESUMEAUTOMATIC` arriving even after a missed suspend still emits `DidWake`;
/// - `SUSPEND` -> `RESUMESUSPEND` (if `RESUMEAUTOMATIC` was omitted or delayed) still emits
///   `DidWake` once.
#[derive(Debug)]
pub struct ResumeDeduplicator {
    window: Duration,
    last_wake: Option<Instant>,
    woke_since_suspend: bool,
}

impl ResumeDeduplicator {
    /// Creates a new deduplicator using `window` to collapse back-to-back wake signals.
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            last_wake: None,
            woke_since_suspend: true,
        }
    }

    /// Records the start of a new suspend cycle so the next wake is always delivered even after
    /// a very brief sleep.
    pub fn record_suspend(&mut self) {
        self.last_wake = None;
        self.woke_since_suspend = false;
    }

    /// Handles an unconditional OS resume notification (e.g. Windows `PBT_APMRESUMEAUTOMATIC`).
    pub fn should_emit_automatic_wake(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_wake {
            if now.saturating_duration_since(prev) < self.window {
                self.woke_since_suspend = true;
                return false;
            }
        }
        self.last_wake = Some(now);
        self.woke_since_suspend = true;
        true
    }

    /// Handles a user-activity resume notification (e.g. Windows `PBT_APMRESUMESUSPEND`), which
    /// Windows may deliver arbitrarily late after an unattended `PBT_APMRESUMEAUTOMATIC`.
    pub fn should_emit_user_wake(&mut self, now: Instant) -> bool {
        if self.woke_since_suspend {
            return false;
        }
        self.should_emit_automatic_wake(now)
    }
}

/// Receives the next [`SystemPowerEvent`] from an optional channel, pending forever when `rx` is
/// `None` or its sender has been dropped. Cancel-safe for use inside `tokio::select!`.
pub async fn recv_power_event(
    rx: &mut Option<mpsc::Receiver<SystemPowerEvent>>,
) -> SystemPowerEvent {
    match rx {
        Some(receiver) => match receiver.recv().await {
            Some(ev) => ev,
            None => {
                *rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

/// Active OS power-notification subscription. Dropping this handle unregisters the OS listener.
pub struct SystemPowerMonitor {
    #[cfg(windows)]
    _inner: windows::WindowsPowerListener,
    #[cfg(target_os = "macos")]
    _inner: macos::MacOsPowerMonitor,
    #[cfg(target_os = "linux")]
    _inner: linux::LinuxLogindPowerMonitor,
}

impl std::fmt::Debug for SystemPowerMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemPowerMonitor").finish_non_exhaustive()
    }
}

impl SystemPowerMonitor {
    /// Starts the platform OS sleep/wake notification listener if supported on this OS.
    ///
    /// Returns `Ok(Some((monitor, rx)))` on platforms with a registered listener, `Ok(None)` on
    /// platforms where no listener is available (such as Linux containers without `systemd-logind`
    /// or unsupported OSes), or `Err(reason)` if OS registration failed. Never requires elevation
    /// and never modifies OS power settings.
    pub fn start() -> Result<Option<(Self, mpsc::Receiver<SystemPowerEvent>)>, String> {
        #[cfg(windows)]
        {
            let (tx, rx) = mpsc::channel(POWER_EVENT_CHANNEL_CAPACITY);
            let inner = windows::WindowsPowerListener::start(tx)?;
            Ok(Some((Self { _inner: inner }, rx)))
        }
        #[cfg(target_os = "macos")]
        {
            let (tx, rx) = mpsc::channel(POWER_EVENT_CHANNEL_CAPACITY);
            let inner = macos::MacOsPowerMonitor::start(tx)?;
            Ok(Some((Self { _inner: inner }, rx)))
        }
        #[cfg(target_os = "linux")]
        {
            let (tx, rx) = mpsc::channel(POWER_EVENT_CHANNEL_CAPACITY);
            match linux::LinuxLogindPowerMonitor::start(tx) {
                Some(inner) => Ok(Some((Self { _inner: inner }, rx))),
                None => Ok(None),
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_ack_guard_drop_wakes_waiter_immediately() {
        let (guard, waiter) = PowerAckGuard::pair();
        assert!(!waiter.is_acknowledged());
        assert!(!waiter.wait_timeout(Duration::ZERO));
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            guard.acknowledge();
        });
        assert!(
            waiter.wait_timeout(Duration::from_secs(2)),
            "waiter should observe guard drop"
        );
        assert!(waiter.is_acknowledged());
        assert!(
            waiter.wait_timeout(Duration::ZERO),
            "already-acknowledged waiter must return true even with zero timeout"
        );
        handle.join().unwrap();
    }

    #[test]
    fn power_ack_waiter_bounds_wait_when_guard_not_dropped() {
        let (guard, waiter) = PowerAckGuard::pair();
        assert!(!waiter.wait_timeout(Duration::ZERO));
        assert!(
            !waiter.wait_timeout(Duration::from_millis(20)),
            "waiter must time out while guard is still held"
        );
        assert!(!waiter.is_acknowledged());
        drop(guard);
        assert!(waiter.is_acknowledged());
        assert!(waiter.wait_timeout(Duration::ZERO));
    }

    #[test]
    fn resume_deduplicator_collapses_attended_wake_pair() {
        let mut dedup = ResumeDeduplicator::new(RESUME_DEDUP_WINDOW);
        let t0 = Instant::now();
        dedup.record_suspend();
        assert!(dedup.should_emit_automatic_wake(t0));
        assert!(
            !dedup.should_emit_user_wake(t0 + Duration::from_millis(5)),
            "PBT_APMRESUMESUSPEND right after PBT_APMRESUMEAUTOMATIC must be collapsed"
        );
    }

    #[test]
    fn resume_deduplicator_ignores_late_user_wake_after_unattended_resume() {
        let mut dedup = ResumeDeduplicator::new(RESUME_DEDUP_WINDOW);
        let t0 = Instant::now();
        dedup.record_suspend();
        assert!(dedup.should_emit_automatic_wake(t0));
        // User touches keyboard 10 minutes after an unattended wake: must NOT drop active session!
        assert!(
            !dedup.should_emit_user_wake(t0 + Duration::from_secs(600)),
            "late PBT_APMRESUMESUSPEND after unattended wake must not emit spurious DidWake"
        );
    }

    #[test]
    fn resume_deduplicator_handles_reversed_order_and_missed_suspend() {
        let mut dedup = ResumeDeduplicator::new(RESUME_DEDUP_WINDOW);
        let t0 = Instant::now();

        // Missed suspend before automatic wake still emits DidWake.
        assert!(dedup.should_emit_automatic_wake(t0));
        assert!(!dedup.should_emit_automatic_wake(t0 + Duration::from_secs(1)));

        // New suspend resets dedup even within the 5 s window; reversed RESUMESUSPEND -> RESUMEAUTOMATIC collapses.
        dedup.record_suspend();
        assert!(dedup.should_emit_user_wake(t0 + Duration::from_secs(2)));
        assert!(
            !dedup.should_emit_automatic_wake(
                t0 + Duration::from_secs(2) + Duration::from_millis(10)
            ),
            "automatic wake right after user wake must collapse into the single DidWake"
        );
    }

    #[test]
    fn system_power_monitor_starts_and_drops_cleanly_without_sleeping_host() {
        let started = SystemPowerMonitor::start().expect("OS power monitor start should succeed");
        #[cfg(any(windows, target_os = "macos"))]
        {
            let (monitor, _rx) = started.expect("OS should register power listener");
            drop(monitor);
        }
        #[cfg(target_os = "linux")]
        {
            // On Linux hosts with systemd-logind this registers; in minimal containers it degrades
            // cleanly to `Ok(None)`.
            drop(started);
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            assert!(started.is_none());
        }
    }

    #[test]
    fn power_ack_waiter_handles_duration_max_without_instant_overflow_panic() {
        let (guard, waiter) = PowerAckGuard::pair();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            guard.acknowledge();
        });
        assert!(
            waiter.wait_timeout(Duration::MAX),
            "Duration::MAX must not panic on Instant addition and must observe guard drop"
        );
        assert!(waiter.is_acknowledged());
        handle.join().unwrap();
    }

    #[test]
    fn power_ack_guard_and_waiter_recover_from_poisoned_mutex() {
        let (guard, waiter) = PowerAckGuard::pair();
        let state = Arc::clone(&waiter.state);
        let _ = std::thread::spawn(move || {
            let mut done = state.0.lock().unwrap();
            *done = true;
            panic!("intentional poison");
        })
        .join();
        assert!(
            waiter.is_acknowledged(),
            "is_acknowledged must recover poisoned mutex consistently with wait_timeout"
        );
        assert!(waiter.wait_timeout(Duration::ZERO));
        assert!(
            format!("{guard:?}").contains("acknowledged: true"),
            "Debug impl must recover poisoned mutex"
        );
    }
}
