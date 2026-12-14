//! Heartbeat subsystem for periodic liveness reporting and lock-free load telemetry.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, trace};
use uuid::Uuid;

use rusty_grid_core::capabilities::{MobileCapabilities, MobileLiveStatus};
use rusty_grid_core::WorkerMessage;

/// Returns current system wall-clock epoch timestamp in seconds.
pub fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Multiplier over the effective heartbeat interval above which a wall-clock jump ahead of the
/// monotonic clock is treated as resuming from system sleep (`PWR-2`, design 0121 D3).
pub const WAKE_JUMP_HEARTBEAT_FACTOR: u32 = 2;

/// Clock source supplying both wall-clock (`SystemTime`) and monotonic (`Instant`) readings for
/// [`WakeDetector`]. Injectable so tests can simulate system sleep deterministically without
/// changing host clocks or sleeping the machine.
pub trait WakeClock: Send + Sync {
    fn now_wall(&self) -> SystemTime;
    fn now_mono(&self) -> Instant;
}

/// Default [`WakeClock`] backed by `SystemTime::now()` and `Instant::now()`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWakeClock;

impl WakeClock for SystemWakeClock {
    fn now_wall(&self) -> SystemTime {
        SystemTime::now()
    }

    fn now_mono(&self) -> Instant {
        Instant::now()
    }
}

/// Detects system wake from sleep on platforms where `Instant` pauses during suspend (macOS
/// `CLOCK_UPTIME_RAW`, Linux `CLOCK_MONOTONIC`) by comparing wall-clock (`SystemTime`) progress
/// against monotonic (`Instant`) progress (`PWR-2`, design 0121 D3).
///
/// Whenever `wall_elapsed - mono_elapsed > WAKE_JUMP_HEARTBEAT_FACTOR * heartbeat_interval`,
/// [`Self::observe`] returns `Some(jump)` so the worker drops its dead socket and reconnects
/// immediately without waiting for `IoClock` or TCP keepalive timeouts.
pub struct WakeDetector {
    clock: Arc<dyn WakeClock>,
    last_wall: SystemTime,
    last_mono: Instant,
}

impl std::fmt::Debug for WakeDetector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WakeDetector")
            .field("last_wall", &self.last_wall)
            .field("last_mono", &self.last_mono)
            .finish()
    }
}

impl WakeDetector {
    /// Creates a detector anchored at the clock's current `(SystemTime, Instant)` pair.
    pub fn new(clock: Arc<dyn WakeClock>) -> Self {
        let last_wall = clock.now_wall();
        let last_mono = clock.now_mono();
        Self {
            clock,
            last_wall,
            last_mono,
        }
    }

    /// Creates a detector anchored at explicit initial `(wall, mono)` readings (primarily for
    /// deterministic unit tests).
    pub fn with_initial(wall: SystemTime, mono: Instant) -> Self {
        Self {
            clock: Arc::new(SystemWakeClock),
            last_wall: wall,
            last_mono: mono,
        }
    }

    /// Samples the configured [`WakeClock`] and checks whether wall-clock time jumped more than
    /// `WAKE_JUMP_HEARTBEAT_FACTOR * heartbeat_interval` ahead of monotonic time since the
    /// previous observation.
    pub fn observe(&mut self, heartbeat_interval: Duration) -> Option<Duration> {
        let wall = self.clock.now_wall();
        let mono = self.clock.now_mono();
        self.observe_at(wall, mono, heartbeat_interval)
    }

    /// Pure comparison against explicit `(wall, mono)` readings.
    ///
    /// Backward wall-clock steps (NTP/DST adjustments) clamp to `Duration::ZERO`, reset the
    /// anchor cleanly, and never trigger a wake event. A zero `heartbeat_interval` never triggers.
    pub fn observe_at(
        &mut self,
        wall: SystemTime,
        mono: Instant,
        heartbeat_interval: Duration,
    ) -> Option<Duration> {
        let mono_elapsed = mono.saturating_duration_since(self.last_mono);
        let wall_elapsed = wall
            .duration_since(self.last_wall)
            .unwrap_or(Duration::ZERO);
        self.last_wall = wall;
        self.last_mono = mono;

        let threshold = heartbeat_interval.saturating_mul(WAKE_JUMP_HEARTBEAT_FACTOR);
        if threshold.is_zero() {
            return None;
        }
        let jump = wall_elapsed.saturating_sub(mono_elapsed);
        (jump > threshold).then_some(jump)
    }
}

/// Lock-free metrics and telemetry for worker heartbeat tracking.
#[derive(Debug, Default)]
pub struct HeartbeatTracker {
    /// Number of tasks currently executing on this worker (shared with runner).
    pub active_tasks: Arc<AtomicUsize>,
    /// Notifies the adaptive heartbeat loop when `active_tasks` transitions from `0` to `> 0`.
    pub active_notify: Notify,
    /// UNIX timestamp in seconds of the last emitted heartbeat.
    pub last_sent_sec: AtomicU64,
    /// UNIX timestamp in seconds of the last received HeartbeatAck from master.
    pub last_ack_sec: AtomicU64,
    /// Total count of sent heartbeats across session.
    pub total_sent: AtomicU64,
    /// Total count of acknowledged heartbeats across session.
    pub total_acks: AtomicU64,
    /// Estimated round-trip latency in milliseconds.
    pub last_latency_ms: AtomicU64,
}

impl HeartbeatTracker {
    pub fn new(active_tasks: Arc<AtomicUsize>) -> Self {
        Self {
            active_tasks,
            active_notify: Notify::new(),
            last_sent_sec: AtomicU64::new(0),
            last_ack_sec: AtomicU64::new(0),
            total_sent: AtomicU64::new(0),
            total_acks: AtomicU64::new(0),
            last_latency_ms: AtomicU64::new(0),
        }
    }

