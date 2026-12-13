//! macOS `IOKit` pre-sleep notifications (`PWR-3`, design `0121` D4), idle-sleep assertion
//! backend, and AC/battery power-source probe (`PWR-4`, design `0121` D5, `Q115`).
//!
//! Uses unprivileged `IORegisterForSystemPower` on a dedicated `CFRunLoop` thread,
//! `IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleSystemSleep)`, and
//! `IOPSCopyPowerSourcesInfo` / `IOPSGetProvidingPowerSourceType` with zero extra crate
//! dependencies, zero elevation, and zero host power-setting changes (Rule `O-R5`).

use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::{
    KeepAwakeBackend, PowerAckGuard, PowerSource, ResumeDeduplicator, SystemPowerEvent,
    KEEP_AWAKE_ASSERTION_REASON, PRESLEEP_ACK_HARD_DEADLINE, RESUME_DEDUP_WINDOW,
};

// IOKit power message constants verified against macOS SDK `IOKit/IOMessage.h`:
// `iokit_common_msg(m) = sys_iokit (0x38 << 26 = 0xe000_0000) | sub_iokit_common (0) | m`.
const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
const K_IO_MESSAGE_SYSTEM_WILL_NOT_SLEEP: u32 = 0xe000_0290;
const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;
const K_IO_RETURN_SUCCESS: IoReturn = 0;
const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
const K_IOPM_ASSERT_PREVENT_USER_IDLE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

type IoConnectT = u32;
type IoObjectT = u32;
type IoServiceT = u32;
type IoReturn = i32;
type IoPmAssertionId = u32;
type IoNotificationPortRef = *mut c_void;
type CfRunLoopRef = *mut c_void;
type CfRunLoopSourceRef = *mut c_void;
type CfStringRef = *const c_void;
type CfTypeRef = *const c_void;

type IoServiceInterestCallback = extern "C" fn(
    refcon: *mut c_void,
    service: IoServiceT,
    message_type: u32,
    message_argument: *mut c_void,
);

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IORegisterForSystemPower(
        refcon: *mut c_void,
        the_port_ref: *mut IoNotificationPortRef,
        callback: IoServiceInterestCallback,
        notifier: *mut IoObjectT,
    ) -> IoConnectT;
    fn IODeregisterForSystemPower(notifier: *mut IoObjectT) -> IoReturn;
    fn IOAllowPowerChange(kernel_port: IoConnectT, notification_id: isize) -> IoReturn;
    fn IOServiceClose(connect: IoConnectT) -> IoReturn;
    fn IONotificationPortGetRunLoopSource(notify: IoNotificationPortRef) -> CfRunLoopSourceRef;
    fn IONotificationPortDestroy(notify: IoNotificationPortRef);
    fn IOPMAssertionCreateWithName(
        assertion_type: CfStringRef,
        assertion_level: u32,
        assertion_name: CfStringRef,
        assertion_id: *mut IoPmAssertionId,
    ) -> IoReturn;
    fn IOPMAssertionRelease(assertion_id: IoPmAssertionId) -> IoReturn;
    fn IOPSCopyPowerSourcesInfo() -> CfTypeRef;
    fn IOPSGetProvidingPowerSourceType(snapshot: CfTypeRef) -> CfStringRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: CfStringRef;
    fn CFRunLoopGetCurrent() -> CfRunLoopRef;
    fn CFRunLoopAddSource(rl: CfRunLoopRef, source: CfRunLoopSourceRef, mode: CfStringRef);
    fn CFRunLoopRemoveSource(rl: CfRunLoopRef, source: CfRunLoopSourceRef, mode: CfStringRef);
    fn CFRunLoopRunInMode(mode: CfStringRef, seconds: f64, return_after_source_handled: u8) -> i32;
    fn CFRunLoopStop(rl: CfRunLoopRef);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> CfStringRef;
    fn CFStringGetCString(
        the_string: CfStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
}

struct CallbackContext {
    root_port: AtomicU32,
    tx: mpsc::Sender<SystemPowerEvent>,
    dedup: Mutex<ResumeDeduplicator>,
    ack_deadline: Duration,
}

