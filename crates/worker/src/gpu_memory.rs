//! Live whole-card free GPU memory tracking for discrete NVIDIA GPUs (`FEAT-9b`, design 0129,
//! updated in protocol 13 by design 0131 D5).
//!
//! While the worker runs on an eligible discrete NVIDIA GPU (without `--vram-mb` override and
//! without unified memory), it polls `nvidia-smi` off the async runtime threads every 15 s and
//! computes:
//!
//! `min(budget_cap_mb, card_free_mb + engine_held_mb)`
//!
//! At startup the initial reading is advertised immediately in `Register`. During an active
//! session, updates are announced only while the worker is idle (`active_task_table` empty) and
//! the effective figure has differed from the last advertised value by strictly more than 1 GiB
//! in the same direction for at least 30 s, rate-limited to at most once per minute. In protocol
//! 13 (design 0131 D5), the worker reports the updated figure in place via
//! `WorkerMessage::GpuMemory { worker_id, free_mb }` on its control lane while staying connected
//! (the design 0129 D3 disconnect/re-register workaround is removed).

use std::sync::Arc;
use std::time::Duration;

use rusty_grid_core::capabilities::{is_nvidia_adapter_name, query_nvidia_smi_memory_csv};
use tracing::warn;

/// How often an idle worker polls `nvidia-smi` for free GPU memory (design 0129 D1).
pub const GPU_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Upper bound on each `nvidia-smi` subprocess invocation (design 0129 D1).
pub const GPU_MEMORY_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Minimum VRAM change (strictly greater than 1 GiB) before drift tracking begins (design 0129 D3).
pub const GPU_MEMORY_CHANGE_THRESHOLD_MB: u64 = 1024;

/// How long a >1 GiB change must persist in the same direction while idle before reporting
/// (design 0129 D3 / design 0131 D5).
pub const GPU_MEMORY_SUSTAIN_DURATION: Duration = Duration::from_secs(30);

/// Minimum interval between consecutive VRAM updates (design 0129 D3 / design 0131 D5).
pub const GPU_MEMORY_MIN_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Consecutive probe failures before live polling is disabled and the start value is kept
/// (design 0129 D1).
pub const GPU_MEMORY_MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// One parsed line from `nvidia-smi --query-gpu=memory.free,memory.total,name --format=csv,noheader,nounits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvidiaSmiGpuReading {
    pub free_mb: u64,
    pub total_mb: u64,
    pub name: String,
}

/// Parses CSV output from `nvidia-smi --query-gpu=memory.free,memory.total,name --format=csv,noheader,nounits`.
///
/// Rejects empty output, `[N/A]` / `[Not Supported]` placeholders, extra/missing columns,
/// malformed trailing lines, `total_mb == 0`, `free_mb > total_mb`, and non-CSV output from an
/// unrelated program.
pub fn parse_nvidia_smi_memory_csv(raw: &str) -> Option<Vec<NvidiaSmiGpuReading>> {
    let mut readings = Vec::new();
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let mut parts = line.split(',');
        let free_str = parts.next()?.trim();
        let total_str = parts.next()?.trim();
        let name = parts.next()?.trim();
        // Reject 4+ column CSV or malformed lines with extra commas.
        if parts.next().is_some() {
            return None;
        }
        if free_str.is_empty()
            || total_str.is_empty()
            || name.is_empty()
            || name.starts_with('[')
            || !free_str.bytes().all(|b| b.is_ascii_digit())
            || !total_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let free_mb = free_str.parse::<u64>().ok()?;
        let total_mb = total_str.parse::<u64>().ok()?;
        if total_mb == 0 || free_mb > total_mb {
            return None;
        }
        readings.push(NvidiaSmiGpuReading {
            free_mb,
            total_mb,
            name: name.to_string(),
        });
    }
    (!readings.is_empty()).then_some(readings)
}

fn normalize_gpu_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn strip_nvidia_prefix(norm: &str) -> &str {
    norm.strip_prefix("nvidia ").unwrap_or(norm).trim()
}

fn names_roughly_compatible(card_name: &str, adapter_name: &str) -> bool {
    let card_norm = normalize_gpu_name(card_name);
    let adapter_norm = normalize_gpu_name(adapter_name);
    if card_norm.is_empty() || adapter_norm.is_empty() {
        return false;
    }
    let card_core = strip_nvidia_prefix(&card_norm);
    let adapter_core = strip_nvidia_prefix(&adapter_norm);
    if card_core.is_empty() || adapter_core.is_empty() {
        return false;
    }
    card_core == adapter_core
        || adapter_core.contains(card_core)
        || card_core.contains(adapter_core)
}

/// Selects the reading matching `adapter_name` from parsed `nvidia-smi` rows (design 0129 D1).
///
/// - Single-card output: accepted when the card name identifies an NVIDIA GPU or matches
///   `adapter_name` (rejecting unrelated 3-column output from a wrong program).
/// - Multi-card output: requires a unique match against `adapter_name` (exact normalized match
///   first, then vendor-stripped substring match). Identical cards or zero matches return `None`
///   so the caller changes nothing.
pub fn select_nvidia_card_reading<'a>(
    readings: &'a [NvidiaSmiGpuReading],
    adapter_name: Option<&str>,
) -> Option<&'a NvidiaSmiGpuReading> {
    match readings {
        [] => None,
        [only] => {
            if is_nvidia_adapter_name(&only.name)
                || adapter_name.is_some_and(|adapter| names_roughly_compatible(&only.name, adapter))
            {
                Some(only)
            } else {
                None
            }
        }
        many => {
            let adapter = adapter_name?;
            let adapter_norm = normalize_gpu_name(adapter);
            if adapter_norm.is_empty() {
                return None;
            }
            let exact: Vec<&NvidiaSmiGpuReading> = many
                .iter()
                .filter(|r| normalize_gpu_name(&r.name) == adapter_norm)
                .collect();
            if exact.len() == 1 {
                return Some(exact[0]);
            }
            if exact.len() > 1 {
                return None;
            }
            let fuzzy: Vec<&NvidiaSmiGpuReading> = many
                .iter()
                .filter(|r| names_roughly_compatible(&r.name, adapter))
                .collect();
            (fuzzy.len() == 1).then(|| fuzzy[0])
        }
    }
}

