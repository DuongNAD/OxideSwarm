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
    PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
};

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
