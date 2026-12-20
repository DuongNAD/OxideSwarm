//! Keep-awake-while-working controller and power-source abstraction (`design 0121` D5, `PWR-4`).
//!
//! Enforces owner decision `Q115` (`2026-12-07`):
//! - Hold an unprivileged OS idle-sleep assertion **only** while `active_tasks > 0` **and** the
//!   host is on mains power (`PowerSource::Mains`).
//! - **Never** hold on battery (`PowerSource::OnBattery`) or when battery state is ambiguous
//!   (`PowerSource::Unknown`).
//! - **Never** block lid-close or user-initiated sleep, **never** set `ES_DISPLAY_REQUIRED`, and
//!   **never** modify OS power plans or wake timers (`O-R5`).
//! - Default enabled (`true`), live-toggleable via CLI/config/IPC/tray (`keep_awake`), and
//!   guaranteed to release the OS assertion on idle, battery transition, pre-sleep, shutdown, or
//!   [`Drop`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tracing::{debug, warn};

/// Host power source relevant to `PWR-4` idle-sleep assertions (`design 0121` D5, `Q115`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSource {
    /// Host is plugged into AC / mains wall power (including desktops with no battery).
    Mains,
    /// Host is currently running on battery power (never hold keep-awake).
    OnBattery,
    /// Power source could not be determined reliably (fail safe: do not hold keep-awake).
    Unknown,
}

/// Classifies a Windows `SYSTEM_POWER_STATUS` (`ACLineStatus`, `BatteryFlag`) reading into a
/// [`PowerSource`] for `PWR-4`.
///
/// Unlike [`crate::limits::classify_windows_power_status`] (which maps desktop machines with
/// `BATTERY_FLAG_NO_BATTERY` to `BatteryStatus::Unknown` so `--no-tasks-on-battery` ignores them),
/// `PWR-4` explicitly recognizes `AC_LINE_ONLINE` (`1`) as [`PowerSource::Mains`] on both plugged-in
/// laptops and battery-less desktop workstations, while failing closed (`Unknown`) if `ACLineStatus`
/// is unknown (`255`) and never holding on `AC_LINE_OFFLINE` (`0`).
pub fn classify_windows_power_source(ac_line_status: u8, _battery_flag: u8) -> PowerSource {
    const AC_LINE_OFFLINE: u8 = 0;
    const AC_LINE_ONLINE: u8 = 1;
    match ac_line_status {
        AC_LINE_OFFLINE => PowerSource::OnBattery,
        AC_LINE_ONLINE => PowerSource::Mains,
        _ => PowerSource::Unknown,
    }
}

/// Injectable probe for the host's current AC / battery power source.
pub trait PowerSourceProbe: Send + Sync {
    fn probe_power_source(&self) -> PowerSource;
}

/// Default reason string passed to OS idle-sleep assertions (`PWR-4`, design `0121` D5).
pub const KEEP_AWAKE_ASSERTION_REASON: &str = "OxideSwarm task running";

/// No-op power-source probe returning [`PowerSource::Unknown`] without issuing any OS syscalls or
/// subprocess invocations (used in unit tests and on platforms whose keep-awake backend is
/// [`NoopKeepAwakeBackend`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPowerSourceProbe;

impl PowerSourceProbe for NoopPowerSourceProbe {
    fn probe_power_source(&self) -> PowerSource {
        PowerSource::Unknown
    }
}

/// Live OS power-source probe (`GetSystemPowerStatus` on Windows; in-process IOKit
/// `IOPSGetProvidingPowerSourceType` on macOS; `/sys/class/power_supply` on Linux;
/// `detect_live_mobile_status` fallback on other Unix targets).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemPowerSourceProbe;