/// Computes the advertised effective GPU memory in MiB (design 0129 D2):
/// `min(budget_cap_mb, card_free_mb + engine_held_mb)`.
pub fn compute_effective_vram_mb(
    budget_cap_mb: u64,
    card_free_mb: u64,
    engine_held_mb: u64,
) -> u64 {
    budget_cap_mb.min(card_free_mb.saturating_add(engine_held_mb))
}

/// A single live GPU free-memory sample from the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFreeMemorySample {
    /// Whole-card free memory reported by the GPU driver (`memory.free`) in MiB.
    pub card_free_mb: u64,
    /// Whole-card total memory reported by the GPU driver (`memory.total`) in MiB.
    pub card_total_mb: u64,
    /// Memory currently allocated by this worker's own GPU engine in MiB.
    pub engine_held_mb: u64,
}

/// Result of one host GPU free-memory probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuFreeMemoryProbeOutcome {
    /// A valid reading uniquely mapped to this worker's GPU.
    Reading(GpuFreeMemorySample),
    /// Multiple NVIDIA GPUs were reported and could not be uniquely matched by adapter name.
    Ambiguous,
    /// The probe failed (tool missing, timeout, non-zero exit, or unparseable output).
    Failed,
}

/// Blocking host probe for live free GPU memory (always run via `spawn_blocking`).
pub trait GpuFreeMemoryProbe: Send + Sync {
    fn probe_free_memory(&self) -> GpuFreeMemoryProbeOutcome;
}

/// Production NVIDIA probe using a full system path to `nvidia-smi` plus live wgpu/DXGI
/// `current_allocated_mb` (design 0129 D1/D2).
pub struct SystemNvidiaSmiProbe {
    adapter_name: Option<String>,
    timeout: Duration,
}

impl SystemNvidiaSmiProbe {
    pub fn new(adapter_name: Option<String>) -> Self {
        Self {
            adapter_name,
            timeout: GPU_MEMORY_PROBE_TIMEOUT,
        }
    }
}