    /// Records transmission of a heartbeat message.
    pub fn record_sent(&self, now_sec: u64) {
        self.last_sent_sec.store(now_sec, Ordering::Release);
        self.total_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Records receipt of a HeartbeatAck, calculating round-trip latency.
    pub fn record_ack(&self, ack_timestamp: u64, now_sec: u64) {
        self.last_ack_sec.store(now_sec, Ordering::Release);
        self.total_acks.fetch_add(1, Ordering::Relaxed);

        if now_sec >= ack_timestamp {
            let latency_sec = now_sec - ack_timestamp;
            self.last_latency_ms
                .store(latency_sec.saturating_mul(1000), Ordering::Release);
        }
    }

    /// Evaluates whether the connection to Master is healthy based on maximum silent period.
    pub fn is_healthy(&self, max_silence_secs: u64) -> bool {
        let last_ack = self.last_ack_sec.load(Ordering::Acquire);
        if last_ack == 0 {
            let last_sent = self.last_sent_sec.load(Ordering::Acquire);
            if last_sent == 0 {
                return true;
            }
            let now = current_epoch_secs();
            return now.saturating_sub(last_sent) <= max_silence_secs;
        }

        let now = current_epoch_secs();
        now.saturating_sub(last_ack) <= max_silence_secs
    }

    /// Returns seconds elapsed since last received heartbeat ack.
    pub fn seconds_since_last_ack(&self) -> u64 {
        let last_ack = self.last_ack_sec.load(Ordering::Acquire);
        if last_ack == 0 {
            return 0;
        }
        current_epoch_secs().saturating_sub(last_ack)
    }

    /// Sets the active task count directly.
    pub fn set_active_tasks(&self, count: usize) {
        let prev = self.active_tasks.swap(count, Ordering::SeqCst);
        if prev == 0 && count > 0 {
            self.active_notify.notify_one();
        }
    }

    /// Atomically increments the active task count (saturating at `usize::MAX`) and returns the new count.
    pub fn increment_active_tasks(&self) -> usize {
        let mut current = self.active_tasks.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_add(1);
            match self.active_tasks.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    if current == 0 && next > 0 {
                        self.active_notify.notify_one();
                    }
                    return next;
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Atomically decrements the active task count (never below zero) and returns the new count.
    pub fn decrement_active_tasks(&self) -> usize {
        // A compare-exchange loop instead of `fetch_update`: newer Rust deprecates it (renamed to
        // `try_update`), and older toolchains do not have `try_update` yet.
        let mut current = self.active_tasks.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(1);
            match self.active_tasks.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    /// Returns the current number of active tasks.
    pub fn active_tasks(&self) -> usize {
        self.active_tasks.load(Ordering::Acquire)
    }
}

/// RAII handle for managing and cancelling the background heartbeat task.
pub struct HeartbeatHandle {
    tracker: Arc<HeartbeatTracker>,
    stop_tx: Option<oneshot::Sender<()>>,
    join_handle: JoinHandle<()>,
}

impl HeartbeatHandle {
    /// Signals the heartbeat task to stop and consumes the handle.
    pub async fn stop(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.join_handle.await;
    }

    /// Provides access to the heartbeat tracker.
    pub fn tracker(&self) -> &Arc<HeartbeatTracker> {
        &self.tracker
    }
}

static TELEMETRY_CACHE: std::sync::Mutex<(f32, u64)> = std::sync::Mutex::new((0.0, 8192));
static TELEMETRY_SAMPLER: std::sync::Once = std::sync::Once::new();

fn ensure_telemetry_sampler_started() {
    // `call_once` also makes a concurrent first caller wait until the cache is seeded.
    TELEMETRY_SAMPLER.call_once(|| {
        // Seed the cache before the first heartbeat reads it. Starting from the (0 %, 8192 MB)
        // placeholder made a freshly started worker report 8 GB free whatever the machine has,
        // and the master's RAM gate trusts that figure. (CPU needs two samples, so it starts at 0.)
        // Only memory is read here, which is cheap; the CPU sampler is set up on its own thread.
        let mut mem = sysinfo::System::new();
        mem.refresh_memory();
        if let Ok(mut cache) = TELEMETRY_CACHE.lock() {
            *cache = (0.0, mem.available_memory() / (1024 * 1024));
        }
        std::thread::spawn(move || {
            let mut sys = sysinfo::System::new_with_specifics(
                sysinfo::RefreshKind::nothing()
                    .with_cpu(sysinfo::CpuRefreshKind::nothing().with_cpu_usage())
                    .with_memory(sysinfo::MemoryRefreshKind::nothing().with_ram()),
            );
            loop {
                sys.refresh_cpu_specifics(sysinfo::CpuRefreshKind::nothing().with_cpu_usage());
                sys.refresh_memory();
                let cpu_usage_pct = sys.global_cpu_usage();
                let ram_available_mb = sys.available_memory() / (1024 * 1024);
                if let Ok(mut cache) = TELEMETRY_CACHE.lock() {
                    *cache = (cpu_usage_pct, ram_available_mb);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });
    });
}

pub(crate) fn get_system_telemetry() -> (f32, u64) {
    ensure_telemetry_sampler_started();
    if let Ok(cache) = TELEMETRY_CACHE.lock() {
        *cache
    } else {
        (0.0, 8192)
    }
}

/// A write of at least this many bytes still waiting to go out is bulk traffic (a task result or
/// checkpoint), as opposed to a heartbeat or a progress report.
pub const BULK_WRITE_BYTES: usize = 16 * 1024;

/// Receive/transmit activity clock of one Master connection, used to detect a peer that has
/// silently died (power loss, Wi-Fi drop, suspended laptop: no FIN, no RST).
///
/// Heartbeats written into the kernel buffer succeed against a dead peer, so *sending* them proves
/// nothing and the only reliable sign of life is bytes arriving. One exception is made for bulk
/// writes (see [`BULK_WRITE_BYTES`]): while a multi-MB task result is being uploaded the Master
/// cannot answer anything, because it has no complete heartbeat to acknowledge yet, and for as long
/// as the bytes it sent are still travelling (the sender's kernel buffer outlives the `write`
/// call, so the tail of the frame reaches the peer well after the upload "finished"). Progress of
/// a bulk write therefore counts as life, from its last accepted byte; a stalled upload stops
/// counting and is detected like any other silence.
#[derive(Debug)]
pub struct IoClock {
    epoch: Instant,
    last_rx_nanos: AtomicU64,
    last_bulk_tx_nanos: AtomicU64,
    #[cfg(test)]
    fake_now_nanos: Option<Arc<AtomicU64>>,
}

impl IoClock {
    /// Creates a clock whose last activity is "now" (the connection was just opened).
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            last_rx_nanos: AtomicU64::new(0),
            last_bulk_tx_nanos: AtomicU64::new(0),
            #[cfg(test)]
            fake_now_nanos: None,
        })
    }

    #[cfg(test)]
    fn with_fake_clock(now_nanos: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            last_rx_nanos: AtomicU64::new(0),
            last_bulk_tx_nanos: AtomicU64::new(0),
            fake_now_nanos: Some(now_nanos),
        })
    }