impl PowerSourceProbe for SystemPowerSourceProbe {
    fn probe_power_source(&self) -> PowerSource {
        #[cfg(windows)]
        {
            super::windows::query_windows_power_source()
        }
        #[cfg(target_os = "macos")]
        {
            super::macos::query_macos_power_source()
        }
        #[cfg(target_os = "linux")]
        {
            super::linux::query_linux_power_source()
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            match rusty_grid_core::capabilities::detect_live_mobile_status() {
                // No battery hardware detected (desktop / server): plugged into mains.
                None => PowerSource::Mains,
                Some(live) => match live.is_charging {
                    Some(true) => PowerSource::Mains,
                    Some(false) => PowerSource::OnBattery,
                    None => PowerSource::Unknown,
                },
            }
        }
    }
}

/// Platform seam for acquiring and releasing an unprivileged OS idle-sleep assertion (`PWR-4`).
///
/// Implementations must be idempotent when called repeatedly with the same `active` flag, must
/// never block lid-close or user sleep, and must release any held assertion in `Drop`.
pub trait KeepAwakeBackend: Send + Sync {
    fn set_active(&self, active: bool) -> Result<(), String>;
}

/// No-op keep-awake backend used in tests and on platforms whose OS assertion backend is not yet
/// registered.
#[derive(Debug, Default)]
pub struct NoopKeepAwakeBackend;

impl KeepAwakeBackend for NoopKeepAwakeBackend {
    fn set_active(&self, _active: bool) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Debug)]
struct KeepAwakeState {
    enabled: bool,
    active_tasks: usize,
    power_source: PowerSource,
    /// Monotonic counter bumped whenever `power_source` is updated so a slow out-of-lock
    /// `probe_power_source()` call cannot overwrite a newer `set_power_source` / probe reading.
    power_source_epoch: u64,
    suspended: bool,
    held: bool,
}

impl KeepAwakeState {
    fn should_hold(&self) -> bool {
        self.enabled
            && !self.suspended
            && self.active_tasks > 0
            && self.power_source == PowerSource::Mains
    }
}

/// Thread-safe state machine managing the worker's `PWR-4` idle-sleep assertion (`design 0121` D5).
pub struct KeepAwakeController {
    state: Mutex<KeepAwakeState>,
    backend: Arc<dyn KeepAwakeBackend>,
    probe: Arc<dyn PowerSourceProbe>,
}

impl std::fmt::Debug for KeepAwakeController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("KeepAwakeController")
            .field("enabled", &guard.enabled)
            .field("active_tasks", &guard.active_tasks)
            .field("power_source", &guard.power_source)
            .field("suspended", &guard.suspended)
            .field("held", &guard.held)
            .finish()
    }
}

impl KeepAwakeController {
    /// Creates a controller with explicit backend and power-source probe (used by tests and
    /// platform-specific wiring).
    pub fn new(
        enabled: bool,
        backend: Arc<dyn KeepAwakeBackend>,
        probe: Arc<dyn PowerSourceProbe>,
    ) -> Self {
        Self {
            state: Mutex::new(KeepAwakeState {
                enabled,
                active_tasks: 0,
                power_source: PowerSource::Unknown,
                power_source_epoch: 0,
                suspended: false,
                held: false,
            }),
            backend,
            probe,
        }
    }

