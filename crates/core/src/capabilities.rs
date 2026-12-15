//! Worker hardware capability models, auto-detection, and requirement matching.

use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::task::TaskRequirements;

/// Battery status tier for mobile load-shedding and concurrency limiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BatteryTier {
    Normal = 0,
    Low = 1,
    SubLow = 2,
    Critical = 3,
}

impl BatteryTier {
    pub fn from_readings(pct: Option<u8>, is_charging: Option<bool>) -> Self {
        MobileLiveStatus::compute_battery_tier(pct, is_charging)
    }
}

/// Thermal status tier for mobile load-shedding and hardware protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ThermalTier {
    Normal = 0,
    Warm = 1,
    Hot = 2,
    Critical = 3,
}

impl ThermalTier {
    pub fn from_temp_c(temp: Option<f32>, thermal_throttled: bool) -> Self {
        MobileLiveStatus::compute_thermal_tier(temp, thermal_throttled)
    }
}

/// Mobile-specific hardware and environmental telemetry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileCapabilities {
    /// Operating system version and API level (e.g. "Android 14 (API 34)", "macOS 14.5").
    pub os_version: String,
    /// System-on-Chip descriptor (e.g. "Snapdragon 8 Gen 2", "Apple M2 Max").
    pub soc_model: String,
    /// Battery charge percentage (0-100), or `None` if no battery could be read.
    #[serde(default)]
    pub battery_pct: Option<u8>,
    /// Whether the device is actively drawing external power / charging.
    #[serde(default)]
    pub is_charging: Option<bool>,
    /// Whether the device is currently experiencing CPU/GPU thermal throttling.
    #[serde(default)]
    pub thermal_throttled: bool,
}

impl Default for MobileCapabilities {
    fn default() -> Self {
        Self {
            os_version: "unknown".into(),
            soc_model: "unknown".into(),
            battery_pct: None,
            is_charging: None,
            thermal_throttled: false,
        }
    }
}

impl MobileCapabilities {
    /// Returns a copy with the fast-changing readings replaced by `status`; the OS version and SoC
    /// descriptor, which never change while the process runs, are kept.
    pub fn with_live_status(&self, status: MobileLiveStatus) -> Self {
        Self {
            os_version: self.os_version.clone(),
            soc_model: self.soc_model.clone(),
            battery_pct: status.battery_pct,
            is_charging: status.is_charging,
            thermal_throttled: status.thermal_throttled,
        }
    }

    /// The fast-changing readings of this snapshot.
    pub fn live_status(&self) -> MobileLiveStatus {
        MobileLiveStatus {
            battery_pct: self.battery_pct,
            is_charging: self.is_charging,
            thermal_throttled: self.thermal_throttled,
            battery_temperature: None,
            network_type: None,
            battery_tier: None,
            thermal_tier: None,
        }
    }
}

/// The part of [`MobileCapabilities`] that changes while a worker runs: what has to be re-read
/// (or pushed by the platform, e.g. Android's `BatteryManager`) to keep scheduling decisions fresh.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MobileLiveStatus {
    /// Battery charge percentage (0-100), or `None` if no battery could be read.
    pub battery_pct: Option<u8>,
    /// Whether the device is drawing external power, `None` when unknown.
    pub is_charging: Option<bool>,
    /// Whether the device is currently thermally throttled.
    pub thermal_throttled: bool,
    /// Battery temperature in degrees Celsius (from HAL/sysfs).
    pub battery_temperature: Option<f32>,
    /// Network connection type (e.g., "wifi", "cellular", "ethernet").
    pub network_type: Option<String>,
    /// Computed battery status tier.
    pub battery_tier: Option<BatteryTier>,
    /// Computed thermal status tier.
    pub thermal_tier: Option<ThermalTier>,
}

impl PartialEq for MobileLiveStatus {
    fn eq(&self, other: &Self) -> bool {
        self.battery_pct == other.battery_pct
            && self.is_charging == other.is_charging
            && self.thermal_throttled == other.thermal_throttled
            && match (self.battery_temperature, other.battery_temperature) {
                (Some(a), Some(b)) => a.to_bits() == b.to_bits(),
                (None, None) => true,
                _ => false,
            }
            && self.network_type == other.network_type
            && self.battery_tier == other.battery_tier
            && self.thermal_tier == other.thermal_tier
    }
}

impl Eq for MobileLiveStatus {}

impl MobileLiveStatus {
    /// Computes the battery tier based on state of charge and charging status.
    pub fn compute_battery_tier(pct: Option<u8>, is_charging: Option<bool>) -> BatteryTier {
        if is_charging.unwrap_or(false) {
            return BatteryTier::Normal;
        }
        match pct {
            Some(p) if p >= 50 => BatteryTier::Normal,
            Some(p) if p >= 30 => BatteryTier::Low,
            Some(p) if p >= 15 => BatteryTier::SubLow,
            Some(_) => BatteryTier::Critical,
            None => BatteryTier::Normal,
        }
    }

    /// Computes the thermal tier based on battery/chassis temperature and OS throttle flag.
    pub fn compute_thermal_tier(temp: Option<f32>, thermal_throttled: bool) -> ThermalTier {
        if let Some(t) = temp {
            if t > 42.0 {
                ThermalTier::Critical
            } else if t > 40.0 {
                ThermalTier::Hot
            } else if t > 37.0 || thermal_throttled {
                ThermalTier::Warm
            } else {
                ThermalTier::Normal
            }
        } else if thermal_throttled {
            ThermalTier::Warm
        } else {
            ThermalTier::Normal
        }
    }

    /// Derives effective concurrency capacity: C_eff = min(C_bat, C_therm).
    pub fn effective_concurrency(&self, max_cores: usize) -> usize {
        let bat = self
            .battery_tier
            .unwrap_or_else(|| Self::compute_battery_tier(self.battery_pct, self.is_charging));
        let therm = self.thermal_tier.unwrap_or_else(|| {
            Self::compute_thermal_tier(self.battery_temperature, self.thermal_throttled)
        });

        calculate_effective_concurrency(max_cores, bat, therm)
    }

    /// Calculates the RRC-aware heartbeat interval when a mobile network type is known.
    ///
    /// Returns `None` when `network_type` is absent or unknown (for example on a battery-powered
    /// laptop), signalling that the caller should keep the master-negotiated heartbeat interval.
    pub fn adaptive_keepalive_interval(&self, active_tasks: usize) -> Option<Duration> {
        let net = self.network_type.as_deref()?.trim();
        if net.is_empty() || net.eq_ignore_ascii_case("unknown") || net.eq_ignore_ascii_case("none")
        {
            return None;
        }
        Some(calculate_keepalive_interval(net, active_tasks))
    }

    /// Returns the RRC-aware keepalive interval when `network_type` is known, or `negotiated`
    /// when `network_type` is unknown (such as on a laptop).
    pub fn recommended_keepalive_interval_or(
        &self,
        active_tasks: usize,
        negotiated: Duration,
    ) -> Duration {
        self.adaptive_keepalive_interval(active_tasks)
            .unwrap_or(negotiated)
    }

    /// Calculates RRC-aware heartbeat interval in seconds.
    pub fn recommended_keepalive_interval(&self, active_tasks: usize) -> Duration {
        if active_tasks > 0 {
            return Duration::from_secs(10);
        }
        match self.adaptive_keepalive_interval(active_tasks) {
            Some(interval) => interval,
            None => Duration::from_secs(60),
        }
    }
}

/// Derives effective concurrency capacity: C_eff = min(C_bat, C_therm).
pub fn calculate_effective_concurrency(
    max_cores: usize,
    bat: BatteryTier,
    therm: ThermalTier,
) -> usize {
    if max_cores == 0 {
        return 0;
    }
    let c_bat = match bat {
        BatteryTier::Normal => max_cores,
        BatteryTier::Low => (max_cores / 2).max(1),
        BatteryTier::SubLow => 1,
        BatteryTier::Critical => 0,
    };
    let c_therm = match therm {
        ThermalTier::Normal => max_cores,
        ThermalTier::Warm => (max_cores / 2).max(1),
        ThermalTier::Hot => 1,
        ThermalTier::Critical => 0,
    };
    c_bat.min(c_therm)
}

/// Helper function to check task eligibility under battery and thermal tiers.
pub fn is_task_eligible(
    spec: &crate::task::TaskSpec,
    bat: BatteryTier,
    therm: ThermalTier,
    is_charging: bool,
) -> bool {
    let eff = calculate_effective_concurrency(8, bat, therm);
    if eff == 0 {
        return false;
    }
    let is_heavy = matches!(
        spec,
        crate::task::TaskSpec::RustCompilation { .. } | crate::task::TaskSpec::GpuCompute { .. }
    );
    match bat {
        BatteryTier::Critical => return false,
        BatteryTier::SubLow | BatteryTier::Low => {
            if is_heavy {
                return false;
            }
        }
        BatteryTier::Normal => {}
    }
    match therm {
        ThermalTier::Critical => return false,
        ThermalTier::Hot => {
            if is_heavy {
                return false;
            }
        }
        ThermalTier::Warm => {
            if is_heavy && !is_charging {
                return false;
            }
        }
        ThermalTier::Normal => {}
    }
    true
}

/// Calculates RRC-aware heartbeat interval in seconds.
pub fn calculate_keepalive_interval(network_type: &str, active_tasks: usize) -> Duration {
    if active_tasks > 0 {
        return Duration::from_secs(10);
    }
    let n = network_type.to_ascii_lowercase();
    let is_wifi = n.contains("wifi") || n.contains("wi-fi") || n.contains("wlan");
    let has_5g_token = !is_wifi
        && n.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|token| token == "5g" || token == "5gnr");
    let is_cellular = n.contains("cellular")
        || n.contains("mobile")
        || n.contains("lte")
        || has_5g_token
        || n.contains("4g")
        || n.contains("3g")
        || n.contains("cgnat");

    if is_cellular {
        Duration::from_secs(25)
    } else {
        Duration::from_secs(60)
    }
}

/// Hardware capability override inputs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareOverrides {
    pub name: Option<String>,
    pub cores: Option<usize>,
    pub ram_mb: Option<u64>,
    pub gpu: Option<bool>,
    pub no_gpu: bool,
    pub simulate_gpu: bool,
    pub gpu_name: Option<String>,
    // --- 3D and Compute Overrides (Milestone 1) ---
    pub blender: Option<bool>,
    pub no_blender: bool,
    pub blender_path: Option<String>,
    pub blender_version: Option<String>,
    pub vram_mb: Option<u64>,
    pub cuda: Option<bool>,
    pub no_cuda: bool,
    /// Disables host battery and mobile capability probing (`pmset`, `/sys/class/power_supply`, `dumpsys`).
    pub no_battery: bool,
}

/// Represents the hardware resources and computational capabilities of a Worker node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCapabilities {
    /// Human-readable identifier or hostname for the worker.
    pub name: String,
    /// Number of available CPU cores for execution.
    pub cpu_cores: usize,
    /// Total system RAM in Megabytes (MB).
    pub ram_mb: u64,
    /// Whether a physical hardware GPU is available.
    pub has_gpu: bool,
    /// Whether the worker is configured to simulate GPU compute workloads.
    pub is_simulated_gpu: bool,
    /// Human-readable model or descriptor of the GPU.
    pub gpu_device_name: Option<String>,
    /// Optional categorization or affinity tags.
    pub tags: Vec<String>,
    /// Optional mobile capabilities (populated automatically on Android, iOS, or battery-powered devices).
    pub mobile: Option<MobileCapabilities>,
    // --- 3D & Hardware Acceleration Telemetry (Milestone 1) ---
    /// Whether the host has Blender installed and available for headless auto-rigging.
    pub has_blender: bool,
    /// Discovered or reported Blender version (e.g. "Blender 4.5.4 LTS").
    pub blender_version: Option<String>,
    /// Dedicated Video RAM in Megabytes (MB), if GPU is present.
    pub vram_mb: Option<u64>,
    /// Whether the host supports NVIDIA CUDA execution.
    pub has_cuda: bool,
}

#[derive(Serialize, Deserialize)]
struct HumanWorkerCapabilities {
    pub name: String,
    pub cpu_cores: usize,
    pub ram_mb: u64,
    pub has_gpu: bool,
    pub is_simulated_gpu: bool,
    pub gpu_device_name: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile: Option<MobileCapabilities>,
    #[serde(default)]
    pub has_blender: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blender_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_mb: Option<u64>,
    #[serde(default)]
    pub has_cuda: bool,
}

#[derive(Serialize, Deserialize)]
struct BinaryWorkerCapabilities {
    pub name: String,
    pub cpu_cores: usize,
    pub ram_mb: u64,
    pub has_gpu: bool,
    pub is_simulated_gpu: bool,
    pub gpu_device_name: Option<String>,
    pub tags: Vec<String>,
    pub mobile: Option<MobileCapabilities>,
    #[serde(default)]
    pub has_blender: bool,
    pub blender_version: Option<String>,
    pub vram_mb: Option<u64>,
    #[serde(default)]
    pub has_cuda: bool,
}

impl From<WorkerCapabilities> for HumanWorkerCapabilities {
    fn from(w: WorkerCapabilities) -> Self {
        Self {
            name: w.name,
            cpu_cores: w.cpu_cores,
            ram_mb: w.ram_mb,
            has_gpu: w.has_gpu,
            is_simulated_gpu: w.is_simulated_gpu,
            gpu_device_name: w.gpu_device_name,
            tags: w.tags,
            mobile: w.mobile,
            has_blender: w.has_blender,
            blender_version: w.blender_version,
            vram_mb: w.vram_mb,
            has_cuda: w.has_cuda,
        }
    }
}

impl From<HumanWorkerCapabilities> for WorkerCapabilities {
    fn from(h: HumanWorkerCapabilities) -> Self {
        Self {
            name: h.name,
            cpu_cores: h.cpu_cores,
            ram_mb: h.ram_mb,
            has_gpu: h.has_gpu,
            is_simulated_gpu: h.is_simulated_gpu,
            gpu_device_name: h.gpu_device_name,
            tags: h.tags,
            mobile: h.mobile,
            has_blender: h.has_blender,
            blender_version: h.blender_version,
            vram_mb: h.vram_mb,
            has_cuda: h.has_cuda,
        }
    }
}

impl From<WorkerCapabilities> for BinaryWorkerCapabilities {
    fn from(w: WorkerCapabilities) -> Self {
        Self {
            name: w.name,
            cpu_cores: w.cpu_cores,
            ram_mb: w.ram_mb,
            has_gpu: w.has_gpu,
            is_simulated_gpu: w.is_simulated_gpu,
            gpu_device_name: w.gpu_device_name,
            tags: w.tags,
            mobile: w.mobile,
            has_blender: w.has_blender,
            blender_version: w.blender_version,
            vram_mb: w.vram_mb,
            has_cuda: w.has_cuda,
        }
    }
}

impl From<BinaryWorkerCapabilities> for WorkerCapabilities {
    fn from(b: BinaryWorkerCapabilities) -> Self {
        Self {
            name: b.name,
            cpu_cores: b.cpu_cores,
            ram_mb: b.ram_mb,
            has_gpu: b.has_gpu,
            is_simulated_gpu: b.is_simulated_gpu,
            gpu_device_name: b.gpu_device_name,
            tags: b.tags,
            mobile: b.mobile,
            has_blender: b.has_blender,
            blender_version: b.blender_version,
            vram_mb: b.vram_mb,
            has_cuda: b.has_cuda,
        }
    }
}

impl Serialize for WorkerCapabilities {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            HumanWorkerCapabilities::from(self.clone()).serialize(serializer)
        } else {
            BinaryWorkerCapabilities::from(self.clone()).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for WorkerCapabilities {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            HumanWorkerCapabilities::deserialize(deserializer).map(Into::into)
        } else {
            BinaryWorkerCapabilities::deserialize(deserializer).map(Into::into)
        }
    }
}

impl Default for WorkerCapabilities {
    fn default() -> Self {
        Self {
            name: "default-worker".to_string(),
            cpu_cores: 1,
            ram_mb: 1024,
            has_gpu: false,
            is_simulated_gpu: false,
            gpu_device_name: None,
            tags: Vec::new(),
            mobile: None,
            has_blender: false,
            blender_version: None,
            vram_mb: None,
            has_cuda: false,
        }
    }
}

impl WorkerCapabilities {
    /// Creates an explicit WorkerCapabilities instance.
    /// Preserves exact 6-parameter signature for 100% backward compatibility.
    pub fn new(
        name: impl Into<String>,
        cpu_cores: usize,
        ram_mb: u64,
        has_gpu: bool,
        is_simulated_gpu: bool,
        gpu_device_name: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            cpu_cores,
            ram_mb,
            has_gpu,
            is_simulated_gpu,
            gpu_device_name,
            tags: Vec::new(),
            mobile: None,
            has_blender: false,
            blender_version: None,
            vram_mb: None,
            has_cuda: false,
        }
    }

    /// Builder method to attach tags.
    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    /// Builder method to attach mobile capabilities.
    pub fn with_mobile(mut self, mobile: Option<MobileCapabilities>) -> Self {
        self.mobile = mobile;
        self
    }

    /// Builder method to attach Blender capability and version.
    pub fn with_blender(mut self, has_blender: bool, version: Option<String>) -> Self {
        self.has_blender = has_blender;
        self.blender_version = version;
        self
    }

    /// Builder method to attach VRAM in MB.
    pub fn with_vram_mb(mut self, vram_mb: Option<u64>) -> Self {
        self.vram_mb = vram_mb;
        self
    }

    /// Builder method to attach CUDA capability.
    pub fn with_cuda(mut self, has_cuda: bool) -> Self {
        self.has_cuda = has_cuda;
        self
    }

    /// Builder method to attach comprehensive 3D capabilities.
    pub fn with_3d_capabilities(
        mut self,
        has_blender: bool,
        blender_version: Option<String>,
        vram_mb: Option<u64>,
        has_cuda: bool,
    ) -> Self {
        self.has_blender = has_blender;
        self.blender_version = blender_version;
        self.vram_mb = vram_mb;
        self.has_cuda = has_cuda;
        self
    }

    /// Automatically detects host system capabilities, applying hardware overrides.
    pub fn detect_with_overrides(overrides: HardwareOverrides) -> Self {
        let name = overrides.name.unwrap_or_else(detect_worker_name);

        let cpu_cores = match overrides.cores {
            Some(c) if c > 0 => c,
            _ => std::thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(1),
        };

        let ram_mb = match overrides.ram_mb {
            Some(r) if r > 0 => r,
            _ => detect_system_ram_mb(),
        };

        let (has_gpu, is_simulated_gpu, gpu_device_name) = if overrides.no_gpu {
            (false, false, None)
        } else if overrides.simulate_gpu {
            (
                true,
                true,
                Some(
                    overrides
                        .gpu_name
                        .unwrap_or_else(|| "Simulated Virtual GPU (Matrix Engine)".to_string()),
                ),
            )
        } else if overrides.gpu == Some(true) {
            (
                true,
                false,
                Some(
                    overrides
                        .gpu_name
                        .unwrap_or_else(|| "Physical GPU (Manual Override)".to_string()),
                ),
            )
        } else {
            let (has, sim, dev) = detect_physical_gpu();
            if has {
                (has, sim, overrides.gpu_name.or(dev))
            } else {
                (false, false, None)
            }
        };

        // --- Blender Detection & Overrides ---
        let (has_blender, blender_version) = if overrides.no_blender {
            (false, None)
        } else if overrides.blender == Some(true) {
            let ver = overrides
                .blender_version
                .or_else(|| probe_blender_version_from_path(overrides.blender_path.as_deref()))
                .or_else(|| Some("Blender (Manual Override)".to_string()));
            (true, ver)
        } else if overrides.blender == Some(false) {
            (false, None)
        } else {
            let env_no_blender = std::env::var("RUSTY_GRID_NO_BLENDER")
                .or_else(|_| std::env::var("OXIDE_SWARM_NO_BLENDER"))
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);

            if env_no_blender {
                (false, None)
            } else {
                detect_blender(overrides.blender_path.as_deref())
            }
        };

        let probe_physical_gpu = has_gpu && !is_simulated_gpu;

        // --- VRAM Detection & Overrides ---
        let vram_mb = if overrides.no_gpu {
            None
        } else if let Some(vram) = overrides.vram_mb {
            Some(vram)
        } else if let Ok(vram_str) =
            std::env::var("RUSTY_GRID_VRAM_MB").or_else(|_| std::env::var("OXIDE_SWARM_VRAM_MB"))
        {
            vram_str.trim().parse::<u64>().ok()
        } else if probe_physical_gpu {
            detect_gpu_vram_mb()
        } else {
            None
        };

        // --- CUDA Detection & Overrides ---
        let has_cuda = if overrides.no_gpu || overrides.no_cuda {
            false
        } else if let Some(c) = overrides.cuda {
            c
        } else if let Ok(val) =
            std::env::var("RUSTY_GRID_CUDA").or_else(|_| std::env::var("OXIDE_SWARM_CUDA"))
        {
            val == "1" || val.eq_ignore_ascii_case("true")
        } else if let Ok(val) =
            std::env::var("RUSTY_GRID_NO_CUDA").or_else(|_| std::env::var("OXIDE_SWARM_NO_CUDA"))
        {
            if val == "1" || val.eq_ignore_ascii_case("true") {
                false
            } else {
                detect_cuda_support(probe_physical_gpu)
            }
        } else if probe_physical_gpu {
            detect_cuda_support(probe_physical_gpu)
        } else {
            false
        };

        let mobile = if overrides.no_battery {
            None
        } else {
            detect_mobile_capabilities()
        };

        Self {
            name,
            cpu_cores,
            ram_mb,
            has_gpu,
            is_simulated_gpu,
            gpu_device_name,
            tags: detect_host_tools(),
            mobile,
            has_blender,
            blender_version,
            vram_mb,
            has_cuda,
        }
    }

    /// Automatically detects host system capabilities, applying optional CLI overrides.
    pub fn detect(
        name_override: Option<String>,
        cores_override: Option<usize>,
        simulate_gpu: bool,
    ) -> Self {
        Self::detect_with_overrides(HardwareOverrides {
            name: name_override,
            cores: cores_override,
            simulate_gpu,
            ..Default::default()
        })
    }

    /// Returns true if this worker has GPU compute capabilities (either physical or simulated).
    #[inline]
    pub fn can_execute_gpu(&self) -> bool {
        self.has_gpu || self.is_simulated_gpu
    }

    /// Evaluates whether this worker satisfies the requirements of a given task.
    pub fn satisfies(&self, requirements: &TaskRequirements) -> bool {
        let req_vram = requirements.effective_vram_mb();
        // 1. Strict GPU constraint (Requirement R3, AC4; positive vram_mb also implies GPU)
        if requirements.requires_gpu_or_vram() && !self.can_execute_gpu() {
            return false;
        }

        // 2. CPU Core constraint
        if requirements.cpu_cores > 0 && self.cpu_cores < requirements.cpu_cores {
            return false;
        }

        // 3. RAM constraint
        if requirements.ram_mb > 0 && self.ram_mb < requirements.ram_mb {
            return false;
        }

        // 4. VRAM constraint (Q56 / design 0068): omitted or zero vram_mb matches any GPU worker;
        // positive vram_mb requires an explicitly advertised vram_mb >= req_vram.
        if req_vram > 0 && self.vram_mb.is_none_or(|cap| cap < req_vram) {
            return false;
        }

        true
    }
}