    fn now_nanos(&self) -> u64 {
        #[cfg(test)]
        if let Some(ref fake) = self.fake_now_nanos {
            return fake.load(Ordering::Relaxed);
        }
        self.epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    /// Records that bytes were received.
    pub fn touch_rx(&self) {
        self.last_rx_nanos
            .fetch_max(self.now_nanos(), Ordering::Relaxed);
    }

    /// Records that the socket accepted part of a bulk write.
    pub fn touch_bulk_tx(&self) {
        self.last_bulk_tx_nanos
            .fetch_max(self.now_nanos(), Ordering::Relaxed);
    }

    /// Time since the last sign of life: the last received byte, or the last accepted byte of a
    /// bulk write, whichever is more recent.
    pub fn silence(&self) -> Duration {
        let last = self
            .last_rx_nanos
            .load(Ordering::Relaxed)
            .max(self.last_bulk_tx_nanos.load(Ordering::Relaxed));
        Duration::from_nanos(self.now_nanos().saturating_sub(last))
    }
}

/// `AsyncRead + AsyncWrite` adapter that stamps an [`IoClock`]: on every successful non-empty read,
/// and on every successful write that was part of a bulk frame.
pub struct StampedStream<S> {
    inner: S,
    clock: Arc<IoClock>,
}

impl<S> StampedStream<S> {
    /// Wraps `inner`, stamping `clock` as data moves.
    pub fn new(inner: S, clock: Arc<IoClock>) -> Self {
        Self { inner, clock }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for StampedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            if buf.filled().len() > before {
                self.clock.touch_rx();
            }
        }
        poll
    }
}

/// Maximum slice handed to a single `poll_write` on a bulk frame so Windows `AFD.sys` cannot
/// lock an entire multi-MB frame in one `WSASend` call (which would prevent `StampedStream` from
/// observing write progress as the peer drains the socket).
pub const MAX_BULK_WRITE_CHUNK_BYTES: usize = 64 * 1024;

impl<S: AsyncWrite + Unpin> AsyncWrite for StampedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let slice = if buf.len() > MAX_BULK_WRITE_CHUNK_BYTES {
            &buf[..MAX_BULK_WRITE_CHUNK_BYTES]
        } else {
            buf
        };
        let poll = Pin::new(&mut self.inner).poll_write(cx, slice);
        if let Poll::Ready(Ok(n)) = &poll {
            if *n > 0 && buf.len() >= BULK_WRITE_BYTES {
                self.clock.touch_bulk_tx();
            }
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        const MAX_VECTORED_SLICES: usize = 64;
        let total_len = bufs
            .iter()
            .fold(0usize, |acc, b| acc.saturating_add(b.len()));
        let mut capped = [io::IoSlice::new(&[]); MAX_VECTORED_SLICES];
        let mut count = 0usize;
        let mut remaining = MAX_BULK_WRITE_CHUNK_BYTES;
        for slice in bufs {
            if remaining == 0 || count == MAX_VECTORED_SLICES {
                break;
            }
            let bytes: &[u8] = slice;
            if bytes.is_empty() {
                continue;
            }
            let take = bytes.len().min(remaining);
            capped[count] = io::IoSlice::new(&bytes[..take]);
            count += 1;
            remaining -= take;
        }
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, &capped[..count]);
        if let Poll::Ready(Ok(n)) = &poll {
            if *n > 0 && total_len >= BULK_WRITE_BYTES {
                self.clock.touch_bulk_tx();
            }
        }
        poll
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Live battery / thermal state of the device, shared between whoever can read it (the platform
/// app on Android, a poller on a laptop) and the running worker.
///
/// `Register` carries a snapshot taken when the worker connected. A phone that registered at 90%
/// and has drained to 4% since must stop receiving builds, so the worker re-reads this handle:
/// to gate incoming tasks locally and to tell the Master about every change
/// (`WorkerMessage::MobileTelemetry`). Cloning is cheap; all clones see the same state.
#[derive(Debug, Clone, Default)]
pub struct MobileTelemetryHandle {
    inner: Arc<RwLock<Option<MobileCapabilities>>>,
    live: Arc<RwLock<Option<MobileLiveStatus>>>,
    externally_fed: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl MobileTelemetryHandle {
    /// A handle starting at `initial` (`None` for a device without battery data).
    pub fn new(initial: Option<MobileCapabilities>) -> Self {
        let live = initial.as_ref().map(|m| m.live_status());
        Self {
            inner: Arc::new(RwLock::new(initial)),
            live: Arc::new(RwLock::new(live)),
            externally_fed: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Whether a caller has explicitly pushed mobile telemetry into this handle via [`Self::set`]
    /// or [`Self::update`]. When `true`, the background host battery poller must not overwrite it.
    pub fn is_externally_fed(&self) -> bool {
        self.externally_fed.load(Ordering::Acquire)
    }

    /// The current state, `None` while nothing is known.
    pub fn snapshot(&self) -> Option<MobileCapabilities> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replaces the whole state (descriptors included).
    pub fn set(&self, mobile: Option<MobileCapabilities>) {
        self.externally_fed.store(true, Ordering::Release);
        let live = mobile.as_ref().map(|m| m.live_status());
        *self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = mobile;
        *self
            .live
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = live;
        self.notify.notify_one();
    }

    /// Replaces the fast-changing readings. The OS / SoC descriptors are kept; if nothing was set
    /// before, they read "unknown". This is what an app calls from its battery / thermal callbacks.
    pub fn update(&self, status: MobileLiveStatus) {
        self.externally_fed.store(true, Ordering::Release);
        self.apply_live_status(status);
    }

    /// Internal update used by [`spawn_mobile_poller`] so host battery polling never overwrites
    /// externally pushed mobile telemetry.
    pub(crate) fn update_polled(&self, status: MobileLiveStatus) {
        if self.is_externally_fed() {
            return;
        }
        self.apply_live_status(status);
    }

    fn apply_live_status(&self, status: MobileLiveStatus) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(match guard.as_ref() {
            Some(current) => current.with_live_status(status.clone()),
            None => MobileCapabilities {
                os_version: "unknown".into(),
                soc_model: "unknown".into(),
                battery_pct: status.battery_pct,
                is_charging: status.is_charging,
                thermal_throttled: status.thermal_throttled,
            },
        });
        *self
            .live
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(status);
        self.notify.notify_one();
    }

    /// The fast-changing readings alone, `None` while nothing is known.
    pub fn live_status(&self) -> Option<MobileLiveStatus> {
        let l = self
            .live
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if l.is_some() {
            l
        } else {
            self.snapshot().map(|m| m.live_status())
        }
    }

    /// Replaces OS / SoC descriptors that are still "unknown" (an app pushed battery readings
    /// before the worker had probed the device) with the probed ones; real values are kept.
    pub fn fill_unknown_descriptors(&self, probed: &MobileCapabilities) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(current) = guard.as_mut() {
            if current.os_version == "unknown" {
                current.os_version = probed.os_version.clone();
            }
            if current.soc_model == "unknown" {
                current.soc_model = probed.soc_model.clone();
            }
        }
    }
}

const MIN_TIMER_INTERVAL: Duration = Duration::from_millis(1);

fn non_zero_interval(period: Duration) -> tokio::time::Interval {
    let mut ticker = tokio::time::interval(period.max(MIN_TIMER_INTERVAL));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker
}

/// Re-reads the device's battery / thermal state every `interval` with `probe` (run on a blocking
/// thread: it reads sysfs and may spawn `pmset` / `dumpsys`) and stores it in `handle`. A probe
/// that finds nothing (`None`) leaves the previous reading alone. Dropping or aborting the
/// returned task stops the polling.
pub fn spawn_mobile_poller(
    handle: MobileTelemetryHandle,
    interval: Duration,
    probe: fn() -> Option<MobileLiveStatus>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = non_zero_interval(interval);
        // The first tick is immediate, but the snapshot was just taken: wait one full period.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if let Ok(Some(status)) = tokio::task::spawn_blocking(probe).await {
                handle.update_polled(status);
            }
        }
    })
}

