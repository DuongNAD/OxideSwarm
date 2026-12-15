//! Windows OS suspend/resume notification listener (`design 0121` D4, `PWR-3`).
//!
//! Uses `PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK, ...)` from
//! `powrprof.dll` with zero elevation, no hidden window/message pump, and no mutation of
//! Windows power plans or wake timers.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, warn};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::System::Power::{
    GetSystemPowerStatus, PowerRegisterSuspendResumeNotification,
    PowerUnregisterSuspendResumeNotification, SetThreadExecutionState,
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, ES_CONTINUOUS, ES_SYSTEM_REQUIRED, HPOWERNOTIFY,
    SYSTEM_POWER_STATUS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
};

use super::keep_awake::{classify_windows_power_source, KeepAwakeBackend, PowerSource};
use super::{PowerAckGuard, ResumeDeduplicator, SystemPowerEvent, RESUME_DEDUP_WINDOW};

/// Bounded wait inside the Win32 `DEVICE_NOTIFY_CALLBACK_ROUTINE` on `PBT_APMSUSPEND`
/// (`design 0121` D4). Kept strictly <= 1.5 s (below Windows Modern Standby's ~2 s dispatch
/// timeout) so the threadpool callback never stalls OS suspend while the worker continues its
/// bounded pre-sleep drain (`PRESLEEP_ACK_HARD_DEADLINE`).
const WINDOWS_CALLBACK_ACK_TIMEOUT: Duration = Duration::from_millis(1500);

struct WindowsCallbackContext {
    tx: mpsc::Sender<SystemPowerEvent>,
    dedup: Mutex<ResumeDeduplicator>,
    ack_timeout: Duration,
}

impl WindowsCallbackContext {
    fn handle_event(&self, event_type: u32) {
        match event_type {
            PBT_APMSUSPEND => {
                if let Ok(mut dedup) = self.dedup.lock() {
                    dedup.record_suspend();
                }
                let (ack, waiter) = PowerAckGuard::pair();
                match self
                    .tx
                    .try_send(SystemPowerEvent::WillSleep { ack: Some(ack) })
                {
                    Ok(()) => {
                        let acked = waiter.wait_timeout(self.ack_timeout);
                        debug!(
                            acknowledged = acked,
                            "Windows PBT_APMSUSPEND callback finished waiting for worker pre-sleep ack"
                        );
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        warn!("Power event channel full on PBT_APMSUSPEND; allowing OS suspend immediately");
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        debug!(
                            "Power event receiver closed on PBT_APMSUSPEND; allowing OS suspend"
                        );
                    }
                }
            }
            PBT_APMRESUMEAUTOMATIC => {
                let emit = self
                    .dedup
                    .lock()
                    .map(|mut d| d.should_emit_automatic_wake(Instant::now()))
                    .unwrap_or(true);
                if emit {
                    let _ = self.tx.try_send(SystemPowerEvent::DidWake);
                }
            }
            PBT_APMRESUMESUSPEND => {
                let emit = self
                    .dedup
                    .lock()
                    .map(|mut d| d.should_emit_user_wake(Instant::now()))
                    .unwrap_or(false);
                if emit {
                    let _ = self.tx.try_send(SystemPowerEvent::DidWake);
                }
            }
            _ => {}
        }
    }
}

/// Win32 `DEVICE_NOTIFY_CALLBACK_ROUTINE` invoked on a Windows system threadpool thread.
///
/// # Safety
/// `context` must either be null or point to a live `WindowsCallbackContext` allocated via
/// `Box::into_raw` that remains valid until `PowerUnregisterSuspendResumeNotification` returns.
unsafe extern "system" fn power_notify_callback(
    context: *const c_void,
    event_type: u32,
    _setting: *const c_void,
) -> u32 {
    if context.is_null() {
        return ERROR_SUCCESS;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `context` was created by `Box::into_raw(Box<WindowsCallbackContext>)` in
        // `WindowsPowerListener::start` and is only reclaimed in `Drop` after
        // `PowerUnregisterSuspendResumeNotification` returns synchronously.
        let ctx = unsafe { &*(context as *const WindowsCallbackContext) };
        ctx.handle_event(event_type);
    }));
    ERROR_SUCCESS
}

/// Registered Windows suspend/resume notification handle.
pub(super) struct WindowsPowerListener {
    handle: *mut c_void,
    _params: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    ctx: *mut WindowsCallbackContext,
}