/// Discovers a reasonable hostname or fallback worker name.
///
/// The OS hostname (`gethostname`, via sysinfo) comes first because `HOSTNAME` is a shell
/// variable that is normally *not* exported to child processes on macOS/Linux and does not exist
/// under launchd, Termux services or Android. The environment variables remain as fallbacks,
/// then `worker-<pid>`.
fn detect_worker_name() -> String {
    pick_worker_name(
        sysinfo::System::host_name(),
        std::env::var("HOSTNAME").ok(),
        std::env::var("COMPUTERNAME").ok(),
        std::process::id(),
    )
}

/// Chooses the first usable name: OS hostname, `HOSTNAME`, `COMPUTERNAME`, `worker-<pid>`.
/// Blank values and a bare "localhost" (Android's default, identical on every device) are skipped.
fn pick_worker_name(
    os_hostname: Option<String>,
    env_hostname: Option<String>,
    env_computername: Option<String>,
    pid: u32,
) -> String {
    [os_hostname, env_hostname, env_computername]
        .into_iter()
        .flatten()
        .map(|h| h.trim().to_string())
        .find(|h| !h.is_empty() && !h.eq_ignore_ascii_case("localhost"))
        .unwrap_or_else(|| format!("worker-{pid}"))
}

/// Converts a byte count to whole MiB, or `None` if it is below 1 MiB (i.e. not a real reading).
fn bytes_to_mb(bytes: u64) -> Option<u64> {
    let mb = bytes / (1024 * 1024);
    (mb > 0).then_some(mb)
}

/// Inspects host OS total memory in Megabytes.
///
/// `sysinfo` is the primary source on every OS (Linux, macOS, Windows, Android); Windows has
/// neither `/proc/meminfo` nor `sysctl`, which used to leave it at the hard-coded 8192 MB. The
/// older probes stay as fallbacks, and the final 8 GB guess is logged because it is only a guess.
fn detect_system_ram_mb() -> u64 {
    // 1. sysinfo (cross-platform total physical memory, reported in bytes)
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    if let Some(mb) = bytes_to_mb(sys.total_memory()) {
        return mb;
    }

    // 2. Linux /proc/meminfo inspection
    if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
        for line in meminfo.lines() {
            if line.starts_with("MemTotal:") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Ok(kb) = parts[1].parse::<u64>() {
                        let mb = kb / 1024;
                        if mb > 0 {
                            return mb;
                        }
                    }
                }
            }
        }
    }

    // 3. macOS / Darwin sysctl hw.memsize inspection
    #[cfg(unix)]
    {
        let mut cmd = crate::cluster_auth::probe_command("sysctl");
        cmd.arg("-n").arg("hw.memsize");
        if let Some(output) = run_host_probe(&mut cmd, "sysctl hw.memsize") {
            if output.status.success() {
                if let Ok(s) = std::str::from_utf8(&output.stdout) {
                    if let Ok(bytes) = s.trim().parse::<u64>() {
                        if let Some(mb) = bytes_to_mb(bytes) {
                            return mb;
                        }
                    }
                }
            }
        }
    }

    // 4. Sensible fallback (8 GB)
    tracing::warn!("could not detect system RAM; assuming 8192 MB (override with --ram-mb)");
    8192
}

/// Detects physical GPU presence.
/// Note: To guarantee that local multi-worker tests (AC1-AC5) do not accidentally
/// flag CPU workers as GPU-capable on machines with integrated GPUs, this returns None
/// unless explicitly enabled by environment variable or verified discrete GPU driver.
fn detect_physical_gpu() -> (bool, bool, Option<String>) {
    if std::env::var("RUSTY_GRID_ENABLE_PHYSICAL_GPU").as_deref() == Ok("1") {
        // Optional probe for nvidia-smi
        let mut cmd = crate::cluster_auth::probe_command("nvidia-smi");
        cmd.arg("--query-gpu=name").arg("--format=csv,noheader");
        if let Some(output) = run_host_probe(&mut cmd, "nvidia-smi --query-gpu=name") {
            if output.status.success() {
                if let Ok(s) = std::str::from_utf8(&output.stdout) {
                    let name = s.trim();
                    if !name.is_empty() {
                        return (true, false, Some(name.to_string()));
                    }
                }
            }
        }
    }

    // Default: CPU-only worker
    (false, false, None)
}

std::thread_local! {
    static TEST_BATTERY_PROBE: std::cell::Cell<Option<(Option<u8>, Option<bool>)>> =
        const { std::cell::Cell::new(None) };
}

/// Overrides the host battery reading returned by `detect_battery` on the current thread for the
/// duration of `f`. Used by unit tests to simulate a discharging battery on any host (such as a
/// headless CI runner without a battery).
#[doc(hidden)]
pub fn with_test_battery_probe<R>(reading: (Option<u8>, Option<bool>), f: impl FnOnce() -> R) -> R {
    struct Reset(Option<(Option<u8>, Option<bool>)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_BATTERY_PROBE.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_BATTERY_PROBE.with(|c| {
        let prev = c.get();
        c.set(Some(reading));
        prev
    });
    let _reset = Reset(prev);
    f()
}

/// Auto-detects mobile hardware attributes and real-time battery/thermal status.
/// Returns `None` on standard desktop/server environments without battery unless on Android.
///
/// Platform sensing coverage:
/// - **Android:** reads `/sys/class/power_supply` (with `/system/bin/dumpsys battery` fallback) and
///   `/system/bin/dumpsys thermalservice` / `/sys/class/thermal`; at runtime the Android app pushes
///   full [`MobileLiveStatus`] readings (including `battery_temperature`, `network_type`,
///   `battery_tier`, and `thermal_tier`) via `OxideWorkerBridge.nativeUpdateMobileTelemetry`.
/// - **Linux:** reads `/sys/class/power_supply` (`BAT0`/`BAT1`/`battery`) and `/sys/class/thermal`.
/// - **macOS:** reads battery percentage and power source via `pmset -g batt`; does not probe
///   battery/die temperature (`thermal_throttled` is `false`, `battery_temperature` is `None`).
/// - **Windows:** does not probe host battery or thermal sensors (`detect_battery` returns
///   `(None, None)` and `detect_thermal_throttling` returns `false`), so this function returns
///   `None` unless `TEST_BATTERY_PROBE` is set in tests.
pub fn detect_mobile_capabilities() -> Option<MobileCapabilities> {
    let is_android = is_android_env();
    let (battery_pct, is_charging) = detect_battery();
    let thermal_throttled = detect_thermal_throttling();
    let soc_model = detect_soc_model(is_android);
    let os_version = detect_os_version(is_android);

    if !is_android && battery_pct.is_none() {
        return None;
    }

    Some(MobileCapabilities {
        os_version,
        soc_model,
        battery_pct,
        is_charging,
        thermal_throttled,
    })
}

/// Re-reads only the battery and thermal state (no SoC / OS probing), cheap enough to run every
/// few seconds. Returns `None` on a machine without a readable battery that is not Android, i.e.
/// exactly when [`detect_mobile_capabilities`] would (including on Windows when no test probe is
/// active). On macOS, `pmset -g batt` supplies `battery_pct` and `is_charging` while
/// `battery_temperature` and `network_type` remain `None`. Blocking (sysfs reads, `pmset`/`dumpsys`
/// child processes): call it from `spawn_blocking`.
pub fn detect_live_mobile_status() -> Option<MobileLiveStatus> {
    let (battery_pct, is_charging) = detect_battery();
    if !is_android_env() && battery_pct.is_none() {
        return None;
    }
    let thermal_throttled = detect_thermal_throttling();
    let bat_tier = MobileLiveStatus::compute_battery_tier(battery_pct, is_charging);
    let therm_tier = MobileLiveStatus::compute_thermal_tier(None, thermal_throttled);
    Some(MobileLiveStatus {
        battery_pct,
        is_charging,
        thermal_throttled,
        battery_temperature: None,
        network_type: None,
        battery_tier: Some(bat_tier),
        thermal_tier: Some(therm_tier),
    })
}

fn is_android_env() -> bool {
    cfg!(target_os = "android")
        || std::path::Path::new("/system/build.prop").exists()
        || std::path::Path::new("/system/bin/getprop").exists()
}

/// Probes battery charge percentage and charging state on Linux/Android (`/sys/class/power_supply`
/// and `/system/bin/dumpsys battery`) and macOS (`pmset -g batt`). Windows has no host battery
/// probe and returns `(None, None)`.
fn detect_battery() -> (Option<u8>, Option<bool>) {
    if let Some(reading) = TEST_BATTERY_PROBE.with(|c| c.get()) {
        return reading;
    }
    // 1. Linux/Android sysfs: /sys/class/power_supply
    let (sysfs_pct, sysfs_charging) =
        parse_sysfs_power_supply(std::path::Path::new("/sys/class/power_supply"));
    if sysfs_pct.is_some() {
        return (sysfs_pct, sysfs_charging);
    }

    // 2. macOS pmset fallback
    #[cfg(target_os = "macos")]
    {
        let mut cmd = crate::cluster_auth::probe_command("pmset");
        cmd.arg("-g").arg("batt");
        if let Some(output) = run_host_probe(&mut cmd, "pmset -g batt") {
            let text = String::from_utf8_lossy(&output.stdout);
            let (pct, charging) = parse_pmset_batt(&text);
            if pct.is_some() {
                return (pct, charging);
            }
        }
    }

    // 3. Android dumpsys battery fallback
    if is_android_env() {
        let mut cmd = crate::cluster_auth::probe_command("/system/bin/dumpsys");
        cmd.arg("battery");
        if let Some(output) = run_host_probe(&mut cmd, "/system/bin/dumpsys battery") {
            let text = String::from_utf8_lossy(&output.stdout);
            let mut level: Option<u8> = None;
            let mut is_charging: Option<bool> = None;

            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("level:") {
                    level = rest.trim().parse::<u8>().ok();
                } else if let Some(rest) = trimmed.strip_prefix("status:") {
                    if let Ok(st) = rest.trim().parse::<u32>() {
                        is_charging = Some(st == 2 || st == 5);
                    }
                } else if let Some(rest) = trimmed.strip_prefix("AC powered:") {
                    if rest.trim() == "true" {
                        is_charging = Some(true);
                    }
                } else if let Some(rest) = trimmed.strip_prefix("USB powered:") {
                    if rest.trim() == "true" {
                        is_charging = Some(true);
                    }
                } else if let Some(rest) = trimmed.strip_prefix("Wireless powered:") {
                    if rest.trim() == "true" {
                        is_charging = Some(true);
                    }
                }
            }
            if level.is_some() {
                return (level, is_charging);
            }
        }
    }

    (None, None)
}

/// Returns whether a sysfs `/sys/class/power_supply/<entry>/type` value names an external
/// power source (`Mains`, `USB*`, or `Wireless`) rather than a battery.
fn is_external_power_supply_type(kind: &str) -> bool {
    let k = kind.trim();
    k.eq_ignore_ascii_case("Mains")
        || k.eq_ignore_ascii_case("Wireless")
        || k.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("USB"))
}

/// Parses a Linux/Android `/sys/class/power_supply` directory into `(battery_pct, is_charging)`.
///
/// Reports `Some(true)` when any external power supply (`Mains`, `USB*`, `Wireless`) has
/// `online == 1` or when the battery `status` attribute is `Charging` or `Full`. Otherwise falls
/// back to `external_online` (`Some(false)` when all present external supplies have `online == 0`)
/// and then `status_charging`.
fn parse_sysfs_power_supply(power_supply: &std::path::Path) -> (Option<u8>, Option<bool>) {
    if !power_supply.is_dir() {
        return (None, None);
    }

    let mut external_online: Option<bool> = None;
    if let Ok(entries) = std::fs::read_dir(power_supply) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let is_external = std::fs::read_to_string(dir.join("type"))
                .map(|t| is_external_power_supply_type(&t))
                .unwrap_or(false);
            if !is_external {
                continue;
            }
            if let Ok(online) = std::fs::read_to_string(dir.join("online")) {
                match online.trim() {
                    "1" => {
                        external_online = Some(true);
                        break;
                    }
                    "0" => {
                        external_online.get_or_insert(false);
                    }
                    _ => {}
                }
            }
        }
    }

    for name in &["battery", "BAT0", "BAT1"] {
        let bat_dir = power_supply.join(name);
        if bat_dir.is_dir() {
            let capacity = std::fs::read_to_string(bat_dir.join("capacity"))
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok());
            let status_str = std::fs::read_to_string(bat_dir.join("status")).unwrap_or_default();
            let status_trim = status_str.trim().to_lowercase();
            let status_charging = if status_trim == "charging" || status_trim == "full" {
                Some(true)
            } else if status_trim == "discharging" || status_trim == "not charging" {
                Some(false)
            } else {
                None
            };
            if capacity.is_some() {
                let is_charging = if external_online == Some(true) || status_charging == Some(true)
                {
                    Some(true)
                } else {
                    external_online.or(status_charging)
                };
                return (capacity, is_charging);
            }
        }
    }

    (None, None)
}

/// Parses the output of `pmset -g batt` into `(battery_pct, is_charging)`.
///
/// The power source line (`Now drawing from 'AC Power'` or `'Battery Power'`) is the primary
/// source of `is_charging`. The semicolon-separated state words on the battery line (`charging`,
/// `charged`, `finishing charge`, `AC attached`, `discharging`, `not charging`) are used only as
/// a fallback when the power source header line is absent.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_pmset_batt(text: &str) -> (Option<u8>, Option<bool>) {
    let mut pct: Option<u8> = None;
    let mut source_charging: Option<bool> = None;
    let mut state_charging: Option<bool> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.contains("'AC Power'") {
            source_charging = Some(true);
        } else if trimmed.contains("'Battery Power'") {
            source_charging = Some(false);
        }

        for part in trimmed.split(';') {
            let p = part.trim();
            if p.ends_with('%') {
                if let Some(num_str) = p.split_whitespace().last() {
                    let clean = num_str.trim_end_matches('%');
                    if let Ok(val) = clean.parse::<u8>() {
                        pct = Some(val);
                    }
                }
            } else if p.eq_ignore_ascii_case("charging")
                || p.eq_ignore_ascii_case("charged")
                || p.eq_ignore_ascii_case("finishing charge")
                || p.eq_ignore_ascii_case("ac attached")
            {
                state_charging = Some(true);
            } else if p.eq_ignore_ascii_case("discharging")
                || (state_charging.is_none()
                    && (p.eq_ignore_ascii_case("not charging")
                        || p.to_ascii_lowercase().starts_with("not charging ")))
            {
                state_charging = Some(false);
            }
        }
    }

    if pct.is_some() {
        (pct, source_charging.or(state_charging))
    } else {
        (None, None)
    }
}