/// Pure dispatch helper separating IOKit message routing from C FFI so all four sleep/wake
/// transitions can be verified deterministically without sleeping the host (Rule `O-R5`).
fn dispatch_iokit_message<F>(
    message_type: u32,
    notification_id: isize,
    tx: &mpsc::Sender<SystemPowerEvent>,
    dedup: &Mutex<ResumeDeduplicator>,
    ack_deadline: Duration,
    mut allow_power_change: F,
) where
    F: FnMut(isize),
{
    match message_type {
        K_IO_MESSAGE_CAN_SYSTEM_SLEEP => {
            // PWR-3 never vetoes idle sleep (idle keep-awake belongs solely to PWR-4).
            allow_power_change(notification_id);
        }
        K_IO_MESSAGE_SYSTEM_WILL_SLEEP => {
            if let Ok(mut d) = dedup.lock() {
                d.record_suspend();
            }
            let (ack_guard, ack_waiter) = PowerAckGuard::pair();
            match tx.try_send(SystemPowerEvent::WillSleep {
                ack: Some(ack_guard),
            }) {
                Ok(()) => {
                    let acked = ack_waiter.wait_timeout(ack_deadline);
                    if !acked {
                        debug!(
                            deadline_ms = ack_deadline.as_millis() as u64,
                            "macOS pre-sleep ack deadline reached; acknowledging sleep to IOKit now"
                        );
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    warn!("Power event channel full on kIOMessageSystemWillSleep; allowing macOS sleep immediately");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    debug!("Power event receiver closed on kIOMessageSystemWillSleep; allowing macOS sleep");
                }
            }
            // Must ALWAYS call IOAllowPowerChange on kIOMessageSystemWillSleep so macOS never
            // hits its 30-second sleep stall timeout.
            allow_power_change(notification_id);
        }
        K_IO_MESSAGE_SYSTEM_WILL_NOT_SLEEP => {
            let _ = tx.try_send(SystemPowerEvent::SleepCancelled);
        }
        K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON => {
            let should_emit = dedup
                .lock()
                .map(|mut d| d.should_emit_automatic_wake(Instant::now()))
                .unwrap_or(true);
            if should_emit {
                let _ = tx.try_send(SystemPowerEvent::DidWake);
            }
        }
        _ => {}
    }
}

extern "C" fn system_power_callback(
    refcon: *mut c_void,
    _service: IoServiceT,
    message_type: u32,
    message_argument: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `refcon` was created via `Box::into_raw(Box::new(CallbackContext))` in
        // `MacOsPowerMonitor::start` and is only reclaimed strictly *after*
        // `IODeregisterForSystemPower` and `IONotificationPortDestroy` complete on the same run-loop
        // thread, so the pointer is valid for the entire lifetime of any callback invocation.
        let ctx = unsafe { &*(refcon as *const CallbackContext) };
        let root_port = ctx.root_port.load(Ordering::Acquire);
        let notification_id = message_argument as isize;
        dispatch_iokit_message(
            message_type,
            notification_id,
            &ctx.tx,
            &ctx.dedup,
            ctx.ack_deadline,
            |nid| {
                if root_port != 0 {
                    // SAFETY: `root_port` is the live `io_connect_t` returned by
                    // `IORegisterForSystemPower` and `nid` is the exact `message_argument` from IOKit.
                    unsafe {
                        let _ = IOAllowPowerChange(root_port, nid);
                    }
                }
            },
        );
    }));
}

/// Raw `CFRunLoopRef` wrapper that is safe to pass across threads solely for `CFRunLoopStop` +
/// `CFRelease` (both documented thread-safe in Apple's CoreFoundation documentation).
struct SendableRunLoop(usize);

impl SendableRunLoop {
    fn as_ptr(&self) -> CfRunLoopRef {
        self.0 as CfRunLoopRef
    }
}

