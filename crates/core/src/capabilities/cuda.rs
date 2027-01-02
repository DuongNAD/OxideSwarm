//! NVIDIA CUDA toolkit and driver-runtime capability probing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{run_command_bounded, run_host_probe, ProbeExecOutcome, HOST_PROBE_TIMEOUT};

/// Resolves an explicit CUDA override from CLI/config overrides or environment variables
/// (`RUSTY_GRID_CUDA`, `OXIDE_SWARM_CUDA`, `RUSTY_GRID_NO_CUDA`, `OXIDE_SWARM_NO_CUDA`).
///
/// Returns `Some(bool)` when CUDA was explicitly forced on or off (`--no-gpu` and `--no-cuda`
/// always dominate), or `None` when CUDA capability should be auto-detected for a real GPU.
pub fn explicit_cuda_override(no_gpu: bool, no_cuda: bool, cuda: Option<bool>) -> Option<bool> {
    explicit_cuda_override_with_env(no_gpu, no_cuda, cuda, |key| std::env::var(key).ok())
}

fn explicit_cuda_override_with_env<F>(
    no_gpu: bool,
    no_cuda: bool,
    cuda: Option<bool>,
    env: F,
) -> Option<bool>
where
    F: Fn(&str) -> Option<String>,
{
    if no_gpu || no_cuda {
        return Some(false);
    }
    if let Some(c) = cuda {
        return Some(c);
    }
    if let Some(val) = env("RUSTY_GRID_CUDA").or_else(|| env("OXIDE_SWARM_CUDA")) {
        return Some(is_truthy_env(&val));
    }
    if let Some(val) = env("RUSTY_GRID_NO_CUDA").or_else(|| env("OXIDE_SWARM_NO_CUDA")) {
        if is_truthy_env(&val) {
            return Some(false);
        }
    }
    None
}

fn is_truthy_env(val: &str) -> bool {
    let t = val.trim();
    t == "1" || t.eq_ignore_ascii_case("true")
}

/// Returns true when a GPU adapter name clearly identifies an NVIDIA GPU.
pub fn is_nvidia_adapter_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["nvidia", "geforce", "quadro", "tesla"]
        .iter()
        .any(|needle| lower.contains(needle))
}