/// Probes OS/sysfs thermal throttling state on Android (`/system/bin/dumpsys thermalservice`) and
/// Linux (`/sys/class/thermal`). macOS and Windows do not expose `/sys/class/thermal` and return
/// `false`.
fn detect_thermal_throttling() -> bool {
    // 1. Android dumpsys thermalservice check
    if is_android_env() {
        let mut cmd = crate::cluster_auth::probe_command("/system/bin/dumpsys");
        cmd.arg("thermalservice");
        if let Some(output) = run_host_probe(&mut cmd, "/system/bin/dumpsys thermalservice") {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("Thermal Status:") {
                    if let Ok(status) = rest.trim().parse::<u32>() {
                        return status >= 2;
                    }
                }
            }
        }
    }

    let thermal_base = std::path::Path::new("/sys/class/thermal");
    if !thermal_base.is_dir() {
        return false;
    }
    if let Ok(entries) = std::fs::read_dir(thermal_base) {
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.starts_with("cooling_device") {
                let kind = std::fs::read_to_string(entry.path().join("type")).unwrap_or_default();
                if let Ok(cur_state_str) = std::fs::read_to_string(entry.path().join("cur_state")) {
                    if let Ok(state) = cur_state_str.trim().parse::<u32>() {
                        if cooling_device_indicates_throttling(&kind, state) {
                            return true;
                        }
                    }
                }
            }
            if file_name.starts_with("thermal_zone") {
                if let Ok(temp_str) = std::fs::read_to_string(entry.path().join("temp")) {
                    if let Ok(temp) = temp_str.trim().parse::<u64>() {
                        if temp >= 75_000 {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// True when a sysfs cooling device in a non-zero state means the CPU/GPU is being throttled.
///
/// A fan running (`Fan`, `pwm-fan`, ...) is a machine doing its job, not throttling: counting it
/// flagged every laptop with an active fan as `thermal_throttled`, which made the scheduler skip
/// it for multi-core, compile and GPU work. Only processor / frequency / idle-injection devices
/// count; an unknown or unreadable `type` does not.
fn cooling_device_indicates_throttling(kind: &str, cur_state: u32) -> bool {
    if cur_state == 0 {
        return false;
    }
    let kind = kind.trim().to_ascii_lowercase();
    if kind.contains("fan") || kind.contains("pwm") {
        return false;
    }
    ["cpu", "gpu", "processor", "devfreq", "powerclamp"]
        .iter()
        .any(|marker| kind.contains(marker))
}

fn detect_soc_model(is_android: bool) -> String {
    if is_android {
        for prop in &["ro.soc.model", "ro.board.platform", "ro.product.board"] {
            let mut cmd = crate::cluster_auth::probe_command("getprop");
            cmd.arg(prop);
            if let Some(output) = run_host_probe(&mut cmd, &format!("getprop {prop}")) {
                let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !val.is_empty() {
                    return val;
                }
            }
        }
    }
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in cpuinfo.lines() {
            if line.starts_with("Hardware") || line.starts_with("Model") {
                if let Some((_, val)) = line.split_once(':') {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = crate::cluster_auth::probe_command("sysctl");
        cmd.arg("-n").arg("machdep.cpu.brand_string");
        if let Some(output) = run_host_probe(&mut cmd, "sysctl machdep.cpu.brand_string") {
            let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !val.is_empty() {
                return val;
            }
        }
    }
    format!("{} ({})", std::env::consts::ARCH, std::env::consts::OS)
}

fn detect_os_version(is_android: bool) -> String {
    if is_android {
        let mut rel_cmd = crate::cluster_auth::probe_command("getprop");
        rel_cmd.arg("ro.build.version.release");
        let release = run_host_probe(&mut rel_cmd, "getprop ro.build.version.release")
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".into());
        let mut sdk_cmd = crate::cluster_auth::probe_command("getprop");
        sdk_cmd.arg("ro.build.version.sdk");
        let sdk = run_host_probe(&mut sdk_cmd, "getprop ro.build.version.sdk")
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".into());
        return format!("Android {} (API {})", release, sdk);
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = crate::cluster_auth::probe_command("sw_vers");
        cmd.arg("-productVersion");
        if let Some(output) = run_host_probe(&mut cmd, "sw_vers -productVersion") {
            let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !val.is_empty() {
                return format!("macOS {}", val);
            }
        }
    }
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Maximum wall-clock time a single host capability probe subprocess (`blender --version`,
/// `cargo --version`, `rustc --version`, `git --version`, `python --version`, `pmset`, `sysctl`,
/// `sw_vers`, `nvidia-smi`, `nvcc`, `dumpsys`, `getprop`) may take before it is killed and treated
/// as unavailable.
pub const HOST_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug)]
enum ProbeExecOutcome {
    Output(std::process::Output),
    TimedOut,
    SpawnFailed,
}

#[cfg(unix)]
fn kill_probe_group(pid: u32) {
    if let Ok(pgid) = libc::pid_t::try_from(pid) {
        if pgid > 1 {
            // `pgid` (never 0 or 1, which would name our own group or init's) is the group that
            // `cmd.process_group(0)` created for this probe: its leader is not reaped yet when
            // `reap_probe_child_detached` calls, and when `try_wait` has reaped it, the id stays
            // reserved while any member of the group lives (otherwise the call fails with ESRCH).
            // SAFETY: `killpg` takes two integers and touches no memory of this process.
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
}

/// Windows creation flag (`CREATE_SUSPENDED`) used so a spawned child can be assigned to a Job
/// Object before its main thread executes any user code or spawns grandchildren.
#[cfg(windows)]
pub const WINDOWS_CREATE_SUSPENDED: u32 = 0x0000_0004;

/// Windows creation flag (`CREATE_NO_WINDOW`): a console child gets a console with no window, so
/// a worker started without a console (a service, a hidden launcher, a test harness) never opens a
/// visible console window per task or probe; stdout and stderr are pipes either way (design 0108).
#[cfg(windows)]
pub const WINDOWS_CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Windows process error-mode flags that suppress modal hard-error and crash dialogs:
/// `SEM_FAILCRITICALERRORS` (`0x0001`) | `SEM_NOGPFAULTERRORBOX` (`0x0002`) |
/// `SEM_NOOPENFILEERRORBOX` (`0x8000`) = `0x8003`.
///
/// Child processes on Windows inherit the parent process's error mode unless spawned with
/// `CREATE_DEFAULT_ERROR_MODE`.
#[cfg(windows)]
pub const WINDOWS_SUPPRESS_ERROR_DIALOGS_MODE: u32 = 0x0001 | 0x0002 | 0x8000;

/// Sets `SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX` (`0x8003`) on
/// the current Windows process (preserving any additional error-mode bits already set) so neither
/// this process nor any child process it spawns can block on a modal Windows hard-error dialog
/// (such as 16-bit/64-bit `.exe` incompatibility or missing-DLL pop-ups). No-op on non-Windows.
pub fn suppress_windows_error_dialogs() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetErrorMode(umode: u32) -> u32;
        }
        // SAFETY: `SetErrorMode` is a thread-safe process-wide Win32 API with no pointer or
        // handle preconditions. Calling `SetErrorMode(prev | mode)` preserves any additional
        // error-mode flags the process already had enabled.
        unsafe {
            let prev = SetErrorMode(WINDOWS_SUPPRESS_ERROR_DIALOGS_MODE);
            let _ = SetErrorMode(prev | WINDOWS_SUPPRESS_ERROR_DIALOGS_MODE);
        }
    }
}

/// Creates a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, assigns
/// the suspended `process` handle to it, and resumes `process` via `NtResumeProcess`.
///
/// Returns the Job Object handle as `isize` on success, or `None` if creation/assignment failed
/// (in which case `process` is still resumed and any partially created job handle is closed).
#[cfg(windows)]
pub fn attach_suspended_process_to_kill_on_close_job(
    process: *mut core::ffi::c_void,
) -> Option<isize> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

    /// Resumes every thread of the suspended `process` through `ntdll!NtResumeProcess`.
    ///
    /// # Safety
    ///
    /// `process` must be an open process handle with `PROCESS_SUSPEND_RESUME` access that stays
    /// open for the call (the caller's handle of the child it just created suspended).
    unsafe fn resume_process(process: HANDLE) {
        // SAFETY: this is the ABI of the `ntdll.dll` export `NTSTATUS NTAPI
        // NtResumeProcess(HANDLE ProcessHandle)`: one handle argument, `NTSTATUS` (`i32`) result,
        // `stdcall` (`"system"`), so the `transmute` below calls it with the right signature.
        type NtResumeProcessFn = unsafe extern "system" fn(HANDLE) -> i32;
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr() as *const u8);
        if !ntdll.is_null() {
            let func = GetProcAddress(ntdll, c"NtResumeProcess".as_ptr() as *const u8);
            if let Some(func) = func {
                let nt_resume: NtResumeProcessFn = std::mem::transmute(func);
                let _ = nt_resume(process);
            }
        }
    }

    let process: HANDLE = process;
    if process.is_null() {
        return None;
    }
    // Both callers pass the handle of a `Child` they borrow (`ProbeJobGuard::attach`,
    // `process_tree::imp::attach`), which `CreateProcess` opened with full access, as
    // `resume_process` needs; a handle value that is not open only makes the calls fail. `info`
    // is plain data (all-zero is valid) and lives across `SetInformationJobObject`, which is
    // given its exact size.
    // SAFETY: Win32 calls on a newly created job handle and the caller's live process handle;
    // the job handle is closed on every failure path and returned to the caller on success.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            resume_process(process);
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if configured == 0 || AssignProcessToJobObject(job, process) == 0 {
            CloseHandle(job);
            resume_process(process);
            return None;
        }
        resume_process(process);
        Some(job as isize)
    }
}

/// Terminates every process in the Windows Job Object `job`.
#[cfg(windows)]
pub fn terminate_job_object(job: isize) {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::TerminateJobObject;
    // `ProbeJobGuard` and `process_tree::TreeInner` call this before their single
    // `close_job_object`, and `terminate_all_task_process_trees` only for ids still registered,
    // under the registry lock that a tree takes to unregister before it closes the handle.
    // SAFETY: `job` is a live Job Object handle created by
    // `attach_suspended_process_to_kill_on_close_job`, passed by value.
    unsafe {
        TerminateJobObject(job as HANDLE, 1);
    }
}

/// Closes the Windows Job Object handle `job`. Because the job was configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, closing the last handle also terminates any remaining
/// processes in the job.
#[cfg(windows)]
pub fn close_job_object(job: isize) {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    // SAFETY: last use of the Job Object handle, closed once: `ProbeJobGuard` takes it out of its
    // `Option` first, and `process_tree::TreeInner` closes it in `kill_and_release_once`, which
    // runs its body once (`done`, under `kill_lock`) after unregistering the id.
    unsafe {
        CloseHandle(job as HANDLE);
    }
}

#[cfg(windows)]
struct ProbeJobGuard(Option<isize>);

#[cfg(windows)]
impl ProbeJobGuard {
    fn attach(child: &std::process::Child) -> Self {
        use std::os::windows::io::AsRawHandle;
        Self(attach_suspended_process_to_kill_on_close_job(
            child.as_raw_handle(),
        ))
    }

    fn terminate_and_close(&mut self) {
        if let Some(job) = self.0.take() {
            terminate_job_object(job);
            close_job_object(job);
        }
    }
}

#[cfg(windows)]
impl Drop for ProbeJobGuard {
    fn drop(&mut self) {
        self.terminate_and_close();
    }
}

fn reap_probe_child_detached(mut child: std::process::Child) {
    #[cfg(unix)]
    kill_probe_group(child.id());
    let _ = child.kill();
    // Reap on a detached thread so a probe stuck in uninterruptible kernel sleep (e.g.
    // `nvidia-smi` on a wedged GPU driver) never blocks worker start-up past the deadline.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Runs `cmd` with stdin/stderr closed, cluster secrets stripped, and stdout captured, killing
/// the process (and its Unix process group or Windows Job Object) if it or its stdout pipe does
/// not finish within `timeout`.
fn run_command_bounded(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> ProbeExecOutcome {
    for var in crate::cluster_auth::SECRET_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        suppress_windows_error_dialogs();
        cmd.creation_flags(WINDOWS_CREATE_SUSPENDED | WINDOWS_CREATE_NO_WINDOW);
    }

    let mut child = {
        let mut attempt = 0;
        loop {
            match crate::process_spawn::spawn_std(cmd) {
                Ok(c) => break c,
                // On Unix, executing a freshly written script while another thread forks can yield
                // ETXTBSY (26); retry briefly.
                Err(e) if e.raw_os_error() == Some(26) && attempt < 5 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return ProbeExecOutcome::SpawnFailed,
            }
        }
    };

    #[cfg(windows)]
    let mut job_guard = ProbeJobGuard::attach(&child);

    let stdout_rx = child.stdout.take().map(|out| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = out.take(64 * 1024).read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    });

    let deadline = std::time::Instant::now() + timeout;
    let mut poll_interval = std::time::Duration::from_millis(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Kill the probe's process group (Unix) or Job Object (Windows) when the direct
                // child exits so a wrapper script that leaves a background grandchild holding
                // stdout (`sleep 8 &` or `start /b`) is terminated immediately and closes the
                // inherited stdout pipe.
                #[cfg(unix)]
                kill_probe_group(child.id());
                #[cfg(windows)]
                job_guard.terminate_and_close();

                let stdout = match stdout_rx {
                    Some(rx) => {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        match rx.recv_timeout(remaining) {
                            Ok(bytes) => bytes,
                            Err(_) => return ProbeExecOutcome::TimedOut,
                        }
                    }
                    None => Vec::new(),
                };
                return ProbeExecOutcome::Output(std::process::Output {
                    status,
                    stdout,
                    stderr: Vec::new(),
                });
            }
            Ok(None) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    #[cfg(windows)]
                    job_guard.terminate_and_close();
                    reap_probe_child_detached(child);
                    return ProbeExecOutcome::TimedOut;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(poll_interval.min(remaining));
                poll_interval = (poll_interval * 2).min(std::time::Duration::from_millis(25));
            }
            Err(_) => {
                #[cfg(windows)]
                job_guard.terminate_and_close();
                reap_probe_child_detached(child);
                return ProbeExecOutcome::SpawnFailed;
            }
        }
    }
}

fn run_host_probe(cmd: &mut std::process::Command, label: &str) -> Option<std::process::Output> {
    match run_command_bounded(cmd, HOST_PROBE_TIMEOUT) {
        ProbeExecOutcome::Output(output) => Some(output),
        ProbeExecOutcome::TimedOut => {
            tracing::warn!(
                probe = %label,
                timeout_secs = HOST_PROBE_TIMEOUT.as_secs_f32(),
                "Host capability probe timed out; ignoring probe result"
            );
            None
        }
        ProbeExecOutcome::SpawnFailed => None,
    }
}

/// Host tools probed at worker start-up (`<tool> --version`, bounded by [`HOST_PROBE_TIMEOUT`]).
pub const HOST_PROBED_TOOLS: [&str; 4] = ["cargo", "rustc", "git", "python"];

/// Prepends standard Git for Windows / MSYS2 binary directories (`C:\Program Files\Git\usr\bin`,
/// `C:\Program Files\Git\bin`, `C:\Program Files (x86)\Git\usr\bin`,
/// `C:\Program Files (x86)\Git\bin`, `C:\msys64\usr\bin`) to `existing_path` when present on disk.
#[cfg(windows)]
pub fn augment_windows_path(existing_path: &str) -> String {
    let paths_to_check = [
        std::path::PathBuf::from(r"C:\Program Files\Git\usr\bin"),
        std::path::PathBuf::from(r"C:\Program Files\Git\bin"),
        std::path::PathBuf::from(r"C:\Program Files (x86)\Git\usr\bin"),
        std::path::PathBuf::from(r"C:\Program Files (x86)\Git\bin"),
        std::path::PathBuf::from(r"C:\msys64\usr\bin"),
    ];

    let mut prefix = String::new();
    for p in &paths_to_check {
        if p.exists() {
            let p_str = p.to_string_lossy();
            if !existing_path.contains(&*p_str) {
                if !prefix.is_empty() {
                    prefix.push(';');
                }
                prefix.push_str(&p_str);
            }
        }
    }
    if prefix.is_empty() {
        existing_path.to_string()
    } else if existing_path.is_empty() {
        prefix
    } else {
        format!("{prefix};{existing_path}")
    }
}

/// Returns `true` when `dir` is an MSYS2 or Cygwin POSIX binary directory (`...\Git\usr\bin`,
/// `...\git\current\usr\bin`, `...\msys64\usr\bin`, `...\cygwin64\bin`, or any folder containing
/// `msys-2.0.dll` or `cygwin1.dll`) whose executables link against `msys-2.0.dll` / `cygwin1.dll`.
///
/// Inside a Windows AppContainer (`--isolation fs` or `--isolation fs+net`), `msys-2.0.dll` and
/// `cygwin1.dll` fail during `DllMain(DLL_PROCESS_ATTACH)` Cygwin shared-heap initialization and
/// terminate the child process with `0xC0000142` (`STATUS_DLL_INIT_FAILURE`). Native Win32 tools
/// in `%SystemRoot%\System32` (`whoami.exe`, `cmd.exe`, `powershell.exe`, `where.exe`, `tar.exe`,
/// `curl.exe`, `find.exe`, `sort.exe`, `timeout.exe`) and `Git\cmd` / `Git\bin` (`git.exe`) do
/// not link `msys-2.0.dll` and run cleanly inside an AppContainer.
#[cfg(windows)]
pub fn is_msys_usr_bin_dir(dir: &std::path::Path) -> bool {
    if dir.join("msys-2.0.dll").is_file() || dir.join("cygwin1.dll").is_file() {
        return true;
    }
    let norm = dir
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    norm.ends_with(r"\git\usr\bin")
        || norm.ends_with(r"\git\current\usr\bin")
        || norm.ends_with(r"\msys64\usr\bin")
        || norm.ends_with(r"\msys32\usr\bin")
        || norm.ends_with(r"\cygwin64\bin")
        || norm.ends_with(r"\cygwin\bin")
}

/// Augments `existing_path` for a task running inside a Windows AppContainer (`--isolation fs`
/// or `--isolation fs+net`): keeps native directories (such as `%SystemRoot%\System32` and
/// `Git\cmd` / `Git\bin`) ahead of MSYS2 `usr\bin` directories so bare command names resolve to
/// native Win32 binaries instead of `msys-2.0.dll` tools that fail with `0xC0000142`.
#[cfg(windows)]
pub fn augment_windows_path_for_isolation(existing_path: &str) -> String {
    let mut native_parts: Vec<String> = Vec::new();
    let mut msys_parts: Vec<String> = Vec::new();
    for part in existing_path.split(';').filter(|s| !s.is_empty()) {
        if is_msys_usr_bin_dir(std::path::Path::new(part)) {
            msys_parts.push(part.to_string());
        } else {
            native_parts.push(part.to_string());
        }
    }

    let contains_ci = |list: &[String], candidate: &str| {
        let cand_norm = candidate
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        list.iter().any(|entry| {
            entry
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_ascii_lowercase()
                == cand_norm
        })
    };

    for native_git in [
        r"C:\Program Files\Git\cmd",
        r"C:\Program Files\Git\bin",
        r"C:\Program Files (x86)\Git\cmd",
        r"C:\Program Files (x86)\Git\bin",
    ] {
        let p = std::path::Path::new(native_git);
        if p.exists() && !contains_ci(&native_parts, native_git) {
            native_parts.push(native_git.to_string());
        }
    }

    for msys_dir in [
        r"C:\Program Files\Git\usr\bin",
        r"C:\Program Files (x86)\Git\usr\bin",
        r"C:\msys64\usr\bin",
    ] {
        let p = std::path::Path::new(msys_dir);
        if p.exists() && !contains_ci(&msys_parts, msys_dir) {
            msys_parts.push(msys_dir.to_string());
        }
    }

    native_parts.extend(msys_parts);
    native_parts.join(";")
}

#[cfg(windows)]
const WINDOWS_EXEC_EXTS: &[&str] = &[".com", ".exe", ".bat", ".cmd"];

#[cfg(windows)]
fn has_windows_exec_ext(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "com" | "exe" | "bat" | "cmd"
            )
        })
        .unwrap_or(false)
}

/// Returns `true` when `path` exists as a regular file with a `.com`, `.exe`, `.bat`, or `.cmd`
/// extension (and a 2-byte `MZ` signature on `.com` / `.exe`).
#[cfg(windows)]
pub fn is_valid_windows_executable(path: &std::path::Path) -> bool {
    if !path.is_file() {
        return false;
    }
    if !has_windows_exec_ext(path) {
        tracing::debug!(
            path = %path.display(),
            "Skipping Windows executable candidate without .com/.exe/.bat/.cmd extension"
        );
        return false;
    }
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if matches!(ext.to_ascii_lowercase().as_str(), "com" | "exe") => {
            use std::io::Read;
            let mut magic = [0u8; 2];
            let valid_mz = std::fs::File::open(path)
                .and_then(|mut f| f.read_exact(&mut magic))
                .map(|()| &magic == b"MZ")
                .unwrap_or(false);
            if !valid_mz {
                tracing::debug!(
                    path = %path.display(),
                    "Skipping Windows PE candidate without valid MZ header"
                );
            }
            valid_mz
        }
        _ => true,
    }
}

#[cfg(windows)]
fn strip_win_verbatim_prefix(raw: std::path::PathBuf) -> std::path::PathBuf {
    let s = raw.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(stripped)
    } else {
        raw
    }
}

