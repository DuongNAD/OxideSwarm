//! What a worker may claim about its GPU, and the limits GPU-class tasks are checked against.
//!
//! Everything here compiles without the `gpu-wgpu` feature, so the rules can be tested on any
//! machine and the same text is printed by a build that cannot drive a GPU:
//!
//! * [`apply_gpu_policy`] decides what [`WorkerCapabilities`] advertise. A *real* GPU is
//!   advertised only when this binary can actually drive one (`gpu-wgpu` compiled in) and an
//!   adapter was found and initialised; `--gpu` on a build that cannot is refused with a
//!   [`GpuNotice`] that says how to get a GPU-capable binary. `--simulate-gpu` stays an explicit,
//!   labelled test mode.
//! * [`DeviceLimits`] / [`check_gemm_request`] turn the task parameters (matrix dimension, work
//!   group size) into either a go or a clear error; nothing is silently clamped.
//! * [`GpuError`] is the one error type of the GPU path.

use rusty_grid_core::capabilities::WorkerCapabilities;
use rusty_grid_core::placement::OPT_UNIFIED_VRAM_TAG;

/// True when this binary contains the wgpu compute engine.
pub const WGPU_COMPILED: bool = cfg!(feature = "gpu-wgpu");

/// The command that builds a GPU-capable `oxideswarm` binary.
pub const ENABLE_GPU_HINT: &str = "cargo build --release --bin oxideswarm --features gpu-wgpu";

/// Largest matrix dimension a real GPU is asked for, whatever the device could hold: the matrices
/// are generated and read back on the host (about 3 * 4 * dim^2 bytes there), and the machine is
/// shared with its owner.
pub const GPU_MAX_DIM: u32 = 8192;

/// Largest matrix dimension the simulated GPU (a CPU multiplication) accepts.
pub const SIMULATOR_MAX_DIM: u32 = 2048;

/// Why a GPU-class task did not produce a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuError {
    /// The request is outside what the device (or this worker) allows. Nothing was run.
    InvalidRequest(String),
    /// There is no usable GPU engine in this process (not compiled in, no adapter, or it could
    /// not be initialised).
    Unavailable(String),
    /// The task was cancelled or ran out of time while the work was under way. A GPU dispatch
    /// that was already submitted is not recalled: the engine stops waiting for it and drops the
    /// buffers.
    Interrupted(&'static str),
    /// wgpu reported a validation, out-of-memory or internal error, the device was lost, or the
    /// driver panicked. The engine is considered dead and is rebuilt for the next task.
    Device(String),
    /// The GPU produced a result that does not match the CPU recomputation.
    VerificationFailed(String),
}

impl std::fmt::Display for GpuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GpuError::InvalidRequest(msg) => write!(f, "invalid GPU request: {msg}"),
            GpuError::Unavailable(msg) => write!(f, "GPU unavailable: {msg}"),
            GpuError::Interrupted(msg) => write!(f, "GPU work interrupted: {msg}"),
            GpuError::Device(msg) => write!(f, "GPU device error: {msg}"),
            GpuError::VerificationFailed(msg) => {
                write!(f, "GPU result failed CPU verification: {msg}")
            }
        }
    }
}

impl std::error::Error for GpuError {}

/// The parts of a device's limits that bound a tiled matrix multiplication, as plain numbers so
/// the checks need no GPU (the wgpu engine converts its `wgpu::Limits` into this).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceLimits {
    /// Largest dimension this device is asked for (a worker policy, see [`GPU_MAX_DIM`]).
    pub max_dim: u32,
    /// Largest single matrix buffer in bytes (storage binding and buffer size limits).
    pub max_matrix_bytes: u64,
    /// Workgroups per dispatch dimension.
    pub max_workgroups_per_dimension: u32,
    /// Largest workgroup edge (`min(max_compute_workgroup_size_x, _y)`).
    pub max_workgroup_edge: u32,
    /// Threads per workgroup.
    pub max_workgroup_invocations: u32,
    /// Workgroup shared memory in bytes.
    pub max_workgroup_shared_bytes: u32,
}

impl DeviceLimits {
    /// What the simulated GPU claims to be: a mid-range device, bounded by what a CPU can multiply
    /// in a reasonable time.
    pub const fn simulator() -> Self {
        Self {
            max_dim: SIMULATOR_MAX_DIM,
            max_matrix_bytes: SIMULATOR_MAX_DIM as u64 * SIMULATOR_MAX_DIM as u64 * 4,
            max_workgroups_per_dimension: 65_535,
            max_workgroup_edge: 32,
            max_workgroup_invocations: 1024,
            max_workgroup_shared_bytes: 32 * 1024,
        }
    }

    /// Largest dimension whose matrices fit these limits.
    pub fn max_supported_dim(&self) -> u32 {
        let by_bytes = (self.max_matrix_bytes / 4).isqrt();
        by_bytes.min(self.max_dim as u64).min(u32::MAX as u64) as u32
    }
}