/// Active macOS `IORegisterForSystemPower` listener running on a dedicated `CFRunLoop` thread.
pub(crate) struct MacOsPowerMonitor {
    run_loop: SendableRunLoop,
    stop_requested: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MacOsPowerMonitor {
    pub(crate) fn start(tx: mpsc::Sender<SystemPowerEvent>) -> Result<Self, String> {
        let (ready_tx, ready_rx) =
            std::sync::mpsc::sync_channel::<Result<SendableRunLoop, String>>(1);
        let stop_requested = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_requested);
        let builder = std::thread::Builder::new().name("oxideswarm-macos-power".into());
        let thread = builder
            .spawn(move || {
                let ctx = Box::new(CallbackContext {
                    root_port: AtomicU32::new(0),
                    tx,
                    dedup: Mutex::new(ResumeDeduplicator::new(RESUME_DEDUP_WINDOW)),
                    ack_deadline: PRESLEEP_ACK_HARD_DEADLINE,
                });
                let ctx_ptr = Box::into_raw(ctx);

                let mut notify_port: IoNotificationPortRef = std::ptr::null_mut();
                let mut notifier: IoObjectT = 0;

                // SAFETY: `ctx_ptr` is a valid heap pointer; `notify_port` and `notifier` are valid
                // stack out-pointers; `system_power_callback` matches `IOServiceInterestCallback`.
                let root_port = unsafe {
                    IORegisterForSystemPower(
                        ctx_ptr.cast::<c_void>(),
                        &mut notify_port,
                        system_power_callback,
                        &mut notifier,
                    )
                };
                if root_port == 0 || notify_port.is_null() {
                    // SAFETY: Registration failed so IOKit holds no reference to `ctx_ptr`; reclaiming
                    // the Box here frees it cleanly without UAF.
                    unsafe {
                        drop(Box::from_raw(ctx_ptr));
                    }
                    let _ = ready_tx.send(Err(
                        "IORegisterForSystemPower returned null port".to_string()
                    ));
                    return;
                }

                // Publish `root_port` before adding the run-loop source so any callback observes it.
                // SAFETY: `ctx_ptr` is uniquely owned by this thread before the run loop starts.
                unsafe {
                    (*ctx_ptr).root_port.store(root_port, Ordering::Release);
                }

                // SAFETY: `notify_port` is non-null from successful `IORegisterForSystemPower`;
                // `CFRunLoopGetCurrent()` returns this thread's valid run loop; `kCFRunLoopDefaultMode`
                // is a valid CoreFoundation constant. We retain `run_loop` once for the parent handle.
                let (run_loop, source) = unsafe {
                    let rl = CFRunLoopGetCurrent();
                    let src = IONotificationPortGetRunLoopSource(notify_port);
                    CFRunLoopAddSource(rl, src, kCFRunLoopDefaultMode);
                    CFRetain(rl.cast::<c_void>());
                    (rl, src)
                };

                if ready_tx
                    .send(Ok(SendableRunLoop(run_loop as usize)))
                    .is_err()
                {
                    // Parent dropped before we entered the run loop; release the parent's retain.
                    // SAFETY: `run_loop` was retained above for the parent handle.
                    unsafe {
                        CFRelease(run_loop.cast::<c_void>());
                    }
                } else {
                    // Loop with `CFRunLoopRunInMode(..., 0.25, 0)` instead of `CFRunLoopRun()` so
                    // even if `Drop` calls `CFRunLoopStop` in the tiny window between `ready_tx.send`
                    // and our first entry into the run loop, `stop_flag` bounds exit cleanly with
                    // zero deadlock risk while sleeping idle in the kernel on `mach_msg`.
                    while !stop_flag.load(Ordering::Acquire) {
                        // SAFETY: Runs this thread's CFRunLoop in default mode; wakes immediately on
                        // any IOKit power notification or `CFRunLoopStop`.
                        unsafe {
                            let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, 0);
                        }
                    }
                }

                // Tear down in Apple's documented order (IOPMLib.h):
                // 1. Remove run-loop source
                // 2. IODeregisterForSystemPower(&notifier)
                // 3. IOServiceClose(root_port)
                // 4. IONotificationPortDestroy(notify_port)
                // 5. ONLY THEN free `ctx_ptr` so no callback can ever fire after drop.
                // SAFETY: Every handle was obtained from successful `IORegisterForSystemPower` above
                // and is torn down exactly once on the run-loop thread after `CFRunLoopRun` returned.
                unsafe {
                    CFRunLoopRemoveSource(run_loop, source, kCFRunLoopDefaultMode);
                    let _ = IODeregisterForSystemPower(&mut notifier);
                    let _ = IOServiceClose(root_port);
                    IONotificationPortDestroy(notify_port);
                    drop(Box::from_raw(ctx_ptr));
                }
            })
            .map_err(|err| format!("failed to spawn macOS power monitor thread: {err}"))?;

        match ready_rx.recv() {
            Ok(Ok(run_loop)) => Ok(Self {
                run_loop,
                stop_requested,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err("macOS power monitor thread exited before signalling readiness".to_string())
            }
        }
    }
}

