//! Feature F16: Headless Blender 4.5.4 LTS Auto-Rig Provider.
//!
//! Executes host Blender in headless mode supervised by the hardened runner
//! (`ProcessTree` with `CREATE_SUSPENDED` on Windows / process group on Unix),
//! with automatic fallback to the built-in Rust rigging engine.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;
use tracing::{debug, info};

use super::mesh_loader::{detect_mesh_format, strip_leading_boms_and_ws, MeshFormat};
use super::types::WorkerError;

pub const EMBEDDED_BLENDER_RIG_SCRIPT: &str =
    include_str!("../../../../engines/autorig/blender_rig.py");

/// Resolves the file path to host Blender executable.
///
/// Delegates to [`rusty_grid_core::capabilities::resolve_blender_binary`] so capability
/// detection (`detect_blender`) and task execution share one resolution rule and search path list.
pub fn resolve_blender_binary(explicit_path: Option<&str>) -> Option<PathBuf> {
    rusty_grid_core::capabilities::resolve_blender_binary(explicit_path)
}

/// Probes whether a Blender executable candidate is runnable by invoking `<program> --version`
/// with sensitive environment variables stripped.
pub fn probe_blender<P: AsRef<std::ffi::OsStr>>(program: P) -> bool {
    rusty_grid_core::capabilities::probe_blender_binary(program).0
}

fn is_regular_non_link_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && !rusty_grid_core::fs_safety::is_link_or_reparse(&meta))
}

fn is_real_non_link_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && !rusty_grid_core::fs_safety::is_link_or_reparse(&meta))
}

fn resolve_blender_rig_script_in(base: &Path) -> Option<PathBuf> {
    let prefixes: [Option<&Path>; 3] = [
        Some(base),
        base.parent(),
        base.parent().and_then(Path::parent),
    ];
    for prefix in prefixes.into_iter().flatten() {
        let engines_dir = prefix.join("engines");
        if !is_real_non_link_dir(&engines_dir) {
            continue;
        }
        let autorig_dir = engines_dir.join("autorig");
        if !is_real_non_link_dir(&autorig_dir) {
            continue;
        }
        let script = autorig_dir.join("blender_rig.py");
        if is_regular_non_link_file(&script) {
            return Some(script);
        }
    }
    None
}

/// Resolves the diagnostic path to `engines/autorig/blender_rig.py` in a source checkout.
///
/// Rejects symbolic links, Windows reparse points/junctions, and non-regular files at every
/// path component. Note: [`BlenderRigProvider::execute_rigging_supervised`] always stages the
/// compiled-in [`EMBEDDED_BLENDER_RIG_SCRIPT`] rather than executing a working-directory file.
pub fn resolve_blender_rig_script() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    resolve_blender_rig_script_in(&cwd)
}

/// Writes `bytes` into a freshly created staging file (`create_new`, `0600` on Unix) so a
/// pre-existing file or symlink cannot be overwritten.
async fn write_staged_file_create_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts.open(path).await?;
    file.write_all(bytes).await?;
    file.flush().await
}

/// Headless Blender provider executing volumetric heat-diffusion auto-weighting.
pub struct BlenderRigProvider;