/// Checks the task parameters against `limits`: `dim` is the matrix edge (`simulated_matrix_dim`),
/// `tile` the work group edge (`work_group_size`, `tile x tile` threads). Returns the plain
/// values on success and a message naming the parameter and the limit on failure; nothing is
/// clamped or rounded.
pub fn check_gemm_request(
    dim: u32,
    tile: u32,
    limits: &DeviceLimits,
) -> Result<(usize, usize), GpuError> {
    let invalid = |msg: String| Err(GpuError::InvalidRequest(msg));
    if dim == 0 {
        return invalid("simulated_matrix_dim must be at least 1 (got 0)".to_string());
    }
    if tile == 0 {
        return invalid("work_group_size must be at least 1 (got 0)".to_string());
    }
    let max_dim = limits.max_supported_dim();
    if dim > max_dim {
        let matrix_bytes = u128::from(dim) * u128::from(dim) * 4;
        return invalid(format!(
            "simulated_matrix_dim {dim} is above what this device accepts (at most {max_dim}: one \
             {dim}x{dim} f32 matrix is {matrix_bytes} bytes, the device allows {} per buffer, and the worker \
             caps the dimension at {})",
            limits.max_matrix_bytes,
            limits.max_dim,
        ));
    }
    if tile > limits.max_workgroup_edge {
        return invalid(format!(
            "work_group_size {tile} is above this device's workgroup edge limit of {}",
            limits.max_workgroup_edge
        ));
    }
    let invocations = tile as u64 * tile as u64;
    if invocations > limits.max_workgroup_invocations as u64 {
        return invalid(format!(
            "work_group_size {tile} needs {invocations} threads per workgroup, the device allows {}",
            limits.max_workgroup_invocations
        ));
    }
    let shared_bytes = 2u128 * u128::from(invocations) * 4;
    if shared_bytes > u128::from(limits.max_workgroup_shared_bytes) {
        return invalid(format!(
            "work_group_size {tile} needs {shared_bytes} bytes of workgroup memory, the device allows {}",
            limits.max_workgroup_shared_bytes
        ));
    }
    let groups = dim.div_ceil(tile);
    if groups > limits.max_workgroups_per_dimension {
        return invalid(format!(
            "simulated_matrix_dim {dim} with work_group_size {tile} needs {groups} workgroups per \
             dimension, the device allows {}",
            limits.max_workgroups_per_dimension
        ));
    }
    let dim_usize = usize::try_from(dim).map_err(|_| {
        GpuError::InvalidRequest(format!(
            "simulated_matrix_dim {dim} does not fit on this platform"
        ))
    })?;
    let tile_usize = usize::try_from(tile).map_err(|_| {
        GpuError::InvalidRequest(format!(
            "work_group_size {tile} does not fit on this platform"
        ))
    })?;
    Ok((dim_usize, tile_usize))
}

/// How loudly a [`GpuNotice`] should be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Good to know; logged.
    Info,
    /// The user asked for something that will not happen; printed to the terminal.
    Warn,
}

/// A line about GPU capability the worker owes its owner at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuNotice {
    pub level: NoticeLevel,
    pub message: String,
}

impl GpuNotice {
    fn info(message: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Info,
            message: message.into(),
        }
    }

    fn warn(message: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Warn,
            message: message.into(),
        }
    }
}

/// The GPU related inputs of a worker's configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuRequest {
    /// `--no-gpu`: advertise nothing.
    pub no_gpu: bool,
    /// `--simulate-gpu`: advertise the labelled CPU simulator.
    pub simulate_gpu: bool,
    /// `--gpu` (`Some(true)`): the owner insists on a real GPU. `Some(false)` switches it off.
    pub gpu: Option<bool>,
    /// Look for a real GPU without being told to (what the CLI does).
    pub auto_detect: bool,
    /// `--gpu-name`: the label to advertise instead of the adapter's own name.
    pub gpu_name: Option<String>,
    /// When true, a live OS-usable memory reading from the GPU probe (e.g. DXGI
    /// `Budget - CurrentUsage` on Windows or Metal `recommendedMaxWorkingSetSize` on macOS)
    /// replaces an auto-detected physical `caps.vram_mb` (such as `nvidia-smi memory.total`).
    /// Leave false when `--vram-mb` / `RUSTY_GRID_VRAM_MB` was set explicitly by the user.
    pub allow_probe_vram_override: bool,
}

/// Live memory reading from a GPU adapter (design 0067 D2, FEAT-9b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuMemorySnapshot {
    /// OS-granted GPU memory budget / working-set limit in MiB (e.g. Metal
    /// `recommendedMaxWorkingSetSize`, or Windows DXGI `DXGI_QUERY_VIDEO_MEMORY_INFO.Budget`).
    pub working_set_mb: u64,
    /// Memory currently allocated by this device/process in MiB (e.g. Metal
    /// `currentAllocatedSize`, or Windows DXGI `DXGI_QUERY_VIDEO_MEMORY_INFO.CurrentUsage`).
    pub current_allocated_mb: u64,
    /// True on unified-memory GPUs (Apple Silicon, integrated WDDM) whose usable pool is shared
    /// with host RAM.
    pub unified_memory: bool,
}

/// Raw byte counters returned by Windows DXGI `IDXGIAdapter3::QueryVideoMemoryInfo` for
/// `DXGI_MEMORY_SEGMENT_GROUP_LOCAL` (design 0067 D2, FEAT-9b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DxgiLocalMemoryInfo {
    /// OS-provided video memory budget for this process in bytes (`Budget`).
    pub budget_bytes: u64,
    /// Current local video memory usage of this process in bytes (`CurrentUsage`).
    pub current_usage_bytes: u64,
}

/// Converts a DXGI `DXGI_MEMORY_SEGMENT_GROUP_LOCAL` reading into a [`GpuMemorySnapshot`].
///
/// Returns `None` when `budget_bytes` is below 1 MiB (invalid or unsupported adapter reading).
/// `working_set_mb` floors `budget_bytes` to MiB and `current_allocated_mb` rounds
/// `current_usage_bytes` up to MiB so [`usable_gpu_memory_mb`] (`Budget - CurrentUsage`) never
/// overstates available GPU memory by a partial megabyte.
pub fn dxgi_local_memory_to_snapshot(
    info: DxgiLocalMemoryInfo,
    unified_memory: bool,
) -> Option<GpuMemorySnapshot> {
    const MIB: u64 = 1024 * 1024;
    let working_set_mb = info.budget_bytes / MIB;
    if working_set_mb == 0 {
        return None;
    }
    Some(GpuMemorySnapshot {
        working_set_mb,
        current_allocated_mb: info.current_usage_bytes.div_ceil(MIB),
        unified_memory,
    })
}