    /// Creates a controller wired to the host's live OS idle-sleep assertion backend (when
    /// implemented for this OS) and matching [`PowerSourceProbe`]. On platforms whose OS assertion
    /// backend is still a no-op (or if backend initialization fails), pairs
    /// [`NoopKeepAwakeBackend`] with [`NoopPowerSourceProbe`] so task starts never incur needless
    /// OS power-source probes (e.g. `pmset -g batt` on macOS).
    pub fn system(enabled: bool) -> Self {
        #[cfg(windows)]
        {
            match super::windows::WindowsKeepAwakeBackend::start() {
                Ok(b) => Self::new(enabled, Arc::new(b), Arc::new(SystemPowerSourceProbe)),
                Err(err) => {
                    warn!(
                        error = %err,
                        "Failed to start Windows keep-awake assertion thread; falling back to no-op"
                    );
                    Self::noop(enabled)
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            Self::new(
                enabled,
                Arc::new(super::macos::MacOsKeepAwakeBackend::default()),
                Arc::new(SystemPowerSourceProbe),
            )
        }
        #[cfg(target_os = "linux")]
        {
            Self::new(
                enabled,
                Arc::new(super::linux::LinuxLogindKeepAwakeBackend::system()),
                Arc::new(SystemPowerSourceProbe),
            )
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            Self::noop(enabled)
        }
    }

    /// Creates a no-op controller that never touches OS sleep assertions or OS power probes
    /// (default for unit tests and platforms without a registered OS assertion backend).
    pub fn noop(enabled: bool) -> Self {
        Self::new(
            enabled,
            Arc::new(NoopKeepAwakeBackend),
            Arc::new(NoopPowerSourceProbe),
        )
    }

    fn apply_probed_power_source(guard: &mut KeepAwakeState, probed: Option<(u64, PowerSource)>) {
        if let Some((expected_epoch, src)) = probed {
            if guard.power_source_epoch == expected_epoch {
                guard.power_source = src;
                guard.power_source_epoch = guard.power_source_epoch.wrapping_add(1);
            }
        }
    }

    /// Enables or disables keep-awake while working (live-updated by CLI/tray `limits set`).
    pub fn set_enabled(&self, enabled: bool) {
        let probe_epoch = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (enabled && !guard.suspended && guard.active_tasks > 0)
                .then_some(guard.power_source_epoch)
        };
        let probed = probe_epoch.map(|epoch| (epoch, self.probe.probe_power_source()));
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.enabled = enabled;
        Self::apply_probed_power_source(&mut guard, probed);
        self.reconcile_locked(&mut guard);
    }

    /// Updates the current active task count. Transitions from `0` to `> 0` (or while active and
    /// not yet held) immediately probe the host power source so an assertion is acquired without
    /// waiting for the periodic tick; transitions back to `0` immediately release any held
    /// assertion.
    pub fn set_active_tasks(&self, count: usize) {
        let probe_epoch = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (count > 0
                && guard.enabled
                && !guard.suspended
                && (guard.active_tasks == 0 || !guard.held))
                .then_some(guard.power_source_epoch)
        };
        let probed = probe_epoch.map(|epoch| (epoch, self.probe.probe_power_source()));
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_tasks = count;
        Self::apply_probed_power_source(&mut guard, probed);
        self.reconcile_locked(&mut guard);
    }

    /// Synchronizes the controller with a live atomic active-task counter so concurrent task
    /// starts, cancellations, and [`Drop`] guards cannot overwrite newer transitions with a stale
    /// snapshot.
    ///
    /// When `allow_probe` is `true` (used on task start from a blocking pool thread), probes the
    /// host power source outside the mutex whenever active work exists and the assertion is not
    /// currently held. When `allow_probe` is `false` (used in synchronous `Drop` guards), never
    /// invokes the OS power probe.
    pub fn sync_active_tasks(&self, counter: &AtomicUsize, allow_probe: bool) {
        let probe_epoch = if allow_probe {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (counter.load(Ordering::SeqCst) > 0
                && guard.enabled
                && !guard.suspended
                && (guard.active_tasks == 0 || !guard.held))
                .then_some(guard.power_source_epoch)
        } else {
            None
        };
        let probed = probe_epoch.map(|epoch| (epoch, self.probe.probe_power_source()));
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_tasks = counter.load(Ordering::SeqCst);
        Self::apply_probed_power_source(&mut guard, probed);
        self.reconcile_locked(&mut guard);
    }

