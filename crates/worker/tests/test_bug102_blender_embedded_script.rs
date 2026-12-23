//! BUG-102: the Blender provider stages the compiled-in driver script, never one found relative
//! to the working directory.
//!
//! This test changes the working directory of its process, so it must stay the only test in this
//! file.
#![cfg(feature = "3d")]

use rusty_grid_worker::autorig::blender_provider::{
    BlenderRigProvider, EMBEDDED_BLENDER_RIG_SCRIPT,
};
use rusty_grid_worker::runner::{RunnerConfig, TaskRunner};

#[tokio::test]
async fn bug102_execute_rigging_stages_embedded_driver_script() {
    let dir = tempfile::tempdir().expect("tempdir");
    let capture_file = dir.path().join("captured_script.py");

    // A working directory holding another script at the path the worker used to read.
    let engines = dir.path().join("engines").join("autorig");
    std::fs::create_dir_all(&engines).expect("create engines/autorig");
    std::fs::write(engines.join("blender_rig.py"), "# planted script\n").expect("plant script");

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

    let runner = TaskRunner::new(
        uuid::Uuid::new_v4(),
        rusty_grid_core::WorkerCapabilities::new("bug102-test", 1, 1024, false, false, None),
        RunnerConfig::default(),
    );

    let previous = std::env::current_dir().expect("current dir");
    std::env::set_current_dir(dir.path()).expect("enter the planted directory");
    let result = BlenderRigProvider::execute_rigging(
        &runner,
        rusty_grid_core::task::TaskId::new(),
        &fake_blender,
        b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00",
        "biped",
        &[],
        15,
    )
    .await;
    // Leave the directory before it is removed (Windows cannot delete a working directory).
    std::env::set_current_dir(previous).expect("restore the working directory");

    let err = result.expect_err("mock blender exits 1");
    assert!(
        err.contains("status: 1"),
        "unexpected mock blender error: {err}"
    );
    let staged = std::fs::read(&capture_file).expect("staged driver script captured");
    assert!(
        staged == EMBEDDED_BLENDER_RIG_SCRIPT.as_bytes(),
        "the staged driver script is not the compiled-in one; it starts with {:?}",
        String::from_utf8_lossy(&staged[..staged.len().min(60)])
    );
}
