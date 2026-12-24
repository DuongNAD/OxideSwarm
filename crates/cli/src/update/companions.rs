//! The other programs of a release archive (`oxideswarm`, `rusty-grid`, `ox-mode`).
//!
//! An install holds all three side by side, and a background service may run `rusty-grid`. An
//! update therefore replaces the ones that stand beside the updated program too, each with its own
//! `<exe>.previous`. It never adds a program that was not there.

use std::path::{Path, PathBuf};

use super::apply::{apply_binary_swap, previous_exe_path, rollback_binary_swap};
use super::extract::{extract_verified_binary, smoke_check_binary};
use super::UpdateError;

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

/// The version that one of our programs prints, or `None` if the file is something else, such as a
/// wrapper script of the user, or does not run.
async fn version_of(exe: &Path) -> Option<String> {
    let line = smoke_check_binary(exe, "").await.ok()?;
    let (program, version) = line.split_once(' ')?;
    (ARCHIVE_PROGRAMS.contains(&program) && !version.contains(char::is_whitespace))
        .then(|| version.to_string())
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
        if version_of(&path).await.is_none() {
            let line = format!("{name} (it does not report an OxideSwarm version)");
            done.kept.push(line);
            continue;
        }
        // The main program is staged as `oxideswarm` in `extract_dir`, so each gets its own folder.
        let dir = extract_dir.join(format!("{name}.d"));
        let result = async {
            std::fs::create_dir(&dir)
                .map_err(|e| UpdateError::General(format!("staging failed: {e}")))?;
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

/// Restores the programs beside `current_exe` whose `<exe>.previous` has the same version as the
/// one of `current_exe`. An older backup, left by an update that did not replace that program, is
/// not used: it would take the program back further than the rest.
pub(super) async fn restore(current_exe: &Path) -> Companions {
    let mut done = Companions::default();
    let is_file = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
    let main_previous = previous_exe_path(current_exe);
    if !is_file(&main_previous) {
        return done; // The rollback of the main program is refused next.
    }
    let target = version_of(&main_previous).await;
    for (name, path) in beside(current_exe) {
        let previous = previous_exe_path(&path);
        if version_of(&path).await == target {
            continue; // Already the version to go back to.
        }
        if !is_file(&previous) || target.is_none() || version_of(&previous).await != target {
            done.kept
                .push(format!("{name} (no backup of the same version)"));
            continue;
        }
        match rollback_binary_swap(&path, true) {
            Ok(_) => done.replaced.push(path),
            Err(e) => done.kept.push(format!("{name} ({e})")),
        }
    }
    done
}

/// A sentence that names the programs beside an up-to-date `current_exe` with another version.
/// An update that ran in `0.5.1` or older leaves them behind.
pub(super) async fn stale_note(current_exe: &Path, version: &str) -> String {
    let mut stale = Vec::new();
    for (name, path) in beside(current_exe) {
        match version_of(&path).await {
            Some(found) if found != version => stale.push(format!("{name} {found}")),
            _ => {}
        }
    }
    if stale.is_empty() {
        return String::new();
    }
    format!(
        " Another version stands beside it: {}. Run the installer again to replace it.",
        stale.join(", ")
    )
}