impl Drop for MacOsPowerMonitor {
    fn drop(&mut self) {
        self.stop_requested.store(true, Ordering::Release);
        // SAFETY: `CFRunLoopStop` is thread-safe and wakes the dedicated run-loop thread; we then
        // join the thread before releasing our retained reference to `run_loop`.
        unsafe {
            CFRunLoopStop(self.run_loop.as_ptr());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // SAFETY: Matches the `CFRetain(rl)` performed for the parent handle in `start`.
        unsafe {
            CFRelease(self.run_loop.as_ptr().cast::<c_void>());
        }
    }
}

/// RAII wrapper for an owned CoreFoundation object released via `CFRelease` on drop.
struct OwnedCfType(CfTypeRef);

impl Drop for OwnedCfType {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created/copied via a CoreFoundation Create/Copy function and
            // is released exactly once on drop.
            unsafe {
                CFRelease(self.0);
            }
        }
    }
}

/// RAII wrapper for an owned `CFStringRef` created via `CFStringCreateWithBytes`.
struct OwnedCfString(CfStringRef);

impl OwnedCfString {
    fn from_str(s: &str) -> Option<Self> {
        let len = isize::try_from(s.len()).ok()?;
        // SAFETY: `s.as_ptr()` is valid for `len` UTF-8 bytes; null allocator selects default.
        let cf = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if cf.is_null() {
            None
        } else {
            Some(Self(cf))
        }
    }

    fn as_raw(&self) -> CfStringRef {
        self.0
    }
}

impl Drop for OwnedCfString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `CFStringCreateWithBytes` and is released once.
            unsafe {
                CFRelease(self.0);
            }
        }
    }
}

/// Classifies the string returned by `IOPSGetProvidingPowerSourceType` (`IOPowerSources.h`:
/// `"AC Power"`, `"Battery Power"`, `"UPS Power"`) into a [`PowerSource`], failing closed to
/// [`PowerSource::Unknown`] on unrecognized values (`PWR-4`, `Q115`).
pub(crate) fn classify_macos_power_source_type(source_type: &str) -> PowerSource {
    match source_type.trim() {
        "AC Power" => PowerSource::Mains,
        "Battery Power" | "UPS Power" => PowerSource::OnBattery,
        _ => PowerSource::Unknown,
    }
}