#[derive(Debug)]
pub(super) enum NvidiaSmiExec {
    Output(std::process::Output),
    TimedOut,
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NvidiaSmiStatus {
    Available,
    Failed,
    TimedOut,
    NotFound,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn env_dir_or<F>(env: &F, keys: &[&str], fallback: &str) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    keys.iter()
        .find_map(|k| env(k))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(fallback))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_nvidia_smi_fallbacks_with_env<F>(env: F) -> [PathBuf; 2]
where
    F: Fn(&str) -> Option<String>,
{
    let sys_root = env_dir_or(&env, &["SystemRoot", "WINDIR"], r"C:\Windows");
    let prog_files = env_dir_or(&env, &["ProgramFiles"], r"C:\Program Files");
    [
        sys_root.join("System32").join("nvidia-smi.exe"),
        prog_files
            .join("NVIDIA Corporation")
            .join("NVSMI")
            .join("nvidia-smi.exe"),
    ]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_nvcuda_dll_path_with_env<F>(env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    env_dir_or(&env, &["SystemRoot", "WINDIR"], r"C:\Windows")
        .join("System32")
        .join("nvcuda.dll")
}

/// Returns trusted absolute paths for `nvidia-smi` without consulting `PATH` or the current
/// working directory (design 0129 D1).
fn absolute_nvidia_smi_paths_with_env<F>(env: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    #[cfg(windows)]
    {
        windows_nvidia_smi_fallbacks_with_env(env)
            .into_iter()
            .filter(|p| p.is_absolute())
            .collect()
    }
    #[cfg(not(windows))]
    {
        let _ = env;
        vec![
            PathBuf::from("/usr/bin/nvidia-smi"),
            PathBuf::from("/usr/local/bin/nvidia-smi"),
        ]
    }
}

/// Queries live NVIDIA GPU memory (`memory.free,memory.total,name`) in CSV form via a full
/// system path to `nvidia-smi`, bounded by `timeout` (design 0129 D1). Never searches `PATH` or
/// the working directory.
pub fn query_nvidia_smi_memory_csv(timeout: Duration) -> Option<String> {
    const ARGS: [&str; 2] = [
        "--query-gpu=memory.free,memory.total,name",
        "--format=csv,noheader,nounits",
    ];
    for program in absolute_nvidia_smi_paths_with_env(|k| std::env::var(k).ok()) {
        if !program.is_absolute() || !program.is_file() {
            continue;
        }
        let mut cmd = std::process::Command::new(&program);
        cmd.args(ARGS);
        match run_command_bounded(&mut cmd, timeout) {
            ProbeExecOutcome::Output(output) => {
                if output.status.success() {
                    return Some(String::from_utf8_lossy(&output.stdout).into_owned());
                }
                return None;
            }
            ProbeExecOutcome::TimedOut => {
                tracing::warn!(
                    probe = "nvidia-smi --query-gpu=memory.free,memory.total,name",
                    timeout_secs = timeout.as_secs_f32(),
                    "Live GPU free-memory probe timed out; ignoring probe result"
                );
                return None;
            }
            ProbeExecOutcome::SpawnFailed => continue,
        }
    }
    None
}

/// Runs `nvidia-smi` with `args`, trying `PATH` first and standard Windows driver paths on
/// `SpawnFailed`. Stops immediately once any candidate executes (success, non-zero exit, or
/// timeout) so at most one `nvidia-smi` process is ever waited on.
pub(super) fn run_nvidia_smi_probe(args: &[&str], label: &str) -> NvidiaSmiExec {
    #[cfg(windows)]
    let candidates = {
        let mut candidates = vec![(PathBuf::from("nvidia-smi"), false)];
        for fallback in windows_nvidia_smi_fallbacks_with_env(|k| std::env::var(k).ok()) {
            candidates.push((fallback, true));
        }
        candidates
    };
    #[cfg(not(windows))]
    let candidates = [(PathBuf::from("nvidia-smi"), false)];

    for (program, require_file) in candidates {
        if require_file && !program.is_file() {
            continue;
        }
        let mut cmd = std::process::Command::new(&program);
        cmd.args(args);
        match run_command_bounded(&mut cmd, HOST_PROBE_TIMEOUT) {
            ProbeExecOutcome::Output(output) => return NvidiaSmiExec::Output(output),
            ProbeExecOutcome::TimedOut => {
                tracing::warn!(
                    probe = %label,
                    timeout_secs = HOST_PROBE_TIMEOUT.as_secs_f32(),
                    "Host capability probe timed out; ignoring probe result"
                );
                return NvidiaSmiExec::TimedOut;
            }
            ProbeExecOutcome::SpawnFailed => continue,
        }
    }
    NvidiaSmiExec::NotFound
}

fn probe_nvidia_smi_cuda() -> NvidiaSmiStatus {
    match run_nvidia_smi_probe(&["-L"], "nvidia-smi -L") {
        NvidiaSmiExec::Output(output) => {
            if output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
            {
                NvidiaSmiStatus::Available
            } else {
                NvidiaSmiStatus::Failed
            }
        }
        NvidiaSmiExec::TimedOut => NvidiaSmiStatus::TimedOut,
        NvidiaSmiExec::NotFound => NvidiaSmiStatus::NotFound,
    }
}

fn standard_cuda_toolkit_present() -> bool {
    #[cfg(windows)]
    {
        let pf = env_dir_or(
            &|k| std::env::var(k).ok(),
            &["ProgramFiles"],
            r"C:\Program Files",
        );
        let bases = [
            pf.join("NVIDIA GPU Computing Toolkit").join("CUDA"),
            PathBuf::from(r"C:\Program Files\NVIDIA GPU Computing Toolkit\CUDA"),
        ];
        bases.iter().any(|base| {
            base.is_dir()
                && std::fs::read_dir(base)
                    .map(|entries| entries.flatten().any(|e| e.path().is_dir()))
                    .unwrap_or(false)
        })
    }

    #[cfg(target_os = "linux")]
    {
        Path::new("/usr/local/cuda").exists()
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

fn windows_nvcuda_dll_present() -> bool {
    #[cfg(windows)]
    {
        windows_nvcuda_dll_path_with_env(|k| std::env::var(k).ok()).is_file()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn detect_cuda_support_with<Env, Nvcc, Toolkit, Smi, Dll>(
    has_gpu: bool,
    adapter_name: Option<&str>,
    env: Env,
    nvcc_ok: Nvcc,
    toolkit_ok: Toolkit,
    smi_probe: Smi,
    nvcuda_ok: Dll,
) -> bool
where
    Env: Fn(&str) -> Option<String>,
    Nvcc: FnOnce() -> bool,
    Toolkit: FnOnce() -> bool,
    Smi: FnOnce() -> NvidiaSmiStatus,
    Dll: FnOnce() -> bool,
{
    let allow_toolkit_and_dll = adapter_name.is_none_or(is_nvidia_adapter_name);

    if allow_toolkit_and_dll {
        let env_hit = ["CUDA_PATH", "CUDA_HOME", "CUDA_ROOT"].iter().any(|k| {
            env(k).is_some_and(|dir| {
                let t = dir.trim();
                !t.is_empty() && Path::new(t).is_dir()
            })
        });
        if env_hit || nvcc_ok() || toolkit_ok() {
            return true;
        }
    }

    if has_gpu {
        return match smi_probe() {
            NvidiaSmiStatus::Available => true,
            NvidiaSmiStatus::Failed => false,
            NvidiaSmiStatus::NotFound | NvidiaSmiStatus::TimedOut => {
                allow_toolkit_and_dll && nvcuda_ok()
            }
        };
    }

    false
}

/// Discovers whether NVIDIA CUDA toolkit/runtime is available on host.
pub fn detect_cuda_support(has_gpu: bool) -> bool {
    detect_cuda_support_for_adapter(has_gpu, None)
}

/// Discovers whether NVIDIA CUDA toolkit/runtime is available on host, taking the probed GPU
/// adapter name into account so non-NVIDIA adapters (AMD/Intel/Apple) do not trigger false
/// positives from stale toolkit paths or driver DLLs while still detecting a secondary live
/// NVIDIA GPU via `nvidia-smi`.
pub fn detect_cuda_support_for_adapter(has_gpu: bool, adapter_name: Option<&str>) -> bool {
    detect_cuda_support_with(
        has_gpu,
        adapter_name,
        |key| std::env::var(key).ok(),
        || {
            let mut cmd = std::process::Command::new("nvcc");
            cmd.arg("--version");
            run_host_probe(&mut cmd, "nvcc --version").is_some_and(|o| o.status.success())
        },
        standard_cuda_toolkit_present,
        probe_nvidia_smi_cuda,
        windows_nvcuda_dll_present,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_cuda_override_precedence() {
        for (no_gpu, no_cuda, cuda, key, val, expected) in [
            (true, false, Some(true), "", "", Some(false)),
            (false, true, Some(true), "", "", Some(false)),
            (false, false, Some(true), "", "", Some(true)),
            (false, false, Some(false), "", "", Some(false)),
            (false, false, None, "", "", None),
            (false, false, None, "RUSTY_GRID_CUDA", "1", Some(true)),
            (true, false, None, "RUSTY_GRID_CUDA", "1", Some(false)),
            (
                false,
                false,
                None,
                "OXIDE_SWARM_NO_CUDA",
                "true",
                Some(false),
            ),
            (false, false, None, "RUSTY_GRID_NO_CUDA", "0", None),
        ] {
            let env = |k: &str| (!key.is_empty() && k == key).then(|| val.to_string());
            assert_eq!(
                explicit_cuda_override_with_env(no_gpu, no_cuda, cuda, env),
                expected
            );
        }
    }

    #[test]
    fn driver_only_nvidia_non_nvidia_and_broken_driver_matrix() {
        let no_env = |_: &str| None;
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_cuda = temp.path().to_string_lossy().into_owned();
        let with_cuda = |k: &str| (k == "CUDA_PATH").then(|| fake_cuda.clone());
        let run = |adapter, env: &dyn Fn(&str) -> Option<String>, tk, smi, dll| {
            detect_cuda_support_with(true, Some(adapter), env, || tk, || tk, || smi, || dll)
        };

        // Driver-only NVIDIA laptop: nvidia-smi succeeds without toolkit.
        assert!(run(
            "NVIDIA GeForce RTX 4060 Laptop GPU",
            &no_env,
            false,
            NvidiaSmiStatus::Available,
            false
        ));
        // Missing or timed-out nvidia-smi falls back to nvcuda.dll on NVIDIA adapters.
        for smi in [NvidiaSmiStatus::NotFound, NvidiaSmiStatus::TimedOut] {
            assert!(run(
                "GeForce RTX 4050 Laptop GPU",
                &no_env,
                false,
                smi,
                true
            ));
            assert!(!run(
                "GeForce RTX 4050 Laptop GPU",
                &no_env,
                false,
                smi,
                false
            ));
        }
        // Broken NVIDIA driver (nvidia-smi ran and failed) does not trust stale nvcuda.dll.
        assert!(!run(
            "NVIDIA GeForce RTX 4060 Laptop GPU",
            &no_env,
            false,
            NvidiaSmiStatus::Failed,
            true
        ));
        // Non-NVIDIA adapters ignore stale toolkit/nvcuda.dll unless nvidia-smi sees a live GPU.
        for a in [
            "AMD Radeon 780M Graphics",
            "Intel(R) UHD Graphics",
            "Apple M5",
        ] {
            assert!(!run(a, &with_cuda, true, NvidiaSmiStatus::NotFound, true));
        }
        assert!(run(
            "AMD Radeon 780M Graphics",
            &no_env,
            false,
            NvidiaSmiStatus::Available,
            false
        ));
    }

    #[test]
    fn windows_driver_fallback_paths_honor_systemroot_and_programfiles() {
        let temp = tempfile::tempdir().expect("tempdir");
        let win = temp.path().join("Windows");
        let pf = temp.path().join("Program Files");
        let env = |k: &str| match k {
            "SystemRoot" => Some(win.to_string_lossy().into_owned()),
            "ProgramFiles" => Some(pf.to_string_lossy().into_owned()),
            _ => None,
        };

        assert_eq!(
            windows_nvidia_smi_fallbacks_with_env(env),
            [
                win.join("System32").join("nvidia-smi.exe"),
                pf.join("NVIDIA Corporation")
                    .join("NVSMI")
                    .join("nvidia-smi.exe"),
            ]
        );
        assert_eq!(
            windows_nvcuda_dll_path_with_env(env),
            win.join("System32").join("nvcuda.dll")
        );
    }

    #[test]
    fn absolute_nvidia_smi_paths_never_use_relative_or_cwd() {
        let paths = absolute_nvidia_smi_paths_with_env(|k| match k {
            "SystemRoot" => Some("relative_windows_dir".to_string()),
            "ProgramFiles" => Some(".".to_string()),
            _ => None,
        });
        for p in &paths {
            assert!(
                p.is_absolute(),
                "expected absolute path only, got {}",
                p.display()
            );
        }
        #[cfg(windows)]
        assert!(
            paths.is_empty(),
            "relative SystemRoot/ProgramFiles must be rejected"
        );
        #[cfg(not(windows))]
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/usr/bin/nvidia-smi"),
                PathBuf::from("/usr/local/bin/nvidia-smi"),
            ]
        );
    }
}