/// Spawns the background periodic heartbeat sender task with adaptive keepalive support.
pub fn spawn_adaptive_heartbeat_task(
    worker_id: Uuid,
    interval: Duration,
    outbound_tx: mpsc::Sender<WorkerMessage>,
    tracker: Arc<HeartbeatTracker>,
    mobile: Option<MobileTelemetryHandle>,
) -> HeartbeatHandle {
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let tracker_clone = Arc::clone(&tracker);
    let base_interval = interval.max(MIN_TIMER_INTERVAL);

    let join_handle = tokio::spawn(async move {
        let initial_active = tracker_clone.active_tasks.load(Ordering::Relaxed);
        let mut current_interval = mobile
            .as_ref()
            .and_then(|mob| mob.live_status())
            .map(|status| status.recommended_keepalive_interval_or(initial_active, base_interval))
            .unwrap_or(base_interval)
            .max(MIN_TIMER_INTERVAL);
        let mut ticker = non_zero_interval(current_interval);
        // Skip the immediate initial tick so first heartbeat is sent after interval has elapsed
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let now_sec = current_epoch_secs();
                    let active = tracker_clone.active_tasks.load(Ordering::Relaxed);

                    // Dynamically adapt keepalive interval based on network status and active tasks
                    let recommended = mobile
                        .as_ref()
                        .and_then(|mob| mob.live_status())
                        .map(|status| status.recommended_keepalive_interval_or(active, base_interval))
                        .unwrap_or(base_interval)
                        .max(MIN_TIMER_INTERVAL);
                    if recommended != current_interval {
                        current_interval = recommended;
                        ticker = non_zero_interval(current_interval);
                        ticker.tick().await;
                    }

                    // Read current system telemetry from non-blocking background sampler
                    let (cpu_usage_pct, ram_available_mb) = get_system_telemetry();

                    let msg = WorkerMessage::Heartbeat {
                        worker_id,
                        timestamp: now_sec,
                        active_tasks: active,
                        cpu_usage_pct,
                        ram_available_mb,
                    };

                    trace!(
                        worker_id = %worker_id,
                        timestamp = now_sec,
                        active_tasks = active,
                        cpu_usage_pct,
                        ram_available_mb,
                        "Dispatching periodic heartbeat"
                    );

                    match outbound_tx.try_send(msg) {
                        Ok(()) => tracker_clone.record_sent(now_sec),
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            debug!(worker_id = %worker_id, "Control queue full; skipping this heartbeat");
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            debug!(worker_id = %worker_id, "Outbound message channel closed; terminating heartbeat task");
                            break;
                        }
                    }
                }
                _ = tracker_clone.active_notify.notified() => {
                    let active = tracker_clone.active_tasks.load(Ordering::Relaxed);
                    let recommended = mobile
                        .as_ref()
                        .and_then(|mob| mob.live_status())
                        .map(|status| status.recommended_keepalive_interval_or(active, base_interval))
                        .unwrap_or(base_interval)
                        .max(MIN_TIMER_INTERVAL);
                    if recommended < current_interval {
                        current_interval = recommended;
                        ticker = non_zero_interval(current_interval);
                        ticker.tick().await;
                    }
                }
                _ = async {
                    match &mobile {
                        Some(mob) => mob.notify.notified().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let active = tracker_clone.active_tasks.load(Ordering::Relaxed);
                    let recommended = mobile
                        .as_ref()
                        .and_then(|mob| mob.live_status())
                        .map(|status| status.recommended_keepalive_interval_or(active, base_interval))
                        .unwrap_or(base_interval)
                        .max(MIN_TIMER_INTERVAL);
                    if recommended < current_interval {
                        current_interval = recommended;
                        ticker = non_zero_interval(current_interval);
                        ticker.tick().await;
                    }
                }
                _ = &mut stop_rx => {
                    debug!(worker_id = %worker_id, "Heartbeat stop signal received; terminating task");
                    break;
                }
            }
        }
    });

    HeartbeatHandle {
        tracker,
        stop_tx: Some(stop_tx),
        join_handle,
    }
}