/// Queries DXGI local video memory through an injectable `source` closure (a real
/// `IDXGIAdapter3::QueryVideoMemoryInfo` call on Windows, or a fake source in unit tests).
pub fn query_dxgi_memory_with<E>(
    unified_memory: bool,
    source: impl FnOnce() -> Result<DxgiLocalMemoryInfo, E>,
) -> Option<GpuMemorySnapshot> {
    let info = source().ok()?;
    dxgi_local_memory_to_snapshot(info, unified_memory)
}

/// Converts a Metal `MTLDevice` memory reading (`recommendedMaxWorkingSetSize` and
/// `currentAllocatedSize`) into a [`GpuMemorySnapshot`].
///
/// Returns `None` when `working_set_bytes` is below 1 MiB. Floors `working_set_bytes` to MiB and
/// rounds `current_allocated_bytes` up to MiB (matching [`dxgi_local_memory_to_snapshot`]) so
/// [`usable_gpu_memory_mb`] never overstates available GPU memory by a partial megabyte.
pub fn metal_memory_to_snapshot(
    working_set_bytes: u64,
    current_allocated_bytes: u64,
    unified_memory: bool,
) -> Option<GpuMemorySnapshot> {
    const MIB: u64 = 1024 * 1024;
    let working_set_mb = working_set_bytes / MIB;
    if working_set_mb == 0 {
        return None;
    }
    Some(GpuMemorySnapshot {
        working_set_mb,
        current_allocated_mb: current_allocated_bytes.div_ceil(MIB),
        unified_memory,
    })
}

/// Computes live usable GPU memory in MiB from an adapter snapshot and host free RAM.
///
/// For unified-memory GPUs (Apple Silicon Metal), `working_set_mb - current_allocated_mb` is
/// bounded by `host_available_ram_mb` when positive (design 0067 D2, Q62).
pub fn usable_gpu_memory_mb(
    snapshot: GpuMemorySnapshot,
    host_available_ram_mb: Option<u64>,
) -> u64 {
    let working_set_free = snapshot
        .working_set_mb
        .saturating_sub(snapshot.current_allocated_mb);
    if snapshot.unified_memory {
        match host_available_ram_mb {
            Some(avail) if avail > 0 => working_set_free.min(avail),
            _ => working_set_free,
        }
    } else {
        working_set_free
    }
}

/// An adapter the engine was initialised on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuProbe {
    pub device_name: String,
    pub backend: String,
    pub device_type: String,
    pub memory: Option<GpuMemorySnapshot>,
}

/// What looking for a real GPU found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuProbeOutcome {
    /// This binary was built without the `gpu-wgpu` feature.
    NotCompiled,
    /// The engine could be built but no usable adapter is present.
    NoAdapter,
    /// An adapter exists but the engine could not be initialised on it.
    Failed(String),
    /// A GPU the engine runs on.
    Found(GpuProbe),
}

fn clear_gpu(caps: &mut WorkerCapabilities) {
    caps.has_gpu = false;
    caps.is_simulated_gpu = false;
    caps.gpu_device_name = None;
    caps.vram_mb = None;
    caps.tags.retain(|t| t != OPT_UNIFIED_VRAM_TAG);
}

/// Decides what `caps` advertise about the GPU.
///
/// * `--no-gpu`: no GPU.
/// * `--simulate-gpu`: whatever the caller already put in `caps` (a labelled simulated GPU).
/// * `gpu: Some(false)` (`RUSTY_GRID_GPU=false`): no real GPU.
/// * a real GPU wanted (`--gpu`, or `auto_detect`): `probe()` is called, and only
///   [`GpuProbeOutcome::Found`] advertises `has_gpu` (with the real adapter name, unless
///   `--gpu-name` overrides the label). Every other outcome advertises no GPU, whatever the
///   caller put in `caps`, and explains why; it is a warning when `--gpu` was explicit.
/// * nothing asked: no GPU. (Detection is never implicit for library users: a test cluster on a
///   laptop must not turn every CPU worker into a GPU worker.)
///
/// `probe` is only called when a real GPU is wanted, because building the engine is not free.
pub fn apply_gpu_policy(
    caps: &mut WorkerCapabilities,
    request: &GpuRequest,
    probe: impl FnOnce() -> GpuProbeOutcome,
) -> Vec<GpuNotice> {
    if request.no_gpu {
        clear_gpu(caps);
        return Vec::new();
    }
    if request.simulate_gpu {
        return vec![GpuNotice::info(
            "advertising a SIMULATED GPU (--simulate-gpu): GPU tasks run on a CPU simulator and \
             are labelled as such; this is a test mode, not your GPU",
        )];
    }
    if request.gpu == Some(false) {
        clear_gpu(caps);
        return Vec::new();
    }
    let explicit = request.gpu == Some(true);
    if !explicit && !request.auto_detect {
        clear_gpu(caps);
        return Vec::new();
    }

    let outcome = probe();
    let refused = |detail: String, caps: &mut WorkerCapabilities| {
        clear_gpu(caps);
        vec![if explicit {
            GpuNotice::warn(format!("--gpu ignored, no GPU is advertised: {detail}"))
        } else {
            GpuNotice::info(format!("no GPU is advertised: {detail}"))
        }]
    };
    match outcome {
        GpuProbeOutcome::Found(found) => {
            caps.has_gpu = true;
            caps.is_simulated_gpu = false;
            caps.tags.retain(|t| t != OPT_UNIFIED_VRAM_TAG);
            let label = request
                .gpu_name
                .clone()
                .unwrap_or_else(|| found.device_name.clone());
            caps.gpu_device_name = Some(label);
            let mem_detail = if let Some(mem) = found.memory {
                let advertised_vram = if mem.unified_memory {
                    mem.working_set_mb
                } else {
                    usable_gpu_memory_mb(mem, None)
                };
                if (caps.vram_mb.is_none() || request.allow_probe_vram_override)
                    && mem.working_set_mb > 0
                {
                    caps.vram_mb = Some(advertised_vram);
                }
                if mem.unified_memory {
                    caps.tags.push(OPT_UNIFIED_VRAM_TAG.to_string());
                    format!(", working set {} MiB, unified memory", mem.working_set_mb)
                } else if mem.current_allocated_mb > 0 {
                    format!(
                        ", usable {} MiB (budget {} MiB, in use {} MiB)",
                        advertised_vram, mem.working_set_mb, mem.current_allocated_mb
                    )
                } else {
                    format!(", working set {} MiB", mem.working_set_mb)
                }
            } else {
                String::new()
            };
            vec![GpuNotice::info(format!(
                "GPU compute enabled on {} ({}, {}{mem_detail})",
                found.device_name, found.backend, found.device_type
            ))]
        }
        GpuProbeOutcome::NotCompiled => refused(
            format!(
                "this binary was built without the `gpu-wgpu` feature, so it cannot run GPU \
                 compute. Build a GPU-capable one with `{ENABLE_GPU_HINT}` (or pass \
                 `--features gpu-wgpu` to build_windows_worker.sh); `--simulate-gpu` advertises a \
                 labelled simulated GPU for testing"
            ),
            caps,
        ),
        GpuProbeOutcome::NoAdapter => refused(
            "no usable GPU adapter (Metal, Vulkan or DirectX 12 with compute support) was found \
             on this machine"
                .to_string(),
            caps,
        ),
        GpuProbeOutcome::Failed(reason) => refused(
            format!(
                "a GPU adapter was found but the compute engine could not start on it: {reason}"
            ),
            caps,
        ),
    }
}

