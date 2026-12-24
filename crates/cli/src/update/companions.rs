//! The other programs of a release archive (`oxideswarm`, `rusty-grid`, `ox-mode`).
//!
//! An install holds all three side by side, and a background service may run `rusty-grid`. An
//! update therefore replaces the ones that stand beside the updated program too, each with its own
//! `<exe>.previous`. It never adds a program that was not there.

use std::path::{Path, PathBuf};

use super::apply::{apply_binary_swap, previous_exe_path, rollback_binary_swap};
use super::extract::{extract_verified_binary, smoke_check_binary};

const ARCHIVE_PROGRAMS: [&str; 3] = ["oxideswarm", "rusty-grid", "ox-mode"];

/// What happened to the programs beside the updated one.
#[derive(Debug, Default)]
pub(super) struct Companions {
    pub replaced: Vec<PathBuf>,
    /// One line per program that kept its old version, with the reason.
    pub kept: Vec<String>,
}

impl Companions {
    /// Puts back the old programs after the main one could not be replaced.
    pub(super) fn undo(&self) {
        for exe in &self.replaced {
            if let Err(e) = rollback_binary_swap(exe, true) {
                tracing::warn!("could not restore '{}': {e}", exe.display());
            }
        }
    }

    /// Sentences for the end of the report's message.
    pub(super) fn summary(&self, verb: &str) -> String {
        let mut out = String::new();
        if !self.replaced.is_empty() {
            out.push_str(&format!(" Also {verb}: {}.", names(&self.replaced)));
        }
        for line in &self.kept {
            out.push_str(&format!(" Not {verb}: {line}."));
        }
        out
    }
}

fn names(paths: &[PathBuf]) -> String {
    let names: Vec<_> = paths
        .iter()
        .filter_map(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    names.join(", ")
}

/// The programs of the archive that are regular files beside `current_exe`. A link (such as
/// `rusty-grid` pointing to `oxideswarm`) is left alone.
fn beside(current_exe: &Path) -> Vec<(String, PathBuf)> {
    let (Some(parent), Some(own_name)) = (current_exe.parent(), current_exe.file_name()) else {
        return Vec::new();
    };
    ARCHIVE_PROGRAMS
        .iter()
        .map(|name| format!("{name}{}", std::env::consts::EXE_SUFFIX))
        .filter(|name| !own_name.eq_ignore_ascii_case(name))
        .map(|name| (parent.join(&name), name))
        .filter(|(path, _)| std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()))
        .map(|(path, name)| (name, path))
        .collect()
}

/// Replaces the programs beside `current_exe` with those of the verified archive. A program that
/// cannot be replaced keeps its old version and is reported; it does not stop the update.
pub(super) async fn replace(
    current_exe: &Path,
    archive_path: &Path,
    archive_name: &str,
    extract_dir: &Path,
    version: &str,
) -> Companions {
    let mut done = Companions::default();
    for (name, path) in beside(current_exe) {
        // The main program is staged as `oxideswarm` in `extract_dir`, so each gets its own folder.
        let dir = extract_dir.join(format!("{name}.d"));
        let result = async {
            std::fs::create_dir(&dir)
                .map_err(|e| super::UpdateError::General(format!("staging failed: {e}")))?;
            let staged = extract_verified_binary(archive_path, archive_name, &dir, &name)?;
            smoke_check_binary(&staged, version).await?;
            apply_binary_swap(&path, &staged, true)
        }
        .await;
        match result {
            Ok(_) => done.replaced.push(path),
            Err(e) => done.kept.push(format!("{name} ({e})")),
        }
    }
    done
}

/// Restores the programs beside `current_exe` that have a `<exe>.previous`.
pub(super) fn restore(current_exe: &Path) -> Companions {
    let mut done = Companions::default();
    for (name, path) in beside(current_exe) {
        if std::fs::symlink_metadata(previous_exe_path(&path)).is_err() {
            continue;
        }
        match rollback_binary_swap(&path, true) {
            Ok(_) => done.replaced.push(path),
            Err(e) => done.kept.push(format!("{name} ({e})")),
        }
    }
    done
}