    /// Explicitly sets the observed [`PowerSource`] and reconciles the assertion.
    pub fn set_power_source(&self, source: PowerSource) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.power_source = source;
        guard.power_source_epoch = guard.power_source_epoch.wrapping_add(1);
        self.reconcile_locked(&mut guard);
    }

    /// Re-probes the host's AC/battery state when enabled and working so unplugging AC power
    /// mid-task releases the keep-awake assertion promptly. When idle, disabled, or suspended,
    /// avoids invoking the OS power probe while still retrying release if a prior backend release
    /// failed transiently.
    pub fn refresh_power_source(&self) {
        let probe_epoch = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.enabled && !guard.suspended && guard.active_tasks > 0 {
                Some(guard.power_source_epoch)
            } else {
                if guard.held {
                    self.reconcile_locked(&mut guard);
                }
                None
            }
        };
        let Some(epoch) = probe_epoch else {
            return;
        };
        let src = self.probe.probe_power_source();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::apply_probed_power_source(&mut guard, Some((epoch, src)));
        self.reconcile_locked(&mut guard);
    }

    /// Marks the host as entering or leaving a pre-sleep/suspended phase (`PWR-3` coordination).
    /// Setting `suspended = true` immediately releases any held assertion so suspend is never
    /// impeded.
    pub fn set_suspended(&self, suspended: bool) {
        let probe_epoch = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (!suspended && guard.enabled && guard.active_tasks > 0)
                .then_some(guard.power_source_epoch)
        };
        let probed = probe_epoch.map(|epoch| (epoch, self.probe.probe_power_source()));
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.suspended = suspended;
        Self::apply_probed_power_source(&mut guard, probed);
        self.reconcile_locked(&mut guard);
    }

    /// Explicitly releases any held keep-awake assertion (called on shutdown and [`Drop`]).
    pub fn release(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_tasks = 0;
        self.reconcile_locked(&mut guard);
    }

    /// Returns `true` when the OS idle-sleep assertion is currently held.
    pub fn is_held(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).held
    }

    /// Returns `true` when keep-awake is enabled in contributor configuration.
    pub fn is_enabled(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).enabled
    }

    fn reconcile_locked(&self, guard: &mut KeepAwakeState) {
        let desired = guard.should_hold();
        if desired == guard.held {
            return;
        }
        match self.backend.set_active(desired) {
            Ok(()) => {
                guard.held = desired;
                debug!(
                    keep_awake_held = desired,
                    active_tasks = guard.active_tasks,
                    power_source = ?guard.power_source,
                    enabled = guard.enabled,
                    "Updated worker keep-awake idle-sleep assertion"
                );
            }
            Err(err) => {
                warn!(
                    desired,
                    error = %err,
                    "Failed to update OS keep-awake idle-sleep assertion"
                );
                // Keep `guard.held` unchanged on failure: if releasing (`desired == false`) failed
                // transiently, the OS assertion may still be held, so leaving `guard.held = true`
                // ensures subsequent reconciliations (`refresh_power_source`, `set_suspended`,
                // `release`, and `Drop`) retry releasing it instead of leaking it permanently.
            }
        }
    }
}

impl Drop for KeepAwakeController {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU8;

    struct RecordingBackend {
        transitions: Mutex<Vec<bool>>,
    }

    impl RecordingBackend {
        fn new() -> Self {
            Self {
                transitions: Mutex::new(Vec::new()),
            }
        }

        fn history(&self) -> Vec<bool> {
            self.transitions.lock().unwrap().clone()
        }
    }

    impl KeepAwakeBackend for RecordingBackend {
        fn set_active(&self, active: bool) -> Result<(), String> {
            self.transitions.lock().unwrap().push(active);
            Ok(())
        }
    }

    struct FakePowerProbe {
        /// 0 = Mains, 1 = OnBattery, 2 = Unknown
        mode: AtomicU8,
    }

    impl FakePowerProbe {
        fn new(src: PowerSource) -> Self {
            let m = match src {
                PowerSource::Mains => 0,
                PowerSource::OnBattery => 1,
                PowerSource::Unknown => 2,
            };
            Self {
                mode: AtomicU8::new(m),
            }
        }

        fn set(&self, src: PowerSource) {
            let m = match src {
                PowerSource::Mains => 0,
                PowerSource::OnBattery => 1,
                PowerSource::Unknown => 2,
            };
            self.mode.store(m, Ordering::Release);
        }
    }