/// Spawns the background periodic heartbeat sender task.
pub fn spawn_heartbeat_task(
    worker_id: Uuid,
    interval: Duration,
    outbound_tx: mpsc::Sender<WorkerMessage>,
    tracker: Arc<HeartbeatTracker>,
) -> HeartbeatHandle {
    spawn_adaptive_heartbeat_task(worker_id, interval, outbound_tx, tracker, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_heartbeat_tracker_metrics() {
        let active = Arc::new(AtomicUsize::new(3));
        let tracker = HeartbeatTracker::new(active);

        assert_eq!(tracker.total_sent.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.total_acks.load(Ordering::Relaxed), 0);

        let t1 = 1000;
        tracker.record_sent(t1);
        assert_eq!(tracker.total_sent.load(Ordering::Relaxed), 1);
        assert_eq!(tracker.last_sent_sec.load(Ordering::Relaxed), t1);

        tracker.record_ack(t1, t1 + 1);
        assert_eq!(tracker.total_acks.load(Ordering::Relaxed), 1);
        assert_eq!(tracker.last_latency_ms.load(Ordering::Relaxed), 1000);
    }

    #[tokio::test]
    async fn test_spawn_heartbeat_task_fires_and_stops() {
        let active = Arc::new(AtomicUsize::new(1));
        let tracker = Arc::new(HeartbeatTracker::new(active));
        let (tx, mut rx) = mpsc::channel(16);
        let worker_id = Uuid::new_v4();

        let handle = spawn_heartbeat_task(
            worker_id,
            Duration::from_millis(30),
            tx,
            Arc::clone(&tracker),
        );

        // Receive first heartbeat
        let msg = tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .expect("timeout")
            .expect("some message");

        match msg {
            WorkerMessage::Heartbeat {
                worker_id: wid,
                active_tasks,
                ..
            } => {
                assert_eq!(wid, worker_id);
                assert_eq!(active_tasks, 1);
            }
            other => panic!("Expected Heartbeat message, got {other:?}"),
        }

        handle.stop().await;
    }

    #[tokio::test]
    async fn test_heartbeat_never_blocks_on_a_full_control_queue() {
        let active = Arc::new(AtomicUsize::new(0));
        let tracker = Arc::new(HeartbeatTracker::new(active));
        // Capacity 1 and nobody reading: the writer is stuck in a large frame.
        let (tx, mut rx) = mpsc::channel(1);
        let handle = spawn_heartbeat_task(
            Uuid::new_v4(),
            Duration::from_millis(20),
            tx,
            Arc::clone(&tracker),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Beats that found the queue full were skipped, not queued up behind it.
        assert_eq!(
            tracker.total_sent.load(Ordering::Relaxed),
            1,
            "only the beat that fitted was sent"
        );
        // And the task is still responsive: it stops promptly instead of hanging on a send.
        tokio::time::timeout(Duration::from_secs(1), handle.stop())
            .await
            .expect("heartbeat task must stay stoppable while the queue is full");
        assert!(matches!(rx.try_recv(), Ok(WorkerMessage::Heartbeat { .. })));
        assert!(rx.try_recv().is_err(), "no backlog of stale beats");
    }

    #[tokio::test]
    async fn test_heartbeat_task_ends_when_the_queue_is_closed() {
        let tracker = Arc::new(HeartbeatTracker::new(Arc::new(AtomicUsize::new(0))));
        let (tx, rx) = mpsc::channel(4);
        drop(rx);
        let handle = spawn_heartbeat_task(Uuid::new_v4(), Duration::from_millis(10), tx, tracker);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(handle.join_handle.is_finished());
        handle.stop().await;
    }

    #[test]
    fn test_telemetry_is_seeded_before_the_first_heartbeat_reads_it() {
        // `ensure_telemetry_sampler_started` fills the cache synchronously, so the first reading
        // is the machine's real free memory, never the 8192 MB placeholder for a machine that
        // does not have exactly that much.
        // (0 is legitimate: sysinfo reports no "available" figure on some macOS versions, and the
        // master treats 0 as unknown. What must not appear is a made-up number.)
        let (_, ram_mb) = get_system_telemetry();
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        let total_mb = sys.total_memory() / (1024 * 1024);
        let available_mb = sys.available_memory() / (1024 * 1024);
        assert!(
            ram_mb <= total_mb.max(1),
            "free {ram_mb} MB cannot exceed total {total_mb} MB"
        );
        // The bound above cannot catch the placeholder on a machine with more than 8 GB, so also
        // compare with a fresh reading: the cached one is at most 500 ms old and stays close,
        // while the placeholder is far off unless the machine happens to have about 8 GB free.
        let tolerance_mb = (total_mb / 4).max(1024);
        assert!(
            available_mb == 0 || ram_mb.abs_diff(available_mb) <= tolerance_mb,
            "first reading of {ram_mb} MB free is far from the {available_mb} MB actually free"
        );
    }

    #[tokio::test]
    async fn test_io_clock_counts_received_bytes_and_bulk_write_progress_only() {
        let now = Arc::new(AtomicU64::new(0));
        let clock = IoClock::with_fake_clock(Arc::clone(&now));
        now.store(60_000_000, Ordering::Relaxed);
        let idle = clock.silence();
        assert_eq!(
            idle,
            Duration::from_millis(60),
            "idle connection ages: {idle:?}"
        );

        // Received bytes are life.
        clock.touch_rx();
        assert_eq!(clock.silence(), Duration::ZERO);

        // Bulk upload progress is life too, until it stalls.
        now.store(120_000_000, Ordering::Relaxed);
        assert_eq!(clock.silence(), Duration::from_millis(60));
        clock.touch_bulk_tx();
        assert_eq!(clock.silence(), Duration::ZERO);
        now.store(180_000_000, Ordering::Relaxed);
        assert_eq!(
            clock.silence(),
            Duration::from_millis(60),
            "a stalled upload stops counting"
        );

        // Cover production Instant-based clock aging with a lower-bound check only.
        let real_clock = IoClock::new();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(real_clock.silence() >= Duration::from_millis(10));
    }

    #[tokio::test]
    async fn test_stamped_stream_stamps_reads_and_only_bulk_writes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a, mut b) = tokio::io::duplex(256 * 1024);
        let now = Arc::new(AtomicU64::new(0));
        let clock = IoClock::with_fake_clock(Arc::clone(&now));
        let mut stamped = StampedStream::new(a, Arc::clone(&clock));
        now.store(60_000_000, Ordering::Relaxed);
        assert_eq!(clock.silence(), Duration::from_millis(60));

        // Reading data from the peer is a sign of life.
        b.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        stamped.read_exact(&mut buf).await.unwrap();
        assert_eq!(clock.silence(), Duration::ZERO);

        // A heartbeat-sized write succeeds into a dead peer's buffer too, so it proves nothing...
        now.store(120_000_000, Ordering::Relaxed);
        stamped.write_all(b"pong").await.unwrap();
        assert_eq!(
            clock.silence(),
            Duration::from_millis(60),
            "small writes are not life"
        );

        // ...a bulk write does (the peer is draining a frame).
        stamped
            .write_all(&vec![7u8; BULK_WRITE_BYTES * 2])
            .await
            .unwrap();
        assert_eq!(
            clock.silence(),
            Duration::ZERO,
            "bulk write progress is life"
        );
    }

    #[test]
    fn test_mobile_handle_update_keeps_descriptors_and_creates_when_empty() {
        let handle = MobileTelemetryHandle::default();
        assert!(handle.snapshot().is_none());
        assert!(handle.live_status().is_none());

        // Nothing known yet: an app's first callback creates the entry.
        handle.update(MobileLiveStatus {
            battery_pct: Some(61),
            is_charging: Some(true),
            thermal_throttled: false,
            ..Default::default()
        });
        let first = handle.snapshot().unwrap();
        assert_eq!(first.battery_pct, Some(61));
        assert_eq!(first.os_version, "unknown");

        // Once descriptors are set, updates keep them.
        handle.set(Some(MobileCapabilities {
            os_version: "Android 14".into(),
            soc_model: "Tensor".into(),
            battery_pct: Some(61),
            is_charging: Some(true),
            thermal_throttled: false,
        }));
        let clone = handle.clone();
        clone.update(MobileLiveStatus {
            battery_pct: Some(3),
            is_charging: Some(false),
            thermal_throttled: true,
            ..Default::default()
        });
        let snap = handle.snapshot().unwrap();
        assert_eq!(
            (snap.os_version.as_str(), snap.soc_model.as_str()),
            ("Android 14", "Tensor")
        );
        assert_eq!(
            handle.live_status().unwrap().battery_pct,
            Some(3),
            "clones share state"
        );
        assert!(snap.thermal_throttled);
    }

    fn fake_probe() -> Option<MobileLiveStatus> {
        Some(MobileLiveStatus {
            battery_pct: Some(7),
            is_charging: Some(false),
            thermal_throttled: true,
            ..Default::default()
        })
    }

    fn silent_probe() -> Option<MobileLiveStatus> {
        None
    }

    #[tokio::test]
    async fn test_mobile_poller_refreshes_the_shared_reading() {
        let handle = MobileTelemetryHandle::new(Some(MobileCapabilities {
            os_version: "macOS".into(),
            soc_model: "M2".into(),
            battery_pct: Some(100),
            is_charging: Some(true),
            thermal_throttled: false,
        }));
        let poller = spawn_mobile_poller(handle.clone(), Duration::from_millis(20), fake_probe);
        tokio::time::sleep(Duration::from_millis(300)).await;
        poller.abort();
        let snap = handle.snapshot().unwrap();
        assert_eq!(
            snap.battery_pct,
            Some(7),
            "the startup snapshot must not stay frozen"
        );
        assert_eq!(snap.is_charging, Some(false));
        assert!(snap.thermal_throttled);
        assert_eq!(snap.os_version, "macOS");
    }

    #[tokio::test]
    async fn test_mobile_poller_keeps_the_old_reading_when_the_probe_finds_nothing() {
        let handle = MobileTelemetryHandle::new(Some(MobileCapabilities {
            os_version: "x".into(),
            soc_model: "y".into(),
            battery_pct: Some(42),
            is_charging: None,
            thermal_throttled: false,
        }));
        let poller = spawn_mobile_poller(handle.clone(), Duration::from_millis(10), silent_probe);
        tokio::time::sleep(Duration::from_millis(120)).await;
        poller.abort();
        assert_eq!(handle.snapshot().unwrap().battery_pct, Some(42));
    }

    #[test]
    fn test_decrement_active_tasks_saturating_no_underflow() {
        let active = Arc::new(AtomicUsize::new(0));
        let tracker = HeartbeatTracker::new(active);

        // Decrementing from 0 should stay at 0 and return 0
        assert_eq!(tracker.decrement_active_tasks(), 0);
        assert_eq!(tracker.active_tasks(), 0);

        // Increment to 2, decrement twice to 0, decrement again stays at 0
        tracker.increment_active_tasks();
        tracker.increment_active_tasks();
        assert_eq!(tracker.active_tasks(), 2);
        assert_eq!(tracker.decrement_active_tasks(), 1);
        assert_eq!(tracker.decrement_active_tasks(), 0);
        assert_eq!(tracker.decrement_active_tasks(), 0);
        assert_eq!(tracker.active_tasks(), 0);
    }

    #[tokio::test]
    async fn test_adaptive_heartbeat_keeps_negotiated_interval_for_laptop_and_10s_for_active_wifi()
    {
        let wifi_one_task = MobileLiveStatus {
            network_type: Some("wifi".into()),
            ..Default::default()
        };
        assert_eq!(
            wifi_one_task.recommended_keepalive_interval_or(1, Duration::from_secs(3)),
            Duration::from_secs(10)
        );

        let negotiated = Duration::from_millis(25);
        let laptop_handle = MobileTelemetryHandle::new(Some(MobileCapabilities {
            os_version: "macOS 14.5".into(),
            soc_model: "Apple M2".into(),
            battery_pct: Some(80),
            is_charging: Some(false),
            thermal_throttled: false,
        }));
        assert_eq!(
            laptop_handle
                .live_status()
                .unwrap()
                .recommended_keepalive_interval_or(0, negotiated),
            negotiated
        );

        let active = Arc::new(AtomicUsize::new(0));
        let tracker = Arc::new(HeartbeatTracker::new(active));
        let (tx, mut rx) = mpsc::channel(8);
        let hb = spawn_adaptive_heartbeat_task(
            Uuid::new_v4(),
            negotiated,
            tx,
            Arc::clone(&tracker),
            Some(laptop_handle),
        );

        let first = tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .expect("laptop worker must heartbeat at the negotiated interval, not 60s")
            .expect("heartbeat message");
        assert!(matches!(first, WorkerMessage::Heartbeat { .. }));
        hb.stop().await;
    }

    #[tokio::test]
    async fn test_mobile_poller_does_not_overwrite_externally_fed_handle() {
        let handle = MobileTelemetryHandle::new(Some(MobileCapabilities {
            os_version: "macOS".into(),
            soc_model: "Apple M2".into(),
            battery_pct: Some(90),
            is_charging: Some(true),
            thermal_throttled: false,
        }));
        assert!(!handle.is_externally_fed());

        // External caller feeds explicit mobile telemetry (e.g. JNI callback or test fixture).
        handle.update(MobileLiveStatus {
            battery_pct: Some(64),
            is_charging: Some(false),
            network_type: Some("wifi".into()),
            ..Default::default()
        });
        assert!(handle.is_externally_fed());

        let poller = spawn_mobile_poller(handle.clone(), Duration::from_millis(15), fake_probe);
        tokio::time::sleep(Duration::from_millis(80)).await;
        poller.abort();

        let live = handle.live_status().unwrap();
        assert_eq!(live.battery_pct, Some(64));
        assert_eq!(live.is_charging, Some(false));
        assert_eq!(live.network_type.as_deref(), Some("wifi"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_adaptive_heartbeat_restarts_timer_when_active_tasks_rises_or_telemetry_interval_shortens(
    ) {
        let negotiated = Duration::from_secs(3);
        let handle = MobileTelemetryHandle::new(None);
        handle.update(MobileLiveStatus {
            battery_pct: Some(85),
            is_charging: Some(false),
            network_type: Some("wifi".into()),
            ..Default::default()
        });

        let active = Arc::new(AtomicUsize::new(0));
        let tracker = Arc::new(HeartbeatTracker::new(active));
        let (tx, mut rx) = mpsc::channel(8);
        let hb = spawn_adaptive_heartbeat_task(
            Uuid::new_v4(),
            negotiated,
            tx,
            Arc::clone(&tracker),
            Some(handle.clone()),
        );

        // Give the spawned task a yield to arm its 60 s Wi-Fi idle timer.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(
            rx.try_recv().is_err(),
            "idle Wi-Fi worker must not heartbeat at 5 s"
        );

        // 1. Transition active_tasks 0 -> 1: the timer must immediately restart to 10 s instead
        // of waiting the remaining 55 s of the 60 s Wi-Fi idle tick.
        tracker.increment_active_tasks();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::task::yield_now().await;
        let msg = rx
            .try_recv()
            .expect("heartbeat must fire within 11 s after active_tasks rises from 0 to 1");
        assert!(matches!(
            msg,
            WorkerMessage::Heartbeat {
                active_tasks: 1,
                ..
            }
        ));

        // 2. Return to idle (60 s Wi-Fi) on the next tick, then switch network_type to None:
        // the timer must immediately restart to the 3 s negotiated interval.
        tracker.decrement_active_tasks();
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::task::yield_now().await;
        let idle_msg = rx
            .try_recv()
            .expect("tick at 10 s transitions worker back to 60 s Wi-Fi idle");
        assert!(matches!(
            idle_msg,
            WorkerMessage::Heartbeat {
                active_tasks: 0,
                ..
            }
        ));

        handle.update(MobileLiveStatus {
            battery_pct: Some(85),
            is_charging: Some(false),
            network_type: None,
            ..Default::default()
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        let unknown_net_msg = rx.try_recv().expect(
            "heartbeat must fire within 4 s after network_type switches from wifi (60 s) to None (3 s)",
        );
        assert!(matches!(
            unknown_net_msg,
            WorkerMessage::Heartbeat {
                active_tasks: 0,
                ..
            }
        ));

        hb.stop().await;
    }

    #[test]
    fn test_pwr2_wake_detector_thresholds_and_clock_anomalies() {
        let wall0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mono0 = Instant::now();
        let hb = Duration::from_secs(5);
        let mut detector = WakeDetector::with_initial(wall0, mono0);

        // 1. Normal tick (wall + 5s, mono + 5s): jump = 0 -> None.
        let wall1 = wall0 + Duration::from_secs(5);
        let mono1 = mono0 + Duration::from_secs(5);
        assert_eq!(detector.observe_at(wall1, mono1, hb), None);

        // 2. Small forward NTP drift (wall + 10s, mono + 1s): jump = 9s <= 2*5s -> None.
        let wall2 = wall1 + Duration::from_secs(10);
        let mono2 = mono1 + Duration::from_secs(1);
        assert_eq!(detector.observe_at(wall2, mono2, hb), None);

        // 3. Exact 2x boundary (wall + 11s, mono + 1s): jump = 10s == 2*5s -> None (strictly >).
        let wall3 = wall2 + Duration::from_secs(11);
        let mono3 = mono2 + Duration::from_secs(1);
        assert_eq!(detector.observe_at(wall3, mono3, hb), None);

        // 4. Strictly over 2x boundary (wall + 11.001s, mono + 1s): jump = 10.001s > 10s -> Some.
        let wall4 = wall3 + Duration::from_millis(11_001);
        let mono4 = mono3 + Duration::from_secs(1);
        assert_eq!(
            detector.observe_at(wall4, mono4, hb),
            Some(Duration::from_millis(10_001))
        );

        // 5. Subsequent normal tick after wake -> None (anchor updated on wake).
        let wall5 = wall4 + Duration::from_secs(1);
        let mono5 = mono4 + Duration::from_secs(1);
        assert_eq!(detector.observe_at(wall5, mono5, hb), None);

        // 6. Backward NTP/DST wall jump -> None, and next normal tick stays None.
        let wall6 = wall5 - Duration::from_secs(300);
        let mono6 = mono5 + Duration::from_secs(1);
        assert_eq!(detector.observe_at(wall6, mono6, hb), None);
        assert_eq!(
            detector.observe_at(
                wall6 + Duration::from_secs(1),
                mono6 + Duration::from_secs(1),
                hb
            ),
            None
        );

        // 7. Equal advance on both clocks (Windows QPC across sleep) -> jump = 0 -> None.
        let wall7 = wall6 + Duration::from_secs(1) + Duration::from_secs(300);
        let mono7 = mono6 + Duration::from_secs(1) + Duration::from_secs(300);
        assert_eq!(detector.observe_at(wall7, mono7, hb), None);

        // 8. Adaptive keepalive scaling (60 s interval -> threshold 120 s).
        let wall8 = wall7 + Duration::from_secs(91);
        let mono8 = mono7 + Duration::from_secs(1);
        assert_eq!(
            detector.observe_at(wall8, mono8, Duration::from_secs(60)),
            None
        );
        let wall9 = wall8 + Duration::from_secs(122);
        let mono9 = mono8 + Duration::from_secs(1);
        assert_eq!(
            detector.observe_at(wall9, mono9, Duration::from_secs(60)),
            Some(Duration::from_secs(121))
        );

        // 9. Zero heartbeat interval never false-triggers.
        assert_eq!(
            detector.observe_at(wall9 + Duration::from_secs(30), mono9, Duration::ZERO),
            None
        );
    }

    #[tokio::test]
    async fn bug156_stamped_stream_poll_write_vectored_caps_chunk_size_and_stamps_bulk() {
        use tokio::io::AsyncWriteExt;

        struct RecordingVectoredWriter {
            writes: Vec<usize>,
        }
        impl AsyncWrite for RecordingVectoredWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                self.writes.push(buf.len());
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_write_vectored(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                bufs: &[io::IoSlice<'_>],
            ) -> Poll<io::Result<usize>> {
                let total: usize = bufs.iter().map(|b| b.len()).sum();
                self.writes.push(total);
                Poll::Ready(Ok(total))
            }
            fn is_write_vectored(&self) -> bool {
                true
            }
        }

        let fake_now = Arc::new(AtomicU64::new(5_000_000));
        let clock = IoClock::with_fake_clock(Arc::clone(&fake_now));
        let mut stream = StampedStream::new(
            RecordingVectoredWriter { writes: Vec::new() },
            Arc::clone(&clock),
        );

        // 1. Small vectored write (< BULK_WRITE_BYTES) does not stamp bulk tx.
        let small_a = [1u8; 100];
        let small_b = [2u8; 200];
        let n_small = stream
            .write_vectored(&[io::IoSlice::new(&small_a), io::IoSlice::new(&small_b)])
            .await
            .expect("small vectored write");
        assert_eq!(n_small, 300);
        assert_eq!(clock.last_bulk_tx_nanos.load(Ordering::Relaxed), 0);

        // 2. Large vectored write (3 x 40 KiB = 120 KiB > MAX_BULK_WRITE_CHUNK_BYTES)
        // must be capped to MAX_BULK_WRITE_CHUNK_BYTES (64 KiB) per call and stamp bulk tx.
        let chunk = vec![0xABu8; 40 * 1024];
        let n_big = stream
            .write_vectored(&[
                io::IoSlice::new(&chunk),
                io::IoSlice::new(&chunk),
                io::IoSlice::new(&chunk),
            ])
            .await
            .expect("big vectored write");
        assert_eq!(
            n_big, MAX_BULK_WRITE_CHUNK_BYTES,
            "poll_write_vectored must cap a single write to MAX_BULK_WRITE_CHUNK_BYTES"
        );
        assert_eq!(
            stream.inner.writes.last().copied(),
            Some(MAX_BULK_WRITE_CHUNK_BYTES)
        );
        assert_eq!(clock.last_bulk_tx_nanos.load(Ordering::Relaxed), 5_000_000);
    }

    #[tokio::test]
    async fn bug156_zero_interval_heartbeat_and_mobile_poller_do_not_panic() {
        let active = Arc::new(AtomicUsize::new(0));
        let tracker = Arc::new(HeartbeatTracker::new(active));
        let (tx, mut rx) = mpsc::channel(8);
        let worker_id = Uuid::new_v4();

        let handle = spawn_heartbeat_task(worker_id, Duration::ZERO, tx, Arc::clone(&tracker));
        let msg = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("heartbeat with Duration::ZERO must not panic")
            .expect("channel must remain open");
        assert!(matches!(msg, WorkerMessage::Heartbeat { worker_id: id, .. } if id == worker_id));
        handle.stop().await;

        fn mock_probe() -> Option<MobileLiveStatus> {
            Some(MobileLiveStatus {
                battery_pct: Some(88),
                is_charging: Some(true),
                thermal_throttled: false,
                ..Default::default()
            })
        }
        let mob = MobileTelemetryHandle::new(None);
        let poller = spawn_mobile_poller(mob.clone(), Duration::ZERO, mock_probe);
        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if mob.live_status().and_then(|s| s.battery_pct) == Some(88) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("mobile poller with Duration::ZERO must not panic and must publish probe");
        poller.abort();
        let _ = poller.await;
    }

    #[test]
    fn bug156_heartbeat_tracker_record_ack_and_increment_saturate_without_overflow() {
        let active = Arc::new(AtomicUsize::new(0));
        let tracker = HeartbeatTracker::new(active);

        tracker.record_ack(0, u64::MAX);
        assert_eq!(tracker.last_latency_ms.load(Ordering::Acquire), u64::MAX);

        tracker.set_active_tasks(usize::MAX);
        assert_eq!(tracker.increment_active_tasks(), usize::MAX);
        assert_eq!(tracker.active_tasks(), usize::MAX);
    }
}