#[cfg(windows)]
fn resolve_canonical_prefix(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let abs = std::path::absolute(path)
        .map_err(|e| format!("cannot resolve path '{}': {e}", path.display()))?;
    if abs.exists() {
        return std::fs::canonicalize(&abs)
            .map(strip_win_verbatim_prefix)
            .map_err(|e| format!("cannot canonicalize '{}': {e}", abs.display()));
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if !parent.as_os_str().is_empty() && parent.exists() {
            let mut rebuilt = std::fs::canonicalize(parent)
                .map(strip_win_verbatim_prefix)
                .map_err(|e| format!("cannot canonicalize '{}': {e}", parent.display()))?;
            for part in tail.into_iter().rev() {
                rebuilt.push(part);
            }
            return Ok(rebuilt);
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    Ok(abs)
}

#[cfg(windows)]
fn win_path_starts_with_ci(child: &std::path::Path, parent: &std::path::Path) -> bool {
    let mut c_iter = child.components();
    for p_comp in parent.components() {
        let Some(c_comp) = c_iter.next() else {
            return false;
        };
        if !p_comp
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&c_comp.as_os_str().to_string_lossy())
        {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn probe_candidate_with_exts(base: &std::path::Path) -> Option<std::path::PathBuf> {
    if is_valid_windows_executable(base) {
        return Some(base.to_path_buf());
    }
    for ext in WINDOWS_EXEC_EXTS {
        let mut os = base.as_os_str().to_os_string();
        os.push(ext);
        let candidate_ext = std::path::PathBuf::from(os);
        if is_valid_windows_executable(&candidate_ext) {
            return Some(candidate_ext);
        }
    }
    None
}

/// Resolves a relative Windows task executable (`./x.exe`, `.\x.exe`, `sub/x.exe`, `sub\x.exe`)
/// against `working_dir` while refusing `..` traversal, drive/root prefixes, and escapes outside
/// `sandbox_root`. Returns `(resolved_absolute_path, is_valid_executable)`.
#[cfg(windows)]
pub fn resolve_relative_windows_program_in_dir(
    program: &str,
    working_dir: &std::path::Path,
    sandbox_root: Option<&std::path::Path>,
) -> Result<(std::path::PathBuf, bool), String> {
    if program.contains('\0') {
        return Err(format!(
            "relative program path '{program}' contains a NUL byte"
        ));
    }
    let rel_path = std::path::Path::new(program);
    if rel_path.is_absolute() {
        return Err(format!(
            "relative program path '{program}' must be relative to the task working directory"
        ));
    }
    for seg in program.split(['/', '\\']) {
        if seg == ".." {
            return Err(format!(
                "relative program path '{program}' escapes the task sandbox ('..' traversal is not allowed)"
            ));
        }
    }
    let mut clean_segments: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in rel_path.components() {
        match comp {
            std::path::Component::Normal(seg) => clean_segments.push(seg),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(format!(
                    "relative program path '{program}' escapes the task sandbox ('..' traversal is not allowed)"
                ));
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(format!(
                    "relative program path '{program}' must not contain a drive or root prefix"
                ));
            }
        }
    }
    if clean_segments.is_empty() {
        return Err(format!(
            "relative program path '{program}' does not name an executable"
        ));
    }

    let abs_cwd = if working_dir.is_absolute() {
        working_dir.to_path_buf()
    } else {
        std::path::absolute(working_dir).unwrap_or_else(|_| working_dir.to_path_buf())
    };
    let mut base_candidate = abs_cwd;
    for seg in clean_segments {
        base_candidate.push(seg);
    }

    let verify_within_sandbox = |cand: &std::path::Path| -> Result<(), String> {
        if let Some(root) = sandbox_root {
            let canon_root = resolve_canonical_prefix(root)?;
            let canon_cand = resolve_canonical_prefix(cand)?;
            if !win_path_starts_with_ci(&canon_cand, &canon_root) {
                return Err(format!(
                    "relative program path '{program}' escapes the task sandbox"
                ));
            }
        }
        Ok(())
    };

    verify_within_sandbox(&base_candidate)?;
    if let Some(found) = probe_candidate_with_exts(&base_candidate) {
        verify_within_sandbox(&found)?;
        return Ok((found, true));
    }
    Ok((base_candidate, false))
}

#[cfg(windows)]
fn resolve_explicit_windows_program(
    program: &str,
    working_dir: Option<&std::path::Path>,
    sandbox_root: Option<&std::path::Path>,
) -> Result<Option<String>, String> {
    let has_path_sep = program.contains('/') || program.contains('\\') || program.contains(':');
    if !has_path_sep {
        return Ok(None);
    }
    if program.contains('\0') {
        return Err(format!("program path '{program}' contains a NUL byte"));
    }
    let p = std::path::Path::new(program);
    if p.is_absolute() {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        if let Some(found) = probe_candidate_with_exts(&abs) {
            return Ok(Some(found.to_string_lossy().into_owned()));
        }
        return Ok(Some(abs.to_string_lossy().into_owned()));
    }
    if program.starts_with("/bin/") || program.starts_with("/usr/bin/") {
        for seg in program.split(['/', '\\']) {
            if seg == ".." {
                return Err(format!(
                    "program path '{program}' escapes the task sandbox ('..' traversal is not allowed)"
                ));
            }
        }
        if let Some(found) = probe_candidate_with_exts(p) {
            return Ok(Some(found.to_string_lossy().into_owned()));
        }
        return Ok(Some(program.to_string()));
    }
    if let Some(cwd) = working_dir {
        let (resolved, _) = resolve_relative_windows_program_in_dir(program, cwd, sandbox_root)?;
        return Ok(Some(resolved.to_string_lossy().into_owned()));
    }
    for seg in program.split(['/', '\\']) {
        if seg == ".." {
            return Err(format!(
                "relative program path '{program}' escapes the task sandbox ('..' traversal is not allowed)"
            ));
        }
    }
    if let Some(found) = probe_candidate_with_exts(p) {
        return Ok(Some(found.to_string_lossy().into_owned()));
    }
    Ok(Some(program.to_string()))
}

#[cfg(windows)]
fn resolve_path_dir(
    dir: &std::path::Path,
    working_dir: Option<&std::path::Path>,
) -> std::path::PathBuf {
    if dir.as_os_str().is_empty() {
        match working_dir {
            Some(cwd) if cwd.is_absolute() => cwd.to_path_buf(),
            Some(cwd) => std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf()),
            None => std::path::PathBuf::from("."),
        }
    } else if !dir.is_absolute() {
        if let Some(cwd) = working_dir {
            let abs_cwd = if cwd.is_absolute() {
                cwd.to_path_buf()
            } else {
                std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf())
            };
            abs_cwd.join(dir)
        } else {
            dir.to_path_buf()
        }
    } else {
        dir.to_path_buf()
    }
}

#[cfg(windows)]
fn probe_candidate_in_dir(dir: &std::path::Path, bare_name: &str) -> Option<String> {
    let candidate = dir.join(bare_name);
    if is_valid_windows_executable(&candidate) {
        return Some(candidate.to_string_lossy().to_string());
    }
    for ext in WINDOWS_EXEC_EXTS {
        let candidate_ext = dir.join(format!("{bare_name}{ext}"));
        if is_valid_windows_executable(&candidate_ext) {
            return Some(candidate_ext.to_string_lossy().to_string());
        }
    }
    None
}

/// Resolves `program` on Windows relative to `working_dir` (and confined to `sandbox_root` for
/// relative paths containing separators), falling back to `Git\usr\bin` / `Git\bin` and
/// `effective_path` for bare names while checking `.com`/`.exe`/`.bat`/`.cmd` and `MZ` headers.
#[cfg(windows)]
pub fn resolve_windows_executable_in_dir(
    program: &str,
    effective_path: &str,
    working_dir: Option<&std::path::Path>,
    sandbox_root: Option<&std::path::Path>,
) -> Result<String, String> {
    if program.contains('\0') {
        return Err(format!("program path '{program}' contains a NUL byte"));
    }
    if let Some(explicit) = resolve_explicit_windows_program(program, working_dir, sandbox_root)? {
        return Ok(explicit);
    }

    let p = std::path::Path::new(program);
    let bare_name = p.file_name().and_then(|n| n.to_str()).unwrap_or(program);

    // Fast path: check Git for Windows usr/bin first so bare Unix tool names
    // (find, sort, timeout, tar, ssh, sh, git) resolve consistently with macOS/Linux
    // workers even when Git's directories sit after System32 in PATH.
    for base in &[r"C:\Program Files\Git\usr\bin", r"C:\Program Files\Git\bin"] {
        if let Some(found) = probe_candidate_in_dir(std::path::Path::new(base), bare_name) {
            return Ok(found);
        }
    }

    for dir in std::env::split_paths(effective_path) {
        let base = resolve_path_dir(&dir, working_dir);
        if let Some(found) = probe_candidate_in_dir(&base, bare_name) {
            return Ok(found);
        }
    }

    Ok(program.to_string())
}

/// Resolves `program` on Windows using the same rules as `TaskRunner` (`Git\usr\bin` / `Git\bin`
/// fast path followed by `effective_path` entries, checking `.com`, `.exe`, `.bat`, `.cmd` and
/// verifying `MZ` headers on `.com`/`.exe`).
#[cfg(windows)]
pub fn resolve_windows_executable(program: &str, effective_path: &str) -> String {
    resolve_windows_executable_in_dir(program, effective_path, None, None)
        .unwrap_or_else(|_| program.to_string())
}

/// Resolves `program` on Windows for a task running inside a Windows AppContainer
/// (`--isolation fs` or `--isolation fs+net`), resolving relative paths against `working_dir`
/// inside `sandbox_root` and searching native directories before MSYS2 `usr\bin`.
#[cfg(windows)]
pub fn resolve_windows_executable_for_isolation_in_dir(
    program: &str,
    effective_path: &str,
    working_dir: Option<&std::path::Path>,
    sandbox_root: Option<&std::path::Path>,
) -> Result<String, String> {
    if program.contains('\0') {
        return Err(format!("program path '{program}' contains a NUL byte"));
    }
    if let Some(explicit) = resolve_explicit_windows_program(program, working_dir, sandbox_root)? {
        return Ok(explicit);
    }

    let p = std::path::Path::new(program);
    let bare_name = p.file_name().and_then(|n| n.to_str()).unwrap_or(program);

    // 1. Search all non-MSYS2 directories in `effective_path` first (preserving caller order).
    let mut deferred_msys_dirs: Vec<std::path::PathBuf> = Vec::new();
    for dir in std::env::split_paths(effective_path) {
        let base = resolve_path_dir(&dir, working_dir);
        if is_msys_usr_bin_dir(&base) {
            deferred_msys_dirs.push(base);
            continue;
        }
        if let Some(found) = probe_candidate_in_dir(&base, bare_name) {
            return Ok(found);
        }
    }

    // 2. Fallback to %SystemRoot%\System32 and native Git wrapper directories if not in PATH.
    let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let sys32 = std::path::Path::new(&sys_root).join("System32");
    if let Some(found) = probe_candidate_in_dir(&sys32, bare_name) {
        return Ok(found);
    }
    for base in &[r"C:\Program Files\Git\cmd", r"C:\Program Files\Git\bin"] {
        if let Some(found) = probe_candidate_in_dir(std::path::Path::new(base), bare_name) {
            return Ok(found);
        }
    }

    // 3. Only check MSYS2 `usr\bin` directories as a last resort when no native binary exists.
    for dir in &deferred_msys_dirs {
        if let Some(found) = probe_candidate_in_dir(dir, bare_name) {
            return Ok(found);
        }
    }
    if let Some(found) = probe_candidate_in_dir(
        std::path::Path::new(r"C:\Program Files\Git\usr\bin"),
        bare_name,
    ) {
        return Ok(found);
    }

    Ok(program.to_string())
}

/// Resolves `program` on Windows for a task running inside a Windows AppContainer
/// (`--isolation fs` or `--isolation fs+net`).
///
/// Unlike [`resolve_windows_executable`], this function searches native directories in
/// `effective_path` (such as `%SystemRoot%\System32` and `Git\cmd` / `Git\bin`) **before**
/// MSYS2 `usr\bin` directories (`...\Git\usr\bin`, `...\msys64\usr\bin`). MSYS2 `usr\bin`
/// executables link against `msys-2.0.dll`, which fails during `DllMain(DLL_PROCESS_ATTACH)`
/// Cygwin shared-heap initialization inside a Windows AppContainer with `0xC0000142`
/// (`STATUS_DLL_INIT_FAILURE`), whereas native Win32 binaries in `%SystemRoot%\System32`
/// (`whoami.exe`, `cmd.exe`, `powershell.exe`, `where.exe`, `tar.exe`, `curl.exe`, `find.exe`,
/// `sort.exe`, `timeout.exe`) and `Git\cmd` / `Git\bin` (`git.exe`) do not link `msys-2.0.dll`
/// and run cleanly inside an AppContainer.
#[cfg(windows)]
pub fn resolve_windows_executable_for_isolation(program: &str, effective_path: &str) -> String {
    resolve_windows_executable_for_isolation_in_dir(program, effective_path, None, None)
        .unwrap_or_else(|_| program.to_string())
}

#[cfg(test)]
std::thread_local! {
    static TEST_TOOL_PROBE: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Overrides the host tool tags returned by [`detect_host_tools`] on the current thread for the
/// duration of `f`. Used by unit tests to simulate a worker with or without specific tools
/// (`cargo`, `rustc`, `git`, `python`).
#[cfg(test)]
pub fn with_test_tool_probe<R>(tools: Vec<String>, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<Vec<String>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_TOOL_PROBE.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let normalized: Vec<String> = tools
        .into_iter()
        .map(|t| {
            if t.starts_with(crate::placement::TOOL_TAG_PREFIX) {
                t
            } else {
                format!("{}{t}", crate::placement::TOOL_TAG_PREFIX)
            }
        })
        .collect();
    let prev = TEST_TOOL_PROBE.with(|c| c.borrow_mut().replace(normalized));
    let _reset = Reset(prev);
    f()
}

const MACOS_CLT_STUB_PATHS: [&str; 2] = ["/usr/bin/python3", "/usr/bin/git"];

fn default_macos_clt_stubs() -> Vec<&'static std::path::Path> {
    if cfg!(target_os = "macos") {
        MACOS_CLT_STUB_PATHS
            .iter()
            .map(std::path::Path::new)
            .collect()
    } else {
        Vec::new()
    }
}

/// Returns `true` when `stdout` prints a Python 3 version banner (`Python 3.<...>`).
fn is_python3_version_output(stdout: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .is_some_and(|line| line.starts_with("Python 3."))
}

fn normalized_path_components(path: &std::path::Path, case_insensitive: bool) -> Vec<String> {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix("//?/UNC/"))
        .or_else(|| raw.strip_prefix(r"\\?\"))
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(&raw);
    stripped
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(|seg| {
            if case_insensitive {
                seg.to_ascii_lowercase()
            } else {
                seg.to_string()
            }
        })
        .collect()
}

/// Returns `true` when `path` is `<local_app_data>/Microsoft/WindowsApps` or inside it.
fn is_windows_apps_path(path: &std::path::Path, local_app_data: Option<&std::path::Path>) -> bool {
    let Some(base) = local_app_data.filter(|p| !p.as_os_str().is_empty()) else {
        return false;
    };
    let apps_dir = base.join("Microsoft").join("WindowsApps");
    let apps_parts = normalized_path_components(&apps_dir, true);
    if apps_parts.is_empty() {
        return false;
    }
    let cand_parts = normalized_path_components(path, true);
    cand_parts.starts_with(&apps_parts)
}

fn path_matches_any_stub(path: &std::path::Path, stub_paths: &[&std::path::Path]) -> bool {
    if stub_paths.is_empty() {
        return false;
    }
    let ci = cfg!(windows);
    let cand_parts = normalized_path_components(path, ci);
    stub_paths
        .iter()
        .any(|stub| cand_parts == normalized_path_components(stub, ci))
}

#[cfg_attr(not(test), allow(dead_code))]
fn is_macos_clt_stub_path(path: &std::path::Path) -> bool {
    let stubs = [
        std::path::Path::new(MACOS_CLT_STUB_PATHS[0]),
        std::path::Path::new(MACOS_CLT_STUB_PATHS[1]),
    ];
    path_matches_any_stub(path, &stubs)
}

fn is_blocked_probe_path(
    path: &std::path::Path,
    local_app_data: Option<&std::path::Path>,
    stub_paths: &[&std::path::Path],
    clt_installed: &mut dyn FnMut() -> bool,
) -> bool {
    if is_windows_apps_path(path, local_app_data) {
        return true;
    }
    #[cfg(windows)]
    if path.exists() {
        if let Ok(canon) = std::fs::canonicalize(path) {
            if is_windows_apps_path(&canon, local_app_data) {
                return true;
            }
        }
    }
    if path_matches_any_stub(path, stub_paths) && !clt_installed() {
        return true;
    }
    false
}

#[cfg(target_os = "macos")]
fn probe_macos_clt_installed(timeout: std::time::Duration) -> bool {
    let mut cmd = crate::cluster_auth::probe_command("/usr/bin/xcode-select");
    cmd.arg("-p");
    matches!(
        run_command_bounded(&mut cmd, timeout),
        ProbeExecOutcome::Output(output) if output.status.success()
    )
}

#[cfg(not(target_os = "macos"))]
fn probe_macos_clt_installed(_timeout: std::time::Duration) -> bool {
    true
}

#[cfg(windows)]
fn filter_windows_probe_path(
    effective_path: &str,
    local_app_data: Option<&std::path::Path>,
) -> String {
    let kept: Vec<std::path::PathBuf> = std::env::split_paths(effective_path)
        .filter(|dir| !dir.as_os_str().is_empty() && !is_windows_apps_path(dir, local_app_data))
        .collect();
    std::env::join_paths(kept)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| effective_path.to_string())
}

#[cfg(windows)]
fn resolve_probe_candidate(
    program: &str,
    filtered_path: &str,
    local_app_data: Option<&std::path::Path>,
    stub_paths: &[&std::path::Path],
    clt_installed: &mut dyn FnMut() -> bool,
    use_git_fast_path: bool,
) -> Option<std::path::PathBuf> {
    if program.is_empty() || program.contains('\0') {
        return None;
    }
    if let Some(explicit) = resolve_explicit_windows_program(program, None, None)
        .ok()
        .flatten()
    {
        let p = std::path::PathBuf::from(&explicit);
        if !is_valid_windows_executable(&p) {
            return None;
        }
        if is_blocked_probe_path(&p, local_app_data, stub_paths, clt_installed) {
            return None;
        }
        return Some(p);
    }

    if use_git_fast_path {
        for base in &[r"C:\Program Files\Git\usr\bin", r"C:\Program Files\Git\bin"] {
            if let Some(found) = probe_candidate_in_dir(std::path::Path::new(base), program) {
                let p = std::path::PathBuf::from(&found);
                if !is_blocked_probe_path(&p, local_app_data, stub_paths, clt_installed) {
                    return Some(p);
                }
            }
        }
    }

    for dir in std::env::split_paths(filtered_path) {
        if dir.as_os_str().is_empty() || is_windows_apps_path(&dir, local_app_data) {
            continue;
        }
        if let Some(found) = probe_candidate_in_dir(&dir, program) {
            let p = std::path::PathBuf::from(&found);
            if !is_blocked_probe_path(&p, local_app_data, stub_paths, clt_installed) {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(windows))]
fn resolve_probe_candidate(
    program: &str,
    path_env: &str,
    local_app_data: Option<&std::path::Path>,
    stub_paths: &[&std::path::Path],
    clt_installed: &mut dyn FnMut() -> bool,
    _use_git_fast_path: bool,
) -> Option<std::path::PathBuf> {
    if program.is_empty() || program.contains('\0') {
        return None;
    }
    if program.contains('/') {
        let p = std::path::PathBuf::from(program);
        if is_blocked_probe_path(&p, local_app_data, stub_paths, clt_installed) {
            return None;
        }
        return Some(p);
    }
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() || is_windows_apps_path(&dir, local_app_data) {
            continue;
        }
        let cand = dir.join(program);
        if !is_executable_file(&cand) {
            continue;
        }
        if is_blocked_probe_path(&cand, local_app_data, stub_paths, clt_installed) {
            continue;
        }
        return Some(cand);
    }
    None
}

fn run_resolved_tool_version_probe(
    resolved: &std::path::Path,
    label: &str,
    filtered_path: Option<&str>,
    timeout: std::time::Duration,
) -> Option<std::process::Output> {
    let mut cmd = crate::cluster_auth::probe_command(resolved);
    if let Some(path_val) = filtered_path {
        cmd.env("PATH", path_val);
    }
    cmd.arg("--version");
    match run_command_bounded(&mut cmd, timeout) {
        ProbeExecOutcome::Output(output) => Some(output),
        ProbeExecOutcome::TimedOut => {
            tracing::warn!(
                tool = %label,
                timeout_secs = timeout.as_secs_f32(),
                "Host tool version probe timed out; treating tool as unavailable"
            );
            None
        }
        ProbeExecOutcome::SpawnFailed => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn probe_single_tool_with_env(
    program: &str,
    timeout: std::time::Duration,
    filtered_path: &str,
    local_app_data: Option<&std::path::Path>,
    stub_paths: &[&std::path::Path],
    clt_installed: &mut dyn FnMut() -> bool,
    use_git_fast_path: bool,
) -> bool {
    let Some(resolved) = resolve_probe_candidate(
        program,
        filtered_path,
        local_app_data,
        stub_paths,
        clt_installed,
        use_git_fast_path,
    ) else {
        return false;
    };
    run_resolved_tool_version_probe(&resolved, program, Some(filtered_path), timeout)
        .is_some_and(|output| output.status.success())
}

fn probe_python_with_env(
    timeout: std::time::Duration,
    filtered_path: &str,
    local_app_data: Option<&std::path::Path>,
    stub_paths: &[&std::path::Path],
    clt_installed: &mut dyn FnMut() -> bool,
    use_git_fast_path: bool,
) -> bool {
    for candidate in ["python", "python3"] {
        let Some(resolved) = resolve_probe_candidate(
            candidate,
            filtered_path,
            local_app_data,
            stub_paths,
            clt_installed,
            use_git_fast_path,
        ) else {
            continue;
        };
        if let Some(output) =
            run_resolved_tool_version_probe(&resolved, candidate, Some(filtered_path), timeout)
        {
            if output.status.success() && is_python3_version_output(&output.stdout) {
                return true;
            }
        }
    }
    false
}

fn detect_host_tools_with_env(
    timeout: std::time::Duration,
    path_env: &str,
    local_app_data: Option<&std::path::Path>,
    stub_paths: &[&std::path::Path],
    probe_clt: &mut dyn FnMut() -> bool,
    use_git_fast_path: bool,
) -> Vec<String> {
    #[cfg(windows)]
    let effective_path = if use_git_fast_path {
        augment_windows_path(path_env)
    } else {
        path_env.to_string()
    };
    #[cfg(windows)]
    let filtered_path = filter_windows_probe_path(&effective_path, local_app_data);
    #[cfg(not(windows))]
    let filtered_path = path_env.to_string();

    let mut clt_cached: Option<bool> = None;
    let mut clt_installed = || -> bool {
        if let Some(cached) = clt_cached {
            cached
        } else {
            let val = probe_clt();
            clt_cached = Some(val);
            val
        }
    };

    HOST_PROBED_TOOLS
        .iter()
        .filter(|&&tool| {
            if tool == "python" {
                probe_python_with_env(
                    timeout,
                    &filtered_path,
                    local_app_data,
                    stub_paths,
                    &mut clt_installed,
                    use_git_fast_path,
                )
            } else {
                probe_single_tool_with_env(
                    tool,
                    timeout,
                    &filtered_path,
                    local_app_data,
                    stub_paths,
                    &mut clt_installed,
                    use_git_fast_path,
                )
            }
        })
        .map(|tool| format!("{}{tool}", crate::placement::TOOL_TAG_PREFIX))
        .collect()
}

/// Runs `<program> --version` bounded by `timeout` (with cluster secrets stripped via
/// [`crate::cluster_auth::probe_command`]) and returns `true` when the subprocess exits 0
/// (skipping Windows Store `WindowsApps` aliases and unconfigured macOS Command Line Tools stubs).
pub fn probe_tool_with_timeout<P: AsRef<std::ffi::OsStr>>(
    program: P,
    timeout: std::time::Duration,
) -> bool {
    let program_str = program.as_ref().to_string_lossy();
    let base_path = std::env::var("PATH").unwrap_or_default();
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    let stubs = default_macos_clt_stubs();
    #[cfg(windows)]
    let filtered_path =
        filter_windows_probe_path(&augment_windows_path(&base_path), local_app_data.as_deref());
    #[cfg(not(windows))]
    let filtered_path = base_path;
    let mut clt_installed = || probe_macos_clt_installed(timeout);
    probe_single_tool_with_env(
        &program_str,
        timeout,
        &filtered_path,
        local_app_data.as_deref(),
        &stubs,
        &mut clt_installed,
        true,
    )
}

/// Probes [`HOST_PROBED_TOOLS`] (`cargo`, `rustc`, `git`, `python`) with [`HOST_PROBE_TIMEOUT`]
/// without consulting the process-wide cache, returning `tool:<name>` tags in
/// [`HOST_PROBED_TOOLS`] order.
pub fn detect_host_tools_uncached() -> Vec<String> {
    let base_path = std::env::var("PATH").unwrap_or_default();
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    let stubs = default_macos_clt_stubs();
    let mut probe_clt = || probe_macos_clt_installed(HOST_PROBE_TIMEOUT);
    detect_host_tools_with_env(
        HOST_PROBE_TIMEOUT,
        &base_path,
        local_app_data.as_deref(),
        &stubs,
        &mut probe_clt,
        true,
    )
}

/// Probes `cargo --version`, `rustc --version`, `git --version` and `python`/`python3 --version`
/// (`Python 3.`) on `PATH` (each bounded by [`HOST_PROBE_TIMEOUT`], skipping `WindowsApps` and
/// macOS Command Line Tools stubs) and returns `tool:<name>` tags for those that succeed.
pub fn detect_host_tools() -> Vec<String> {
    #[cfg(test)]
    if let Some(override_tags) = TEST_TOOL_PROBE.with(|c| c.borrow().clone()) {
        return override_tags;
    }
    static DETECTED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    DETECTED.get_or_init(detect_host_tools_uncached).clone()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BlenderProbeResult {
    Version(String),
    SucceededWithoutVersion,
    Failed,
    TimedOut,
}

fn probe_blender_with_timeout<P: AsRef<std::ffi::OsStr>>(
    program: P,
    timeout: std::time::Duration,
) -> BlenderProbeResult {
    let program_ref = program.as_ref();
    let mut cmd = crate::cluster_auth::probe_command(program_ref);
    cmd.arg("--version");
    match run_command_bounded(&mut cmd, timeout) {
        ProbeExecOutcome::Output(output) => {
            if output.status.success() {
                if let Ok(text) = std::str::from_utf8(&output.stdout) {
                    if let Some(first_line) = text.lines().next() {
                        let trimmed = first_line.trim();
                        if trimmed.starts_with("Blender") {
                            return BlenderProbeResult::Version(trimmed.to_string());
                        }
                    }
                }
                BlenderProbeResult::SucceededWithoutVersion
            } else {
                BlenderProbeResult::Failed
            }
        }
        ProbeExecOutcome::TimedOut => {
            tracing::warn!(
                path = %program_ref.to_string_lossy(),
                timeout_secs = timeout.as_secs_f32(),
                "Blender version probe timed out; treating Blender as unavailable"
            );
            BlenderProbeResult::TimedOut
        }
        ProbeExecOutcome::SpawnFailed => BlenderProbeResult::Failed,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BlenderResolution {
    /// An explicit argument or environment variable override was set to a non-empty path that
    /// does not point to an existing regular file. Do not fall through to host installations.
    InvalidOverride,
    /// Found a concrete Blender executable file on disk, along with its fallback version label.
    File {
        path: std::path::PathBuf,
        fallback_label: String,
    },
    /// No override was set and no standard OS installation path matched; try `blender` on `PATH`.
    NotFoundInStandardPaths,
}

fn resolve_blender_candidate(explicit_path: Option<&str>) -> BlenderResolution {
    resolve_blender_candidate_with_env(explicit_path, |key| std::env::var(key).ok())
}

fn resolve_blender_candidate_with_env<F>(
    explicit_path: Option<&str>,
    env_lookup: F,
) -> BlenderResolution
where
    F: Fn(&str) -> Option<String>,
{
    // 1. Check explicit path override. If non-empty and missing, do not fall through.
    if let Some(path_str) = explicit_path {
        let trimmed = path_str.trim();
        if !trimmed.is_empty() {
            let p = std::path::PathBuf::from(trimmed);
            if p.is_file() {
                return BlenderResolution::File {
                    path: p,
                    fallback_label: "Blender (Custom Path)".to_string(),
                };
            }
            return BlenderResolution::InvalidOverride;
        }
    }

    // 2. Check environment variable overrides in precedence order.
    // The first non-empty variable is authoritative; if it points at no file, do not fall through.
    for env_var in &[
        "RUSTY_GRID_BLENDER_PATH",
        "OXIDE_SWARM_BLENDER_PATH",
        "BLENDER_PATH",
    ] {
        if let Some(env_path) = env_lookup(env_var) {
            let trimmed = env_path.trim();
            if !trimmed.is_empty() {
                let p = std::path::PathBuf::from(trimmed);
                if p.is_file() {
                    return BlenderResolution::File {
                        path: p,
                        fallback_label: "Blender (Env Path)".to_string(),
                    };
                }
                return BlenderResolution::InvalidOverride;
            }
        }
    }

    // 3. Platform standard paths
    #[cfg(windows)]
    {
        let mut search_dirs = Vec::new();
        if let Ok(pf) = std::env::var("ProgramFiles") {
            search_dirs.push(std::path::PathBuf::from(pf).join("Blender Foundation"));
        }
        if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
            search_dirs.push(std::path::PathBuf::from(pf86).join("Blender Foundation"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            search_dirs.push(
                std::path::PathBuf::from(local)
                    .join("Programs")
                    .join("Blender Foundation"),
            );
        }
        search_dirs.push(std::path::PathBuf::from(
            r"C:\Program Files\Blender Foundation",
        ));

        for base_dir in search_dirs {
            if base_dir.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&base_dir) {
                    let mut version_dirs: Vec<std::path::PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.is_dir()
                                && p.file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .starts_with("Blender")
                        })
                        .collect();

                    // Sort descending so newer versions (e.g. 4.5) precede older versions (e.g. 4.2)
                    version_dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));

                    for dir in version_dirs {
                        let candidate = dir.join("blender.exe");
                        if candidate.is_file() {
                            let dir_name = dir
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "Blender".to_string());
                            return BlenderResolution::File {
                                path: candidate,
                                fallback_label: dir_name,
                            };
                        }
                    }
                }
            }
        }

        // Check Steam standard path
        let steam_blender = std::path::PathBuf::from(
            r"C:\Program Files (x86)\Steam\steamapps\common\Blender\blender.exe",
        );
        if steam_blender.is_file() {
            return BlenderResolution::File {
                path: steam_blender,
                fallback_label: "Blender (Steam)".to_string(),
            };
        }
    }

    #[cfg(target_os = "macos")]
    {
        for app_path in &[
            "/Applications/Blender.app/Contents/MacOS/Blender",
            "/Applications/Blender/Blender.app/Contents/MacOS/Blender",
        ] {
            let p = std::path::PathBuf::from(app_path);
            if p.is_file() {
                return BlenderResolution::File {
                    path: p,
                    fallback_label: "Blender".to_string(),
                };
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for linux_path in &[
            "/usr/bin/blender",
            "/usr/local/bin/blender",
            "/snap/bin/blender",
        ] {
            let p = std::path::PathBuf::from(linux_path);
            if p.is_file() {
                return BlenderResolution::File {
                    path: p,
                    fallback_label: "Blender".to_string(),
                };
            }
        }
    }

    BlenderResolution::NotFoundInStandardPaths
}

/// Resolves the file path to the host Blender executable using the shared resolution order:
/// explicit path override -> environment variable overrides (`RUSTY_GRID_BLENDER_PATH`,
/// `OXIDE_SWARM_BLENDER_PATH`, `BLENDER_PATH`) -> OS standard installation paths -> `PATH`.
///
/// If a non-empty explicit path or environment variable override is set but does not point to an
/// existing regular file, returns `None` rather than falling through to host installations.
pub fn resolve_blender_binary(explicit_path: Option<&str>) -> Option<std::path::PathBuf> {
    match resolve_blender_candidate(explicit_path) {
        BlenderResolution::InvalidOverride => None,
        BlenderResolution::File { path, .. } => Some(path),
        BlenderResolution::NotFoundInStandardPaths => {
            if probe_blender_binary("blender").0 {
                Some(std::path::PathBuf::from("blender"))
            } else {
                None
            }
        }
    }
}

/// Discovers Blender executable and queries its version.
pub fn detect_blender(explicit_path: Option<&str>) -> (bool, Option<String>) {
    match resolve_blender_candidate(explicit_path) {
        BlenderResolution::InvalidOverride => (false, None),
        BlenderResolution::File {
            path,
            fallback_label,
        } => match probe_blender_with_timeout(&path, HOST_PROBE_TIMEOUT) {
            BlenderProbeResult::Version(ver) => (true, Some(ver)),
            BlenderProbeResult::TimedOut => (false, None),
            BlenderProbeResult::SucceededWithoutVersion | BlenderProbeResult::Failed => {
                (true, Some(fallback_label))
            }
        },
        BlenderResolution::NotFoundInStandardPaths => probe_blender_binary("blender"),
    }
}

/// Probes a Blender executable candidate by running `<program> --version` with secrets stripped.
pub fn probe_blender_binary<P: AsRef<std::ffi::OsStr>>(program: P) -> (bool, Option<String>) {
    match probe_blender_with_timeout(program, HOST_PROBE_TIMEOUT) {
        BlenderProbeResult::Version(ver) => (true, Some(ver)),
        BlenderProbeResult::SucceededWithoutVersion => (true, Some("Blender".to_string())),
        BlenderProbeResult::Failed | BlenderProbeResult::TimedOut => (false, None),
    }
}

pub fn query_blender_version<P: AsRef<std::ffi::OsStr>>(program: P) -> Option<String> {
    match probe_blender_with_timeout(program, HOST_PROBE_TIMEOUT) {
        BlenderProbeResult::Version(ver) => Some(ver),
        BlenderProbeResult::SucceededWithoutVersion
        | BlenderProbeResult::Failed
        | BlenderProbeResult::TimedOut => None,
    }
}

fn probe_blender_version_from_path(path: Option<&str>) -> Option<String> {
    let path_str = path?;
    query_blender_version(std::path::Path::new(path_str))
}

/// Inspects host GPU dedicated VRAM in Megabytes.
pub fn detect_gpu_vram_mb() -> Option<u64> {
    // 1. Probe nvidia-smi
    let mut cmd = crate::cluster_auth::probe_command("nvidia-smi");
    cmd.arg("--query-gpu=memory.total")
        .arg("--format=csv,noheader,nounits");
    if let Some(output) = run_host_probe(&mut cmd, "nvidia-smi --query-gpu=memory.total") {
        if output.status.success() {
            if let Ok(text) = std::str::from_utf8(&output.stdout) {
                for line in text.lines() {
                    if let Ok(mb) = line.trim().parse::<u64>() {
                        if mb > 0 {
                            return Some(mb);
                        }
                    }
                }
            }
        }
    }

    // 2. Linux sysfs: /sys/class/drm/card0/device/mem_info_vram_total
    #[cfg(target_os = "linux")]
    {
        for card_idx in 0..4 {
            let path = format!("/sys/class/drm/card{card_idx}/device/mem_info_vram_total");
            if let Ok(bytes_str) = std::fs::read_to_string(&path) {
                if let Ok(bytes) = bytes_str.trim().parse::<u64>() {
                    if let Some(mb) = bytes_to_mb(bytes) {
                        return Some(mb);
                    }
                }
            }
        }
    }

    None
}

/// Returns `true` when `dir` is an existing directory containing a CUDA compiler (`bin/nvcc` or
/// `bin/nvcc.exe`) or header (`include/cuda.h`).
fn cuda_dir_has_toolkit(dir: &std::path::Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    #[cfg(windows)]
    let nvcc = dir.join("bin").join("nvcc.exe");
    #[cfg(not(windows))]
    let nvcc = dir.join("bin").join("nvcc");
    nvcc.is_file() || dir.join("include").join("cuda.h").is_file()
}

/// Discovers whether NVIDIA CUDA toolkit/runtime is available on host.
pub fn detect_cuda_support(has_gpu: bool) -> bool {
    // 1. Check CUDA_PATH or CUDA_HOME environment variables
    for env_key in &["CUDA_PATH", "CUDA_HOME", "CUDA_ROOT"] {
        if let Ok(cuda_dir) = std::env::var(env_key) {
            let trimmed = cuda_dir.trim();
            if !trimmed.is_empty() && cuda_dir_has_toolkit(std::path::Path::new(trimmed)) {
                return true;
            }
        }
    }

    // 2. Probe nvcc compiler on PATH
    let mut nvcc_cmd = crate::cluster_auth::probe_command("nvcc");
    nvcc_cmd.arg("--version");
    if let Some(output) = run_host_probe(&mut nvcc_cmd, "nvcc --version") {
        if output.status.success() {
            return true;
        }
    }

    // 3. Platform standard paths
    #[cfg(windows)]
    {
        let cuda_base = std::path::Path::new(r"C:\Program Files\NVIDIA GPU Computing Toolkit\CUDA");
        if cuda_base.is_dir() {
            if let Ok(entries) = std::fs::read_dir(cuda_base) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        return true;
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if std::path::Path::new("/usr/local/cuda").exists() {
            return true;
        }
    }

    // 4. If has_gpu is true and nvidia-smi ran successfully, NVIDIA driver provides CUDA runtime
    if has_gpu {
        let mut smi_cmd = crate::cluster_auth::probe_command("nvidia-smi");
        if let Some(output) = run_host_probe(&mut smi_cmd, "nvidia-smi") {
            if output.status.success() {
                return true;
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskRequirements;

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_capabilities_detect_default() {
        let caps = WorkerCapabilities::detect(None, None, false);
        assert!(!caps.name.is_empty(), "Worker name should not be empty");
        assert!(caps.cpu_cores >= 1, "CPU cores must be >= 1");
        assert!(caps.ram_mb > 0, "RAM MB must be positive");
        assert!(
            !caps.is_simulated_gpu,
            "Simulated GPU must be false by default"
        );
    }

    #[test]
    fn test_pick_worker_name_prefers_os_hostname_and_skips_useless_values() {
        let some = |s: &str| Some(s.to_string());
        // The OS hostname wins even when the env vars are set.
        assert_eq!(
            pick_worker_name(some("mac-mini"), some("from-env"), some("WINBOX"), 7),
            "mac-mini"
        );
        // Env fallbacks keep their old order.
        assert_eq!(
            pick_worker_name(None, some("from-env"), some("WINBOX"), 7),
            "from-env"
        );
        assert_eq!(pick_worker_name(None, None, some("WINBOX"), 7), "WINBOX");
        // Blank and "localhost" (Android default) are not names.
        assert_eq!(
            pick_worker_name(some("  "), some(""), some("Localhost"), 7),
            "worker-7"
        );
        assert_eq!(
            pick_worker_name(some("localhost"), None, some("WINBOX"), 7),
            "WINBOX"
        );
        // Whitespace is trimmed; nothing at all falls back to the pid.
        assert_eq!(pick_worker_name(some(" box \n"), None, None, 7), "box");
        assert_eq!(pick_worker_name(None, None, None, 4242), "worker-4242");
    }

    #[test]
    fn test_detect_worker_name_uses_real_hostname_not_pid() {
        let name = detect_worker_name();
        assert!(!name.is_empty());
        if let Some(host) = sysinfo::System::host_name() {
            let host = host.trim();
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                assert_eq!(name, host, "worker name must come from the OS hostname");
            }
        }
    }

    #[test]
    fn test_bytes_to_mb_rounds_down_and_rejects_noise() {
        assert_eq!(bytes_to_mb(0), None);
        assert_eq!(bytes_to_mb(1024 * 1024 - 1), None);
        assert_eq!(bytes_to_mb(1024 * 1024), Some(1));
        assert_eq!(bytes_to_mb(64 * 1024 * 1024 * 1024), Some(65536));
        assert_eq!(bytes_to_mb(u64::MAX), Some(u64::MAX / (1024 * 1024)));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_detect_system_ram_matches_sysinfo_total_memory() {
        // This is the code path Windows relies on (no /proc, no sysctl): the figure must be the
        // OS-reported total, not the old hard-coded 8192 MB fallback.
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        let expected = sys.total_memory() / (1024 * 1024);
        if expected > 0 {
            assert_eq!(detect_system_ram_mb(), expected);
        }
        assert!(detect_system_ram_mb() > 0);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_capabilities_detect_cores_override() {
        let caps = WorkerCapabilities::detect(Some("worker-test".into()), Some(16), false);
        assert_eq!(caps.name, "worker-test");
        assert_eq!(caps.cpu_cores, 16);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_capabilities_detect_simulate_gpu() {
        let caps = WorkerCapabilities::detect(Some("gpu-worker".into()), Some(4), true);
        assert_eq!(caps.name, "gpu-worker");
        assert!(caps.has_gpu);
        assert!(caps.is_simulated_gpu);
        assert!(caps.gpu_device_name.is_some());
        assert!(caps.can_execute_gpu());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns a process")]
    fn test_capabilities_hardware_overrides() {
        let overrides = HardwareOverrides {
            name: Some("custom-node".into()),
            cores: Some(32),
            ram_mb: Some(65536),
            gpu: None,
            no_gpu: false,
            simulate_gpu: true,
            gpu_name: Some("Custom Tensor Node".into()),
            ..Default::default()
        };
        let caps = WorkerCapabilities::detect_with_overrides(overrides);
        assert_eq!(caps.name, "custom-node");
        assert_eq!(caps.cpu_cores, 32);
        assert_eq!(caps.ram_mb, 65536);
        assert!(caps.has_gpu);
        assert!(caps.is_simulated_gpu);
        assert_eq!(caps.gpu_device_name.as_deref(), Some("Custom Tensor Node"));

        // Test no_gpu takes precedence
        let no_gpu_overrides = HardwareOverrides {
            no_gpu: true,
            simulate_gpu: true,
            ..Default::default()
        };
        let caps_no_gpu = WorkerCapabilities::detect_with_overrides(no_gpu_overrides);
        assert!(!caps_no_gpu.has_gpu);
        assert!(!caps_no_gpu.is_simulated_gpu);
        assert!(caps_no_gpu.gpu_device_name.is_none());
    }

    #[test]
    fn test_capabilities_satisfies_cpu_requirements() {
        let caps = WorkerCapabilities::new("worker", 4, 8192, false, false, None);

        let req_less = TaskRequirements::generic(2, 60);
        let req_exact = TaskRequirements::generic(4, 60);
        let req_more = TaskRequirements::generic(8, 60);

        assert!(caps.satisfies(&req_less));
        assert!(caps.satisfies(&req_exact));
        assert!(!caps.satisfies(&req_more));
    }

    #[test]
    fn test_capabilities_satisfies_ram_requirements() {
        let caps = WorkerCapabilities::new("worker", 4, 4096, false, false, None);

        let mut req_pass = TaskRequirements::generic(2, 60);
        req_pass.ram_mb = 2048;

        let mut req_fail = TaskRequirements::generic(2, 60);
        req_fail.ram_mb = 8192;

        assert!(caps.satisfies(&req_pass));
        assert!(!caps.satisfies(&req_fail));
    }

    #[test]
    fn test_capabilities_satisfies_gpu_requirements() {
        let cpu_worker = WorkerCapabilities::new("cpu-worker", 8, 16384, false, false, None);
        let gpu_worker = WorkerCapabilities::new(
            "gpu-worker",
            8,
            16384,
            true,
            true,
            Some("Simulated Virtual GPU".into()),
        );

        let generic_req = TaskRequirements::generic(2, 60);
        let gpu_req = TaskRequirements::gpu(60);

        // CPU worker satisfies generic tasks, but NEVER GPU tasks (AC4 verification)
        assert!(cpu_worker.satisfies(&generic_req));
        assert!(!cpu_worker.satisfies(&gpu_req));

        // GPU worker satisfies both generic and GPU tasks
        assert!(gpu_worker.satisfies(&generic_req));
        assert!(gpu_worker.satisfies(&gpu_req));
    }

    #[test]
    fn test_capabilities_satisfies_vram_requirements() {
        let cpu_worker = WorkerCapabilities::new("cpu-worker", 8, 16384, false, false, None);
        let gpu_no_vram = WorkerCapabilities::new("gpu-unknown", 8, 16384, true, true, None);
        let gpu_8g = WorkerCapabilities::new("gpu-8g", 8, 16384, true, false, Some("RTX".into()))
            .with_vram_mb(Some(8_192));

        let generic_gpu = TaskRequirements::gpu(60);
        let req_4g = TaskRequirements::gpu(60).with_vram_mb(4_096);
        let req_8g = TaskRequirements::gpu(60).with_vram_mb(8_192);
        let req_16g = TaskRequirements::gpu(60).with_vram_mb(16_384);
        let req_implicit_gpu = TaskRequirements {
            vram_mb: Some(2_048),
            ..TaskRequirements::generic(1, 60)
        };

        assert!(gpu_no_vram.satisfies(&generic_gpu));
        assert!(!gpu_no_vram.satisfies(&req_4g));

        assert!(gpu_8g.satisfies(&generic_gpu));
        assert!(gpu_8g.satisfies(&req_4g));
        assert!(gpu_8g.satisfies(&req_8g));
        assert!(!gpu_8g.satisfies(&req_16g));
        assert!(gpu_8g.satisfies(&req_implicit_gpu));

        assert!(!cpu_worker.satisfies(&req_implicit_gpu));
        assert!(!cpu_worker.satisfies(&req_4g));
    }

    #[test]
    fn test_capabilities_serialization_roundtrip() {
        let mut caps = WorkerCapabilities::new(
            "worker-serde",
            8,
            16384,
            true,
            true,
            Some("Simulated Virtual GPU".into()),
        );
        caps = caps.with_mobile(Some(MobileCapabilities {
            os_version: "Android 14".into(),
            soc_model: "Snapdragon 8 Gen 2".into(),
            battery_pct: Some(85),
            is_charging: Some(true),
            thermal_throttled: false,
        }));

        let json = serde_json::to_string(&caps).expect("Failed to serialize");
        let deserialized: WorkerCapabilities =
            serde_json::from_str(&json).expect("Failed to deserialize");

        assert_eq!(caps, deserialized);
        assert_eq!(deserialized.mobile.as_ref().unwrap().battery_pct, Some(85));
    }

    #[test]
    fn test_mobile_detection_safe_non_panicking() {
        let mob = detect_mobile_capabilities();
        // Should not panic, can be Some or None depending on OS
        if let Some(m) = mob {
            assert!(!m.os_version.is_empty());
            assert!(!m.soc_model.is_empty());
        }
        // The live re-read must agree with the full probe about whether this is a mobile device.
        assert_eq!(
            detect_live_mobile_status().is_some(),
            detect_mobile_capabilities().is_some()
        );
    }

    #[test]
    fn test_live_status_replaces_only_the_fast_changing_fields() {
        let snapshot = MobileCapabilities {
            os_version: "Android 14".into(),
            soc_model: "Snapdragon 8 Gen 2".into(),
            battery_pct: Some(90),
            is_charging: Some(true),
            thermal_throttled: false,
        };
        let live = snapshot.with_live_status(MobileLiveStatus {
            battery_pct: Some(4),
            is_charging: Some(false),
            thermal_throttled: true,
            battery_temperature: Some(41.0),
            network_type: Some("cellular".into()),
            battery_tier: Some(BatteryTier::Critical),
            thermal_tier: Some(ThermalTier::Hot),
        });
        assert_eq!(live.os_version, "Android 14");
        assert_eq!(live.soc_model, "Snapdragon 8 Gen 2");
        assert_eq!(live.battery_pct, Some(4));
        assert_eq!(live.is_charging, Some(false));
        assert!(live.thermal_throttled);
        assert_eq!(live.live_status().battery_pct, Some(4));
        // The original snapshot is untouched.
        assert_eq!(snapshot.battery_pct, Some(90));
    }

    #[test]
    fn test_battery_and_thermal_tier_computations() {
        // Battery tiers
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(80), Some(false)),
            BatteryTier::Normal
        );
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(50), Some(false)),
            BatteryTier::Normal
        );
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(49), Some(false)),
            BatteryTier::Low
        );
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(30), Some(false)),
            BatteryTier::Low
        );
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(29), Some(false)),
            BatteryTier::SubLow
        );
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(15), Some(false)),
            BatteryTier::SubLow
        );
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(14), Some(false)),
            BatteryTier::Critical
        );
        // Charging overrides battery percentage
        assert_eq!(
            MobileLiveStatus::compute_battery_tier(Some(10), Some(true)),
            BatteryTier::Normal
        );

        // Thermal tiers
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(Some(35.0), false),
            ThermalTier::Normal
        );
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(Some(37.0), false),
            ThermalTier::Normal
        );
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(Some(38.0), false),
            ThermalTier::Warm
        );
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(Some(40.0), false),
            ThermalTier::Warm
        );
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(Some(41.0), false),
            ThermalTier::Hot
        );
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(Some(42.0), false),
            ThermalTier::Hot
        );
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(Some(43.0), false),
            ThermalTier::Critical
        );
        assert_eq!(
            MobileLiveStatus::compute_thermal_tier(None, true),
            ThermalTier::Warm
        );

        // Effective concurrency C_eff = min(C_bat, C_therm)
        assert_eq!(
            calculate_effective_concurrency(8, BatteryTier::Normal, ThermalTier::Normal),
            8
        );
        assert_eq!(
            calculate_effective_concurrency(8, BatteryTier::Low, ThermalTier::Normal),
            4
        );
        assert_eq!(
            calculate_effective_concurrency(8, BatteryTier::SubLow, ThermalTier::Warm),
            1
        );
        assert_eq!(
            calculate_effective_concurrency(8, BatteryTier::Low, ThermalTier::Hot),
            1
        );
        assert_eq!(
            calculate_effective_concurrency(8, BatteryTier::Critical, ThermalTier::Normal),
            0
        );
        assert_eq!(
            calculate_effective_concurrency(8, BatteryTier::Normal, ThermalTier::Critical),
            0
        );

        // Keepalive intervals
        assert_eq!(
            calculate_keepalive_interval("wifi", 0),
            Duration::from_secs(60)
        );
        assert_eq!(
            calculate_keepalive_interval("wifi-5g", 0),
            Duration::from_secs(60)
        );
        assert_eq!(
            calculate_keepalive_interval("wi-fi 5g", 0),
            Duration::from_secs(60)
        );
        assert_eq!(
            calculate_keepalive_interval("wlan-5g", 0),
            Duration::from_secs(60)
        );
        assert_eq!(
            calculate_keepalive_interval("wifi 5ghz", 0),
            Duration::from_secs(60)
        );
        assert_eq!(
            calculate_keepalive_interval("wifi", 1),
            Duration::from_secs(10)
        );
        assert_eq!(
            calculate_keepalive_interval("ethernet", 0),
            Duration::from_secs(60)
        );
        assert_eq!(
            calculate_keepalive_interval("ethernet", 2),
            Duration::from_secs(10)
        );
        assert_eq!(
            calculate_keepalive_interval("cellular", 0),
            Duration::from_secs(25)
        );
        assert_eq!(
            calculate_keepalive_interval("5g", 0),
            Duration::from_secs(25)
        );
        assert_eq!(
            calculate_keepalive_interval("5G NR", 0),
            Duration::from_secs(25)
        );
        assert_eq!(
            calculate_keepalive_interval("5G LTE", 1),
            Duration::from_secs(10)
        );

        let wifi_status = MobileLiveStatus {
            network_type: Some("wifi".into()),
            ..Default::default()
        };
        assert_eq!(
            wifi_status.recommended_keepalive_interval(0),
            Duration::from_secs(60)
        );
        assert_eq!(
            wifi_status.recommended_keepalive_interval(1),
            Duration::from_secs(10)
        );
        assert_eq!(
            wifi_status.recommended_keepalive_interval_or(1, Duration::from_secs(1)),
            Duration::from_secs(10)
        );

        let laptop_status = MobileLiveStatus {
            battery_pct: Some(80),
            is_charging: Some(false),
            network_type: None,
            ..Default::default()
        };
        assert_eq!(laptop_status.adaptive_keepalive_interval(0), None);
        assert_eq!(laptop_status.adaptive_keepalive_interval(1), None);
        assert_eq!(
            laptop_status.recommended_keepalive_interval_or(0, Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert_eq!(
            laptop_status.recommended_keepalive_interval_or(1, Duration::from_secs(1)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn test_running_fan_is_not_thermal_throttling() {
        // Fans and unknown devices never count, whatever their state.
        assert!(!cooling_device_indicates_throttling("Fan", 3));
        assert!(!cooling_device_indicates_throttling("pwm-fan", 1));
        assert!(!cooling_device_indicates_throttling("", 5));
        assert!(!cooling_device_indicates_throttling("Battery", 2));
        // An idle processor device is not throttling either.
        assert!(!cooling_device_indicates_throttling("Processor", 0));
        // CPU/GPU frequency capping and idle injection are.
        assert!(cooling_device_indicates_throttling("Processor\n", 1));
        assert!(cooling_device_indicates_throttling("thermal-cpufreq-0", 2));
        assert!(cooling_device_indicates_throttling("cpu-isolate0", 1));
        assert!(cooling_device_indicates_throttling("devfreq-gpu", 1));
        assert!(cooling_device_indicates_throttling("intel_powerclamp", 10));
    }

    #[test]
    fn test_capabilities_3d_extensions_default() {
        let caps = WorkerCapabilities::new("worker-3d", 4, 8192, false, false, None);
        assert!(!caps.has_blender);
        assert!(caps.blender_version.is_none());
        assert!(caps.vram_mb.is_none());
        assert!(!caps.has_cuda);
    }

    #[test]
    fn test_capabilities_3d_builders() {
        let caps =
            WorkerCapabilities::new("worker-3d", 8, 16384, true, false, Some("RTX 4090".into()))
                .with_blender(true, Some("Blender 4.5.4 LTS".into()))
                .with_vram_mb(Some(24576))
                .with_cuda(true);

        assert!(caps.has_blender);
        assert_eq!(caps.blender_version.as_deref(), Some("Blender 4.5.4 LTS"));
        assert_eq!(caps.vram_mb, Some(24576));
        assert!(caps.has_cuda);
    }

    #[test]
    fn test_capabilities_json_backward_compatibility() {
        // Legacy JSON missing has_blender, blender_version, vram_mb, has_cuda
        let legacy_json = r#"{
            "name": "legacy-worker",
            "cpu_cores": 4,
            "ram_mb": 8192,
            "has_gpu": false,
            "is_simulated_gpu": false,
            "gpu_device_name": null,
            "tags": []
        }"#;

        let caps: WorkerCapabilities =
            serde_json::from_str(legacy_json).expect("Deserialization failed");
        assert_eq!(caps.name, "legacy-worker");
        assert_eq!(caps.cpu_cores, 4);
        assert_eq!(caps.ram_mb, 8192);
        assert!(!caps.has_blender);
        assert!(caps.blender_version.is_none());
        assert!(caps.vram_mb.is_none());
        assert!(!caps.has_cuda);
    }

    #[test]
    fn test_capabilities_json_roundtrip_with_3d() {
        let caps =
            WorkerCapabilities::new("3d-worker", 16, 32768, true, false, Some("RTX 5090".into()))
                .with_3d_capabilities(true, Some("Blender 4.5".into()), Some(32768), true);

        let json = serde_json::to_string(&caps).expect("Failed to serialize");
        let deserialized: WorkerCapabilities =
            serde_json::from_str(&json).expect("Failed to deserialize");

        assert_eq!(caps, deserialized);
        assert!(deserialized.has_blender);
        assert_eq!(deserialized.blender_version.as_deref(), Some("Blender 4.5"));
        assert_eq!(deserialized.vram_mb, Some(32768));
        assert!(deserialized.has_cuda);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_capabilities_detect_with_blender_overrides() {
        let overrides = HardwareOverrides {
            blender: Some(true),
            blender_version: Some("Blender 4.5 Custom".into()),
            ..Default::default()
        };
        let caps = WorkerCapabilities::detect_with_overrides(overrides);
        assert!(caps.has_blender);
        assert_eq!(caps.blender_version.as_deref(), Some("Blender 4.5 Custom"));

        let no_blender_overrides = HardwareOverrides {
            no_blender: true,
            blender: Some(true),
            blender_version: Some("Should be ignored".into()),
            ..Default::default()
        };
        let caps_disabled = WorkerCapabilities::detect_with_overrides(no_blender_overrides);
        assert!(!caps_disabled.has_blender);
        assert!(caps_disabled.blender_version.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_capabilities_detect_with_vram_and_cuda_overrides() {
        let overrides = HardwareOverrides {
            gpu: Some(true),
            vram_mb: Some(16384),
            cuda: Some(true),
            ..Default::default()
        };
        let caps = WorkerCapabilities::detect_with_overrides(overrides);
        assert!(caps.has_gpu);
        assert_eq!(caps.vram_mb, Some(16384));
        assert!(caps.has_cuda);

        let overrides_no_cuda = HardwareOverrides {
            gpu: Some(true),
            vram_mb: Some(8192),
            cuda: Some(true),
            no_cuda: true,
            ..Default::default()
        };
        let caps_no_cuda = WorkerCapabilities::detect_with_overrides(overrides_no_cuda);
        assert!(!caps_no_cuda.has_cuda);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_capabilities_no_gpu_dominates_vram_and_cuda() {
        let overrides = HardwareOverrides {
            no_gpu: true,
            vram_mb: Some(32768),
            cuda: Some(true),
            ..Default::default()
        };
        let caps = WorkerCapabilities::detect_with_overrides(overrides);
        assert!(!caps.has_gpu);
        assert!(caps.vram_mb.is_none(), "no_gpu must strip vram_mb");
        assert!(!caps.has_cuda, "no_gpu must force has_cuda to false");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns a process")]
    fn test_detect_blender_non_panicking() {
        let (has_blender, ver) = detect_blender(None);
        if has_blender {
            assert!(ver.is_some());
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: sysinfo queries the host system")]
    fn test_stale_blender_override_returns_none_and_false_without_fallthrough() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("stale_missing_blender_404.exe");
        let missing_str = missing.to_string_lossy().to_string();
        let existing_file = dir.path().join("fake_blender_file.exe");
        std::fs::write(&existing_file, b"not-a-real-blender").expect("write fake file");
        let existing_str = existing_file.to_string_lossy().to_string();

        // 1. Stale explicit_path returns None / (false, None) without falling through to host or env.
        assert_eq!(resolve_blender_binary(Some(&missing_str)), None);
        assert_eq!(detect_blender(Some(&missing_str)), (false, None));
        let stale_caps = WorkerCapabilities::detect_with_overrides(HardwareOverrides {
            blender_path: Some(missing_str.clone()),
            ..Default::default()
        });
        assert!(!stale_caps.has_blender);
        assert!(stale_caps.blender_version.is_none());

        // 2. Valid explicit_path resolves on both sides.
        assert_eq!(
            resolve_blender_binary(Some(&existing_str)),
            Some(existing_file.clone()),
            "valid explicit_path must resolve to the file"
        );
        let (has_valid, ver_valid) = detect_blender(Some(&existing_str));
        assert!(
            has_valid,
            "valid explicit_path file must report has_blender"
        );
        assert!(ver_valid.is_some());
        let valid_caps = WorkerCapabilities::detect_with_overrides(HardwareOverrides {
            blender_path: Some(existing_str.clone()),
            ..Default::default()
        });
        assert!(valid_caps.has_blender);
        assert!(valid_caps.blender_version.is_some());

        // 3. Stale explicit_path does not fall through even when BLENDER_PATH points to an existing file.
        let res_stale_explicit = resolve_blender_candidate_with_env(Some(&missing_str), |k| {
            (k == "BLENDER_PATH").then(|| existing_str.clone())
        });
        assert!(matches!(
            res_stale_explicit,
            BlenderResolution::InvalidOverride
        ));

        // 4. Stale env override in any of the three variables returns InvalidOverride without falling through.
        for &var in &[
            "RUSTY_GRID_BLENDER_PATH",
            "OXIDE_SWARM_BLENDER_PATH",
            "BLENDER_PATH",
        ] {
            let res = resolve_blender_candidate_with_env(None, |k| {
                (k == var).then(|| missing_str.clone())
            });
            assert!(
                matches!(res, BlenderResolution::InvalidOverride),
                "stale {var} must not fall through"
            );

            let res_valid = resolve_blender_candidate_with_env(None, |k| {
                (k == var).then(|| existing_str.clone())
            });
            assert!(
                matches!(res_valid, BlenderResolution::File { ref path, .. } if path == &existing_file),
                "valid {var} must resolve to the file"
            );
        }

        // 5. Higher-precedence stale override (RUSTY_GRID_BLENDER_PATH) does not fall through to
        //    lower-precedence valid override (BLENDER_PATH).
        let res_prec = resolve_blender_candidate_with_env(None, |k| match k {
            "RUSTY_GRID_BLENDER_PATH" => Some(missing_str.clone()),
            "BLENDER_PATH" => Some(existing_str.clone()),
            _ => None,
        });
        assert!(matches!(res_prec, BlenderResolution::InvalidOverride));
    }

    #[test]
    fn test_register_bincode_roundtrip_all_mobile_battery_combinations() {
        use crate::protocol::{
            deserialize_message, serialize_message, InboundMessage, ProtocolCapabilities,
            WireCodec, WorkerMessage, PROTOCOL_VERSION_CURRENT,
        };
        use uuid::Uuid;

        let worker_id = Uuid::new_v4();
        let combinations = [
            (None, None),
            (Some(80), None),
            (None, Some(true)),
            (Some(100), Some(false)),
            (Some(80), Some(true)),
        ];

        for (battery_pct, is_charging) in combinations {
            let caps = WorkerCapabilities::new(
                "mac-worker",
                10,
                16384,
                true,
                false,
                Some("Apple M2 Pro".into()),
            )
            .with_mobile(Some(MobileCapabilities {
                os_version: "macOS 15.1".into(),
                soc_model: "Apple M2 Pro".into(),
                battery_pct,
                is_charging,
                thermal_throttled: false,
            }))
            .with_3d_capabilities(
                true,
                Some("Blender 4.5.4 LTS".into()),
                Some(16384),
                false,
            );

            let msg = WorkerMessage::Register {
                worker_id,
                capabilities: caps,
                protocol_version: PROTOCOL_VERSION_CURRENT,
                features: ProtocolCapabilities::all_supported(),
            };

            let bytes = serialize_message(&msg, WireCodec::Bincode)
                .expect("bincode serialization of WorkerMessage::Register failed");

            let (decoded_worker, codec) = deserialize_message::<WorkerMessage>(&bytes)
                .expect("bincode deserialization of WorkerMessage::Register failed");
            assert_eq!(codec, WireCodec::Bincode);
            assert_eq!(decoded_worker, msg);

            let (decoded_inbound, inbound_codec) = deserialize_message::<InboundMessage>(&bytes)
                .expect("bincode deserialization of InboundMessage::Worker(Register) failed");
            assert_eq!(inbound_codec, WireCodec::Bincode);
            assert_eq!(decoded_inbound, InboundMessage::Worker(msg));
        }
    }

    #[test]
    fn test_parse_pmset_batt_all_five_states() {
        // 1. charging
        let charging = "\
Now drawing from 'AC Power'
 -InternalBattery-0 (id=23658595)\t65%; charging; 1:15 remaining present: true";
        assert_eq!(parse_pmset_batt(charging), (Some(65), Some(true)));

        // 2. charged
        let charged = "\
Now drawing from 'AC Power'
 -InternalBattery-0 (id=23658595)\t100%; charged; 0:00 remaining present: true";
        assert_eq!(parse_pmset_batt(charged), (Some(100), Some(true)));

        // 3. discharging
        let discharging = "\
Now drawing from 'Battery Power'
 -InternalBattery-0 (id=23658595)\t72%; discharging; 3:40 remaining present: true";
        assert_eq!(parse_pmset_batt(discharging), (Some(72), Some(false)));

        // 4. 100%; finishing charge
        let finishing_charge = "\
Now drawing from 'AC Power'
 -InternalBattery-0 (id=23658595)\t100%; finishing charge; 0:00 remaining present: true";
        assert_eq!(parse_pmset_batt(finishing_charge), (Some(100), Some(true)));

        // 5. 80%; AC attached; not charging
        let ac_attached_not_charging = "\
Now drawing from 'AC Power'
 -InternalBattery-0 (id=23658595)\t80%; AC attached; not charging present: true";
        assert_eq!(
            parse_pmset_batt(ac_attached_not_charging),
            (Some(80), Some(true))
        );

        // Fallback when the "Now drawing from ..." header line is absent
        assert_eq!(
            parse_pmset_batt(" -InternalBattery-0\t65%; charging; 1:15 remaining"),
            (Some(65), Some(true))
        );
        assert_eq!(
            parse_pmset_batt(" -InternalBattery-0\t100%; charged; 0:00 remaining"),
            (Some(100), Some(true))
        );
        assert_eq!(
            parse_pmset_batt(" -InternalBattery-0\t72%; discharging; 3:40 remaining"),
            (Some(72), Some(false))
        );
        assert_eq!(
            parse_pmset_batt(" -InternalBattery-0\t100%; finishing charge; 0:00 remaining"),
            (Some(100), Some(true))
        );
        assert_eq!(
            parse_pmset_batt(" -InternalBattery-0\t80%; AC attached; not charging present: true"),
            (Some(80), Some(true))
        );

        // Power source header takes precedence over unknown or conflicting state words
        assert_eq!(
            parse_pmset_batt(
                "Now drawing from 'AC Power'\n -InternalBattery-0\t80%; not charging present: true"
            ),
            (Some(80), Some(true))
        );
        assert_eq!(
            parse_pmset_batt(
                "Now drawing from 'Battery Power'\n -InternalBattery-0\t80%; unknown state"
            ),
            (Some(80), Some(false))
        );

        // Desktop Mac on AC power without an internal battery returns (None, None)
        assert_eq!(
            parse_pmset_batt("Now drawing from 'AC Power'\n"),
            (None, None)
        );
    }

    #[test]
    fn test_is_external_power_supply_type_non_ascii_does_not_panic() {
        assert!(!is_external_power_supply_type("abéz"));
        assert!(!is_external_power_supply_type("é"));
        assert!(is_external_power_supply_type("USB_Type_C"));
    }

    #[test]
    fn test_parse_sysfs_power_supply_mains_and_status_fallback() {
        let write_sysfs = |bat_capacity: Option<u8>,
                           bat_status: &str,
                           mains_online: Option<&str>|
         -> tempfile::TempDir {
            let dir = tempfile::tempdir().expect("temp sysfs");
            if let Some(cap) = bat_capacity {
                let bat = dir.path().join("BAT0");
                std::fs::create_dir_all(&bat).unwrap();
                std::fs::write(bat.join("type"), "Battery\n").unwrap();
                // A `Battery` device's own `online` attribute must never be mistaken for an
                // external adapter (`R3`).
                std::fs::write(bat.join("online"), "1\n").unwrap();
                std::fs::write(bat.join("capacity"), format!("{cap}\n")).unwrap();
                std::fs::write(bat.join("status"), format!("{bat_status}\n")).unwrap();
            }
            if let Some(online) = mains_online {
                let ac = dir.path().join("AC0");
                std::fs::create_dir_all(&ac).unwrap();
                std::fs::write(ac.join("type"), "Mains\n").unwrap();
                std::fs::write(ac.join("online"), format!("{online}\n")).unwrap();
            }
            dir
        };

        // AC online ("1") across all four statuses: Charging, Full, Discharging, Not charging
        for status in ["Charging", "Full", "Discharging", "Not charging"] {
            let sysfs = write_sysfs(Some(10), status, Some("1"));
            let (pct, charging) = parse_sysfs_power_supply(sysfs.path());
            assert_eq!(
                (pct, charging),
                (Some(10), Some(true)),
                "AC online with status '{status}' must report is_charging = Some(true)"
            );
            assert_eq!(
                MobileLiveStatus::compute_battery_tier(pct, charging),
                BatteryTier::Normal
            );
        }

        // Offline external supplies ("0") never override a battery that reports `Charging` or
        // `Full` (`N1`), and report `Some(false)` when the battery is `Discharging` or
        // `Not charging`.
        for (status, expected) in [
            ("Charging", Some(true)),
            ("Full", Some(true)),
            ("Discharging", Some(false)),
            ("Not charging", Some(false)),
        ] {
            let sysfs = write_sysfs(Some(45), status, Some("0"));
            assert_eq!(
                parse_sysfs_power_supply(sysfs.path()),
                (Some(45), expected),
                "Mains offline with status '{status}' must report is_charging = {expected:?}"
            );

            let usb_only = write_sysfs(Some(45), status, None);
            let usb = usb_only.path().join("usb");
            std::fs::create_dir_all(&usb).unwrap();
            std::fs::write(usb.join("type"), "USB\n").unwrap();
            std::fs::write(usb.join("online"), "0\n").unwrap();
            assert_eq!(
                parse_sysfs_power_supply(usb_only.path()),
                (Some(45), expected),
                "USB offline with status '{status}' must report is_charging = {expected:?}"
            );
        }

        // Non-ASCII `type` file does not panic (`N2`).
        assert!(!is_external_power_supply_type("abéz"));
        {
            let sysfs = write_sysfs(Some(50), "Discharging", None);
            let weird = sysfs.path().join("weird");
            std::fs::create_dir_all(&weird).unwrap();
            std::fs::write(weird.join("type"), "abéz\n").unwrap();
            std::fs::write(weird.join("online"), "1\n").unwrap();
            assert_eq!(
                parse_sysfs_power_supply(sysfs.path()),
                (Some(50), Some(false))
            );
        }

        // USB / USB-C supplies count as external power even when a barrel `Mains` adapter is
        // offline (`F1`), and multiple adapters in any `read_dir` order report `Some(true)` as
        // soon as any one external supply is online (`R4`).
        {
            let sysfs = write_sysfs(Some(40), "Discharging", Some("0"));
            let usb = sysfs.path().join("usb");
            std::fs::create_dir_all(&usb).unwrap();
            std::fs::write(usb.join("type"), "USB\n").unwrap();
            std::fs::write(usb.join("online"), "1\n").unwrap();
            let (pct, charging) = parse_sysfs_power_supply(sysfs.path());
            assert_eq!((pct, charging), (Some(40), Some(true)));
            assert_eq!(
                MobileLiveStatus::compute_battery_tier(pct, charging),
                BatteryTier::Normal
            );
        }
        {
            let sysfs = write_sysfs(Some(20), "Not charging", Some("0"));
            for (name, kind, online) in [
                ("AA_ADP0", "Mains", "0"),
                ("ucsi-source-psy", "USB_Type_C", "1"),
                ("ZZ_ADP1", "Mains", "0"),
            ] {
                let d = sysfs.path().join(name);
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("type"), format!("{kind}\n")).unwrap();
                std::fs::write(d.join("online"), format!("{online}\n")).unwrap();
            }
            let (pct, charging) = parse_sysfs_power_supply(sysfs.path());
            assert_eq!((pct, charging), (Some(20), Some(true)));
            assert_eq!(
                MobileLiveStatus::compute_battery_tier(pct, charging),
                BatteryTier::Normal
            );
        }

        // Fallback when no Mains supply is present: status alone determines is_charging
        for (status, expected) in [
            ("Charging", Some(true)),
            ("Full", Some(true)),
            ("Discharging", Some(false)),
            ("Not charging", Some(false)),
            ("Unknown", None),
        ] {
            let sysfs = write_sysfs(Some(60), status, None);
            assert_eq!(
                parse_sysfs_power_supply(sysfs.path()),
                (Some(60), expected),
                "fallback without Mains for status '{status}'"
            );
        }

        // Desktop with Mains online but no battery returns (None, None)
        let desktop = write_sysfs(None, "", Some("1"));
        assert_eq!(parse_sysfs_power_supply(desktop.path()), (None, None));
    }

    fn write_test_script(
        dir: &std::path::Path,
        name: &str,
        unix_body: &str,
        win_body: &str,
    ) -> std::path::PathBuf {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = win_body;
            let path = dir.join(format!("{name}.sh"));
            std::fs::write(&path, format!("#!/bin/sh\n{unix_body}\n")).expect("write script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod script");
            path
        }
        #[cfg(windows)]
        {
            let _ = unix_body;
            let path = dir.join(format!("{name}.cmd"));
            std::fs::write(&path, format!("@echo off\r\n{win_body}\r\n")).expect("write script");
            path
        }
    }

    fn write_bare_test_script(
        dir: &std::path::Path,
        name: &str,
        unix_body: &str,
        win_body: &str,
    ) -> std::path::PathBuf {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = win_body;
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{unix_body}\n")).expect("write script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod script");
            path
        }
        #[cfg(windows)]
        {
            let _ = unix_body;
            let path = dir.join(format!("{name}.cmd"));
            std::fs::write(&path, format!("@echo off\r\n{win_body}\r\n")).expect("write script");
            path
        }
    }

    fn assert_pid_file_process_dead(pid_file: &std::path::Path) {
        let raw = std::fs::read_to_string(pid_file).unwrap_or_else(|e| {
            panic!(
                "expected probe script to write pid file {}: {e}",
                pid_file.display()
            )
        });
        let pid: u32 = raw.trim().parse().unwrap_or_else(|e| {
            panic!(
                "invalid pid '{}' in {}: {e}",
                raw.trim(),
                pid_file.display()
            )
        });
        assert!(pid > 1, "unexpected pid {pid}");
        let mut sys = sysinfo::System::new();
        let wait_budget = if cfg!(windows) {
            std::time::Duration::from_secs(5)
        } else {
            std::time::Duration::from_secs(2)
        };
        let deadline = std::time::Instant::now() + wait_budget;
        loop {
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            let alive = sys
                .process(sysinfo::Pid::from(pid as usize))
                .is_some_and(|p| p.status() != sysinfo::ProcessStatus::Zombie);
            if !alive {
                return;
            }
            if std::time::Instant::now() >= deadline {
                if let Some(p) = sys.process(sysinfo::Pid::from(pid as usize)) {
                    let _ = p.kill();
                }
                panic!("probe grandchild process {pid} survived after probe finished");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns a process")]
    fn test_probe_blender_with_timeout_handles_version_non_version_failure_and_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let simple_probe_timeout = if cfg!(windows) {
            std::time::Duration::from_secs(15)
        } else {
            std::time::Duration::from_secs(2)
        };

        let ok_ver = write_test_script(
            dir.path(),
            "blender_ok",
            "echo 'Blender 4.5.4 LTS'",
            "echo Blender 4.5.4 LTS",
        );
        assert_eq!(
            probe_blender_with_timeout(&ok_ver, simple_probe_timeout),
            BlenderProbeResult::Version("Blender 4.5.4 LTS".to_string())
        );

        let no_ver = write_test_script(
            dir.path(),
            "blender_custom",
            "echo 'custom stub'",
            "echo custom stub",
        );
        assert_eq!(
            probe_blender_with_timeout(&no_ver, simple_probe_timeout),
            BlenderProbeResult::SucceededWithoutVersion
        );

        let fail = write_test_script(dir.path(), "blender_fail", "exit 1", "exit /b 1");
        assert_eq!(
            probe_blender_with_timeout(&fail, simple_probe_timeout),
            BlenderProbeResult::Failed
        );

        // Wrapper script that prints a version, leaves a background grandchild holding stdout open,
        // and exits immediately: group kill on child exit (Unix) or Job Object termination on
        // child exit (Windows) must kill the grandchild so stdout closes and the version is
        // returned well before the grandchild's 60s sleep.
        let bg_pid_file = dir.path().join("bg_grandchild.pid");
        let bg_ver = write_test_script(
            dir.path(),
            "blender_bg_stdout",
            &format!(
                "echo 'Blender 4.5.4 LTS'\nsleep 120 &\necho $! > '{}'\nexit 0",
                bg_pid_file.display()
            ),
            &format!(
                "echo Blender 4.5.4 LTS\r\npython -c \"import subprocess; p = subprocess.Popen(['ping', '-n', '120', '127.0.0.1']); open(r'{}', 'w').write(str(p.pid))\"\r\nexit /b 0",
                bg_pid_file.display()
            ),
        );
        let bg_timeout = std::time::Duration::from_secs(60);
        let bg_elapsed_bound = std::time::Duration::from_secs(60);
        let bg_start = std::time::Instant::now();
        assert_eq!(
            probe_blender_with_timeout(&bg_ver, bg_timeout),
            BlenderProbeResult::Version("Blender 4.5.4 LTS".to_string())
        );
        let bg_elapsed = bg_start.elapsed();
        println!("background-stdout wrapper completed in {bg_elapsed:?}");
        assert!(
            bg_elapsed < bg_elapsed_bound,
            "background-stdout wrapper hung for {bg_elapsed:?}"
        );
        assert_pid_file_process_dead(&bg_pid_file);

        // Even if a grandchild escapes the process group (`setsid`) and holds stdout open after the
        // direct child exits, `recv_timeout(remaining)` must bound the probe to `timeout`.
        #[cfg(unix)]
        {
            let detached_pid_file = dir.path().join("detached_grandchild.pid");
            // The grandchild writes this after `setsid`; the direct child waits for it (bounded)
            // before exiting, so the process-group kill on child exit can never reach a
            // grandchild that has not yet detached (TEST-31).
            let detached_ready_file = dir.path().join("detached_grandchild.ready");
            let detached = write_test_script(
                dir.path(),
                "blender_detached_stdout",
                &format!(
                    "python3 -c 'import os, time\npid = os.fork()\nif pid > 0:\n    open({:?}, \"w\").write(str(pid))\n    end = time.time() + 5\n    while not os.path.exists({:?}) and time.time() < end:\n        time.sleep(0.01)\n    os._exit(0)\nos.setsid()\nopen({:?}, \"w\").write(\"1\")\ntime.sleep(120)\n'",
                    detached_pid_file.to_string_lossy(),
                    detached_ready_file.to_string_lossy(),
                    detached_ready_file.to_string_lossy()
                ),
                "",
            );
            let det_start = std::time::Instant::now();
            let det_res =
                probe_blender_with_timeout(&detached, std::time::Duration::from_millis(2500));
            let det_elapsed = det_start.elapsed();
            assert!(
                detached_ready_file.is_file(),
                "grandchild must have called setsid before the direct child exited"
            );
            assert!(
                detached_pid_file.is_file(),
                "setsid grandchild PID file must exist so the post-exit stdout deadline was exercised"
            );
            if let Ok(raw) = std::fs::read_to_string(&detached_pid_file) {
                if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                    if pid > 1 {
                        // SAFETY: `kill` takes two integers and touches no memory of this
                        // process. `pid` (> 1) is the `setsid` grandchild this test started,
                        // which sleeps for 120 s, so it is still alive and its PID is not reused.
                        unsafe {
                            let _ = libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
            }
            assert_eq!(
                det_res,
                BlenderProbeResult::TimedOut,
                "unexpected result for detached-stdout wrapper: {det_res:?}"
            );
            println!("detached-stdout wrapper timed out in {det_elapsed:?}");
            assert!(
                det_elapsed < std::time::Duration::from_secs(60),
                "detached-stdout wrapper blocked past timeout guard: {det_elapsed:?}"
            );
        }

        let hung_pid_file = dir.path().join("hung_grandchild.pid");
        let hung = write_test_script(
            dir.path(),
            "blender_hung",
            &format!("sleep 120 &\necho $! > '{}'\nwait", hung_pid_file.display()),
            &format!(
                "python -c \"import subprocess; p = subprocess.Popen(['ping', '-n', '120', '127.0.0.1']); open(r'{}', 'w').write(str(p.pid)); p.wait()\"",
                hung_pid_file.display()
            ),
        );
        let hung_timeout = if cfg!(windows) {
            std::time::Duration::from_secs(5)
        } else {
            // Generous: under CPU load the script may need well over 800 ms to start and write
            // its PID file before the timeout fires (TEST-31).
            std::time::Duration::from_secs(4)
        };
        let hung_elapsed_bound = std::time::Duration::from_secs(60);
        let start = std::time::Instant::now();
        assert_eq!(
            probe_blender_with_timeout(&hung, hung_timeout),
            BlenderProbeResult::TimedOut
        );
        let elapsed = start.elapsed();
        println!("timed-out blender probe finished in {elapsed:?}");
        assert!(
            elapsed < hung_elapsed_bound,
            "timed-out probe hung for {elapsed:?}"
        );
        assert_pid_file_process_dead(&hung_pid_file);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns a process")]
    fn test_hung_blender_probe_via_override_times_out_and_reports_no_blender() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        let env_pid_file = dir.path().join("env_hung_grandchild.pid");
        let unix_script = {
            #[cfg(unix)]
            {
                format!("sleep 120 &\necho $! > '{}'\nwait", env_pid_file.display())
            }
            #[cfg(not(unix))]
            {
                String::new()
            }
        };
        let hung = write_test_script(
            dir.path(),
            "hung_blender_env",
            &unix_script,
            "ping -n 120 127.0.0.1 >NUL",
        );

        let start = std::time::Instant::now();
        let hung_str = hung.to_string_lossy().to_string();
        let (has_blender, blender_version) = detect_blender(Some(&hung_str));
        let elapsed = start.elapsed();

        assert!(
            !has_blender,
            "a hung blender_path override probe must report has_blender = false"
        );
        assert!(
            blender_version.is_none(),
            "a hung blender_path override probe must report blender_version = None, got {:?}",
            blender_version
        );
        let max_overhead = std::time::Duration::from_secs(60);
        println!("override blender probe timed out in {elapsed:?}");
        assert!(
            elapsed >= std::time::Duration::from_secs(2)
                && elapsed < HOST_PROBE_TIMEOUT + max_overhead,
            "expected probe to time out around {:?}, took {:?}",
            HOST_PROBE_TIMEOUT,
            elapsed
        );
        #[cfg(unix)]
        assert_pid_file_process_dead(&env_pid_file);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns a process")]
    fn test_probe_tool_with_timeout_and_host_tool_tags() {
        let dir = tempfile::tempdir().expect("tempdir");
        let simple_timeout = if cfg!(windows) {
            std::time::Duration::from_secs(15)
        } else {
            std::time::Duration::from_secs(2)
        };

        let ok_tool = write_test_script(
            dir.path(),
            "tool_ok",
            "echo 'cargo 1.91.0'",
            "echo cargo 1.91.0",
        );
        assert!(probe_tool_with_timeout(&ok_tool, simple_timeout));

        let fail_tool = write_test_script(dir.path(), "tool_fail", "exit 1", "exit /b 1");
        assert!(!probe_tool_with_timeout(&fail_tool, simple_timeout));

        let hung_pid_file = dir.path().join("hung_tool.pid");
        let hung_tool = write_test_script(
            dir.path(),
            "tool_hung",
            &format!("sleep 120 &\necho $! > '{}'\nwait", hung_pid_file.display()),
            &format!(
                "python -c \"import subprocess; p = subprocess.Popen(['ping', '-n', '120', '127.0.0.1']); open(r'{}', 'w').write(str(p.pid)); p.wait()\"",
                hung_pid_file.display()
            ),
        );
        let hung_timeout = if cfg!(windows) {
            HOST_PROBE_TIMEOUT
        } else {
            std::time::Duration::from_millis(800)
        };
        let start = std::time::Instant::now();
        assert!(!probe_tool_with_timeout(&hung_tool, hung_timeout));
        let elapsed = start.elapsed();
        println!("timed-out tool probe finished in {elapsed:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(60),
            "timed-out tool probe hung for {elapsed:?}"
        );
        assert_pid_file_process_dead(&hung_pid_file);

        let uncached = detect_host_tools_uncached();
        for tag in &uncached {
            assert!(
                matches!(
                    tag.as_str(),
                    "tool:cargo" | "tool:rustc" | "tool:git" | "tool:python"
                ),
                "unexpected tool tag {tag}"
            );
        }

        with_test_tool_probe(vec!["git".into()], || {
            let caps = WorkerCapabilities::detect_with_overrides(HardwareOverrides {
                no_gpu: true,
                no_blender: true,
                no_cuda: true,
                no_battery: true,
                ..Default::default()
            });
            assert_eq!(caps.tags, vec!["tool:git".to_string()]);
        });
    }

    #[test]
    fn test_tool1_python_version_and_stub_path_predicates() {
        assert!(is_python3_version_output(b"Python 3.12.0\n"));
        assert!(is_python3_version_output(b"\r\n  Python 3.15.2 \r\n"));
        assert!(!is_python3_version_output(b"Python 2.7.18\n"));
        assert!(!is_python3_version_output(b""));
        assert!(!is_python3_version_output(
            b"Python was not found; run without arguments to install from the Microsoft Store\n"
        ));

        let local_app_data = std::path::Path::new(r"C:\Users\dev\AppData\Local");
        assert!(is_windows_apps_path(
            std::path::Path::new(r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps"),
            Some(local_app_data)
        ));
        assert!(is_windows_apps_path(
            std::path::Path::new(
                r"\\?\c:\users\dev\appdata\local\microsoft\windowsapps\python.exe"
            ),
            Some(local_app_data)
        ));
        assert!(is_windows_apps_path(
            std::path::Path::new(r"C:/Users/dev/AppData/Local/Microsoft/WindowsApps/python3.exe"),
            Some(local_app_data)
        ));
        assert!(!is_windows_apps_path(
            std::path::Path::new(r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps2\python.exe"),
            Some(local_app_data)
        ));
        assert!(!is_windows_apps_path(
            std::path::Path::new(r"C:\Python312\python.exe"),
            Some(local_app_data)
        ));
        assert!(!is_windows_apps_path(
            std::path::Path::new(r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps\python.exe"),
            None
        ));

        assert!(is_macos_clt_stub_path(std::path::Path::new(
            "/usr/bin/python3"
        )));
        assert!(is_macos_clt_stub_path(std::path::Path::new("/usr/bin/git")));
        assert!(!is_macos_clt_stub_path(std::path::Path::new(
            "/opt/homebrew/bin/python3"
        )));
        assert!(!is_macos_clt_stub_path(std::path::Path::new(
            "/usr/local/bin/git"
        )));
        assert!(!is_macos_clt_stub_path(std::path::Path::new(
            "/usr/bin/python"
        )));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns a process")]
    fn test_tool1_python_probe_and_stub_skipping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let probe_timeout = if cfg!(windows) {
            std::time::Duration::from_secs(15)
        } else {
            std::time::Duration::from_secs(3)
        };
        let join_path = |dirs: &[&std::path::Path]| -> String {
            std::env::join_paths(dirs)
                .expect("join_paths")
                .to_string_lossy()
                .into_owned()
        };
        let mut always_clt = || true;

        // 1. `python` prints `Python 3.12.0` -> `tool:python`.
        let py3_dir = dir.path().join("py3");
        std::fs::create_dir_all(&py3_dir).unwrap();
        write_bare_test_script(
            &py3_dir,
            "python",
            "echo 'Python 3.12.0'",
            "echo Python 3.12.0",
        );
        assert_eq!(
            detect_host_tools_with_env(
                probe_timeout,
                &join_path(&[&py3_dir]),
                None,
                &[],
                &mut always_clt,
                false,
            ),
            vec!["tool:python".to_string()]
        );

        // 2. `python` prints `Python 2.7.18` (and no `python3`) -> no `tool:python`.
        let py2_dir = dir.path().join("py2");
        std::fs::create_dir_all(&py2_dir).unwrap();
        write_bare_test_script(
            &py2_dir,
            "python",
            "echo 'Python 2.7.18'",
            "echo Python 2.7.18",
        );
        assert!(detect_host_tools_with_env(
            probe_timeout,
            &join_path(&[&py2_dir]),
            None,
            &[],
            &mut always_clt,
            false,
        )
        .is_empty());

        // 3. `python` exits 9009 (and no `python3`) -> no `tool:python`.
        let py_err_dir = dir.path().join("py_err");
        std::fs::create_dir_all(&py_err_dir).unwrap();
        write_bare_test_script(&py_err_dir, "python", "exit 9009", "exit /b 9009");
        assert!(detect_host_tools_with_env(
            probe_timeout,
            &join_path(&[&py_err_dir]),
            None,
            &[],
            &mut always_clt,
            false,
        )
        .is_empty());

        // 4. `python` exits 9009 (or prints Python 2) and `python3` prints `Python 3.12.0` -> `tool:python`.
        let py3_fallback_dir = dir.path().join("py3_fallback");
        std::fs::create_dir_all(&py3_fallback_dir).unwrap();
        write_bare_test_script(&py3_fallback_dir, "python", "exit 9009", "exit /b 9009");
        write_bare_test_script(
            &py3_fallback_dir,
            "python3",
            "echo 'Python 3.12.0'",
            "echo Python 3.12.0",
        );
        assert_eq!(
            detect_host_tools_with_env(
                probe_timeout,
                &join_path(&[&py3_fallback_dir]),
                None,
                &[],
                &mut always_clt,
                false,
            ),
            vec!["tool:python".to_string()]
        );

        // 5. WindowsApps candidates are skipped without executing them; real Python later in PATH wins.
        let fake_local = dir.path().join("local_app_data");
        let win_apps = fake_local.join("Microsoft").join("WindowsApps");
        std::fs::create_dir_all(&win_apps).unwrap();
        let winapps_sentinel = dir.path().join("winapps_ran.txt");
        let winapps_py = write_bare_test_script(
            &win_apps,
            "python",
            &format!(
                "echo ran > '{}'\necho 'Python 3.12.0'",
                winapps_sentinel.display()
            ),
            &format!(
                "echo ran>\"{}\"\r\necho Python 3.12.0",
                winapps_sentinel.display()
            ),
        );
        assert!(detect_host_tools_with_env(
            probe_timeout,
            &join_path(&[&win_apps]),
            Some(&fake_local),
            &[],
            &mut always_clt,
            false,
        )
        .is_empty());
        assert!(
            !winapps_sentinel.exists(),
            "WindowsApps python candidate must not be executed"
        );
        assert!(
            !probe_single_tool_with_env(
                &winapps_py.to_string_lossy(),
                probe_timeout,
                &join_path(&[&win_apps]),
                Some(&fake_local),
                &[],
                &mut always_clt,
                false,
            ),
            "explicit WindowsApps path must be skipped"
        );
        assert!(!winapps_sentinel.exists());
        assert_eq!(
            detect_host_tools_with_env(
                probe_timeout,
                &join_path(&[&win_apps, &py3_dir]),
                Some(&fake_local),
                &[],
                &mut always_clt,
                false,
            ),
            vec!["tool:python".to_string()]
        );
        assert!(!winapps_sentinel.exists());

        // 6. macOS CLT stubs (/usr/bin/python3, /usr/bin/git model) are skipped without running when
        //    xcode-select -p fails, while earlier non-stub entries run and CLT=true allows them.
        let fake_usr_bin = dir.path().join("fake_usr_bin");
        std::fs::create_dir_all(&fake_usr_bin).unwrap();
        let py_stub_sentinel = dir.path().join("clt_py_ran.txt");
        let git_stub_sentinel = dir.path().join("clt_git_ran.txt");
        let py_stub = write_bare_test_script(
            &fake_usr_bin,
            "python3",
            &format!(
                "echo ran > '{}'\necho 'Python 3.12.0'",
                py_stub_sentinel.display()
            ),
            &format!(
                "echo ran>\"{}\"\r\necho Python 3.12.0",
                py_stub_sentinel.display()
            ),
        );
        let git_stub = write_bare_test_script(
            &fake_usr_bin,
            "git",
            &format!(
                "echo ran > '{}'\necho 'git version 2.45.0'",
                git_stub_sentinel.display()
            ),
            &format!(
                "echo ran>\"{}\"\r\necho git version 2.45.0",
                git_stub_sentinel.display()
            ),
        );
        let stub_refs = [py_stub.as_path(), git_stub.as_path()];
        let mut clt_calls = 0usize;
        let mut clt_missing = || {
            clt_calls += 1;
            false
        };
        assert!(detect_host_tools_with_env(
            probe_timeout,
            &join_path(&[&fake_usr_bin]),
            None,
            &stub_refs,
            &mut clt_missing,
            false,
        )
        .is_empty());
        assert!(
            !py_stub_sentinel.exists() && !git_stub_sentinel.exists(),
            "macOS CLT stub candidates must not execute when xcode-select -p fails"
        );
        assert_eq!(
            clt_calls, 1,
            "xcode-select -p result should be cached per pass"
        );

        let real_first = dir.path().join("homebrew_bin");
        std::fs::create_dir_all(&real_first).unwrap();
        write_bare_test_script(
            &real_first,
            "python3",
            "echo 'Python 3.13.1'",
            "echo Python 3.13.1",
        );
        let mut clt_calls_with_brew = 0usize;
        let mut clt_missing_brew = || {
            clt_calls_with_brew += 1;
            false
        };
        assert_eq!(
            detect_host_tools_with_env(
                probe_timeout,
                &join_path(&[&real_first, &fake_usr_bin]),
                None,
                &stub_refs,
                &mut clt_missing_brew,
                false,
            ),
            vec!["tool:python".to_string()]
        );
        assert!(!py_stub_sentinel.exists() && !git_stub_sentinel.exists());
        assert_eq!(clt_calls_with_brew, 1);

        let mut clt_present = || true;
        assert_eq!(
            detect_host_tools_with_env(
                probe_timeout,
                &join_path(&[&fake_usr_bin]),
                None,
                &stub_refs,
                &mut clt_present,
                false,
            ),
            vec!["tool:git".to_string(), "tool:python".to_string()]
        );
        assert!(py_stub_sentinel.exists() && git_stub_sentinel.exists());
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_executable_resolution_for_isolation_prefers_system32_over_msys_usr_bin() {
        assert!(is_msys_usr_bin_dir(std::path::Path::new(
            r"C:\Program Files\Git\usr\bin"
        )));
        assert!(is_msys_usr_bin_dir(std::path::Path::new(
            r"C:\Users\dev\scoop\apps\git\current\usr\bin"
        )));
        assert!(is_msys_usr_bin_dir(std::path::Path::new(
            r"C:\msys64\usr\bin\"
        )));
        assert!(is_msys_usr_bin_dir(std::path::Path::new(
            r"C:\cygwin64\bin"
        )));
        assert!(!is_msys_usr_bin_dir(std::path::Path::new(
            r"C:\Windows\System32"
        )));
        assert!(!is_msys_usr_bin_dir(std::path::Path::new(
            r"C:\Program Files\Git\cmd"
        )));
        assert!(!is_msys_usr_bin_dir(std::path::Path::new(
            r"C:\Program Files\Git\bin"
        )));

        // A custom folder containing msys-2.0.dll or cygwin1.dll is also detected (N4).
        let custom_msys = tempfile::tempdir().expect("tempdir");
        assert!(!is_msys_usr_bin_dir(custom_msys.path()));
        std::fs::write(custom_msys.path().join("msys-2.0.dll"), b"MZ").unwrap();
        assert!(is_msys_usr_bin_dir(custom_msys.path()));

        // Even when the caller's PATH places Git\usr\bin ahead of System32 (e.g. Git Bash),
        // augment_windows_path_for_isolation moves MSYS2 usr\bin after native directories,
        // and resolve_windows_executable_for_isolation resolves bare `whoami` to
        // System32\whoami.exe instead of Git\usr\bin\whoami.exe (BUG-18).
        let git_bash_path = r"C:\Program Files\Git\usr\bin;C:\Windows\System32;C:\Windows";
        let eff_path = augment_windows_path_for_isolation(git_bash_path);
        let parts: Vec<&str> = eff_path.split(';').collect();
        let sys32_idx = parts
            .iter()
            .position(|p| p.eq_ignore_ascii_case(r"C:\Windows\System32"))
            .expect("System32 in effective PATH");
        if let Some(msys_idx) = parts
            .iter()
            .position(|p| is_msys_usr_bin_dir(std::path::Path::new(p)))
        {
            assert!(
                sys32_idx < msys_idx,
                "System32 must precede MSYS2 usr\\bin in isolated PATH: {eff_path}"
            );
        }

        let resolved_whoami = resolve_windows_executable_for_isolation("whoami", git_bash_path);
        assert!(
            !resolved_whoami
                .to_ascii_lowercase()
                .contains(r"\git\usr\bin\"),
            "whoami under isolation must not resolve to MSYS2 Git\\usr\\bin: {resolved_whoami}"
        );
        assert!(
            resolved_whoami
                .to_ascii_lowercase()
                .ends_with(r"\system32\whoami.exe"),
            "whoami under isolation must resolve to System32\\whoami.exe, got: {resolved_whoami}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_relative_task_executable_resolution_and_sandbox_confinement() {
        let root = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let sandbox = root.path().join("sandbox");
        let sub = sandbox.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        let prog_root = sandbox.join("prog.exe");
        let prog_sub = sub.join("prog.exe");
        std::fs::write(&prog_root, b"MZroot-pe").unwrap();
        std::fs::write(&prog_sub, b"MZsub-pe").unwrap();

        // Design 0025 validation order inside relative path resolution without extension.
        std::fs::write(sub.join("noext"), b"#!/bin/sh\necho no\n").unwrap();
        std::fs::write(sub.join("noext.exe"), b"").unwrap();
        std::fs::write(sub.join("noext.bat"), b"@echo bat\r\n").unwrap();

        let (resolved_bat, valid_bat) =
            resolve_relative_windows_program_in_dir("./sub/noext", &sandbox, Some(&sandbox))
                .expect("relative noext -> noext.bat");
        assert!(valid_bat);
        assert_eq!(resolved_bat, sub.join("noext.bat"));

        std::fs::write(sub.join("noext.exe"), b"MZvalid-exe").unwrap();
        let (resolved_exe, valid_exe) =
            resolve_relative_windows_program_in_dir(r"sub\noext", &sandbox, Some(&sandbox))
                .expect("relative noext -> noext.exe over noext.bat");
        assert!(valid_exe);
        assert_eq!(resolved_exe, sub.join("noext.exe"));

        std::fs::write(sub.join("noext.com"), b"MZvalid-com").unwrap();
        let (resolved_com, valid_com) =
            resolve_relative_windows_program_in_dir("sub/noext", &sandbox, Some(&sandbox))
                .expect("relative noext -> noext.com over noext.exe");
        assert!(valid_com);
        assert_eq!(resolved_com, sub.join("noext.com"));

        // Resolvers in both off and isolated modes resolve ./, .\, sub/, sub\ against working_dir.
        for resolver in [
            resolve_windows_executable_in_dir,
            resolve_windows_executable_for_isolation_in_dir,
        ] {
            let dot_slash =
                resolver("./prog.exe", "", Some(&sandbox), Some(&sandbox)).expect("./prog.exe");
            assert_eq!(std::path::Path::new(&dot_slash), prog_root);

            let dot_bs =
                resolver(r".\prog.exe", "", Some(&sandbox), Some(&sandbox)).expect(r".\prog.exe");
            assert_eq!(std::path::Path::new(&dot_bs), prog_root);

            let sub_slash =
                resolver("sub/prog.exe", "", Some(&sandbox), Some(&sandbox)).expect("sub/prog.exe");
            assert_eq!(std::path::Path::new(&sub_slash), prog_sub);

            let sub_bs = resolver(r"sub\prog.exe", "", Some(&sandbox), Some(&sandbox))
                .expect(r"sub\prog.exe");
            assert_eq!(std::path::Path::new(&sub_bs), prog_sub);

            let cwd_sub = resolver(r".\prog.exe", "", Some(&sub), Some(&sandbox))
                .expect("cwd sub .\\prog.exe");
            assert_eq!(std::path::Path::new(&cwd_sub), prog_sub);

            // Missing explicit relative path must return an absolute candidate inside cwd, never
            // falling back to a matching command on PATH (e.g. System32\cmd.exe).
            let sys32_path = r"C:\Windows\System32";
            let missing_cmd = resolver("./cmd.exe", sys32_path, Some(&sandbox), Some(&sandbox))
                .expect("missing relative ./cmd.exe");
            assert_eq!(std::path::Path::new(&missing_cmd), sandbox.join("cmd.exe"));

            // Traversal, drive-relative, root-relative, and NUL paths are refused.
            for bad in [
                r"..\prog.exe",
                "../prog.exe",
                r"sub\..\..\prog.exe",
                r"\prog.exe",
                "/prog.exe",
                "C:prog.exe",
                "prog\0.exe",
            ] {
                let err = resolver(bad, sys32_path, Some(&sandbox), Some(&sandbox))
                    .expect_err(&format!("path '{bad}' must be refused"));
                assert!(
                    !err.is_empty(),
                    "refusal error for '{bad}' must be non-empty"
                );
            }
        }

        // A junction/symlink escaping outside sandbox_root is refused by canonical prefix check.
        let outside_prog = outside.path().join("evil.exe");
        std::fs::write(&outside_prog, b"MZevil").unwrap();
        let junction = sandbox.join("escape_link");
        let mk = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(outside.path())
            .status()
            .expect("mklink /J");
        assert!(mk.success(), "mklink /J must succeed");
        let esc_err = resolve_relative_windows_program_in_dir(
            "escape_link/evil.exe",
            &sandbox,
            Some(&sandbox),
        )
        .expect_err("junction escaping sandbox must be refused");
        assert!(
            esc_err.contains("escapes the task sandbox"),
            "unexpected escape error: {esc_err}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns host subprocess")]
    fn capabilities_hardening_run_command_bounded_strips_cluster_secrets() {
        #[cfg(windows)]
        let mut cmd = {
            let script = crate::cluster_auth::SECRET_ENV_VARS
                .iter()
                .map(|var| format!("(if defined {var} echo LEAK_{var})"))
                .collect::<Vec<_>>()
                .join(" & ");
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", &format!("{script} & echo DONE")]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let vars = crate::cluster_auth::SECRET_ENV_VARS.join(" ");
            let mut c = std::process::Command::new("/bin/sh");
            c.args([
                "-c",
                &format!(
                    "for v in {vars}; do eval \"val=\\${{$v-}}\"; [ -n \"$val\" ] && echo \"LEAK_$v\"; done; echo DONE"
                ),
            ]);
            c
        };

        for var in crate::cluster_auth::SECRET_ENV_VARS {
            cmd.env(var, "must-not-leak-to-probe");
        }

        let ProbeExecOutcome::Output(out) =
            run_command_bounded(&mut cmd, std::time::Duration::from_secs(5))
        else {
            panic!("expected probe command to complete");
        };
        assert!(out.status.success(), "probe script must exit 0");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("DONE"),
            "probe script must run to completion, got: {stdout:?}"
        );
        assert!(
            !stdout.contains("LEAK_"),
            "run_command_bounded must strip SECRET_ENV_VARS before spawn, got: {stdout:?}"
        );
    }

    #[test]
    fn capabilities_hardening_effective_concurrency_never_exceeds_zero_max_cores() {
        for bat in [
            BatteryTier::Normal,
            BatteryTier::Low,
            BatteryTier::SubLow,
            BatteryTier::Critical,
        ] {
            for therm in [
                ThermalTier::Normal,
                ThermalTier::Warm,
                ThermalTier::Hot,
                ThermalTier::Critical,
            ] {
                assert_eq!(
                    calculate_effective_concurrency(0, bat, therm),
                    0,
                    "max_cores=0 must yield 0 concurrency for ({bat:?}, {therm:?})"
                );
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: filesystem access via tempdir")]
    fn capabilities_hardening_cuda_dir_requires_nvcc_or_header() {
        let empty = tempfile::tempdir().unwrap();
        assert!(
            !cuda_dir_has_toolkit(empty.path()),
            "an empty directory must not report CUDA toolkit presence"
        );
        assert!(
            !cuda_dir_has_toolkit(&empty.path().join("missing")),
            "a nonexistent directory must not report CUDA toolkit presence"
        );

        let with_header = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(with_header.path().join("include")).unwrap();
        std::fs::write(with_header.path().join("include").join("cuda.h"), b"").unwrap();
        assert!(cuda_dir_has_toolkit(with_header.path()));

        let with_nvcc = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(with_nvcc.path().join("bin")).unwrap();
        #[cfg(windows)]
        let nvcc_name = "nvcc.exe";
        #[cfg(not(windows))]
        let nvcc_name = "nvcc";
        std::fs::write(with_nvcc.path().join("bin").join(nvcc_name), b"").unwrap();
        assert!(cuda_dir_has_toolkit(with_nvcc.path()));
    }
}