    impl PowerSourceProbe for FakePowerProbe {
        fn probe_power_source(&self) -> PowerSource {
            match self.mode.load(Ordering::Acquire) {
                0 => PowerSource::Mains,
                1 => PowerSource::OnBattery,
                _ => PowerSource::Unknown,
            }
        }
    }

    #[test]
    fn classify_windows_power_source_handles_desktop_laptop_battery_and_unknown() {
        // Desktop with no battery (AC_LINE_ONLINE=1, NO_BATTERY=128) is on mains power.
        assert_eq!(classify_windows_power_source(1, 128), PowerSource::Mains);
        // Laptop plugged into AC (AC_LINE_ONLINE=1, charging/high=1).
        assert_eq!(classify_windows_power_source(1, 1), PowerSource::Mains);
        // Laptop running on battery (AC_LINE_OFFLINE=0).
        assert_eq!(classify_windows_power_source(0, 1), PowerSource::OnBattery);
        // Unknown AC line status fails safe -> Unknown (do not hold keep-awake).
        assert_eq!(classify_windows_power_source(255, 1), PowerSource::Unknown);
        assert_eq!(
            classify_windows_power_source(255, 128),
            PowerSource::Unknown
        );
    }

    #[test]
    fn keep_awake_holds_only_when_enabled_active_and_on_mains_power() {
        let backend = Arc::new(RecordingBackend::new());
        let probe = Arc::new(FakePowerProbe::new(PowerSource::Mains));
        let ctrl = KeepAwakeController::new(true, backend.clone(), probe.clone());

        // Idle on mains -> must NOT hold.
        assert!(!ctrl.is_held());
        assert_eq!(backend.history(), Vec::<bool>::new());

        // First task starts on mains -> acquires assertion immediately.
        ctrl.set_active_tasks(1);
        assert!(ctrl.is_held());
        assert_eq!(backend.history(), vec![true]);

        // Second concurrent task -> stays held without redundant backend call.
        ctrl.set_active_tasks(2);
        assert!(ctrl.is_held());
        assert_eq!(backend.history(), vec![true]);

        // Unplug AC mid-task -> refresh releases assertion immediately (Q115: never on battery).
        probe.set(PowerSource::OnBattery);
        ctrl.refresh_power_source();
        assert!(!ctrl.is_held());
        assert_eq!(backend.history(), vec![true, false]);

        // Plug AC back in mid-task -> refresh re-acquires assertion.
        probe.set(PowerSource::Mains);
        ctrl.refresh_power_source();
        assert!(ctrl.is_held());
        assert_eq!(backend.history(), vec![true, false, true]);

        // Toggle off via tray/CLI mid-task -> releases assertion immediately.
        ctrl.set_enabled(false);
        assert!(!ctrl.is_held());
        assert_eq!(backend.history(), vec![true, false, true, false]);

        // Toggle back on while still working on mains -> re-acquires.
        ctrl.set_enabled(true);
        assert!(ctrl.is_held());
        assert_eq!(backend.history(), vec![true, false, true, false, true]);

        // Last task finishes -> releases immediately when idle.
        ctrl.set_active_tasks(0);
        assert!(!ctrl.is_held());
        assert_eq!(
            backend.history(),
            vec![true, false, true, false, true, false]
        );
    }