impl BlenderRigProvider {
    /// Executes automated rigging via host Blender in headless mode.
    ///
    /// Supervised under the hardened runner (`ProcessTree`).
    pub async fn execute_rigging(
        runner: &crate::runner::TaskRunner,
        task_id: rusty_grid_core::task::TaskId,
        blender_bin: &Path,
        input_mesh_bytes: &[u8],
        preset: &str,
        animations: &[String],
        timeout_secs: u64,
    ) -> Result<Vec<u8>, String> {
        Self::execute_rigging_supervised(
            runner,
            task_id,
            blender_bin,
            input_mesh_bytes,
            preset,
            animations,
            Duration::from_secs(timeout_secs),
            None,
            None,
            Instant::now(),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Executes headless Blender auto-rigging with full timeout, PID, and cancel propagation.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_rigging_supervised(
        runner: &crate::runner::TaskRunner,
        task_id: rusty_grid_core::task::TaskId,
        blender_bin: &Path,
        input_mesh_bytes: &[u8],
        preset: &str,
        animations: &[String],
        timeout: Duration,
        child_pid: Option<Arc<AtomicU32>>,
        cancel_rx: Option<oneshot::Receiver<String>>,
        start_time: Instant,
    ) -> Result<Vec<u8>, WorkerError> {
        let format = detect_mesh_format(input_mesh_bytes).map_err(WorkerError::AutoRig)?;
        let staged_input_bytes = match format {
            MeshFormat::Glb => input_mesh_bytes,
            MeshFormat::Gltf | MeshFormat::Obj => strip_leading_boms_and_ws(input_mesh_bytes),
        };

        let temp_dir = tempfile::tempdir().map_err(|e| {
            WorkerError::AutoRig(format!(
                "Failed to create temporary directory for Blender: {e}"
            ))
        })?;
        if !is_real_non_link_dir(temp_dir.path()) {
            return Err(WorkerError::AutoRig(
                "Refusing to stage Blender task inside symlink or reparse-point temp directory"
                    .to_string(),
            ));
        }

        let input_path = temp_dir
            .path()
            .join(format!("input_mesh.{}", format.extension()));
        let output_path = temp_dir.path().join("rigged_output.glb");
        let script_path = temp_dir.path().join("blender_rig.py");

        // Write input mesh (BOM/leading-whitespace stripped for text .obj/.gltf)
        write_staged_file_create_new(&input_path, staged_input_bytes)
            .await
            .map_err(|e| {
                WorkerError::AutoRig(format!("Failed to write input mesh to temp dir: {e}"))
            })?;

        // Always stage the compiled-in driver script rather than loading a relative path from
        // the worker's working directory (BUG-102).
        write_staged_file_create_new(&script_path, EMBEDDED_BLENDER_RIG_SCRIPT.as_bytes())
            .await
            .map_err(|e| WorkerError::AutoRig(format!("Failed to write blender_rig.py: {e}")))?;

        let anim_arg = animations.join(",");

        let cmd_args = vec![
            "--background".to_string(),
            "--factory-startup".to_string(),
            "--python-exit-code".to_string(),
            "1".to_string(),
            "--python".to_string(),
            script_path.to_string_lossy().to_string(),
            "--".to_string(),
            "--input".to_string(),
            input_path.to_string_lossy().to_string(),
            "--output".to_string(),
            output_path.to_string_lossy().to_string(),
            "--preset".to_string(),
            preset.to_string(),
            "--animations".to_string(),
            anim_arg,
        ];

        let res = runner
            .execute_process_supervised(
                task_id,
                temp_dir.path(),
                &blender_bin.to_string_lossy(),
                &cmd_args,
                temp_dir.path(),
                &std::collections::HashMap::new(),
                None,
                timeout,
                child_pid,
                cancel_rx,
                start_time,
            )
            .await;

        let stdout_str = String::from_utf8_lossy(res.stdout.as_slice());
        for line in stdout_str.lines() {
            debug!("[BLENDER] {line}");
            if let Some((progress, msg)) = crate::gen3d::runner::parse_progress_marker(line) {
                info!(progress = progress, message = %msg, "Blender auto-rigging progress");
            }
        }

        if res.exit_code == crate::runner::EXIT_CODE_CANCELLED {
            return Err(WorkerError::Cancelled(
                res.error.unwrap_or_else(|| "Task cancelled".to_string()),
            ));
        }
        if res.exit_code == crate::runner::EXIT_CODE_TIMEOUT {
            if let Some(err) = res.error {
                return Err(WorkerError::TimedOut(err));
            }
        }

        if res.is_success() {
            match crate::runner::read_output_file(&output_path).await {
                Ok(Some(bytes)) => {
                    if bytes.len() >= 12 && bytes.starts_with(b"glTF") {
                        Ok(bytes)
                    } else {
                        Err(WorkerError::AutoRig(
                            "Blender output .glb has invalid glTF 2.0 header".to_string(),
                        ))
                    }
                }
                Ok(None) => Err(WorkerError::AutoRig(
                    "Blender output .glb missing".to_string(),
                )),
                Err(e) => Err(WorkerError::AutoRig(format!(
                    "Failed to read Blender output .glb: {e}"
                ))),
            }
        } else {
            let err_msg = res.error.unwrap_or_else(|| {
                let last_err_line = String::from_utf8_lossy(res.stderr.as_slice())
                    .lines()
                    .map(str::trim)
                    .rfind(|l| !l.is_empty())
                    .map(str::to_string);
                match last_err_line {
                    Some(line) => format!(
                        "Blender process exited with status {}: {line}",
                        res.exit_code
                    ),
                    None => format!(
                        "Blender process exited with error status: {}",
                        res.exit_code
                    ),
                }
            });
            Err(WorkerError::AutoRig(err_msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bug102_execute_rigging_stages_embedded_driver_script() {
        let dir = tempfile::tempdir().expect("tempdir");
        let capture_file = dir.path().join("captured_script.py");

        #[cfg(windows)]
        let fake_blender = {
            let p = dir.path().join("fake_blender.cmd");
            let script = format!(
                "@echo off\r\n:loop\r\nif \"%~1\"==\"\" goto done\r\nif \"%~1\"==\"--python\" (\r\n  copy /Y \"%~2\" \"{}\" >nul\r\n)\r\nshift\r\ngoto loop\r\n:done\r\nexit /b 1\r\n",
                capture_file.display()
            );
            std::fs::write(&p, script).expect("write fake blender cmd");
            p
        };

        #[cfg(unix)]
        let fake_blender = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.path().join("fake_blender.sh");
            let script = format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--python\" ]; then\n    cp \"$2\" '{}'\n  fi\n  shift\ndone\nexit 1\n",
                capture_file.display().to_string().replace('\'', "'\\''")
            );
            std::fs::write(&p, script).expect("write fake blender sh");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700))
                .expect("chmod fake blender");
            p
        };

        let runner = crate::runner::TaskRunner::new(
            uuid::Uuid::new_v4(),
            rusty_grid_core::WorkerCapabilities::new("bug102-test", 1, 1024, false, false, None),
            crate::runner::RunnerConfig::default(),
        );
        let err = BlenderRigProvider::execute_rigging(
            &runner,
            rusty_grid_core::task::TaskId::new(),
            &fake_blender,
            b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00",
            "biped",
            &[],
            15,
        )
        .await
        .expect_err("mock blender exits 1");
        assert!(
            err.contains("status: 1"),
            "unexpected mock blender error: {err}"
        );

        let staged = std::fs::read(&capture_file).expect("staged driver script captured");
        assert_eq!(
            staged,
            EMBEDDED_BLENDER_RIG_SCRIPT.as_bytes(),
            "execute_rigging must always stage the exact compiled-in EMBEDDED_BLENDER_RIG_SCRIPT"
        );
    }

    #[tokio::test]
    async fn bug102_write_staged_file_create_new_refuses_existing_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("blender_rig.py");
        std::fs::write(&target, b"original").expect("seed existing file");

        let err = write_staged_file_create_new(&target, b"overwrite")
            .await
            .expect_err("create_new must refuse existing file");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).expect("read"), b"original");

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.py");
            std::fs::write(&outside, b"untouched").expect("seed outside");
            let link = dir.path().join("link_rig.py");
            std::os::unix::fs::symlink(&outside, &link).expect("create symlink");
            let err = write_staged_file_create_new(&link, b"overwrite")
                .await
                .expect_err("create_new must refuse symlink");
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&outside).expect("read outside"), b"untouched");
        }
    }

    #[test]
    fn bug102_resolve_blender_rig_script_in_validates_regular_files_and_refuses_links() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("a").join("b");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        assert!(resolve_blender_rig_script_in(&nested).is_none());

        // Directory at blender_rig.py must be rejected.
        let as_dir = dir
            .path()
            .join("engines")
            .join("autorig")
            .join("blender_rig.py");
        std::fs::create_dir_all(&as_dir).expect("mkdir fake script dir");
        assert!(resolve_blender_rig_script_in(&nested).is_none());
        std::fs::remove_dir(&as_dir).expect("rmdir fake script dir");

        // Regular file at grandparent resolves cleanly.
        std::fs::write(&as_dir, b"# valid script\n").expect("write regular script");
        assert_eq!(resolve_blender_rig_script_in(&nested), Some(as_dir.clone()));

        #[cfg(unix)]
        {
            // Symlinked blender_rig.py must be refused.
            let outside = dir.path().join("outside.py");
            std::fs::write(&outside, b"# outside\n").expect("write outside");
            std::fs::remove_file(&as_dir).expect("remove regular script");
            std::os::unix::fs::symlink(&outside, &as_dir).expect("symlink script");
            assert!(resolve_blender_rig_script_in(&nested).is_none());

            // Symlinked engines/ directory must be refused.
            let real_engines = dir.path().join("real_engines");
            std::fs::create_dir_all(real_engines.join("autorig")).expect("mkdir real_engines");
            std::fs::write(real_engines.join("autorig").join("blender_rig.py"), b"# ok")
                .expect("write real script");
            let alt_root = dir.path().join("alt_root");
            std::fs::create_dir_all(&alt_root).expect("mkdir alt_root");
            std::os::unix::fs::symlink(&real_engines, alt_root.join("engines"))
                .expect("symlink engines dir");
            assert!(resolve_blender_rig_script_in(&alt_root).is_none());
        }
    }

    #[test]
    fn bug102_execute_rigging_supervised_never_calls_resolve_blender_rig_script() {
        let src = include_str!("blender_provider.rs");
        let exec_start = src
            .find("pub async fn execute_rigging_supervised(")
            .expect("execute_rigging_supervised signature");
        let tests_start = src.find("#[cfg(test)]").expect("tests module");
        let exec_body = &src[exec_start..tests_start];
        assert!(
            !exec_body.contains("resolve_blender_rig_script"),
            "execute_rigging_supervised must never read a CWD-relative driver script"
        );
        assert!(
            exec_body.contains("EMBEDDED_BLENDER_RIG_SCRIPT"),
            "execute_rigging_supervised must stage EMBEDDED_BLENDER_RIG_SCRIPT"
        );
    }
}