/// Looks for a real GPU this process can compute on, building the engine if there is one (the
/// engine is shared with the task runner, so the work is not repeated for the first task).
pub fn probe_real_gpu() -> GpuProbeOutcome {
    #[cfg(feature = "gpu-wgpu")]
    {
        crate::wgpu_engine::probe_shared_engine()
    }
    #[cfg(not(feature = "gpu-wgpu"))]
    {
        GpuProbeOutcome::NotCompiled
    }
}

/// Reads live GPU memory usage from an already-initialized shared engine without triggering a
/// cold adapter probe.
pub fn probe_live_gpu_memory() -> Option<GpuMemorySnapshot> {
    #[cfg(feature = "gpu-wgpu")]
    {
        crate::wgpu_engine::query_shared_gpu_memory()
    }
    #[cfg(not(feature = "gpu-wgpu"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> WorkerCapabilities {
        WorkerCapabilities::new("w", 4, 8192, false, false, None)
    }

    fn found(name: &str) -> GpuProbeOutcome {
        GpuProbeOutcome::Found(GpuProbe {
            device_name: name.to_string(),
            backend: "Metal".to_string(),
            device_type: "IntegratedGpu".to_string(),
            memory: None,
        })
    }

    fn never_probed() -> GpuProbeOutcome {
        panic!("the GPU must not be probed when nobody asked for a real GPU");
    }

    // ---- check_gemm_request -------------------------------------------------------------

    #[test]
    fn requests_inside_the_limits_are_taken_literally() {
        let limits = DeviceLimits::simulator();
        assert_eq!(check_gemm_request(1, 1, &limits), Ok((1, 1)));
        assert_eq!(check_gemm_request(64, 16, &limits), Ok((64, 16)));
        assert_eq!(check_gemm_request(1000, 7, &limits), Ok((1000, 7)));
        assert_eq!(check_gemm_request(2048, 32, &limits), Ok((2048, 32)));
    }

    #[test]
    fn requests_outside_the_limits_are_errors_never_clamped() {
        let limits = DeviceLimits::simulator();
        for (dim, tile, needle) in [
            (0, 16, "simulated_matrix_dim must be at least 1"),
            (16, 0, "work_group_size must be at least 1"),
            (2049, 16, "simulated_matrix_dim 2049 is above"),
            (100_000, 16, "simulated_matrix_dim 100000 is above"),
            (64, 33, "work_group_size 33 is above"),
            (64, 1000, "work_group_size 1000 is above"),
        ] {
            let err = check_gemm_request(dim, tile, &limits).unwrap_err();
            let GpuError::InvalidRequest(message) = &err else {
                panic!("{err:?}");
            };
            assert!(message.contains(needle), "({dim}, {tile}): {message}");
        }
    }

    #[test]
    fn device_limits_bound_dim_workgroup_and_dispatch() {
        let webgpu_defaults = DeviceLimits {
            max_dim: GPU_MAX_DIM,
            max_matrix_bytes: 128 * 1024 * 1024,
            max_workgroups_per_dimension: 65_535,
            max_workgroup_edge: 256,
            max_workgroup_invocations: 256,
            max_workgroup_shared_bytes: 16_384,
        };
        // 128 MiB / 4 = 32 Mi entries -> sqrt = 5792
        assert_eq!(webgpu_defaults.max_supported_dim(), 5792);
        assert!(check_gemm_request(5792, 16, &webgpu_defaults).is_ok());
        let err = check_gemm_request(5793, 16, &webgpu_defaults)
            .unwrap_err()
            .to_string();
        assert!(err.contains("at most 5792"), "{err}");

        // a 32x32 workgroup is 1024 threads: more than the 256 this device allows
        let err = check_gemm_request(64, 32, &webgpu_defaults)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1024 threads"), "{err}");

        // the worker's own cap wins on a big device
        let big = DeviceLimits {
            max_matrix_bytes: u32::MAX as u64,
            ..webgpu_defaults
        };
        assert_eq!(big.max_supported_dim(), GPU_MAX_DIM);
        assert!(check_gemm_request(GPU_MAX_DIM + 1, 16, &big).is_err());

        // tiles of one thread need a workgroup per element
        let few_groups = DeviceLimits {
            max_workgroups_per_dimension: 100,
            ..webgpu_defaults
        };
        let err = check_gemm_request(1000, 1, &few_groups)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1000 workgroups per dimension"), "{err}");
        assert!(check_gemm_request(1000, 16, &few_groups).is_ok());

        // shared memory: 2 * tile^2 * 4 bytes
        let little_shared = DeviceLimits {
            max_workgroup_shared_bytes: 1024,
            ..webgpu_defaults
        };
        assert!(check_gemm_request(64, 11, &little_shared).is_ok()); // 968 bytes
        let err = check_gemm_request(64, 12, &little_shared)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1152 bytes of workgroup memory"), "{err}");
    }

    // ---- apply_gpu_policy ---------------------------------------------------------------

    #[test]
    fn explicit_gpu_on_a_build_without_wgpu_advertises_nothing_and_says_how_to_fix_it() {
        let mut c = caps();
        // what core's declarative override would have produced
        c.has_gpu = true;
        c.gpu_device_name = Some("Physical GPU (Manual Override)".into());
        let notices = apply_gpu_policy(
            &mut c,
            &GpuRequest {
                gpu: Some(true),
                ..Default::default()
            },
            || GpuProbeOutcome::NotCompiled,
        );
        assert!(
            !c.has_gpu && !c.is_simulated_gpu && c.gpu_device_name.is_none(),
            "{c:?}"
        );
        assert!(!c.can_execute_gpu());
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].level, NoticeLevel::Warn);
        assert!(
            notices[0].message.contains("--features gpu-wgpu"),
            "{}",
            notices[0].message
        );
        assert!(notices[0].message.contains("--simulate-gpu"));
    }

    #[test]
    fn auto_detect_on_a_build_without_wgpu_is_informational() {
        let mut c = caps();
        let notices = apply_gpu_policy(
            &mut c,
            &GpuRequest {
                auto_detect: true,
                ..Default::default()
            },
            || GpuProbeOutcome::NotCompiled,
        );
        assert!(!c.can_execute_gpu());
        assert_eq!(notices[0].level, NoticeLevel::Info);
        assert!(notices[0].message.contains("gpu-wgpu"));
    }

    #[test]
    fn a_found_adapter_is_advertised_under_its_real_name() {
        for request in [
            GpuRequest {
                gpu: Some(true),
                ..Default::default()
            },
            GpuRequest {
                auto_detect: true,
                ..Default::default()
            },
        ] {
            let mut c = caps();
            let notices = apply_gpu_policy(&mut c, &request, || found("Apple M2 Pro"));
            assert!(c.has_gpu && !c.is_simulated_gpu);
            assert_eq!(c.gpu_device_name.as_deref(), Some("Apple M2 Pro"));
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].level, NoticeLevel::Info);
            assert!(notices[0].message.contains("Apple M2 Pro"));
            assert!(notices[0].message.contains("Metal"));
        }
    }

    #[test]
    fn gpu_name_overrides_only_the_advertised_label() {
        let mut c = caps();
        apply_gpu_policy(
            &mut c,
            &GpuRequest {
                gpu: Some(true),
                gpu_name: Some("RTX in the study".into()),
                ..Default::default()
            },
            || found("NVIDIA GeForce RTX 5060 Ti"),
        );
        assert!(c.has_gpu);
        assert_eq!(c.gpu_device_name.as_deref(), Some("RTX in the study"));
    }

    #[test]
    fn no_adapter_or_a_failed_engine_advertises_nothing() {
        for (outcome, needle) in [
            (GpuProbeOutcome::NoAdapter, "no usable GPU adapter"),
            (GpuProbeOutcome::Failed("device lost".into()), "device lost"),
        ] {
            let mut c = caps();
            c.has_gpu = true;
            let notices = apply_gpu_policy(
                &mut c,
                &GpuRequest {
                    gpu: Some(true),
                    ..Default::default()
                },
                || outcome.clone(),
            );
            assert!(!c.can_execute_gpu(), "{outcome:?}");
            assert_eq!(notices[0].level, NoticeLevel::Warn);
            assert!(
                notices[0].message.contains(needle),
                "{}",
                notices[0].message
            );
        }
    }

    #[test]
    fn simulate_gpu_is_left_alone_and_labelled() {
        let mut c = WorkerCapabilities::new(
            "w",
            4,
            8192,
            true,
            true,
            Some("Simulated Virtual GPU (Matrix Engine)".into()),
        );
        let notices = apply_gpu_policy(
            &mut c,
            &GpuRequest {
                simulate_gpu: true,
                ..Default::default()
            },
            never_probed,
        );
        assert!(c.has_gpu && c.is_simulated_gpu);
        assert_eq!(
            c.gpu_device_name.as_deref(),
            Some("Simulated Virtual GPU (Matrix Engine)")
        );
        assert!(notices[0].message.contains("SIMULATED"));
    }

    #[test]
    fn no_gpu_wins_over_everything() {
        for request in [
            GpuRequest {
                no_gpu: true,
                gpu: Some(true),
                auto_detect: true,
                ..Default::default()
            },
            GpuRequest {
                gpu: Some(false),
                auto_detect: true,
                ..Default::default()
            },
        ] {
            let mut c = caps();
            c.has_gpu = true;
            let notices = apply_gpu_policy(&mut c, &request, never_probed);
            assert!(!c.can_execute_gpu());
            assert!(notices.is_empty());
        }
    }

    #[test]
    fn nothing_asked_means_no_gpu_and_no_probe() {
        let mut c = caps();
        c.has_gpu = true; // e.g. from core's nvidia-smi heuristic
        let notices = apply_gpu_policy(&mut c, &GpuRequest::default(), never_probed);
        assert!(!c.can_execute_gpu());
        assert!(notices.is_empty());
    }

    #[test]
    fn display_of_errors_names_the_kind() {
        assert!(GpuError::Unavailable("x".into())
            .to_string()
            .starts_with("GPU unavailable"));
        assert!(GpuError::Device("x".into())
            .to_string()
            .contains("device error"));
        assert!(GpuError::VerificationFailed("x".into())
            .to_string()
            .contains("CPU verification"));
        assert!(GpuError::Interrupted("x")
            .to_string()
            .contains("interrupted"));
        assert!(GpuError::InvalidRequest("x".into())
            .to_string()
            .starts_with("invalid GPU request"));
    }

    #[test]
    fn usable_gpu_memory_mb_bounds_unified_memory_by_host_free_ram() {
        let unified = GpuMemorySnapshot {
            working_set_mb: 21_845,
            current_allocated_mb: 1_000,
            unified_memory: true,
        };
        assert_eq!(usable_gpu_memory_mb(unified, Some(12_000)), 12_000);
        assert_eq!(usable_gpu_memory_mb(unified, Some(25_000)), 20_845);
        assert_eq!(usable_gpu_memory_mb(unified, None), 20_845);
        assert_eq!(usable_gpu_memory_mb(unified, Some(0)), 20_845);

        let saturated_alloc = GpuMemorySnapshot {
            working_set_mb: 512,
            current_allocated_mb: 900,
            unified_memory: true,
        };
        assert_eq!(usable_gpu_memory_mb(saturated_alloc, Some(4096)), 0);

        let discrete = GpuMemorySnapshot {
            working_set_mb: 16_384,
            current_allocated_mb: 2_048,
            unified_memory: false,
        };
        assert_eq!(usable_gpu_memory_mb(discrete, Some(1_024)), 14_336);
        assert_eq!(
            usable_gpu_memory_mb(
                GpuMemorySnapshot {
                    working_set_mb: 0,
                    current_allocated_mb: 0,
                    unified_memory: true,
                },
                Some(8_192)
            ),
            0
        );
    }

    #[test]
    fn apply_gpu_policy_populates_metal_working_set_and_unified_tag() {
        let unified_probe = || {
            GpuProbeOutcome::Found(GpuProbe {
                device_name: "Apple M5".to_string(),
                backend: "Metal".to_string(),
                device_type: "IntegratedGpu".to_string(),
                memory: Some(GpuMemorySnapshot {
                    working_set_mb: 21_845,
                    current_allocated_mb: 0,
                    unified_memory: true,
                }),
            })
        };

        let mut c = caps();
        let notices = apply_gpu_policy(
            &mut c,
            &GpuRequest {
                auto_detect: true,
                ..Default::default()
            },
            unified_probe,
        );
        assert_eq!(c.vram_mb, Some(21_845));
        assert!(c.tags.iter().any(|t| t == OPT_UNIFIED_VRAM_TAG));
        assert!(notices[0].message.contains("21845 MiB"));
        assert!(notices[0].message.contains("unified memory"));

        // Explicit --vram-mb override is preserved while keeping opt:unified-vram.
        let mut overridden = caps().with_vram_mb(Some(16_000));
        apply_gpu_policy(
            &mut overridden,
            &GpuRequest {
                gpu: Some(true),
                ..Default::default()
            },
            unified_probe,
        );
        assert_eq!(overridden.vram_mb, Some(16_000));
        assert!(overridden.tags.iter().any(|t| t == OPT_UNIFIED_VRAM_TAG));

        // Discrete adapter does not carry opt:unified-vram.
        let mut discrete = caps();
        apply_gpu_policy(
            &mut discrete,
            &GpuRequest {
                auto_detect: true,
                ..Default::default()
            },
            || {
                GpuProbeOutcome::Found(GpuProbe {
                    device_name: "Discrete GPU".to_string(),
                    backend: "Vulkan".to_string(),
                    device_type: "DiscreteGpu".to_string(),
                    memory: Some(GpuMemorySnapshot {
                        working_set_mb: 16_384,
                        current_allocated_mb: 0,
                        unified_memory: false,
                    }),
                })
            },
        );
        assert_eq!(discrete.vram_mb, Some(16_384));
        assert!(!discrete.tags.iter().any(|t| t == OPT_UNIFIED_VRAM_TAG));

        // clear_gpu removes vram_mb and opt:unified-vram.
        apply_gpu_policy(
            &mut overridden,
            &GpuRequest {
                no_gpu: true,
                ..Default::default()
            },
            never_probed,
        );
        assert_eq!(overridden.vram_mb, None);
        assert!(!overridden.tags.iter().any(|t| t == OPT_UNIFIED_VRAM_TAG));
    }

    #[test]
    fn dxgi_fake_source_computes_usable_budget_and_handles_edge_cases() {
        const MIB: u64 = 1024 * 1024;

        // Discrete GPU (e.g. RTX 5060 Ti under WDDM): partial-MiB usage rounds up so usable
        // memory is never overstated, and host free RAM does not clamp a discrete VRAM pool.
        let discrete = query_dxgi_memory_with(false, || {
            Ok::<_, &'static str>(DxgiLocalMemoryInfo {
                budget_bytes: 15_400 * MIB + 512 * 1024,
                current_usage_bytes: 256 * MIB + 1,
            })
        })
        .expect("positive DXGI budget yields snapshot");
        assert_eq!(
            discrete,
            GpuMemorySnapshot {
                working_set_mb: 15_400,
                current_allocated_mb: 257,
                unified_memory: false,
            }
        );
        assert_eq!(usable_gpu_memory_mb(discrete, Some(2_048)), 15_143);

        // Zero current usage stays exact.
        let idle = query_dxgi_memory_with(false, || {
            Ok::<_, &'static str>(DxgiLocalMemoryInfo {
                budget_bytes: 15_400 * MIB,
                current_usage_bytes: 0,
            })
        })
        .unwrap();
        assert_eq!(idle.current_allocated_mb, 0);
        assert_eq!(usable_gpu_memory_mb(idle, Some(1_024)), 15_400);

        // WDDM over-budget (CurrentUsage > Budget) saturates to 0 without underflow.
        let over_budget = query_dxgi_memory_with(false, || {
            Ok::<_, &'static str>(DxgiLocalMemoryInfo {
                budget_bytes: 4_096 * MIB,
                current_usage_bytes: 5_000 * MIB,
            })
        })
        .unwrap();
        assert_eq!(usable_gpu_memory_mb(over_budget, None), 0);

        // Integrated WDDM GPU (unified memory) is bounded by host free RAM.
        let integrated = query_dxgi_memory_with(true, || {
            Ok::<_, &'static str>(DxgiLocalMemoryInfo {
                budget_bytes: 8_192 * MIB,
                current_usage_bytes: 128 * MIB,
            })
        })
        .unwrap();
        assert!(integrated.unified_memory);
        assert_eq!(usable_gpu_memory_mb(integrated, Some(3_072)), 3_072);
        assert_eq!(usable_gpu_memory_mb(integrated, Some(16_384)), 8_064);

        // Zero or sub-MiB budget and DXGI errors return None cleanly.
        assert_eq!(
            query_dxgi_memory_with(false, || {
                Ok::<_, &'static str>(DxgiLocalMemoryInfo {
                    budget_bytes: 0,
                    current_usage_bytes: 0,
                })
            }),
            None
        );
        assert_eq!(
            query_dxgi_memory_with(false, || {
                Ok::<_, &'static str>(DxgiLocalMemoryInfo {
                    budget_bytes: MIB - 1,
                    current_usage_bytes: 0,
                })
            }),
            None
        );
        assert_eq!(
            query_dxgi_memory_with(false, || Err("DXGI_ERROR_DEVICE_REMOVED")),
            None
        );
    }

    #[test]
    fn apply_gpu_policy_prefers_dxgi_usable_over_physical_vram_unless_user_overrode() {
        let dxgi_probe = || {
            GpuProbeOutcome::Found(GpuProbe {
                device_name: "NVIDIA GeForce RTX 5060 Ti".to_string(),
                backend: "Dx12".to_string(),
                device_type: "DiscreteGpu".to_string(),
                memory: Some(GpuMemorySnapshot {
                    working_set_mb: 15_400,
                    current_allocated_mb: 250,
                    unified_memory: false,
                }),
            })
        };

        // Auto-detected nvidia-smi physical VRAM (16303 MiB) is replaced by DXGI Budget - Usage
        // (15150 MiB) when the user did not explicitly set --vram-mb.
        let mut auto_vram = caps().with_vram_mb(Some(16_303));
        let notices = apply_gpu_policy(
            &mut auto_vram,
            &GpuRequest {
                gpu: Some(true),
                allow_probe_vram_override: true,
                ..Default::default()
            },
            dxgi_probe,
        );
        assert_eq!(auto_vram.vram_mb, Some(15_150));
        assert!(!auto_vram.tags.iter().any(|t| t == OPT_UNIFIED_VRAM_TAG));
        assert!(
            notices[0]
                .message
                .contains("usable 15150 MiB (budget 15400 MiB, in use 250 MiB)"),
            "{}",
            notices[0].message
        );

        // Explicit --vram-mb override is preserved even when DXGI reports a different budget.
        let mut explicit_vram = caps().with_vram_mb(Some(12_000));
        apply_gpu_policy(
            &mut explicit_vram,
            &GpuRequest {
                gpu: Some(true),
                allow_probe_vram_override: false,
                ..Default::default()
            },
            dxgi_probe,
        );
        assert_eq!(explicit_vram.vram_mb, Some(12_000));

        // When the probe returns no live memory snapshot, auto-detected physical VRAM stays intact.
        let mut fallback = caps().with_vram_mb(Some(16_303));
        apply_gpu_policy(
            &mut fallback,
            &GpuRequest {
                gpu: Some(true),
                allow_probe_vram_override: true,
                ..Default::default()
            },
            || {
                GpuProbeOutcome::Found(GpuProbe {
                    device_name: "NVIDIA GeForce RTX 5060 Ti".to_string(),
                    backend: "Vulkan".to_string(),
                    device_type: "DiscreteGpu".to_string(),
                    memory: None,
                })
            },
        );
        assert_eq!(fallback.vram_mb, Some(16_303));
    }

    #[test]
    fn e5_check_gemm_request_u32_max_dim_returns_error_without_overflow_panic() {
        let limits = DeviceLimits::simulator();
        for dim in [1u32 << 31, u32::MAX] {
            let err = check_gemm_request(dim, 16, &limits)
                .expect_err("oversized u32 dim must return InvalidRequest, not panic");
            let msg = err.to_string();
            let expected_bytes = u128::from(dim) * u128::from(dim) * 4;
            assert!(
                msg.contains(&expected_bytes.to_string()),
                "dim={dim}: expected exact byte count {expected_bytes} in error: {msg}"
            );
        }
    }

    #[test]
    fn e5_max_supported_dim_is_exact_without_f64_rounding_overestimate() {
        // (2^27)^2 - 1 = 2^54 - 1 exceeds f64's 53-bit significand and rounds UP to 2^54 in f64.
        let just_under_2_pow_27_sq = (((1u64 << 27) * (1u64 << 27)) - 1) * 4;
        let limits = DeviceLimits {
            max_dim: u32::MAX,
            max_matrix_bytes: just_under_2_pow_27_sq,
            ..DeviceLimits::simulator()
        };
        let d = limits.max_supported_dim();
        assert_eq!(d, (1u32 << 27) - 1);
        assert!(u128::from(d) * u128::from(d) * 4 <= u128::from(just_under_2_pow_27_sq));

        // u64::MAX / 4 = 2^62 - 1 must floor to 2^31 - 1, not round up to 2^31.
        let max_bytes = DeviceLimits {
            max_dim: u32::MAX,
            max_matrix_bytes: u64::MAX,
            ..DeviceLimits::simulator()
        };
        let d_max = max_bytes.max_supported_dim();
        assert_eq!(d_max, (1u32 << 31) - 1);
        assert!(u128::from(d_max) * u128::from(d_max) * 4 <= u128::from(u64::MAX));
    }

    #[test]
    fn apply_gpu_policy_exhausted_discrete_vram_overrides_stale_physical_vram() {
        let exhausted_dxgi_probe = || {
            GpuProbeOutcome::Found(GpuProbe {
                device_name: "NVIDIA GeForce RTX 5060 Ti".to_string(),
                backend: "Dx12".to_string(),
                device_type: "DiscreteGpu".to_string(),
                memory: Some(GpuMemorySnapshot {
                    working_set_mb: 15_400,
                    current_allocated_mb: 15_500,
                    unified_memory: false,
                }),
            })
        };

        // When DXGI reports a valid budget that is fully exhausted (usable == 0), stale physical
        // nvidia-smi VRAM (16303 MiB) must be replaced with Some(0) rather than advertised as free.
        let mut auto_vram = caps().with_vram_mb(Some(16_303));
        let notices = apply_gpu_policy(
            &mut auto_vram,
            &GpuRequest {
                gpu: Some(true),
                allow_probe_vram_override: true,
                ..Default::default()
            },
            exhausted_dxgi_probe,
        );
        assert_eq!(auto_vram.vram_mb, Some(0));
        assert!(
            notices[0]
                .message
                .contains("usable 0 MiB (budget 15400 MiB, in use 15500 MiB)"),
            "{}",
            notices[0].message
        );

        // When no prior vram_mb was detected, exhausted live DXGI budget still records Some(0).
        let mut no_prior_vram = caps();
        apply_gpu_policy(
            &mut no_prior_vram,
            &GpuRequest {
                gpu: Some(true),
                allow_probe_vram_override: true,
                ..Default::default()
            },
            exhausted_dxgi_probe,
        );
        assert_eq!(no_prior_vram.vram_mb, Some(0));

        // Explicit user --vram-mb override is still preserved.
        let mut explicit_vram = caps().with_vram_mb(Some(12_000));
        apply_gpu_policy(
            &mut explicit_vram,
            &GpuRequest {
                gpu: Some(true),
                allow_probe_vram_override: false,
                ..Default::default()
            },
            exhausted_dxgi_probe,
        );
        assert_eq!(explicit_vram.vram_mb, Some(12_000));

        // Invalid zero-budget snapshot (working_set_mb == 0) must not clobber fallback physical VRAM.
        let mut fallback = caps().with_vram_mb(Some(16_303));
        apply_gpu_policy(
            &mut fallback,
            &GpuRequest {
                gpu: Some(true),
                allow_probe_vram_override: true,
                ..Default::default()
            },
            || {
                GpuProbeOutcome::Found(GpuProbe {
                    device_name: "Unknown GPU".to_string(),
                    backend: "Vulkan".to_string(),
                    device_type: "DiscreteGpu".to_string(),
                    memory: Some(GpuMemorySnapshot {
                        working_set_mb: 0,
                        current_allocated_mb: 0,
                        unified_memory: false,
                    }),
                })
            },
        );
        assert_eq!(fallback.vram_mb, Some(16_303));
    }

    #[test]
    fn metal_memory_to_snapshot_rounds_conservatively_and_rejects_sub_mib() {
        const MIB: u64 = 1024 * 1024;

        assert_eq!(metal_memory_to_snapshot(0, 0, true), None);
        assert_eq!(metal_memory_to_snapshot(MIB - 1, 0, true), None);

        let snap = metal_memory_to_snapshot(21_845 * MIB + 512 * 1024, 1_000 * MIB + 1, true)
            .expect("valid Metal working set yields snapshot");
        assert_eq!(
            snap,
            GpuMemorySnapshot {
                working_set_mb: 21_845,
                current_allocated_mb: 1_001,
                unified_memory: true,
            }
        );
        assert_eq!(usable_gpu_memory_mb(snap, Some(25_000)), 20_844);
        assert_eq!(usable_gpu_memory_mb(snap, Some(12_000)), 12_000);

        let exact_zero_alloc = metal_memory_to_snapshot(16_384 * MIB, 0, false).unwrap();
        assert_eq!(exact_zero_alloc.current_allocated_mb, 0);
        assert!(!exact_zero_alloc.unified_memory);
        assert_eq!(usable_gpu_memory_mb(exact_zero_alloc, Some(1_024)), 16_384);

        let saturated = metal_memory_to_snapshot(4_096 * MIB, 4_096 * MIB + 1, true).unwrap();
        assert_eq!(usable_gpu_memory_mb(saturated, Some(8_192)), 0);
    }
}
