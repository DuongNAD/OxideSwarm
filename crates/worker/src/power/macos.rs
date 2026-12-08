//! macOS `IOKit` pre-sleep notifications (`PWR-3`, design `0121` D4).
//!
//! Uses unprivileged `IORegisterForSystemPower` on a dedicated `CFRunLoop` thread with zero extra
//! crate dependencies, zero elevation, and zero host power-setting changes (Rule `O-R5`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::{
    PowerAckGuard, ResumeDeduplicator, SystemPowerEvent, PRESLEEP_ACK_HARD_DEADLINE,
    RESUME_DEDUP_WINDOW,
};

// IOKit power message constants verified against macOS SDK `IOKit/IOMessage.h`:
// `iokit_common_msg(m) = sys_iokit (0x38 << 26 = 0xe000_0000) | sub_iokit_common (0) | m`.
const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
const K_IO_MESSAGE_SYSTEM_WILL_NOT_SLEEP: u32 = 0xe000_0290;
const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;

type IoConnectT = u32;
type IoObjectT = u32;
type IoServiceT = u32;
type IoReturn = i32;
type IoNotificationPortRef = *mut c_void;
type CfRunLoopRef = *mut c_void;
type CfRunLoopSourceRef = *mut c_void;
type CfStringRef = *const c_void;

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
}