impl GpuFreeMemoryProbe for SystemNvidiaSmiProbe {
    fn probe_free_memory(&self) -> GpuFreeMemoryProbeOutcome {
        let Some(raw) = query_nvidia_smi_memory_csv(self.timeout) else {
            return GpuFreeMemoryProbeOutcome::Failed;
        };
        let Some(readings) = parse_nvidia_smi_memory_csv(&raw) else {
            return GpuFreeMemoryProbeOutcome::Failed;
        };
        match select_nvidia_card_reading(&readings, self.adapter_name.as_deref()) {
            Some(reading) => {
                let engine_held_mb =
                    crate::gpu::probe_live_gpu_memory().map_or(0, |m| m.current_allocated_mb);
                GpuFreeMemoryProbeOutcome::Reading(GpuFreeMemorySample {
                    card_free_mb: reading.free_mb,
                    card_total_mb: reading.total_mb,
                    engine_held_mb,
                })
            }
            None if readings.len() > 1 => GpuFreeMemoryProbeOutcome::Ambiguous,
            None => GpuFreeMemoryProbeOutcome::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriftDirection {
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DriftState {
    direction: DriftDirection,
    since: tokio::time::Instant,
}

/// Action returned by [`GpuMemoryTracker::observe_idle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuMemoryDecision {
    /// Advertised VRAM stays unchanged.
    NoChange,
    /// Send `WorkerMessage::GpuMemory` with the updated effective VRAM figure on the live session.
    Report { old_mb: u64, new_mb: u64 },
    /// Probe failed `max_consecutive_failures` times in a row; stop polling and keep `kept_mb`.
    DisabledAfterFailures { failures: u32, kept_mb: Option<u64> },
}

/// Stateful hysteresis and rate-limit controller for live GPU free-memory updates (design 0129
/// D1-D4, design 0131 D5).
#[derive(Debug, Clone)]
pub struct GpuMemoryTracker {
    budget_cap_mb: Option<u64>,
    reported_vram_mb: Option<u64>,
    threshold_mb: u64,
    sustain_duration: Duration,
    min_report_interval: Duration,
    max_consecutive_failures: u32,
    consecutive_failures: u32,
    disabled: bool,
    ambiguous_seen: bool,
    ambiguous_logged: bool,
    drift: Option<DriftState>,
    last_report: Option<tokio::time::Instant>,
    prev_drift: Option<DriftState>,
    prev_last_report: Option<tokio::time::Instant>,
}

impl GpuMemoryTracker {
    pub fn new(budget_cap_mb: Option<u64>) -> Self {
        Self::with_policy(
            budget_cap_mb,
            GPU_MEMORY_CHANGE_THRESHOLD_MB,
            GPU_MEMORY_SUSTAIN_DURATION,
            GPU_MEMORY_MIN_REPORT_INTERVAL,
            GPU_MEMORY_MAX_CONSECUTIVE_FAILURES,
        )
    }

    pub fn with_policy(
        budget_cap_mb: Option<u64>,
        threshold_mb: u64,
        sustain_duration: Duration,
        min_report_interval: Duration,
        max_consecutive_failures: u32,
    ) -> Self {
        Self {
            budget_cap_mb,
            reported_vram_mb: budget_cap_mb,
            threshold_mb,
            sustain_duration,
            min_report_interval,
            max_consecutive_failures: max_consecutive_failures.max(1),
            consecutive_failures: 0,
            disabled: false,
            ambiguous_seen: false,
            ambiguous_logged: false,
            drift: None,
            last_report: None,
            prev_drift: None,
            prev_last_report: None,
        }
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub fn reported_vram_mb(&self) -> Option<u64> {
        self.reported_vram_mb
    }

    /// Returns true once after an ambiguous multi-card reading is observed so callers log once.
    pub fn take_ambiguous_warning_needed(&mut self) -> bool {
        if self.ambiguous_seen && !self.ambiguous_logged {
            self.ambiguous_logged = true;
            true
        } else {
            false
        }
    }

    fn effective_for(&self, sample: GpuFreeMemorySample) -> u64 {
        let cap = self.budget_cap_mb.unwrap_or(sample.card_total_mb);
        compute_effective_vram_mb(cap, sample.card_free_mb, sample.engine_held_mb)
    }

    /// Applies the initial startup reading before the first `Register` (design 0129 D3:
    /// "At start the first figure is told as it is").
    pub fn apply_initial_sample(&mut self, outcome: GpuFreeMemoryProbeOutcome) -> Option<u64> {
        if self.disabled {
            return None;
        }
        match outcome {
            GpuFreeMemoryProbeOutcome::Reading(sample) => {
                self.consecutive_failures = 0;
                let effective = self.effective_for(sample);
                self.reported_vram_mb = Some(effective);
                self.drift = None;
                Some(effective)
            }
            GpuFreeMemoryProbeOutcome::Ambiguous => {
                self.ambiguous_seen = true;
                self.drift = None;
                None
            }
            GpuFreeMemoryProbeOutcome::Failed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= self.max_consecutive_failures {
                    self.disabled = true;
                }
                self.drift = None;
                None
            }
        }
    }

    /// Called when the worker is executing one or more tasks (design 0129 D4):
    /// clears any in-progress drift timer and suppresses reporting.
    pub fn on_busy(&mut self) {
        self.drift = None;
    }

    /// Reverts the state updates made when [`Self::observe_idle`] returned
    /// [`GpuMemoryDecision::Report`] after a non-terminal enqueue failure (e.g. control channel
    /// `TrySendError::Full`). Restores `reported_vram_mb`, the sustained drift start instant, and
    /// `last_report` so the very next idle poll (15 s later) retries sending without waiting for
    /// another full sustain or rate-limit window.
    pub fn revert_unsent_report(&mut self, old_mb: u64) {
        self.reported_vram_mb = Some(old_mb);
        self.drift = self.prev_drift.take();
        self.last_report = self.prev_last_report.take();
    }

    /// Evaluates one probe outcome collected while the worker is idle (design 0129 D1-D3).
    pub fn observe_idle(
        &mut self,
        now: tokio::time::Instant,
        outcome: GpuFreeMemoryProbeOutcome,
    ) -> GpuMemoryDecision {
        if self.disabled {
            return GpuMemoryDecision::NoChange;
        }
        match outcome {
            GpuFreeMemoryProbeOutcome::Failed => {
                self.drift = None;
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= self.max_consecutive_failures {
                    self.disabled = true;
                    return GpuMemoryDecision::DisabledAfterFailures {
                        failures: self.consecutive_failures,
                        kept_mb: self.reported_vram_mb,
                    };
                }
                GpuMemoryDecision::NoChange
            }
            GpuFreeMemoryProbeOutcome::Ambiguous => {
                self.ambiguous_seen = true;
                self.drift = None;
                GpuMemoryDecision::NoChange
            }
            GpuFreeMemoryProbeOutcome::Reading(sample) => {
                self.consecutive_failures = 0;
                let effective = self.effective_for(sample);
                let Some(reported) = self.reported_vram_mb else {
                    self.reported_vram_mb = Some(effective);
                    self.drift = None;
                    return GpuMemoryDecision::NoChange;
                };
                let delta = effective.abs_diff(reported);
                if delta <= self.threshold_mb {
                    self.drift = None;
                    return GpuMemoryDecision::NoChange;
                }
                let direction = if effective > reported {
                    DriftDirection::Up
                } else {
                    DriftDirection::Down
                };
                let since = match self.drift {
                    Some(prev) if prev.direction == direction => prev.since,
                    _ => {
                        self.drift = Some(DriftState {
                            direction,
                            since: now,
                        });
                        now
                    }
                };
                if now.saturating_duration_since(since) < self.sustain_duration {
                    return GpuMemoryDecision::NoChange;
                }
                if self.last_report.is_some_and(|last| {
                    now.saturating_duration_since(last) < self.min_report_interval
                }) {
                    return GpuMemoryDecision::NoChange;
                }
                self.prev_drift = self.drift;
                self.prev_last_report = self.last_report;
                self.reported_vram_mb = Some(effective);
                self.drift = None;
                self.last_report = Some(now);
                GpuMemoryDecision::Report {
                    old_mb: reported,
                    new_mb: effective,
                }
            }
        }
    }
}

/// Worker-owned monitor pairing a [`GpuFreeMemoryProbe`] with [`GpuMemoryTracker`].
pub struct GpuMemoryMonitor {
    probe: Arc<dyn GpuFreeMemoryProbe>,
    tracker: GpuMemoryTracker,
    poll_interval: Duration,
}

impl GpuMemoryMonitor {
    /// Creates the default production NVIDIA monitor for a discrete GPU adapter.
    pub fn new_nvidia(adapter_name: String, budget_cap_mb: Option<u64>) -> Self {
        Self {
            probe: Arc::new(SystemNvidiaSmiProbe::new(Some(adapter_name))),
            tracker: GpuMemoryTracker::new(budget_cap_mb),
            poll_interval: GPU_MEMORY_POLL_INTERVAL,
        }
    }

    /// Creates a monitor with a custom probe and policy timings (for deterministic tests).
    pub fn with_probe(
        probe: Arc<dyn GpuFreeMemoryProbe>,
        budget_cap_mb: Option<u64>,
        poll_interval: Duration,
        sustain_duration: Duration,
        min_report_interval: Duration,
    ) -> Self {
        Self {
            probe,
            tracker: GpuMemoryTracker::with_policy(
                budget_cap_mb,
                GPU_MEMORY_CHANGE_THRESHOLD_MB,
                sustain_duration,
                min_report_interval,
                GPU_MEMORY_MAX_CONSECUTIVE_FAILURES,
            ),
            poll_interval: poll_interval.max(Duration::from_millis(1)),
        }
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn is_disabled(&self) -> bool {
        self.tracker.is_disabled()
    }

    pub fn probe_arc(&self) -> Arc<dyn GpuFreeMemoryProbe> {
        Arc::clone(&self.probe)
    }

    pub fn apply_initial_sample(&mut self, outcome: GpuFreeMemoryProbeOutcome) -> Option<u64> {
        self.tracker.apply_initial_sample(outcome)
    }

    pub fn on_busy(&mut self) {
        self.tracker.on_busy();
    }

    pub fn observe_idle(
        &mut self,
        now: tokio::time::Instant,
        outcome: GpuFreeMemoryProbeOutcome,
    ) -> GpuMemoryDecision {
        self.tracker.observe_idle(now, outcome)
    }

    pub fn revert_unsent_report(&mut self, old_mb: u64) {
        self.tracker.revert_unsent_report(old_mb);
    }

    pub fn reported_vram_mb(&self) -> Option<u64> {
        self.tracker.reported_vram_mb()
    }

    pub fn take_ambiguous_warning_needed(&mut self) -> bool {
        self.tracker.take_ambiguous_warning_needed()
    }
}

/// Applies one idle GPU free-memory poll result against the active session's control channel.
///
/// Updates `capabilities.vram_mb` only after `control_tx.try_send` succeeds (or when the channel
/// is already closed so the upcoming `Register` carries the new figure). When `control_tx` is
/// full, reverts `monitor` back to `old_mb` and leaves `capabilities.vram_mb` unchanged so the
/// next 15 s poll retries immediately instead of staying silent for hours.
pub(crate) fn apply_idle_gpu_memory_poll(
    monitor: &mut GpuMemoryMonitor,
    capabilities: &mut rusty_grid_core::WorkerCapabilities,
    worker_id: uuid::Uuid,
    negotiated_gpu_memory: bool,
    now: tokio::time::Instant,
    outcome: GpuFreeMemoryProbeOutcome,
    control_tx: &tokio::sync::mpsc::Sender<rusty_grid_core::WorkerMessage>,
) {
    match monitor.observe_idle(now, outcome) {
        GpuMemoryDecision::NoChange => {
            if monitor.take_ambiguous_warning_needed() {
                warn!(
                    worker_id = %worker_id,
                    "Multiple NVIDIA GPUs detected and adapter name did not uniquely match one; keeping initial VRAM figure"
                );
            }
        }
        GpuMemoryDecision::DisabledAfterFailures { failures, kept_mb } => {
            warn!(
                worker_id = %worker_id,
                consecutive_failures = failures,
                kept_vram_mb = kept_mb,
                "Live GPU free-memory probe failed repeatedly; stopping live VRAM polling and keeping start value"
            );
        }
        GpuMemoryDecision::Report { old_mb, new_mb } => {
            if !negotiated_gpu_memory {
                capabilities.vram_mb = Some(new_mb);
                return;
            }
            let msg = rusty_grid_core::WorkerMessage::GpuMemory {
                worker_id,
                free_mb: new_mb,
            };
            match control_tx.try_send(msg) {
                Ok(()) => {
                    capabilities.vram_mb = Some(new_mb);
                    tracing::info!(
                        worker_id = %worker_id,
                        old_vram_mb = old_mb,
                        new_vram_mb = new_mb,
                        "Idle GPU free memory changed by more than 1 GiB for 30 s; sent GpuMemory update"
                    );
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    monitor.revert_unsent_report(old_mb);
                    warn!(
                        worker_id = %worker_id,
                        old_vram_mb = old_mb,
                        new_vram_mb = new_mb,
                        "Control channel full; deferred GpuMemory update until next idle poll"
                    );
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    // Channel closed means the session is ending; the next Register carries `new_mb`.
                    capabilities.vram_mb = Some(new_mb);
                    warn!(
                        worker_id = %worker_id,
                        old_vram_mb = old_mb,
                        new_vram_mb = new_mb,
                        "Control channel closed while sending GpuMemory; next Register will carry updated VRAM"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn reading(free_mb: u64, engine_held_mb: u64) -> GpuFreeMemoryProbeOutcome {
        GpuFreeMemoryProbeOutcome::Reading(GpuFreeMemorySample {
            card_free_mb: free_mb,
            card_total_mb: 16_303,
            engine_held_mb,
        })
    }

    // ---- D1 parser and card selection ---------------------------------------------------

    #[test]
    fn parse_nvidia_smi_csv_one_card_and_two_cards() {
        let one = "14613, 16303, NVIDIA GeForce RTX 5060 Ti\n";
        let rows = parse_nvidia_smi_memory_csv(one).expect("one card");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].free_mb, 14_613);
        assert_eq!(rows[0].total_mb, 16_303);
        assert_eq!(rows[0].name, "NVIDIA GeForce RTX 5060 Ti");
        assert_eq!(
            select_nvidia_card_reading(&rows, Some("NVIDIA GeForce RTX 5060 Ti")),
            Some(&rows[0])
        );

        let two = "\
6120, 12288, NVIDIA GeForce RTX 3060\r\n\
14613, 16303, NVIDIA GeForce RTX 5060 Ti\r\n";
        let rows = parse_nvidia_smi_memory_csv(two).expect("two cards");
        assert_eq!(rows.len(), 2);
        // Matches second line by adapter name.
        assert_eq!(
            select_nvidia_card_reading(&rows, Some("NVIDIA GeForce RTX 5060 Ti")),
            Some(&rows[1])
        );
        // Matches first line even without leading "NVIDIA ".
        assert_eq!(
            select_nvidia_card_reading(&rows, Some("GeForce RTX 3060")),
            Some(&rows[0])
        );
        // Unknown adapter or missing adapter name on multi-card host -> change nothing.
        assert_eq!(
            select_nvidia_card_reading(&rows, Some("NVIDIA GeForce RTX 4090")),
            None
        );
        assert_eq!(select_nvidia_card_reading(&rows, None), None);

        // Two identical cards -> ambiguous -> change nothing.
        let identical = "\
6000, 16303, NVIDIA GeForce RTX 5060 Ti\n\
14000, 16303, NVIDIA GeForce RTX 5060 Ti\n";
        let rows = parse_nvidia_smi_memory_csv(identical).expect("two identical cards");
        assert_eq!(
            select_nvidia_card_reading(&rows, Some("NVIDIA GeForce RTX 5060 Ti")),
            None
        );
    }

    #[test]
    fn parse_nvidia_smi_csv_rejects_na_empty_malformed_second_line_and_wrong_program() {
        // [N/A] and driver placeholders
        for bad in [
            "[N/A], 16303, NVIDIA GeForce RTX 5060 Ti\n",
            "14613, [N/A], NVIDIA GeForce RTX 5060 Ti\n",
            "[Not Supported], [Not Supported], NVIDIA GeForce RTX 5060 Ti\n",
            "14613, 16303, [Insufficient Permissions]\n",
            // Empty / whitespace output
            "",
            "   \n\t\r\n",
            // Malformed second line (driver warning / trailing error)
            "14613, 16303, NVIDIA GeForce RTX 5060 Ti\nFailed to initialize NVML: Driver/library version mismatch\n",
            "14613, 16303, NVIDIA GeForce RTX 5060 Ti\n12000, [N/A], NVIDIA GeForce RTX 3060\n",
            // Wrong program / banner / units / invalid numbers
            "NVIDIA-SMI 572.16 Driver Version: 572.16 CUDA Version: 12.8\n",
            "usage: some-other-tool --query-gpu\n",
            "14613 MiB, 16303 MiB, NVIDIA GeForce RTX 5060 Ti\n",
            "+14613, 16303, NVIDIA GeForce RTX 5060 Ti\n",
            "17000, 16303, NVIDIA GeForce RTX 5060 Ti\n",
            "0, 0, NVIDIA GeForce RTX 5060 Ti\n",
            "100, 200, NVIDIA GeForce RTX 5060 Ti, extra-col\n",
        ] {
            assert!(
                parse_nvidia_smi_memory_csv(bad).is_none(),
                "expected rejection for input: {bad:?}"
            );
        }

        // Wrong program that happens to print 3 CSV fields with non-GPU text
        let wrong_three_col =
            parse_nvidia_smi_memory_csv("100, 200, total\n").expect("syntactically 3 fields");
        assert_eq!(
            select_nvidia_card_reading(&wrong_three_col, Some("NVIDIA GeForce RTX 5060 Ti")),
            None,
            "3-column output from a wrong program must not match an NVIDIA GPU"
        );
    }

    #[test]
    fn effective_vram_formula_d2_caps_at_budget_and_adds_engine_held() {
        // Other program holds 8 GiB: free=6400, engine=199 -> 6599 (< budget 15083)
        assert_eq!(compute_effective_vram_mb(15_083, 6_400, 199), 6_599);
        // Idle card with high free memory: capped at budget_cap_mb
        assert_eq!(compute_effective_vram_mb(15_083, 15_500, 199), 15_083);
        // Overflow-safe saturating add
        assert_eq!(compute_effective_vram_mb(15_083, u64::MAX, 199), 15_083);
    }

    // ---- D3/D4 hysteresis, idle-only, rate-limit, anti-oscillation, 3-failure stop -----

    #[tokio::test(start_paused = true)]
    async fn d3_requires_over_1_gib_sustained_for_30s_while_idle() {
        let mut tracker = GpuMemoryTracker::new(Some(15_083));
        assert_eq!(
            tracker.apply_initial_sample(reading(15_000, 199)),
            Some(15_083)
        );

        // Exactly 1024 MiB drop is NOT strictly > 1 GiB -> never triggers.
        let t0 = tokio::time::Instant::now();
        assert_eq!(
            tracker.observe_idle(t0, reading(15_083 - 1024, 0)),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(45)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), reading(15_083 - 1024, 0)),
            GpuMemoryDecision::NoChange
        );

        // 1025 MiB drop (> 1 GiB) starts drift, waits until 30 s sustained.
        let drop_sample = reading(15_083 - 1025, 0);
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), drop_sample),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(15)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), drop_sample),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(14)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), drop_sample),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), drop_sample),
            GpuMemoryDecision::Report {
                old_mb: 15_083,
                new_mb: 15_083 - 1025,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn d4_busy_resets_drift_and_blocks_reporting() {
        let mut tracker = GpuMemoryTracker::new(Some(15_083));
        assert_eq!(
            tracker.apply_initial_sample(reading(15_000, 199)),
            Some(15_083)
        );

        let low = reading(6_000, 200);
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), low),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(20)).await;
        // Task runs -> drift timer resets.
        tracker.on_busy();
        tokio::time::advance(Duration::from_secs(15)).await;
        // Idle again: must wait a fresh 30 s, not the old 20 s + 15 s.
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), low),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(29)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), low),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), low),
            GpuMemoryDecision::Report {
                old_mb: 15_083,
                new_mb: 6_200,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn d3_rate_limits_to_once_per_minute_and_prevents_oscillation_loops() {
        let mut tracker = GpuMemoryTracker::new(Some(15_083));
        assert_eq!(
            tracker.apply_initial_sample(reading(15_000, 199)),
            Some(15_083)
        );

        // First sustained drop -> report at t=30s.
        let low = reading(6_000, 200);
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), low),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), low),
            GpuMemoryDecision::Report {
                old_mb: 15_083,
                new_mb: 6_200,
            }
        );

        // Immediately jumps back up and sustains 30s -> still within 60s cooldown at +45s.
        tokio::time::advance(Duration::from_secs(15)).await;
        let high = reading(15_000, 200);
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), high),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(30)).await; // 45s since last report
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), high),
            GpuMemoryDecision::NoChange
        );
        tokio::time::advance(Duration::from_secs(15)).await; // 60s since last report
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), high),
            GpuMemoryDecision::Report {
                old_mb: 6_200,
                new_mb: 15_083,
            }
        );

        // Rapid oscillation every 15s (above/below threshold or flipping direction) must never
        // trigger endless re-registration.
        tokio::time::advance(Duration::from_secs(60)).await;
        for _ in 0..10 {
            assert_eq!(
                tracker.observe_idle(tokio::time::Instant::now(), reading(12_000, 0)),
                GpuMemoryDecision::NoChange
            );
            tokio::time::advance(Duration::from_secs(15)).await;
            assert_eq!(
                tracker.observe_idle(tokio::time::Instant::now(), reading(14_800, 200)),
                GpuMemoryDecision::NoChange
            );
            tokio::time::advance(Duration::from_secs(15)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn d1_three_consecutive_failures_disable_and_keep_start_value() {
        let mut tracker = GpuMemoryTracker::new(Some(15_083));
        assert!(!tracker.is_disabled());
        assert_eq!(
            tracker.observe_idle(
                tokio::time::Instant::now(),
                GpuFreeMemoryProbeOutcome::Failed
            ),
            GpuMemoryDecision::NoChange
        );
        // One success resets consecutive failure count.
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), reading(14_800, 200)),
            GpuMemoryDecision::NoChange
        );
        // Three failures in a row disable further polling and keep the start value.
        assert_eq!(
            tracker.observe_idle(
                tokio::time::Instant::now(),
                GpuFreeMemoryProbeOutcome::Failed
            ),
            GpuMemoryDecision::NoChange
        );
        assert_eq!(
            tracker.observe_idle(
                tokio::time::Instant::now(),
                GpuFreeMemoryProbeOutcome::Failed
            ),
            GpuMemoryDecision::NoChange
        );
        assert_eq!(
            tracker.observe_idle(
                tokio::time::Instant::now(),
                GpuFreeMemoryProbeOutcome::Failed
            ),
            GpuMemoryDecision::DisabledAfterFailures {
                failures: 3,
                kept_mb: Some(15_083),
            }
        );
        assert!(tracker.is_disabled());
        assert_eq!(tracker.reported_vram_mb(), Some(15_083));
        // Further observations are ignored once disabled.
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(
            tracker.observe_idle(tokio::time::Instant::now(), reading(2_000, 0)),
            GpuMemoryDecision::NoChange
        );
    }

    // ---- End-to-end with MasterServer and fake free-VRAM source -------------------------

    struct AtomicFakeGpuProbe {
        card_free_mb: AtomicU64,
        card_total_mb: u64,
        engine_held_mb: u64,
    }

    impl AtomicFakeGpuProbe {
        fn new(card_free_mb: u64, card_total_mb: u64, engine_held_mb: u64) -> Self {
            Self {
                card_free_mb: AtomicU64::new(card_free_mb),
                card_total_mb,
                engine_held_mb,
            }
        }

        fn set_free_mb(&self, free_mb: u64) {
            self.card_free_mb.store(free_mb, Ordering::Release);
        }
    }

    impl GpuFreeMemoryProbe for AtomicFakeGpuProbe {
        fn probe_free_memory(&self) -> GpuFreeMemoryProbeOutcome {
            GpuFreeMemoryProbeOutcome::Reading(GpuFreeMemorySample {
                card_free_mb: self.card_free_mb.load(Ordering::Acquire),
                card_total_mb: self.card_total_mb,
                engine_held_mb: self.engine_held_mb,
            })
        }
    }

    #[tokio::test]
    async fn e2e_task_waits_when_free_vram_low_then_starts_after_memory_freed_without_failover() {
        use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};
        use rusty_grid_master::queue::TaskState;
        use rusty_grid_master::reaper::ReaperConfig;
        use rusty_grid_master::registry::WorkerStatus;
        use rusty_grid_master::scheduler::SchedulerConfig;
        use rusty_grid_master::server::{MasterServer, ServerConfig};

        let master = MasterServer::spawn_with_config(
            ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(5),
            SchedulerConfig::default().without_host_cpu_backpressure(),
            ReaperConfig::default(),
        )
        .await
        .expect("spawn master");

        let fake_probe = Arc::new(AtomicFakeGpuProbe::new(6_000, 16_303, 200));
        let monitor = GpuMemoryMonitor::with_probe(
            Arc::clone(&fake_probe) as Arc<dyn GpuFreeMemoryProbe>,
            Some(15_083),
            Duration::from_millis(20),
            Duration::from_millis(40),
            Duration::from_millis(60),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let base_worker = crate::WorkerClient::new(
            crate::WorkerConfig::new(master.server_addr().to_string())
                .with_name("e2e-gpu-mem-worker")
                .with_cores(2)
                .with_sandbox_base_dir(dir.path())
                .with_redirection_portal(false)
                .with_no_battery(true)
                .with_no_gpu(true)
                .with_no_blender(true)
                .with_no_cuda(true)
                .with_os_power_monitor(false)
                .with_os_keep_awake(false)
                .with_fake_runner(crate::sim::FakeRunnerConfig {
                    execution_delay: Duration::from_millis(10),
                    ..Default::default()
                }),
        );
        let mut caps = base_worker.capabilities().clone();
        caps.has_gpu = true;
        caps.is_simulated_gpu = false;
        caps.gpu_device_name = Some("NVIDIA GeForce RTX 5060 Ti".to_string());
        caps.vram_mb = Some(15_083);
        let mut worker = base_worker
            .with_capabilities(caps)
            .with_gpu_memory_monitor(monitor);
        let worker_id = worker.worker_id();

        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let worker_handle = tokio::spawn(async move { worker.run(stop_rx).await });

        // Wait for initial registration with the low free figure (6000 + 200 = 6200 MiB) and
        // record `initial_session_id` to prove P13-E updates VRAM without reconnecting.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let initial_session_id = loop {
            if let Ok(workers) = master.list_workers().await {
                if let Some(w) = workers
                    .iter()
                    .find(|w| w.worker_id == worker_id && w.status == WorkerStatus::Connected)
                {
                    assert_eq!(w.capabilities.vram_mb, Some(6_200));
                    assert_eq!(w.usable_vram_mb(), Some(6_200));
                    break w.session_id;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "worker did not register with initial free VRAM"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        };

        // Submit a task asking for 12000 MiB VRAM (> 6200 MiB currently free).
        let mut req = TaskRequirements::generic(1, 30);
        req.gpu_required = true;
        req.vram_mb = Some(12_000);
        let big_task = Task::new(
            TaskSpec::BuiltinTest {
                test_name: "vram-wait".into(),
                iterations: 1,
                duration_ms: 5,
                should_fail: false,
                require_gpu: true,
            },
            req,
        );
        let big_task_id = master.submit_task(big_task).await.expect("submit big task");

        // Run a small 0-VRAM task on the same worker to prove the scheduler is active and
        // actively skipping `big_task` due to low free VRAM rather than stalled.
        let probe_task = Task::new(
            TaskSpec::BuiltinTest {
                test_name: "cpu-probe".into(),
                iterations: 1,
                duration_ms: 5,
                should_fail: false,
                require_gpu: false,
            },
            TaskRequirements::generic(1, 30),
        );
        let probe_task_id = master
            .submit_task(probe_task)
            .await
            .expect("submit cpu probe task");
        let probe_res = master
            .wait_task(probe_task_id, Some(Duration::from_secs(10)))
            .await
            .expect("cpu probe task finished");
        assert_eq!(probe_res.exit_code, 0);

        let info_while_low = master
            .get_task_info(big_task_id)
            .await
            .expect("task info while low");
        assert_eq!(
            info_while_low.state,
            TaskState::Queued,
            "12000 MiB task must wait in queue while worker has only 6200 MiB free"
        );

        // External program releases 8 GiB -> free VRAM jumps to 14800 (+200 engine = 15000).
        fake_probe.set_free_mb(14_800);

        // Task must now start and finish on the same worker without failovers or lost tasks.
        let big_res = master
            .wait_task(big_task_id, Some(Duration::from_secs(10)))
            .await
            .expect("big VRAM task should complete once free VRAM rises");
        assert_eq!(big_res.exit_code, 0);
        assert_eq!(big_res.worker_id, worker_id);

        let big_info = master
            .get_task_info(big_task_id)
            .await
            .expect("final task info");
        assert_eq!(
            big_info.failover_count, 0,
            "in-place GpuMemory update must not cause failover"
        );
        assert_eq!(big_info.retry_count, 0);
        assert_eq!(big_info.evacuation_count, 0);

        let workers = master.list_workers().await.expect("list workers after");
        let updated = workers
            .iter()
            .find(|w| w.worker_id == worker_id)
            .expect("worker still registered under same id");
        assert_eq!(
            updated.session_id, initial_session_id,
            "P13-E GpuMemory update must keep the exact same session_id without reconnecting"
        );
        assert_eq!(updated.capabilities.vram_mb, Some(15_000));
        assert_eq!(updated.usable_vram_mb(), Some(15_000));

        // External program re-allocates 8 GiB while worker is idle -> VRAM drops back on the same session.
        fake_probe.set_free_mb(5_500);
        let drop_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let workers = master
                .list_workers()
                .await
                .expect("list workers after drop");
            let w = workers
                .iter()
                .find(|w| w.worker_id == worker_id)
                .expect("worker still registered");
            assert_eq!(
                w.session_id, initial_session_id,
                "downward GpuMemory update must also keep the same session_id"
            );
            if w.capabilities.vram_mb == Some(5_700) {
                assert_eq!(w.usable_vram_mb(), Some(5_700));
                break;
            }
            assert!(
                tokio::time::Instant::now() < drop_deadline,
                "master did not reflect downward GpuMemory update (got {:?})",
                w.capabilities.vram_mb
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let _ = stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), worker_handle).await;
        let _ = master.shutdown();
    }

    #[tokio::test]
    async fn e2e_fail_unfulfillable_tasks_fails_task_above_current_free_vram() {
        use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};
        use rusty_grid_master::queue::TaskState;
        use rusty_grid_master::reaper::ReaperConfig;
        use rusty_grid_master::registry::WorkerStatus;
        use rusty_grid_master::scheduler::SchedulerConfig;
        use rusty_grid_master::server::{MasterServer, ServerConfig};

        let mut sched = SchedulerConfig::default().without_host_cpu_backpressure();
        sched.fail_unfulfillable_tasks = true;
        let master = MasterServer::spawn_with_config(
            ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(5),
            sched,
            ReaperConfig::default(),
        )
        .await
        .expect("spawn master");

        let fake_probe = Arc::new(AtomicFakeGpuProbe::new(6_000, 16_303, 200));
        let monitor = GpuMemoryMonitor::with_probe(
            Arc::clone(&fake_probe) as Arc<dyn GpuFreeMemoryProbe>,
            Some(15_083),
            Duration::from_millis(20),
            Duration::from_millis(40),
            Duration::from_millis(60),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let base_worker = crate::WorkerClient::new(
            crate::WorkerConfig::new(master.server_addr().to_string())
                .with_name("e2e-gpu-unfulfillable")
                .with_cores(2)
                .with_sandbox_base_dir(dir.path())
                .with_redirection_portal(false)
                .with_no_battery(true)
                .with_no_gpu(true)
                .with_no_blender(true)
                .with_no_cuda(true)
                .with_os_power_monitor(false)
                .with_os_keep_awake(false)
                .with_fake_runner(crate::sim::FakeRunnerConfig::default()),
        );
        let mut caps = base_worker.capabilities().clone();
        caps.has_gpu = true;
        caps.is_simulated_gpu = false;
        caps.gpu_device_name = Some("NVIDIA GeForce RTX 5060 Ti".to_string());
        caps.vram_mb = Some(15_083);
        let mut worker = base_worker
            .with_capabilities(caps)
            .with_gpu_memory_monitor(monitor);
        let worker_id = worker.worker_id();

        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let worker_handle = tokio::spawn(async move { worker.run(stop_rx).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(workers) = master.list_workers().await {
                if workers
                    .iter()
                    .any(|w| w.worker_id == worker_id && w.status == WorkerStatus::Connected)
                {
                    break;
                }
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let mut req = TaskRequirements::generic(1, 30);
        req.gpu_required = true;
        req.vram_mb = Some(12_000);
        let task = Task::new(
            TaskSpec::BuiltinTest {
                test_name: "vram-unfulfillable".into(),
                iterations: 1,
                duration_ms: 5,
                should_fail: false,
                require_gpu: true,
            },
            req,
        );
        let task_id = master.submit_task(task).await.expect("submit task");
        let res = master
            .wait_task(task_id, Some(Duration::from_secs(10)))
            .await
            .expect("task should fail immediately with --fail-unfulfillable-tasks");
        assert_ne!(res.exit_code, 0);
        let info = master.get_task_info(task_id).await.expect("task info");
        assert_eq!(info.state, TaskState::Failed);

        let _ = stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), worker_handle).await;
        let _ = master.shutdown();
    }

    #[tokio::test]
    async fn e2e_running_task_suppresses_reregister_and_completes_without_failover() {
        use rusty_grid_core::task::{Task, TaskRequirements, TaskSpec};
        use rusty_grid_master::reaper::ReaperConfig;
        use rusty_grid_master::registry::WorkerStatus;
        use rusty_grid_master::scheduler::SchedulerConfig;
        use rusty_grid_master::server::{MasterServer, ServerConfig};

        let master = MasterServer::spawn_with_config(
            ServerConfig::new("127.0.0.1:0".parse().unwrap()).with_heartbeat_interval(5),
            SchedulerConfig::default().without_host_cpu_backpressure(),
            ReaperConfig::default(),
        )
        .await
        .expect("spawn master");

        let fake_probe = Arc::new(AtomicFakeGpuProbe::new(14_800, 16_303, 200));
        let monitor = GpuMemoryMonitor::with_probe(
            Arc::clone(&fake_probe) as Arc<dyn GpuFreeMemoryProbe>,
            Some(15_083),
            Duration::from_millis(15),
            Duration::from_millis(30),
            Duration::from_millis(60),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let base_worker = crate::WorkerClient::new(
            crate::WorkerConfig::new(master.server_addr().to_string())
                .with_name("e2e-gpu-busy-worker")
                .with_cores(2)
                .with_sandbox_base_dir(dir.path())
                .with_redirection_portal(false)
                .with_no_battery(true)
                .with_no_gpu(true)
                .with_no_blender(true)
                .with_no_cuda(true)
                .with_os_power_monitor(false)
                .with_os_keep_awake(false)
                .with_fake_runner(crate::sim::FakeRunnerConfig {
                    execution_delay: Duration::from_millis(250),
                    ..Default::default()
                }),
        );
        let mut caps = base_worker.capabilities().clone();
        caps.has_gpu = true;
        caps.is_simulated_gpu = false;
        caps.gpu_device_name = Some("NVIDIA GeForce RTX 5060 Ti".to_string());
        caps.vram_mb = Some(15_083);
        let mut worker = base_worker
            .with_capabilities(caps)
            .with_gpu_memory_monitor(monitor);
        let worker_id = worker.worker_id();
        let active_tasks = worker.active_tasks_counter();

        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let worker_handle = tokio::spawn(async move { worker.run(stop_rx).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(workers) = master.list_workers().await {
                if workers
                    .iter()
                    .any(|w| w.worker_id == worker_id && w.status == WorkerStatus::Connected)
                {
                    break;
                }
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let mut req = TaskRequirements::generic(1, 30);
        req.gpu_required = true;
        req.vram_mb = Some(8_000);
        let task = Task::new(
            TaskSpec::BuiltinTest {
                test_name: "busy-vram".into(),
                iterations: 1,
                duration_ms: 10,
                should_fail: false,
                require_gpu: true,
            },
            req,
        );
        let task_id = master.submit_task(task).await.expect("submit busy task");

        // Wait until the worker is actively running the task, then drop free VRAM by 8 GiB
        // (simulating the task's own VRAM allocation).
        let start_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while active_tasks.load(Ordering::Acquire) == 0 {
            assert!(tokio::time::Instant::now() < start_deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fake_probe.set_free_mb(6_000);

        let res = master
            .wait_task(task_id, Some(Duration::from_secs(10)))
            .await
            .expect("running task must complete without interruption");
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.worker_id, worker_id);

        let info = master.get_task_info(task_id).await.expect("task info");
        assert_eq!(info.failover_count, 0);
        assert_eq!(info.evacuation_count, 0);
        assert_eq!(info.retry_count, 0);

        let _ = stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), worker_handle).await;
        let _ = master.shutdown();
    }

    #[test]
    fn full_control_channel_reverts_tracker_and_retries_on_next_poll() {
        let probe = Arc::new(AtomicFakeGpuProbe::new(15_000, 16_384, 0));
        let mut monitor = GpuMemoryMonitor::with_probe(
            probe,
            Some(15_000),
            Duration::from_secs(15),
            Duration::from_secs(30),
            Duration::from_secs(60),
        );
        let mut caps = rusty_grid_core::WorkerCapabilities::new(
            "rtx-full-q",
            4,
            16_384,
            true,
            false,
            Some("RTX".into()),
        )
        .with_vram_mb(Some(15_000));
        let wid = uuid::Uuid::new_v4();
        let t0 = tokio::time::Instant::now();
        let low = GpuFreeMemoryProbeOutcome::Reading(GpuFreeMemorySample {
            card_free_mb: 6_000,
            card_total_mb: 16_384,
            engine_held_mb: 0,
        });

        // Fill a 1-slot control channel so `try_send` returns `TrySendError::Full`.
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel(1);
        ctrl_tx
            .try_send(rusty_grid_core::WorkerMessage::Heartbeat {
                worker_id: wid,
                timestamp: 1,
                active_tasks: 0,
                cpu_usage_pct: 0.0,
                ram_available_mb: 8_192,
            })
            .expect("fill 1-slot control channel");

        // Start drift at t0, sustain 30 s at t0 + 30 s: send fails with Full.
        apply_idle_gpu_memory_poll(&mut monitor, &mut caps, wid, true, t0, low, &ctrl_tx);
        apply_idle_gpu_memory_poll(
            &mut monitor,
            &mut caps,
            wid,
            true,
            t0 + Duration::from_secs(30),
            low,
            &ctrl_tx,
        );
        assert_eq!(
            monitor.reported_vram_mb(),
            Some(15_000),
            "tracker must revert to old VRAM on Full"
        );
        assert_eq!(
            caps.vram_mb,
            Some(15_000),
            "capabilities.vram_mb must stay at old VRAM on Full"
        );

        // Drain the queued heartbeat; the very next 15 s poll must retry immediately and succeed.
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(rusty_grid_core::WorkerMessage::Heartbeat { .. })
        ));
        apply_idle_gpu_memory_poll(
            &mut monitor,
            &mut caps,
            wid,
            true,
            t0 + Duration::from_secs(45),
            low,
            &ctrl_tx,
        );
        assert_eq!(monitor.reported_vram_mb(), Some(6_000));
        assert_eq!(caps.vram_mb, Some(6_000));
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(rusty_grid_core::WorkerMessage::GpuMemory {
                worker_id,
                free_mb: 6_000,
            }) if worker_id == wid
        ));

        // When the control channel is closed, capabilities still updates so next Register carries it.
        drop(ctrl_rx);
        let recovered = GpuFreeMemoryProbeOutcome::Reading(GpuFreeMemorySample {
            card_free_mb: 14_500,
            card_total_mb: 16_384,
            engine_held_mb: 0,
        });
        apply_idle_gpu_memory_poll(
            &mut monitor,
            &mut caps,
            wid,
            true,
            t0 + Duration::from_secs(120),
            recovered,
            &ctrl_tx,
        );
        apply_idle_gpu_memory_poll(
            &mut monitor,
            &mut caps,
            wid,
            true,
            t0 + Duration::from_secs(150),
            recovered,
            &ctrl_tx,
        );
        assert_eq!(monitor.reported_vram_mb(), Some(14_500));
        assert_eq!(caps.vram_mb, Some(14_500));
    }
}