// SAFETY: Win32 `HPOWERNOTIFY` handles registered with `DEVICE_NOTIFY_CALLBACK` are process-wide
// (not thread-affine) and may be unregistered via `PowerUnregisterSuspendResumeNotification` from
// any thread. `WindowsCallbackContext` is `Send + Sync` and is reclaimed exclusively in `Drop`
// after unregistration completes.
unsafe impl Send for WindowsPowerListener {}

impl WindowsPowerListener {
    pub(super) fn start(tx: mpsc::Sender<SystemPowerEvent>) -> Result<Self, String> {
        let ctx = Box::into_raw(Box::new(WindowsCallbackContext {
            tx,
            dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
            ack_timeout: WINDOWS_CALLBACK_ACK_TIMEOUT,
        }));
        let mut params = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(power_notify_callback),
            Context: ctx.cast::<c_void>(),
        });
        let mut reg_handle: *mut c_void = std::ptr::null_mut();

        // SAFETY: `params` points to a valid initialized `DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS`
        // whose `Context` points to `ctx` (alive until after unregistration), and `reg_handle`
        // points to valid writable storage for the returned `HPOWERNOTIFY`.
        let rc = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                (&mut *params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast::<c_void>()
                    as HANDLE,
                &mut reg_handle,
            )
        };
        if rc != ERROR_SUCCESS || reg_handle.is_null() {
            // SAFETY: Registration failed so the OS holds no reference to `ctx`; reclaim it now.
            unsafe {
                drop(Box::from_raw(ctx));
            }
            return Err(format!(
                "PowerRegisterSuspendResumeNotification failed with Win32 error {rc}"
            ));
        }

        Ok(Self {
            handle: reg_handle,
            _params: params,
            ctx,
        })
    }
}

impl Drop for WindowsPowerListener {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was returned by a successful
        // `PowerRegisterSuspendResumeNotification` call and has not been unregistered yet.
        // Win32 waits synchronously for any in-flight callback to return before returning here.
        let rc = unsafe { PowerUnregisterSuspendResumeNotification(self.handle as HPOWERNOTIFY) };
        if rc == ERROR_SUCCESS {
            // SAFETY: Unregistration succeeded and drained any active callback; `self.ctx` is
            // exclusively owned here and can now be freed.
            unsafe {
                drop(Box::from_raw(self.ctx));
            }
        } else {
            warn!(
                win32_error = rc,
                "PowerUnregisterSuspendResumeNotification failed; leaking callback context to avoid use-after-free"
            );
        }
    }
}

/// Queries Windows AC/battery state for `PWR-4` keep-awake gating (`GetSystemPowerStatus`).
pub(super) fn query_windows_power_source() -> PowerSource {
    // SAFETY: `SYSTEM_POWER_STATUS` is plain integer data safe to zero-initialize before passing
    // its pointer to Win32 `GetSystemPowerStatus`.
    let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `status` points to valid initialized stack storage.
    let ok = unsafe { GetSystemPowerStatus(&mut status) };
    if ok == 0 {
        return PowerSource::Unknown;
    }
    classify_windows_power_source(status.ACLineStatus, status.BatteryFlag)
}

type KeepAwakeCommand = (bool, std::sync::mpsc::SyncSender<Result<(), String>>);

/// Windows idle-sleep assertion backend (`design 0121` D5, `PWR-4`).
///
/// Win32 `SetThreadExecutionState` is thread-affine: continuous flags remain attached to the OS
/// thread that set them until that same thread clears them (or exits). Running all calls on a
/// single dedicated thread guarantees that `ES_CONTINUOUS | ES_SYSTEM_REQUIRED` is always cleared
/// cleanly on the same thread when tasks finish, on battery switch, on pre-sleep, or in `Drop`.
///
/// Never sets `ES_DISPLAY_REQUIRED` or `ES_AWAYMODE_REQUIRED`, never modifies OS power plans or
/// wake timers (`O-R5`), and never blocks lid-close or user-initiated sleep.
pub(super) struct WindowsKeepAwakeBackend {
    tx: Mutex<Option<std::sync::mpsc::SyncSender<KeepAwakeCommand>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl WindowsKeepAwakeBackend {
    pub(super) fn start() -> Result<Self, String> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<KeepAwakeCommand>(8);
        let thread = std::thread::Builder::new()
            .name("oxideswarm-keep-awake".to_string())
            .spawn(move || {
                let mut currently_active = false;
                while let Ok((active, reply)) = rx.recv() {
                    let flags = if active {
                        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
                    } else {
                        ES_CONTINUOUS
                    };
                    // SAFETY: `SetThreadExecutionState` is a thread-safe Win32 call taking only
                    // bitflag values; we exclusively use `ES_CONTINUOUS` and `ES_SYSTEM_REQUIRED`
                    // (never `ES_DISPLAY_REQUIRED`) on this dedicated thread.
                    let prev = unsafe { SetThreadExecutionState(flags) };
                    let res = if prev == 0 {
                        Err("SetThreadExecutionState returned 0".to_string())
                    } else {
                        currently_active = active;
                        Ok(())
                    };
                    let _ = reply.send(res);
                }
                if currently_active {
                    // SAFETY: Clear this thread's continuous execution-state request before exit.
                    unsafe {
                        SetThreadExecutionState(ES_CONTINUOUS);
                    }
                }
            })
            .map_err(|e| format!("failed to spawn keep-awake thread: {e}"))?;

        Ok(Self {
            tx: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
        })
    }
}