    #[test]
    fn keep_awake_never_holds_on_battery_or_unknown_and_releases_on_presleep_and_drop() {
        let backend = Arc::new(RecordingBackend::new());
        let probe = Arc::new(FakePowerProbe::new(PowerSource::OnBattery));
        {
            let ctrl = KeepAwakeController::new(true, backend.clone(), probe.clone());

            // Starting a task on battery never acquires.
            ctrl.set_active_tasks(1);
            assert!(!ctrl.is_held());
            assert_eq!(backend.history(), Vec::<bool>::new());

            // Unknown power source also fails safe (never acquires).
            probe.set(PowerSource::Unknown);
            ctrl.refresh_power_source();
            assert!(!ctrl.is_held());

            // Mains power acquires, then WillSleep immediately releases.
            probe.set(PowerSource::Mains);
            ctrl.refresh_power_source();
            assert!(ctrl.is_held());
            ctrl.set_suspended(true);
            assert!(!ctrl.is_held());
            assert_eq!(backend.history(), vec![true, false]);

            // SleepCancelled / DidWake re-acquires while task is still running.
            ctrl.set_suspended(false);
            assert!(ctrl.is_held());
            assert_eq!(backend.history(), vec![true, false, true]);
            // Dropping `ctrl` while held MUST release the backend assertion.
        }
        assert_eq!(backend.history(), vec![true, false, true, false]);
    }

    #[test]
    fn noop_keep_awake_controller_fails_closed_without_os_probe() {
        assert_eq!(
            NoopPowerSourceProbe.probe_power_source(),
            PowerSource::Unknown
        );
        let ctrl = KeepAwakeController::noop(true);
        assert!(ctrl.is_enabled());
        ctrl.set_active_tasks(1);
        assert!(
            !ctrl.is_held(),
            "NoopPowerSourceProbe returns Unknown so noop controller must never hold automatically"
        );
        ctrl.set_active_tasks(0);
    }

    #[test]
    fn system_keep_awake_controller_smoke_acquires_and_releases_cleanly() {
        let ctrl = KeepAwakeController::system(true);
        assert!(ctrl.is_enabled());
        assert!(!ctrl.is_held());
        // Exercise a real acquire/release cycle on the OS backend without mutating any OS power
        // plan or blocking lid-close/user sleep (O-R5).
        ctrl.set_active_tasks(1);
        ctrl.set_power_source(PowerSource::Mains);
        assert!(ctrl.is_held());
        ctrl.set_active_tasks(0);
        assert!(!ctrl.is_held());
        drop(ctrl);
    }