/// Queries macOS IOKit in-process (`IOPSCopyPowerSourcesInfo` +
/// `IOPSGetProvidingPowerSourceType`) for the current providing power source without spawning
/// `pmset`. Returns [`PowerSource::Unknown`] (fail closed: never hold keep-awake) if IOKit
/// returns null or an unrecognized type.
pub(crate) fn query_macos_power_source() -> PowerSource {
    // SAFETY: `IOPSCopyPowerSourcesInfo` takes no arguments and returns an owned `CFTypeRef`
    // (or null on failure) that `OwnedCfType` releases on drop.
    let snapshot = unsafe { IOPSCopyPowerSourcesInfo() };
    if snapshot.is_null() {
        return PowerSource::Unknown;
    }
    let _guard = OwnedCfType(snapshot);

    // SAFETY: `snapshot` is non-null and kept alive by `_guard`. Per CoreFoundation Get Rule
    // (`IOPowerSources.h`), the returned `CFStringRef` is non-owned and must not be released.
    let source_cf = unsafe { IOPSGetProvidingPowerSourceType(snapshot) };
    if source_cf.is_null() {
        return PowerSource::Unknown;
    }

    let mut buf = [0 as c_char; 64];
    // SAFETY: `source_cf` is a valid non-null `CFStringRef`; `buf` is a writable stack buffer of
    // 64 bytes where `CFStringGetCString` writes a NUL-terminated UTF-8 string on success (`!= 0`).
    let ok = unsafe {
        CFStringGetCString(
            source_cf,
            buf.as_mut_ptr(),
            buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return PowerSource::Unknown;
    }
    // SAFETY: `CFStringGetCString` succeeded (`!= 0`), guaranteeing a NUL-terminated string in `buf`.
    let raw = unsafe { CStr::from_ptr(buf.as_ptr()) };
    match raw.to_str() {
        Ok(text) => classify_macos_power_source_type(text),
        Err(_) => PowerSource::Unknown,
    }
}

/// Owned macOS `IOPMAssertionID` that releases `PreventUserIdleSystemSleep` on drop (`PWR-4`).
struct MacOsAssertionGuard {
    assertion_id: IoPmAssertionId,
}

impl Drop for MacOsAssertionGuard {
    fn drop(&mut self) {
        if self.assertion_id != 0 {
            // SAFETY: `self.assertion_id` was returned by a successful
            // `IOPMAssertionCreateWithName` call and is released exactly once here.
            let rc = unsafe { IOPMAssertionRelease(self.assertion_id) };
            if rc != K_IO_RETURN_SUCCESS {
                debug!(
                    assertion_id = self.assertion_id,
                    io_return = rc,
                    "IOPMAssertionRelease returned non-zero status"
                );
            }
            self.assertion_id = 0;
        }
    }
}

/// macOS `IOPMAssertionCreateWithName(PreventUserIdleSystemSleep)` backend (`PWR-4`, design `0121`
/// D5, `Q115`). Never blocks lid-close, explicit user sleep, or display dimming. Idempotent across
/// repeated `set_active` calls and always releases any active assertion on `Drop`.
#[derive(Default)]
pub(crate) struct MacOsKeepAwakeBackend {
    active: Mutex<Option<MacOsAssertionGuard>>,
}

impl MacOsKeepAwakeBackend {
    fn acquire_guard(reason: &str) -> Result<MacOsAssertionGuard, String> {
        let cf_type = OwnedCfString::from_str(K_IOPM_ASSERT_PREVENT_USER_IDLE_SYSTEM_SLEEP)
            .ok_or_else(|| "failed to allocate CFString for assertion type".to_string())?;
        // Apple IOPMLib.h limits AssertionName to 128 characters.
        let truncated: String = reason.chars().take(120).collect();
        let cf_name = OwnedCfString::from_str(&truncated)
            .ok_or_else(|| "failed to allocate CFString for assertion name".to_string())?;
        let mut assertion_id: IoPmAssertionId = 0;
        // SAFETY: `cf_type` and `cf_name` are valid non-null `CFStringRef`s owned for the duration
        // of this call; `assertion_id` is a valid out-pointer.
        let rc = unsafe {
            IOPMAssertionCreateWithName(
                cf_type.as_raw(),
                K_IOPM_ASSERTION_LEVEL_ON,
                cf_name.as_raw(),
                &mut assertion_id,
            )
        };
        if rc != K_IO_RETURN_SUCCESS {
            return Err(format!(
                "IOPMAssertionCreateWithName failed: IOReturn({rc})"
            ));
        }
        Ok(MacOsAssertionGuard { assertion_id })
    }
}

impl KeepAwakeBackend for MacOsKeepAwakeBackend {
    fn set_active(&self, active: bool) -> Result<(), String> {
        let mut slot = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match (active, slot.is_some()) {
            (true, false) => {
                *slot = Some(Self::acquire_guard(KEEP_AWAKE_ASSERTION_REASON)?);
            }
            (false, true) => {
                *slot = None;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_dispatch_iokit_messages_handles_all_four_power_events() {
        let (tx, mut rx) = mpsc::channel(16);
        let dedup = Mutex::new(ResumeDeduplicator::new(Duration::from_secs(5)));
        let mut allowed: Vec<isize> = Vec::new();

        // 1. kIOMessageCanSystemSleep -> immediate allow, no WillSleep event emitted.
        dispatch_iokit_message(
            K_IO_MESSAGE_CAN_SYSTEM_SLEEP,
            101,
            &tx,
            &dedup,
            Duration::from_millis(50),
            |nid| allowed.push(nid),
        );
        assert_eq!(allowed, vec![101]);
        assert!(rx.try_recv().is_err());

        // 2. kIOMessageSystemWillSleep -> emits WillSleep, waits for ack drop, then allows.
        let ack_observed = Arc::new(AtomicBool::new(false));
        let ack_observed_worker = Arc::clone(&ack_observed);
        let (tx2, mut rx2) = mpsc::channel(16);
        let ack_thread = std::thread::spawn(move || {
            let ev = rx2.blocking_recv().expect("WillSleep received");
            match ev {
                SystemPowerEvent::WillSleep { ack } => {
                    ack_observed_worker.store(true, Ordering::Release);
                    drop(ack);
                }
                other => panic!("expected WillSleep, got {other:?}"),
            }
        });
        dispatch_iokit_message(
            K_IO_MESSAGE_SYSTEM_WILL_SLEEP,
            202,
            &tx2,
            &dedup,
            Duration::from_secs(2),
            |nid| {
                // IOAllowPowerChange must fire strictly *after* the receiver drops PowerAckGuard.
                assert!(
                    ack_observed.load(Ordering::Acquire),
                    "IOAllowPowerChange called before receiver acknowledged WillSleep"
                );
                allowed.push(nid);
            },
        );
        ack_thread.join().unwrap();
        assert_eq!(allowed, vec![101, 202]);

        // 3. kIOMessageSystemWillSleep with stalled receiver -> bounded by deadline, still allows.
        dispatch_iokit_message(
            K_IO_MESSAGE_SYSTEM_WILL_SLEEP,
            303,
            &tx,
            &dedup,
            Duration::from_millis(30),
            |nid| allowed.push(nid),
        );
        assert_eq!(allowed, vec![101, 202, 303]);
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemPowerEvent::WillSleep { .. })
        ));

        // 4. kIOMessageSystemWillNotSleep -> emits SleepCancelled, does NOT call IOAllowPowerChange.
        dispatch_iokit_message(
            K_IO_MESSAGE_SYSTEM_WILL_NOT_SLEEP,
            404,
            &tx,
            &dedup,
            Duration::from_millis(50),
            |nid| allowed.push(nid),
        );
        assert_eq!(allowed, vec![101, 202, 303]);
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemPowerEvent::SleepCancelled)
        ));

        // 5. kIOMessageSystemHasPoweredOn -> emits DidWake once, deduplicates rapid second call.
        dispatch_iokit_message(
            K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON,
            505,
            &tx,
            &dedup,
            Duration::from_millis(50),
            |nid| allowed.push(nid),
        );
        dispatch_iokit_message(
            K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON,
            506,
            &tx,
            &dedup,
            Duration::from_millis(50),
            |nid| allowed.push(nid),
        );
        assert_eq!(allowed, vec![101, 202, 303]);
        assert!(matches!(rx.try_recv(), Ok(SystemPowerEvent::DidWake)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn macos_iokit_power_monitor_registers_and_drops_cleanly() {
        // Unprivileged registration + clean CFRunLoop teardown (never sleeps host; Rule O-R5).
        // Repeat rapidly to cover the start/immediate-drop thread scheduling window.
        for _ in 0..10 {
            let (tx, _rx) = mpsc::channel(16);
            let monitor = MacOsPowerMonitor::start(tx)
                .expect("IORegisterForSystemPower should succeed for unprivileged macOS user");
            drop(monitor);
        }
    }

    #[test]
    fn macos_classify_power_source_type_handles_ac_battery_ups_and_unknown() {
        assert_eq!(
            classify_macos_power_source_type("AC Power"),
            PowerSource::Mains
        );
        assert_eq!(
            classify_macos_power_source_type("  AC Power \n"),
            PowerSource::Mains
        );
        assert_eq!(
            classify_macos_power_source_type("Battery Power"),
            PowerSource::OnBattery
        );
        assert_eq!(
            classify_macos_power_source_type("UPS Power"),
            PowerSource::OnBattery
        );
        assert_eq!(classify_macos_power_source_type(""), PowerSource::Unknown);
        assert_eq!(
            classify_macos_power_source_type("Solar"),
            PowerSource::Unknown
        );
    }

    #[test]
    fn macos_live_power_source_probe_returns_valid_source() {
        // Read-only IOKit power-source query (zero subprocesses, zero OS mutations; Rule O-R5).
        let src = query_macos_power_source();
        assert!(
            matches!(
                src,
                PowerSource::Mains | PowerSource::OnBattery | PowerSource::Unknown
            ),
            "unexpected power source variant: {src:?}"
        );
    }

    #[test]
    fn macos_keep_awake_backend_acquires_is_idempotent_and_releases_cleanly() {
        let backend = MacOsKeepAwakeBackend::default();
        backend
            .set_active(true)
            .expect("IOPMAssertionCreateWithName(PreventUserIdleSystemSleep) should succeed");
        let first_id = backend
            .active
            .lock()
            .unwrap()
            .as_ref()
            .expect("assertion guard held")
            .assertion_id;
        assert_ne!(first_id, 0);

        // Repeated set_active(true) is idempotent and retains the same IOPMAssertionID.
        backend.set_active(true).unwrap();
        let second_id = backend
            .active
            .lock()
            .unwrap()
            .as_ref()
            .expect("assertion guard still held")
            .assertion_id;
        assert_eq!(first_id, second_id);

        // set_active(false) releases cleanly and repeated set_active(false) is a no-op.
        backend.set_active(false).unwrap();
        assert!(backend.active.lock().unwrap().is_none());
        backend.set_active(false).unwrap();

        // Re-acquire and verify Drop releases without leaking or panicking.
        backend.set_active(true).unwrap();
        assert!(backend.active.lock().unwrap().is_some());
        drop(backend);
    }
}