impl KeepAwakeBackend for WindowsKeepAwakeBackend {
    fn set_active(&self, active: bool) -> Result<(), String> {
        let tx = {
            let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .cloned()
                .ok_or_else(|| "keep-awake backend has been shut down".to_string())?
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        tx.send((active, reply_tx))
            .map_err(|_| "keep-awake thread exited unexpectedly".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "keep-awake thread dropped reply channel".to_string())?
    }
}

impl Drop for WindowsKeepAwakeBackend {
    fn drop(&mut self) {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_keep_awake_backend_sets_and_clears_execution_state_cleanly() {
        let backend = WindowsKeepAwakeBackend::start().expect("keep-awake thread starts");
        backend
            .set_active(true)
            .expect("SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) succeeds");
        backend
            .set_active(false)
            .expect("SetThreadExecutionState(ES_CONTINUOUS) succeeds");
        // Re-enable and drop directly to verify Drop clears and joins cleanly without hanging.
        backend.set_active(true).expect("re-enable succeeds");
        drop(backend);
    }

    #[test]
    fn windows_callback_dispatches_suspend_and_deduplicates_resume() {
        let (tx, mut rx) = mpsc::channel(8);
        let ctx = Box::new(WindowsCallbackContext {
            tx,
            dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
            ack_timeout: Duration::from_secs(2),
        });
        let ctx_ptr = (&*ctx as *const WindowsCallbackContext).cast::<c_void>();

        // Consumer thread receives WillSleep and drops PowerAckGuard immediately.
        let consumer = std::thread::spawn(move || {
            let ev = rx.blocking_recv().expect("expected WillSleep");
            match ev {
                SystemPowerEvent::WillSleep { ack } => {
                    assert!(ack.is_some(), "Windows WillSleep must carry PowerAckGuard");
                    drop(ack);
                }
                other => panic!("expected WillSleep, got {other:?}"),
            }
            let wake = rx.blocking_recv().expect("expected DidWake");
            assert!(matches!(wake, SystemPowerEvent::DidWake));
            assert!(
                rx.try_recv().is_err(),
                "duplicate PBT_APMRESUMESUSPEND must not enqueue a second DidWake"
            );
        });

        // SAFETY: `ctx_ptr` points to live `ctx` for the duration of this test.
        unsafe {
            assert_eq!(
                power_notify_callback(ctx_ptr, PBT_APMSUSPEND, std::ptr::null()),
                ERROR_SUCCESS
            );
            assert_eq!(
                power_notify_callback(ctx_ptr, PBT_APMRESUMEAUTOMATIC, std::ptr::null()),
                ERROR_SUCCESS
            );
            assert_eq!(
                power_notify_callback(ctx_ptr, PBT_APMRESUMESUSPEND, std::ptr::null()),
                ERROR_SUCCESS
            );
            // Null context must be a safe no-op.
            assert_eq!(
                power_notify_callback(std::ptr::null(), PBT_APMSUSPEND, std::ptr::null()),
                ERROR_SUCCESS
            );
        }

        consumer.join().unwrap();
    }

    #[test]
    fn windows_callback_handles_full_and_closed_channels_without_blocking() {
        // 1. Full channel: PBT_APMSUSPEND must not wait for ack_timeout when TrySendError::Full.
        let (tx_full, mut rx_full) = mpsc::channel(1);
        tx_full.try_send(SystemPowerEvent::DidWake).unwrap();
        let ctx_full = WindowsCallbackContext {
            tx: tx_full,
            dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
            ack_timeout: Duration::from_secs(30),
        };
        ctx_full.handle_event(PBT_APMSUSPEND);
        assert!(matches!(rx_full.try_recv(), Ok(SystemPowerEvent::DidWake)));
        assert!(
            rx_full.try_recv().is_err(),
            "full channel must drop WillSleep cleanly without enqueuing"
        );

        // 2. Closed channel: PBT_APMSUSPEND and wake events must return immediately without panic.
        let (tx_closed, rx_closed) = mpsc::channel(1);
        drop(rx_closed);
        let ctx_closed = WindowsCallbackContext {
            tx: tx_closed,
            dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
            ack_timeout: Duration::from_secs(30),
        };
        ctx_closed.handle_event(PBT_APMSUSPEND);
        ctx_closed.handle_event(PBT_APMRESUMEAUTOMATIC);
        ctx_closed.handle_event(PBT_APMRESUMESUSPEND);
    }

    #[test]
    fn windows_callback_returns_after_ack_timeout_when_unacknowledged() {
        let (tx, mut rx) = mpsc::channel(4);
        let ctx = WindowsCallbackContext {
            tx,
            dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
            ack_timeout: Duration::from_millis(5),
        };
        // Consumer never drops `ack` before callback returns; callback must still return cleanly.
        ctx.handle_event(PBT_APMSUSPEND);
        match rx.try_recv() {
            Ok(SystemPowerEvent::WillSleep { ack: Some(_guard) }) => {}
            other => panic!("expected WillSleep with PowerAckGuard, got {other:?}"),
        }
    }

    #[test]
    fn windows_callback_ignores_unknown_events_and_handles_standalone_user_wake() {
        let (tx, mut rx) = mpsc::channel(8);
        let ctx = WindowsCallbackContext {
            tx,
            dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
            ack_timeout: Duration::from_millis(5),
        };

        // Unknown Win32 PBT_* code is a no-op.
        ctx.handle_event(0xDEAD);
        assert!(rx.try_recv().is_err());

        // PBT_APMRESUMESUSPEND without a prior suspend is suppressed.
        ctx.handle_event(PBT_APMRESUMESUSPEND);
        assert!(rx.try_recv().is_err());

        // SUSPEND followed directly by PBT_APMRESUMESUSPEND (omitted automatic wake) emits once.
        ctx.handle_event(PBT_APMSUSPEND);
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemPowerEvent::WillSleep { .. })
        ));
        ctx.handle_event(PBT_APMRESUMESUSPEND);
        assert!(matches!(rx.try_recv(), Ok(SystemPowerEvent::DidWake)));
        // A second PBT_APMRESUMESUSPEND in the same cycle is deduplicated.
        ctx.handle_event(PBT_APMRESUMESUSPEND);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn windows_callback_recovers_from_poisoned_dedup_mutex() {
        let (tx, mut rx) = mpsc::channel(8);
        let ctx = WindowsCallbackContext {
            tx,
            dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
            ack_timeout: Duration::from_millis(5),
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ctx.dedup.lock().unwrap();
            panic!("intentional poison");
        }));
        assert!(ctx.dedup.is_poisoned());

        ctx.handle_event(PBT_APMSUSPEND);
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemPowerEvent::WillSleep { .. })
        ));
        // Poisoned automatic wake defaults to emit=true; user wake defaults to emit=false.
        ctx.handle_event(PBT_APMRESUMEAUTOMATIC);
        assert!(matches!(rx.try_recv(), Ok(SystemPowerEvent::DidWake)));
        ctx.handle_event(PBT_APMRESUMESUSPEND);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn windows_keep_awake_backend_reports_error_after_shutdown() {
        let backend = WindowsKeepAwakeBackend::start().expect("keep-awake thread starts");
        // Simulate shutdown by closing the command sender while keeping the struct inspectable.
        backend.tx.lock().unwrap().take();
        let err_on = backend
            .set_active(true)
            .expect_err("set_active(true) after shutdown must error");
        assert!(err_on.contains("shut down"), "{err_on}");
        let err_off = backend
            .set_active(false)
            .expect_err("set_active(false) after shutdown must error");
        assert!(err_off.contains("shut down"), "{err_off}");
        drop(backend);
    }

    #[test]
    fn windows_power_listener_registers_unregisters_and_queries_power_source() {
        let (tx, _rx) = mpsc::channel(4);
        let listener = WindowsPowerListener::start(tx)
            .expect("PowerRegisterSuspendResumeNotification succeeds without elevation");
        drop(listener);

        let src = query_windows_power_source();
        assert!(matches!(
            src,
            PowerSource::Mains | PowerSource::OnBattery | PowerSource::Unknown
        ));
    }
}