    #[test]
    fn sync_active_tasks_never_leaks_assertion_when_task_cancels_during_probe() {
        use std::sync::Barrier;

        struct BlockingMainsProbe {
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
        }

        impl PowerSourceProbe for BlockingMainsProbe {
            fn probe_power_source(&self) -> PowerSource {
                self.entered.wait();
                self.release.wait();
                PowerSource::Mains
            }
        }

        let backend = Arc::new(RecordingBackend::new());
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let probe = Arc::new(BlockingMainsProbe {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let ctrl = Arc::new(KeepAwakeController::new(true, backend.clone(), probe));
        let counter = Arc::new(AtomicUsize::new(1));

        let ctrl_t = Arc::clone(&ctrl);
        let counter_t = Arc::clone(&counter);
        let handle = std::thread::spawn(move || {
            ctrl_t.sync_active_tasks(&counter_t, true);
        });

        // Wait until the task-start sync is mid-probe, then cancel/drop the task to 0.
        entered.wait();
        counter.store(0, Ordering::SeqCst);
        ctrl.sync_active_tasks(&counter, false);
        release.wait();

        handle.join().expect("sync thread joined");
        assert!(
            !ctrl.is_held(),
            "keep-awake must not leak when task cancels while power probe is in flight"
        );
        assert!(
            backend.history().is_empty(),
            "backend must never acquire keep-awake after counter dropped to 0, got {:?}",
            backend.history()
        );
    }

    #[test]
    fn sync_active_tasks_drop_racing_new_task_never_drops_assertion_and_probes_when_unheld() {
        struct CountingMainsProbe {
            calls: AtomicUsize,
        }

        impl PowerSourceProbe for CountingMainsProbe {
            fn probe_power_source(&self) -> PowerSource {
                self.calls.fetch_add(1, Ordering::SeqCst);
                PowerSource::Mains
            }
        }

        // Case 1: Drop from Task A runs after Task B already incremented counter back to 1.
        let backend = Arc::new(RecordingBackend::new());
        let probe = Arc::new(CountingMainsProbe {
            calls: AtomicUsize::new(0),
        });
        let ctrl = KeepAwakeController::new(true, backend.clone(), probe.clone());
        let counter = AtomicUsize::new(1);

        ctrl.sync_active_tasks(&counter, true);
        assert!(ctrl.is_held());
        assert_eq!(backend.history(), vec![true]);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

        // Task A decrements (1 -> 0), Task B increments (0 -> 1), then Task A's Drop syncs.
        counter.store(1, Ordering::SeqCst);
        ctrl.sync_active_tasks(&counter, false);
        assert!(ctrl.is_held());
        assert_eq!(backend.history(), vec![true]);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

        // Case 2: Fresh controller where Drop (`allow_probe=false`) runs while Task B is active
        // (counter=1) before Task B's `allow_probe=true` runs. Drop must NOT probe, and Task B
        // must still probe and acquire keep-awake.
        let backend2 = Arc::new(RecordingBackend::new());
        let probe2 = Arc::new(CountingMainsProbe {
            calls: AtomicUsize::new(0),
        });
        let ctrl2 = KeepAwakeController::new(true, backend2.clone(), probe2.clone());
        let counter2 = AtomicUsize::new(1);

        ctrl2.sync_active_tasks(&counter2, false);
        assert_eq!(
            probe2.calls.load(Ordering::SeqCst),
            0,
            "allow_probe=false (Drop path) must never invoke OS power probe"
        );
        assert!(!ctrl2.is_held());

        ctrl2.sync_active_tasks(&counter2, true);
        assert_eq!(probe2.calls.load(Ordering::SeqCst), 1);
        assert!(ctrl2.is_held());
        assert_eq!(backend2.history(), vec![true]);

        // Task B finishes -> releases immediately without probing.
        counter2.store(0, Ordering::SeqCst);
        ctrl2.sync_active_tasks(&counter2, false);
        assert!(!ctrl2.is_held());
        assert_eq!(backend2.history(), vec![true, false]);
        assert_eq!(probe2.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn bug161_failed_release_keeps_held_and_retries_on_subsequent_reconcile_and_refresh() {
        use std::sync::atomic::AtomicBool;

        struct FlakyReleaseBackend {
            fail_next_release: AtomicBool,
            history: Mutex<Vec<(bool, bool)>>,
        }

        impl FlakyReleaseBackend {
            fn new() -> Self {
                Self {
                    fail_next_release: AtomicBool::new(true),
                    history: Mutex::new(Vec::new()),
                }
            }

            fn arm_release_failure(&self) {
                self.fail_next_release.store(true, Ordering::SeqCst);
            }

            fn history(&self) -> Vec<(bool, bool)> {
                self.history.lock().unwrap().clone()
            }
        }

        impl KeepAwakeBackend for FlakyReleaseBackend {
            fn set_active(&self, active: bool) -> Result<(), String> {
                if !active && self.fail_next_release.swap(false, Ordering::SeqCst) {
                    self.history.lock().unwrap().push((false, false));
                    return Err("transient OS release failure".to_string());
                }
                self.history.lock().unwrap().push((active, true));
                Ok(())
            }
        }

        struct CountingProbe {
            mode: AtomicU8,
            calls: AtomicUsize,
        }

        impl CountingProbe {
            fn new(src: PowerSource) -> Self {
                let m = match src {
                    PowerSource::Mains => 0,
                    PowerSource::OnBattery => 1,
                    PowerSource::Unknown => 2,
                };
                Self {
                    mode: AtomicU8::new(m),
                    calls: AtomicUsize::new(0),
                }
            }
        }

        impl PowerSourceProbe for CountingProbe {
            fn probe_power_source(&self) -> PowerSource {
                self.calls.fetch_add(1, Ordering::SeqCst);
                match self.mode.load(Ordering::Acquire) {
                    0 => PowerSource::Mains,
                    1 => PowerSource::OnBattery,
                    _ => PowerSource::Unknown,
                }
            }
        }

        // Case 1: Transient release error on idle leaves `held == true`, and periodic
        // `refresh_power_source()` retries release without invoking the OS power probe.
        let backend = Arc::new(FlakyReleaseBackend::new());
        let probe = Arc::new(CountingProbe::new(PowerSource::Mains));
        let ctrl = KeepAwakeController::new(true, backend.clone(), probe.clone());

        ctrl.set_active_tasks(1);
        assert!(ctrl.is_held());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

        ctrl.set_active_tasks(0);
        assert!(
            ctrl.is_held(),
            "failed backend release must keep held=true so subsequent reconciles retry"
        );
        assert_eq!(backend.history(), vec![(true, true), (false, false)]);

        ctrl.refresh_power_source();
        assert!(
            !ctrl.is_held(),
            "refresh_power_source must retry releasing a still-held assertion when idle"
        );
        assert_eq!(
            probe.calls.load(Ordering::SeqCst),
            1,
            "idle release retry must not invoke the OS power probe"
        );
        assert_eq!(
            backend.history(),
            vec![(true, true), (false, false), (false, true)]
        );

        // Case 2: Transient release error on battery transition is retried on Drop.
        backend.arm_release_failure();
        {
            let ctrl2 = KeepAwakeController::new(true, backend.clone(), probe.clone());
            ctrl2.set_active_tasks(1);
            assert!(ctrl2.is_held());
            ctrl2.set_power_source(PowerSource::OnBattery);
            assert!(
                ctrl2.is_held(),
                "failed release on battery must keep held=true so Drop retries release"
            );
        }
        assert_eq!(
            backend.history(),
            vec![
                (true, true),
                (false, false),
                (false, true),
                (true, true),
                (false, false),
                (false, true),
            ]
        );
    }

    #[test]
    fn bug161_stale_probe_cannot_clobber_newer_battery_state() {
        use std::sync::Barrier;

        struct BlockingMainsProbe {
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
        }

        impl PowerSourceProbe for BlockingMainsProbe {
            fn probe_power_source(&self) -> PowerSource {
                self.entered.wait();
                self.release.wait();
                PowerSource::Mains
            }
        }

        let backend = Arc::new(RecordingBackend::new());
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let probe = Arc::new(BlockingMainsProbe {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let ctrl = Arc::new(KeepAwakeController::new(true, backend.clone(), probe));

        let ctrl_t = Arc::clone(&ctrl);
        let handle = std::thread::spawn(move || {
            ctrl_t.set_active_tasks(1);
        });

        // While the task-start probe is in flight, a newer power reading observes battery.
        entered.wait();
        ctrl.set_power_source(PowerSource::OnBattery);
        release.wait();

        handle.join().expect("probe thread joined");
        assert!(
            !ctrl.is_held(),
            "stale Mains probe must not overwrite newer OnBattery state and acquire keep-awake"
        );
        assert!(
            backend.history().is_empty(),
            "backend must never acquire keep-awake on battery, got {:?}",
            backend.history()
        );
    }

    #[test]
    fn bug161_set_active_tasks_reprobes_when_unheld_after_battery_transition() {
        let backend = Arc::new(RecordingBackend::new());
        let probe = Arc::new(FakePowerProbe::new(PowerSource::OnBattery));
        let ctrl = KeepAwakeController::new(true, backend.clone(), probe.clone());

        // Task 1 starts on battery: must not hold.
        ctrl.set_active_tasks(1);
        assert!(!ctrl.is_held());
        assert_eq!(backend.history(), Vec::<bool>::new());

        // AC power is plugged back in before task 2 starts: set_active_tasks(2) must re-probe
        // while unheld (consistent with sync_active_tasks) and acquire keep-awake.
        probe.set(PowerSource::Mains);
        ctrl.set_active_tasks(2);
        assert!(
            ctrl.is_held(),
            "set_active_tasks should re-probe when active and not yet held"
        );
        assert_eq!(backend.history(), vec![true]);
    }
}
