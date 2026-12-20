//! Placing a task's blob inputs into its sandbox and collecting its output files from it
//! (`Task::inputs`, `Task::output_globs`; design record
//! `docs/design/0006-content-addressed-data-plane.md`).
//!
//! Both directions treat the paths as untrusted:
//!
//! * **Inputs.** Every destination is a canonical relative path
//!   ([`rusty_grid_core::blob::validate_blob_path`]), checked again here with the rules of this
//!   platform (Windows device names, trailing dots). Files are created with `create_new`, so an
//!   input never overwrites another one or follows a link placed in the sandbox.
//! * **Outputs.** The walk never follows a symbolic link (a task could point one at the worker's
//!   secrets) and takes regular files only. What the patterns select is capped in count and total
//!   size ([`OutputLimits`]); exceeding a cap fails the task with a message naming the cap, the
//!   size found and the largest file. A pattern without wildcards that matches nothing fails a
//!   task that otherwise succeeded: a declared output that was not produced is an error.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusty_grid_core::blob::{
    join_blob_path, open_regular_file_nofollow, validate_blob_path, BlobFile, InputSource,
    OutputPattern, TaskInput, TreeManifest, MAX_MANIFEST_BYTES,
};

use crate::blob_cache::{BlobCache, CachePin};
use crate::runner::is_reserved_checkpoint_rel;

/// Default cap on the total size of a task's output files: 1 GiB.
pub const DEFAULT_OUTPUT_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
/// Default cap on the number of a task's output files.
pub const DEFAULT_MAX_OUTPUT_FILES: usize = 10_000;
/// Directory entries a collection walk may visit before it gives up.
const MAX_WALK_ENTRIES: usize = 1_000_000;
/// Maximum directory nesting depth below the sandbox root during output collection.
const MAX_WALK_DEPTH: usize = 64;

use rusty_grid_core::fs_safety::is_link_or_reparse;

fn is_dir_entry_link_or_reparse(
    entry: &std::fs::DirEntry,
    file_type: &std::fs::FileType,
) -> Result<bool, std::io::Error> {
    if file_type.is_symlink() {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        let meta = std::fs::symlink_metadata(entry.path())?;
        Ok(is_link_or_reparse(&meta))
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        Ok(false)
    }
}

/// Ensures every parent directory of `rel` inside `root` is a real directory (never a symbolic
/// link or Windows reparse point/junction), creating missing directories one component at a time.
fn ensure_safe_parent_dirs(root: &Path, rel: &str) -> Result<(), String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return Ok(());
    }
    let mut cur = root.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_link_or_reparse(&meta) {
                    return Err(format!(
                        "input '{rel}' traverses a symbolic link or reparse point (refusing to write outside sandbox)"
                    ));
                }
                if !meta.is_dir() {
                    return Err(format!(
                        "input '{rel}' collides with another input or a file the task already has"
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(create_err) => {
                        return Err(format!(
                            "input '{rel}': cannot create its directory: {create_err}"
                        ));
                    }
                }
                let meta = std::fs::symlink_metadata(&cur).map_err(|meta_err| {
                    format!("input '{rel}': cannot verify its directory: {meta_err}")
                })?;
                if is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(format!(
                        "input '{rel}' traverses a symbolic link or non-directory component"
                    ));
                }
            }
            Err(e) => {
                return Err(format!("input '{rel}': cannot inspect its directory: {e}"));
            }
        }
    }
    Ok(())
}

/// Caps on what output patterns may bring back from one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimits {
    pub max_bytes: u64,
    pub max_files: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_OUTPUT_LIMIT_BYTES,
            max_files: DEFAULT_MAX_OUTPUT_FILES,
        }
    }
}

/// The absolute path of the sandbox-relative `rel`, after checking it with this platform's
/// rules.
fn sandbox_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    validate_blob_path(rel)?;
    #[cfg(windows)]
    crate::sandbox::normalize_relative_path_str(rel).map_err(|e| e.to_string())?;
    let mut path = root.to_path_buf();
    path.extend(rel.split('/'));
    Ok(path)
}

/// Normalizes trailing separators and trailing `.` components before calling `symlink_metadata`,
/// preventing OS path lookup from silently following a symlink or Windows NTFS junction when the
/// caller passes `dir/` or `dir/.` (`BUG-126`).
fn normalize_root_for_symlink_metadata(path: &Path) -> PathBuf {
    let mut comps: Vec<std::path::Component<'_>> = path.components().collect();
    while comps.len() > 1 {
        let is_trailing_dot = matches!(comps.last(), Some(std::path::Component::CurDir))
            || matches!(
                comps.last(),
                Some(std::path::Component::Normal(s)) if *s == "."
            );
        if is_trailing_dot {
            comps.pop();
        } else {
            break;
        }
    }
    comps.into_iter().collect()
}

/// Validates that `root` itself is a real directory (never a symbolic link, Windows reparse
/// point/junction, or non-directory) before staging inputs or collecting outputs (`BUG-126`).
fn validate_real_sandbox_root(root: &Path) -> Result<PathBuf, String> {
    let probe = normalize_root_for_symlink_metadata(root);
    let meta = std::fs::symlink_metadata(&probe)
        .map_err(|e| format!("cannot read the task sandbox: {e}"))?;
    if is_link_or_reparse(&meta) {
        return Err(format!(
            "task sandbox '{}' is a symbolic link or reparse point (refusing to traverse outside sandbox)",
            probe.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "task sandbox '{}' is not a directory",
            probe.display()
        ));
    }
    Ok(probe)
}

/// Places every input of a task into the sandbox at `root`. All blobs must already be in
/// `cache` (the worker fetches them before the run). Returns the number of files placed.
pub fn materialize_inputs(
    root: &Path,
    inputs: &[TaskInput],
    cache: &BlobCache,
) -> Result<usize, String> {
    let root = validate_real_sandbox_root(root)?;
    let mut placed = 0;
    for input in inputs {
        match &input.source {
            InputSource::File { id, executable, .. } => {
                place(&root, &input.path, id, *executable, cache)?;
                placed += 1;
            }
            InputSource::Tree { manifest, .. } => {
                if input.path != rusty_grid_core::blob::SANDBOX_ROOT
                    && is_reserved_checkpoint_rel(&input.path)
                {
                    return Err(format!(
                        "input '{}' targets the reserved checkpoint directory",
                        input.path
                    ));
                }
                let bytes = cache
                    .read_verified(manifest, MAX_MANIFEST_BYTES)
                    .map_err(|e| format!("input '{}': directory manifest: {e}", input.path))?;
                let tree = TreeManifest::decode(&bytes)
                    .map_err(|e| format!("input '{}': {e}", input.path))?;
                for file in tree.files() {
                    let rel = join_blob_path(&input.path, &file.path);
                    place(&root, &rel, &file.id, file.executable, cache)?;
                    placed += 1;
                }
            }
        }
    }
    Ok(placed)
}

fn place(
    root: &Path,
    rel: &str,
    id: &rusty_grid_core::blob::BlobId,
    executable: bool,
    cache: &BlobCache,
) -> Result<(), String> {
    if is_reserved_checkpoint_rel(rel) {
        return Err(format!(
            "input '{rel}' targets the reserved checkpoint directory"
        ));
    }
    let dest = sandbox_path(root, rel).map_err(|e| format!("input '{rel}': {e}"))?;
    ensure_safe_parent_dirs(root, rel)?;
    if let Ok(meta) = std::fs::symlink_metadata(&dest) {
        if is_link_or_reparse(&meta) {
            return Err(format!(
                "input '{rel}' targets a symbolic link or reparse point"
            ));
        }
    }
    cache.materialize(id, &dest, executable).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!("input '{rel}' collides with another input or a file the task already has")
        } else {
            format!("input '{rel}': {e}")
        }
    })
}

/// A file a pattern selected.
struct Found {
    path: PathBuf,
    size: u64,
}

/// Collects the files the `patterns` select in the sandbox at `root` into `cache` and describes
/// them as blobs, sorted by path. `process_failed` relaxes one rule: a failed task may well not
/// have produced a declared output, and that is not worth a second error.
pub fn collect_outputs(
    root: &Path,
    patterns: &[String],
    cache: &BlobCache,
    limits: OutputLimits,
    process_failed: bool,
) -> Result<Vec<BlobFile>, String> {
    collect_outputs_inner(root, patterns, cache, limits, process_failed, true, None)
}

/// Like [`collect_outputs`], and pins each file in `cache` at the moment it enters the cache so
/// a concurrent [`BlobCache::evict_to_fit`] cannot evict it before its upload finishes. If
/// collection fails partway through, the partial pin is dropped before returning.
pub fn collect_outputs_pinned(
    root: &Path,
    patterns: &[String],
    cache: &Arc<BlobCache>,
    limits: OutputLimits,
    process_failed: bool,
) -> Result<(Vec<BlobFile>, CachePin), String> {
    collect_outputs_from_dir_pinned(root, patterns, cache, limits, process_failed, true)
}

/// Like [`collect_outputs_pinned`], with `allow_move` controlling whether `cache` may move files
/// out of `root` (pass `false` for persistent workspace trees so outputs remain in place).
pub fn collect_outputs_from_dir_pinned(
    root: &Path,
    patterns: &[String],
    cache: &Arc<BlobCache>,
    limits: OutputLimits,
    process_failed: bool,
    allow_move: bool,
) -> Result<(Vec<BlobFile>, CachePin), String> {
    let mut pin = cache.pin(std::iter::empty());
    let outputs = collect_outputs_inner(
        root,
        patterns,
        cache,
        limits,
        process_failed,
        allow_move,
        Some(&mut pin),
    )?;
    Ok((outputs, pin))
}

fn collect_outputs_inner(
    root: &Path,
    patterns: &[String],
    cache: &BlobCache,
    limits: OutputLimits,
    process_failed: bool,
    allow_move: bool,
    pin: Option<&mut CachePin>,
) -> Result<Vec<BlobFile>, String> {
    let patterns = patterns
        .iter()
        .map(|p| OutputPattern::parse(p))
        .collect::<Result<Vec<_>, _>>()?;
    let root = validate_real_sandbox_root(root)?
        .canonicalize()
        .map_err(|e| format!("cannot read the task sandbox: {e}"))?;

    let mut found: BTreeMap<String, Found> = BTreeMap::new();
    let mut not_produced = Vec::new();
    let mut visited = 0usize;
    'patterns: for pattern in &patterns {
        let prefix = pattern.literal_prefix();
        if is_reserved_checkpoint_rel(&prefix) {
            if pattern.is_literal() {
                return Err(format!(
                    "output '{}' targets the reserved checkpoint directory",
                    pattern.as_str()
                ));
            }
            continue 'patterns;
        }
        let start = if prefix.is_empty() {
            root.clone()
        } else {
            match sandbox_path(&root, &prefix) {
                Ok(path) => path,
                Err(e) => return Err(format!("output '{}': {e}", pattern.as_str())),
            }
        };
        if !prefix.is_empty() {
            let parts: Vec<&str> = prefix.split('/').collect();
            let mut ancestor = root.clone();
            for part in &parts[..parts.len() - 1] {
                ancestor.push(part);
                if let Ok(meta) = std::fs::symlink_metadata(&ancestor) {
                    if is_link_or_reparse(&meta) {
                        if pattern.is_literal() {
                            return Err(format!(
                                "output '{}' traverses a symbolic link (symbolic links are never returned)",
                                pattern.as_str()
                            ));
                        }
                        continue 'patterns;
                    }
                }
            }
        }
        let meta = match std::fs::symlink_metadata(&start) {
            Ok(meta) => meta,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                if pattern.is_literal() {
                    not_produced.push(pattern.as_str().to_string());
                }
                continue;
            }
            Err(e) => {
                return Err(format!("cannot read output '{}': {e}", pattern.as_str()));
            }
        };
        if is_link_or_reparse(&meta) {
            if pattern.is_literal() {
                return Err(format!(
                    "output '{}' is not a regular file or directory (symbolic links are never returned)",
                    pattern.as_str()
                ));
            }
            continue;
        }
        if meta.is_file() {
            if pattern.selects(&prefix) {
                found.entry(prefix.clone()).or_insert(Found {
                    path: start,
                    size: meta.len(),
                });
            }
        } else if meta.is_dir() {
            walk(&start, &prefix, pattern, &mut found, &mut visited)?;
        } else if pattern.is_literal() {
            return Err(format!(
                "output '{}' is not a regular file or directory (symbolic links are never returned)",
                pattern.as_str()
            ));
        }
    }

    if !not_produced.is_empty() && !process_failed {
        return Err(format!(
            "the task did not produce {} (declared with --output; use a wildcard pattern for optional outputs).{}",
            not_produced
                .iter()
                .map(|p| format!("'{p}'"))
                .collect::<Vec<_>>()
                .join(", "),
            describe_sandbox_root(&root)
        ));
    }

    insert_found_outputs(found, cache, limits, allow_move, pin)
}

/// Most entries of the sandbox root read, and most names shown, by [`describe_sandbox_root`].
const MAX_ROOT_ENTRIES_READ: usize = 1000;
const MAX_ROOT_NAMES_SHOWN: usize = 20;
const MAX_ROOT_NAME_CHARS: usize = 48;

/// Says what the top level of the sandbox holds, for the error of a declared output that is not
/// there. A missing output has several causes that look the same from outside (the script wrote
/// nothing, wrote it under another name or in another directory, or something took the file
/// away before it was collected, for example an earlier collection that moved it into the blob
/// cache); the entries tell them apart. Names only, relative to the sandbox root: no host path
/// leaves the worker.
fn describe_sandbox_root(root: &Path) -> String {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => return format!(" The sandbox root could not be listed: {e}."),
    };
    let mut labels = Vec::new();
    let mut read = 0usize;
    let mut capped = false;
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(is_reserved_checkpoint_rel)
        {
            continue;
        }
        if read == MAX_ROOT_ENTRIES_READ {
            capped = true;
            break;
        }
        read += 1;
        let mut name: String = entry
            .file_name()
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_control() { '?' } else { c })
            .take(MAX_ROOT_NAME_CHARS)
            .collect();
        match std::fs::symlink_metadata(entry.path()) {
            Ok(m) if is_link_or_reparse(&m) => name.push_str(" (symbolic link)"),
            Ok(m) if m.is_dir() => name.push('/'),
            Ok(m) => {
                name.push_str(&format!(" ({} B)", m.len()));
            }
            Err(_) => {}
        }
        labels.push(name);
    }
    if read == 0 {
        return " The sandbox root is empty.".to_string();
    }
    labels.sort();
    let more = if labels.len() > MAX_ROOT_NAMES_SHOWN {
        ", ..."
    } else {
        ""
    };
    labels.truncate(MAX_ROOT_NAMES_SHOWN);
    format!(
        " The sandbox root holds {}{} {}: {}{}.",
        if capped { "at least " } else { "" },
        read,
        if read == 1 { "entry" } else { "entries" },
        labels.join(", "),
        more
    )
}

fn check_output_limits(
    found: &BTreeMap<String, Found>,
    limits: OutputLimits,
) -> Result<(), String> {
    let total: u64 = found
        .values()
        .map(|f| f.size)
        .fold(0u64, u64::saturating_add);
    if found.len() > limits.max_files || total > limits.max_bytes {
        let (largest_path, largest) = found
            .iter()
            .max_by_key(|(_, f)| f.size)
            .map(|(p, f)| (p.as_str(), f.size))
            .unwrap_or(("", 0));
        return Err(format!(
            "the output patterns select {} files, {} in total (largest: '{largest_path}', {}); \
             this worker returns at most {} files and {} per task: narrow the patterns or raise \
             `worker --output-limit-mb`",
            found.len(),
            human_bytes(total),
            human_bytes(largest),
            limits.max_files,
            human_bytes(limits.max_bytes)
        ));
    }
    Ok(())
}

fn format_output_error(rel: &str, err: std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::InvalidInput {
        format!(
            "output '{rel}' is not a regular file or directory (symbolic links are never returned): {err}"
        )
    } else {
        format!("output '{rel}': {err}")
    }
}

fn insert_found_outputs(
    mut found: BTreeMap<String, Found>,
    cache: &BlobCache,
    limits: OutputLimits,
    allow_move: bool,
    mut pin: Option<&mut CachePin>,
) -> Result<Vec<BlobFile>, String> {
    check_output_limits(&found, limits)?;

    let mut outputs = Vec::with_capacity(found.len());
    let paths: Vec<String> = found.keys().cloned().collect();
    for rel in paths {
        let path = found[&rel].path.clone();
        let (file, meta) =
            open_regular_file_nofollow(&path).map_err(|e| format_output_error(&rel, e))?;
        let descriptor_size = meta.len();
        found.get_mut(&rel).expect("key from found").size = descriptor_size;
        check_output_limits(&found, limits)?;
        let executable = is_executable(&meta);
        let (id, size) = cache
            .insert_open_file(&path, file, &meta, allow_move, pin.as_deref_mut())
            .map_err(|e| format_output_error(&rel, e))?;
        if size != descriptor_size {
            found.get_mut(&rel).expect("key from found").size = size;
            check_output_limits(&found, limits)?;
        }
        outputs.push(BlobFile {
            path: rel,
            id,
            size,
            executable,
        });
    }
    Ok(outputs)
}

/// Adds the regular files below `dir` (sandbox path `rel_dir`) that `pattern` selects.
fn walk(
    dir: &Path,
    rel_dir: &str,
    pattern: &OutputPattern,
    found: &mut BTreeMap<String, Found>,
    visited: &mut usize,
) -> Result<(), String> {
    let mut stack = vec![(dir.to_path_buf(), rel_dir.to_string(), true, 0usize)];
    while let Some((dir, rel_dir, dir_utf8, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| format!("cannot read output directory '{rel_dir}': {e}"))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("cannot read output directory '{rel_dir}': {e}"))?;
            *visited += 1;
            if *visited > MAX_WALK_ENTRIES {
                return Err(format!(
                    "the task sandbox has more than {MAX_WALK_ENTRIES} entries below the output patterns; narrow them"
                ));
            }
            let file_type = entry
                .file_type()
                .map_err(|e| format!("cannot read output '{}': {e}", entry.path().display()))?;
            if is_dir_entry_link_or_reparse(&entry, &file_type)
                .map_err(|e| format!("cannot inspect output '{}': {e}", entry.path().display()))?
            {
                continue;
            }
            let file_name = entry.file_name();
            let name_utf8 = file_name.to_str().is_some();
            let lossy_name = file_name.to_string_lossy();
            let rel = if rel_dir.is_empty() {
                lossy_name.into_owned()
            } else {
                format!("{rel_dir}/{lossy_name}")
            };
            let entry_utf8 = dir_utf8 && name_utf8;
            if is_reserved_checkpoint_rel(&rel) {
                continue;
            }
            if file_type.is_dir() {
                if depth >= MAX_WALK_DEPTH {
                    return Err(format!(
                        "output directory '{rel}' exceeds maximum nesting depth of {MAX_WALK_DEPTH}"
                    ));
                }
                stack.push((entry.path(), rel, entry_utf8, depth + 1));
            } else if file_type.is_file() && pattern.selects(&rel) {
                check_selected_entry_path(&rel, entry_utf8)?;
                let size = entry
                    .metadata()
                    .map_err(|e| format!("cannot read output '{rel}': {e}"))?
                    .len();
                found.entry(rel).or_insert(Found {
                    path: entry.path(),
                    size,
                });
            }
        }
    }
    Ok(())
}

fn check_selected_entry_path(rel: &str, entry_utf8: bool) -> Result<(), String> {
    if !entry_utf8 {
        return Err(format!("output '{rel}' has a name that is not valid UTF-8"));
    }
    validate_blob_path(rel).map_err(|e| format!("output '{rel}': {e}"))
}

fn is_executable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// `1.5 MiB`-style sizes for messages.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in UNITS {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    format!("{value:.1} {unit}")
}

// LV-4: cfg(unix) libc::mkfifo fixture in staging tests (production staging.rs stays denied).
#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use rusty_grid_core::blob::{BlobId, SANDBOX_ROOT};
    use std::sync::Arc;

    fn setup() -> (tempfile::TempDir, PathBuf, Arc<BlobCache>) {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = dir.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let cache = BlobCache::open(&dir.path().join("cache"), 1 << 30).unwrap();
        (dir, sandbox, cache)
    }

    fn cache_blob(cache: &BlobCache, dir: &Path, data: &[u8]) -> BlobId {
        let src = dir.join(format!("src-{}", BlobId::of(data).short()));
        std::fs::write(&src, data).unwrap();
        cache.insert_file(&src, true).unwrap().0
    }

    fn write(root: &Path, rel: &str, data: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    #[test]
    fn files_and_trees_are_placed_where_the_task_says() {
        let (dir, sandbox, cache) = setup();
        let main = cache_blob(&cache, dir.path(), b"fn main() {}");
        let readme = cache_blob(&cache, dir.path(), b"# readme");
        let tree = TreeManifest::new(vec![
            BlobFile {
                path: "src/main.rs".into(),
                id: main,
                size: 12,
                executable: false,
            },
            BlobFile {
                path: "README.md".into(),
                id: readme,
                size: 8,
                executable: false,
            },
        ])
        .unwrap();
        let encoded = tree.encode();
        let manifest = cache_blob(&cache, dir.path(), &encoded);
        let inputs = vec![
            TaskInput::tree("proj", manifest, encoded.len() as u64),
            TaskInput::tree(SANDBOX_ROOT, manifest, encoded.len() as u64),
            TaskInput::file("bin/run.sh", readme, 8, true),
        ];
        assert_eq!(materialize_inputs(&sandbox, &inputs, &cache).unwrap(), 5);
        assert_eq!(
            std::fs::read(sandbox.join("proj/src/main.rs")).unwrap(),
            b"fn main() {}"
        );
        assert_eq!(
            std::fs::read(sandbox.join("src/main.rs")).unwrap(),
            b"fn main() {}"
        );
        assert_eq!(
            std::fs::read(sandbox.join("bin/run.sh")).unwrap(),
            b"# readme"
        );
    }

    #[test]
    fn inputs_never_overwrite_each_other_or_escape() {
        let (dir, sandbox, cache) = setup();
        let id = cache_blob(&cache, dir.path(), b"x");
        let clash = vec![
            TaskInput::file("a.txt", id, 1, false),
            TaskInput::file("a.txt", id, 1, false),
        ];
        assert!(materialize_inputs(&sandbox, &clash, &cache)
            .unwrap_err()
            .contains("collides"));
        let escape = vec![TaskInput::file("sub/../../a.txt", id, 1, false)];
        assert!(materialize_inputs(&sandbox, &escape, &cache).is_err());
        assert!(!dir.path().join("a.txt").exists());
        let twice = vec![
            TaskInput::file("b.txt", id, 1, false),
            TaskInput::tree(SANDBOX_ROOT, id, 1),
        ];
        // The second input names a blob that is not a manifest.
        assert!(materialize_inputs(&sandbox, &twice, &cache)
            .unwrap_err()
            .contains("manifest"));
        let missing = vec![TaskInput::file("c.txt", BlobId::of(b"absent"), 6, false)];
        assert!(materialize_inputs(&sandbox, &missing, &cache)
            .unwrap_err()
            .contains("not in the worker's blob cache"));
    }

    #[test]
    fn patterns_collect_files_and_directories_into_the_cache() {
        let (_dir, sandbox, cache) = setup();
        write(&sandbox, "out/report.txt", b"report");
        write(&sandbox, "out/deep/data.bin", b"\x00\x01");
        write(&sandbox, "logs/a.log", b"log a");
        write(&sandbox, "logs/a.txt", b"not selected");
        write(&sandbox, "input.txt", b"not selected either");
        let patterns = vec!["out".to_string(), "logs/*.log".to_string()];
        let outputs =
            collect_outputs(&sandbox, &patterns, &cache, OutputLimits::default(), false).unwrap();
        let paths: Vec<&str> = outputs.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(paths, ["logs/a.log", "out/deep/data.bin", "out/report.txt"]);
        let report = &outputs[2];
        assert_eq!(report.id, BlobId::of(b"report"));
        assert_eq!(report.size, 6);
        assert_eq!(
            cache.read_verified(&report.id, 100).unwrap(),
            b"report",
            "outputs are kept in the cache for upload"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_never_followed_out_of_the_sandbox() {
        let (dir, sandbox, cache) = setup();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"cluster secret").unwrap();
        std::os::unix::fs::symlink(&secret, sandbox.join("leak.txt")).unwrap();
        std::fs::create_dir_all(sandbox.join("out")).unwrap();
        std::os::unix::fs::symlink(dir.path(), sandbox.join("out/escape")).unwrap();
        write(&sandbox, "out/real.txt", b"real");

        let outputs = collect_outputs(
            &sandbox,
            &["out".to_string(), "*.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap();
        let paths: Vec<&str> = outputs.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(paths, ["out/real.txt"]);

        let err = collect_outputs(
            &sandbox,
            &["leak.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(err.contains("symbolic links"), "{err}");
    }

    #[test]
    fn symbolic_link_in_parent_directory_of_output_pattern_is_never_followed() {
        let (dir, sandbox, cache) = setup();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(outside.join("important.txt"), b"do not steal").unwrap();
        std::fs::write(outside.join("sub/other.txt"), b"also outside").unwrap();
        write(&sandbox, "inside.txt", b"inside");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, sandbox.join("link")).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, sandbox.join("link")).is_ok();
        if !linked {
            eprintln!("skipping: host refused to create a directory symlink");
            return;
        }

        // Literal pattern through a symlinked parent directory fails and names the pattern.
        let err = collect_outputs(
            &sandbox,
            &["link/important.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(err.contains("link/important.txt"), "{err}");
        assert!(err.contains("symbolic link"), "{err}");
        assert_eq!(
            std::fs::read(outside.join("important.txt")).unwrap(),
            b"do not steal",
            "outside file must remain untouched"
        );

        // Wildcard pattern with a symlinked directory in its literal prefix selects nothing,
        // while '**/*.txt' still returns files inside the sandbox and nothing from outside.
        let outputs = collect_outputs(
            &sandbox,
            &["link/sub/*.txt".to_string(), "**/*.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap();
        let paths: Vec<&str> = outputs.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(paths, ["inside.txt"]);
        assert_eq!(
            std::fs::read(outside.join("sub/other.txt")).unwrap(),
            b"also outside",
            "outside subfile must remain untouched"
        );
    }

    #[test]
    fn exceeding_the_caps_is_a_clear_error() {
        let (_dir, sandbox, cache) = setup();
        write(&sandbox, "big/one.bin", &[0u8; 3000]);
        write(&sandbox, "big/two.bin", &[1u8; 500]);
        let limits = OutputLimits {
            max_bytes: 2048,
            max_files: 10,
        };
        let err =
            collect_outputs(&sandbox, &["big".to_string()], &cache, limits, false).unwrap_err();
        assert!(err.contains("2 files"), "{err}");
        assert!(err.contains("big/one.bin"), "names the largest file: {err}");
        assert!(
            err.contains("--output-limit-mb"),
            "says how to fix it: {err}"
        );

        let few = OutputLimits {
            max_bytes: 1 << 30,
            max_files: 1,
        };
        assert!(collect_outputs(&sandbox, &["big".to_string()], &cache, few, false).is_err());
    }

    #[test]
    fn a_missing_literal_output_fails_only_a_successful_task() {
        let (_dir, sandbox, cache) = setup();
        let patterns = vec!["result.json".to_string(), "maybe/*.txt".to_string()];
        let err = collect_outputs(&sandbox, &patterns, &cache, OutputLimits::default(), false)
            .unwrap_err();
        assert!(err.contains("'result.json'"), "{err}");
        assert!(
            !err.contains("maybe"),
            "a wildcard may match nothing: {err}"
        );
        let outputs =
            collect_outputs(&sandbox, &patterns, &cache, OutputLimits::default(), true).unwrap();
        assert!(outputs.is_empty());

        // A pattern whose literal prefix passes through a regular file (`a/b/*.txt` where `a`
        // is a regular file) produces `NotADirectory` on `symlink_metadata(&start)`: a glob
        // must skip it just like `NotFound`, while a literal pattern reports "did not produce".
        write(&sandbox, "a", b"regular file");
        let glob_below_file = collect_outputs(
            &sandbox,
            &["a/b/*.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .expect("a glob below a regular file must not fail a successful task");
        assert!(glob_below_file.is_empty());

        let literal_err = collect_outputs(
            &sandbox,
            &["a/b/c.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(
            literal_err.contains("did not produce 'a/b/c.txt'"),
            "{literal_err}"
        );
        assert!(collect_outputs(
            &sandbox,
            &["a/b/c.txt".to_string()],
            &cache,
            OutputLimits::default(),
            true,
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn a_missing_literal_output_says_what_the_sandbox_holds() {
        let (dir, sandbox, cache) = setup();
        let wanted = vec!["out.txt".to_string()];

        // An empty sandbox is said to be empty.
        let err =
            collect_outputs(&sandbox, &wanted, &cache, OutputLimits::default(), false).unwrap_err();
        assert!(err.contains("did not produce 'out.txt'"), "{err}");
        assert!(err.contains("The sandbox root is empty."), "{err}");

        // The wanted name under another name and in a sub-directory both show, at the top level
        // only, sorted, with sizes of files and a slash after directories.
        write(&sandbox, "out.txt.tmp", b"12345");
        write(&sandbox, "sub/out.txt", b"nested");
        let err =
            collect_outputs(&sandbox, &wanted, &cache, OutputLimits::default(), false).unwrap_err();
        assert!(err.contains("did not produce 'out.txt'"), "{err}");
        assert!(
            err.contains("The sandbox root holds 2 entries: out.txt.tmp (5 B), sub/."),
            "{err}"
        );
        assert!(
            !err.contains(&*dir.path().to_string_lossy()),
            "no host path may leave the worker: {err}"
        );

        // A task that failed is still not charged a second error, and nothing is listed.
        assert!(
            collect_outputs(&sandbox, &wanted, &cache, OutputLimits::default(), true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_sandbox_listing_is_bounded_and_sorted() {
        let (_dir, sandbox, _cache) = setup();
        for i in 0..25 {
            write(&sandbox, &format!("f{i:02}"), b"");
        }
        let listing = describe_sandbox_root(&sandbox);
        assert!(
            listing.contains("holds 25 entries: f00 (0 B), f01 (0 B)"),
            "{listing}"
        );
        assert!(listing.contains("f19 (0 B), ..."), "{listing}");
        assert!(
            !listing.contains("f20"),
            "only 20 names are shown: {listing}"
        );
        assert!(listing.ends_with("."), "{listing}");

        let single = tempfile::tempdir().unwrap();
        write(single.path(), "only", b"abc");
        assert_eq!(
            describe_sandbox_root(single.path()),
            " The sandbox root holds 1 entry: only (3 B)."
        );

        let long = tempfile::tempdir().unwrap();
        write(long.path(), &"n".repeat(MAX_ROOT_NAME_CHARS + 30), b"");
        let listing = describe_sandbox_root(long.path());
        assert!(
            listing.contains(&format!("{} (0 B)", "n".repeat(MAX_ROOT_NAME_CHARS))),
            "names are cut at {MAX_ROOT_NAME_CHARS} characters: {listing}"
        );
        assert!(
            !listing.contains(&"n".repeat(MAX_ROOT_NAME_CHARS + 1)),
            "{listing}"
        );
    }

    #[test]
    fn an_unlistable_sandbox_root_is_said_so() {
        let missing = tempfile::tempdir().unwrap().path().join("gone");
        assert!(
            describe_sandbox_root(&missing).starts_with(" The sandbox root could not be listed: ")
        );
    }

    #[cfg(unix)]
    #[test]
    fn control_characters_in_names_cannot_break_the_error_text() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a\nb\tc", b"");
        assert_eq!(
            describe_sandbox_root(dir.path()),
            " The sandbox root holds 1 entry: a?b?c (0 B)."
        );
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[cfg(unix)]
    #[test]
    fn walk_fails_on_selected_invalid_blob_path_non_utf8_name_or_unreadable_directory() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let (_dir, sandbox, cache) = setup();
        std::fs::create_dir_all(sandbox.join("out")).unwrap();

        // 1. A file with ':' in its name is not a valid blob path; if selected, it must fail.
        write(&sandbox, "out/bad:colon.txt", b"colon");
        let err = collect_outputs(
            &sandbox,
            &["out/*.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(err.contains("bad:colon.txt"), "{err}");
        std::fs::remove_file(sandbox.join("out/bad:colon.txt")).unwrap();

        // 2. A file with a non-UTF-8 name selected by the pattern must fail (APFS refuses
        //    creating non-UTF-8 filenames with EILSEQ, so test on disk when the filesystem
        //    permits it and always verify `check_selected_entry_path`).
        let non_utf8_os = OsStr::from_bytes(b"bad-\xff.txt");
        assert!(check_selected_entry_path(
            &format!("out/{}", non_utf8_os.to_string_lossy()),
            false
        )
        .unwrap_err()
        .contains("UTF-8"));
        let non_utf8 = sandbox.join("out").join(non_utf8_os);
        if std::fs::write(&non_utf8, b"bytes").is_ok() {
            let err = collect_outputs(
                &sandbox,
                &["out/*.txt".to_string()],
                &cache,
                OutputLimits::default(),
                false,
            )
            .unwrap_err();
            assert!(err.contains("UTF-8"), "{err}");
            let _ = std::fs::remove_file(&non_utf8);
        }

        // 3. A real stat error at `&start` (e.g. an unreadable ancestor directory `locked_parent`
        //    for pattern `locked_parent/sub/*.txt`) must fail collection (catches M3b).
        let locked_parent = sandbox.join("locked_parent");
        std::fs::create_dir_all(locked_parent.join("sub")).unwrap();
        std::fs::write(locked_parent.join("sub/file.txt"), b"secret").unwrap();
        std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        let start_res = collect_outputs(
            &sandbox,
            &["locked_parent/sub/*.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        );
        std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start_err =
            start_res.expect_err("unreadable ancestor at start path must fail collection");
        assert!(
            start_err.contains("cannot read output 'locked_parent/sub/*.txt'"),
            "{start_err}"
        );

        // 4. A directory with read permission (`0o400`) but no search/execute permission (`+x`)
        //    lets `read_dir` and `entry.file_type()` succeed on Unix while `entry.metadata()`
        //    fails with `PermissionDenied`; `walk` and `collect_outputs` must fail (catches M3d).
        let no_search = sandbox.join("out/no_search");
        std::fs::create_dir_all(&no_search).unwrap();
        std::fs::write(no_search.join("file.txt"), b"secret").unwrap();
        std::fs::set_permissions(&no_search, std::fs::Permissions::from_mode(0o400)).unwrap();
        let meta_res = collect_outputs(
            &sandbox,
            &["out/**".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        );
        std::fs::set_permissions(&no_search, std::fs::Permissions::from_mode(0o755)).unwrap();
        let meta_err =
            meta_res.expect_err("metadata failure on a selected file must fail collection");
        assert!(
            meta_err.contains("cannot read output 'out/no_search/file.txt'"),
            "{meta_err}"
        );
        std::fs::remove_dir_all(&no_search).unwrap();

        // 5. An unreadable directory (`0o000`) below a pattern must fail at `read_dir`.
        let locked = sandbox.join("out/locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file.txt"), b"secret").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let res = collect_outputs(
            &sandbox,
            &["out/**".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = res.expect_err("unreadable directory must fail output collection");
        assert!(
            err.contains("cannot read output directory 'out/locked'"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn swapping_selected_output_for_symlink_after_walk_is_refused() {
        let (dir, sandbox, cache) = setup();
        let secret = dir.path().join("outside-secret.txt");
        let secret_bytes = b"worker-only secret outside sandbox";
        std::fs::write(&secret, secret_bytes).unwrap();

        write(&sandbox, "out/result.txt", b"initial output");
        let target_path = sandbox.join("out/result.txt");
        let mut found = BTreeMap::new();
        found.insert(
            "out/result.txt".to_string(),
            Found {
                path: target_path.clone(),
                size: 14,
            },
        );

        // Simulate a surviving process replacing the selected output with a symlink after the walk
        // and before insertion into the blob cache.
        std::fs::remove_file(&target_path).unwrap();
        std::os::unix::fs::symlink(&secret, &target_path).unwrap();

        let err =
            insert_found_outputs(found, &cache, OutputLimits::default(), true, None).unwrap_err();
        assert!(err.contains("out/result.txt"), "{err}");
        assert!(err.contains("symbolic link"), "{err}");
        assert!(
            !cache.contains(&BlobId::of(secret_bytes)),
            "symlink target bytes must never enter the cache"
        );
        assert_eq!(cache.usage(), (0, 0));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_output_does_not_block_and_is_refused() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let (_dir, sandbox, cache) = setup();
        let fifo = sandbox.join("pipe.out");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_c` is a valid NUL-terminated path in a private tempdir.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);

        // 1. Literal output pattern naming a FIFO is refused during the walk.
        let walk_err = collect_outputs(
            &sandbox,
            &["pipe.out".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(walk_err.contains("pipe.out"), "{walk_err}");
        assert!(walk_err.contains("not a regular file"), "{walk_err}");

        // 2. A selected output replaced by a FIFO after the walk and before insertion is opened
        //    with O_NONBLOCK (never blocks) and refused.
        let mut found = BTreeMap::new();
        found.insert(
            "pipe.out".to_string(),
            Found {
                path: fifo,
                size: 0,
            },
        );
        let insert_err =
            insert_found_outputs(found, &cache, OutputLimits::default(), true, None).unwrap_err();
        assert!(insert_err.contains("pipe.out"), "{insert_err}");
        assert!(insert_err.contains("not a regular file"), "{insert_err}");
        assert_eq!(cache.usage(), (0, 0));
    }

    #[cfg(windows)]
    #[test]
    fn insert_found_outputs_refuses_ntfs_junction() {
        let (dir, sandbox, cache) = setup();
        let target_dir = dir.path().join("outside-target");
        std::fs::create_dir_all(&target_dir).unwrap();
        let secret_bytes = b"worker-only secret outside sandbox";
        std::fs::write(target_dir.join("secret.txt"), secret_bytes).unwrap();

        std::fs::create_dir_all(sandbox.join("out")).unwrap();
        let link = sandbox.join("out").join("result");
        let mklink = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target_dir)
            .output();
        match mklink {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                eprintln!(
                    "skipping test because mklink /J failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                return;
            }
            Err(e) => {
                eprintln!("skipping test because cmd /C mklink /J could not run: {e}");
                return;
            }
        }

        let mut found = BTreeMap::new();
        found.insert(
            "out/result".to_string(),
            Found {
                path: link,
                size: 14,
            },
        );
        let err =
            insert_found_outputs(found, &cache, OutputLimits::default(), true, None).unwrap_err();
        assert!(err.contains("out/result"), "{err}");
        assert!(err.contains("symbolic link"), "{err}");
        assert!(!cache.contains(&BlobId::of(secret_bytes)));
        assert_eq!(cache.usage(), (0, 0));
    }

    #[test]
    fn hard_linked_outputs_and_descriptor_size_limits_work() {
        let (_dir, sandbox, cache) = setup();
        write(&sandbox, "out/normal.bin", b"normal");
        write(&sandbox, "out/shared.bin", b"shared");
        #[cfg(any(unix, windows))]
        std::fs::hard_link(sandbox.join("out/shared.bin"), sandbox.join("kept.bin")).unwrap();

        let outputs = collect_outputs(
            &sandbox,
            &["out/**".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap();
        let paths: Vec<&str> = outputs.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(paths, ["out/normal.bin", "out/shared.bin"]);
        assert_eq!(outputs[0].id, BlobId::of(b"normal"));
        assert_eq!(outputs[1].id, BlobId::of(b"shared"));
        #[cfg(any(unix, windows))]
        assert_eq!(
            std::fs::read(sandbox.join("kept.bin")).unwrap(),
            b"shared",
            "hard-linked output is copied into the cache without stealing the other link"
        );

        // Output size limits are checked against the open descriptor's size even if the file grew
        // after the directory walk recorded a smaller `Found.size`.
        let grown = sandbox.join("out/grown.bin");
        std::fs::write(&grown, vec![7u8; 4096]).unwrap();
        let mut found = BTreeMap::new();
        found.insert(
            "out/grown.bin".to_string(),
            Found {
                path: grown,
                size: 16,
            },
        );
        let err = insert_found_outputs(
            found,
            &cache,
            OutputLimits {
                max_bytes: 1024,
                max_files: 10,
            },
            true,
            None,
        )
        .unwrap_err();
        assert!(err.contains("out/grown.bin"), "{err}");
        assert!(err.contains("--output-limit-mb"), "{err}");
        assert!(!cache.contains(&BlobId::of(&vec![7u8; 4096])));
    }

    #[test]
    fn output_globs_and_star_star_exclude_checkpoint_directory() {
        let (_dir, sandbox, cache) = setup();
        write(&sandbox, "result.txt", b"ok");
        write(&sandbox, "nested/data.bin", b"123");
        write(&sandbox, ".oxideswarm_checkpoint/state.bin", b"secret-cp");
        write(&sandbox, ".oxideswarm_checkpoint/sub/step.txt", b"step1");

        let outputs = collect_outputs(
            &sandbox,
            &["**/*".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap();
        let paths: Vec<&str> = outputs.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(paths, ["nested/data.bin", "result.txt"]);

        // Wildcard targeting checkpoint dir directly returns nothing.
        let cp_glob = collect_outputs(
            &sandbox,
            &[".oxideswarm_checkpoint/*".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap();
        assert!(cp_glob.is_empty());

        // Literal targeting checkpoint dir is refused.
        let err = collect_outputs(
            &sandbox,
            &[".oxideswarm_checkpoint/state.bin".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(err.contains("reserved checkpoint directory"), "{err}");

        // Mixed-case, Unicode case-folded, & `./`-normalized wildcards return nothing
        // (even on case-insensitive APFS/NTFS).
        for wildcard in [
            ".OXIDESWARM_CHECKPOINT/*",
            ".Oxideswarm_Checkpoint/**",
            "./.Oxideswarm_Checkpoint/*",
            ".\\.OXIDESWARM_CHECKPOINT\\**",
            ".oxideswarm_chec\u{212a}point/*",
            ".oxide\u{017f}warm_checkpoint/*",
            "./.oxideswarm_chec\u{212a}point/**",
            ".\\.oxide\u{017f}warm_checkpoint\\**",
        ] {
            let mixed_glob = collect_outputs(
                &sandbox,
                &[wildcard.to_string()],
                &cache,
                OutputLimits::default(),
                false,
            )
            .unwrap();
            assert!(
                mixed_glob.is_empty(),
                "wildcard '{wildcard}' must not leak checkpoint files: {mixed_glob:?}"
            );
        }

        // Mixed-case, Unicode case-folded, & `./`-normalized literal paths targeting checkpoint dir are refused.
        for literal in [
            ".OXIDESWARM_CHECKPOINT/state.bin",
            "./.Oxideswarm_Checkpoint/state.bin",
            ".\\.Oxideswarm_Checkpoint\\sub\\step.txt",
            ".OXIDESWARM_CHECKPOINT",
            ".oxideswarm_chec\u{212a}point/state.bin",
            "./.oxideswarm_chec\u{212a}point/state.bin",
            ".oxide\u{017f}warm_checkpoint/state.bin",
            ".oxideswarm_chec\u{212a}point",
        ] {
            let err = collect_outputs(
                &sandbox,
                &[literal.to_string()],
                &cache,
                OutputLimits::default(),
                false,
            )
            .unwrap_err();
            assert!(
                err.contains("reserved checkpoint directory"),
                "literal '{literal}' must be rejected, got: {err}"
            );
        }

        // `describe_sandbox_root` omits checkpoint directory even under mixed-case or Unicode case folding.
        for variant in [
            ".OXIDESWARM_CHECKPOINT",
            ".oxideswarm_chec\u{212a}point",
            ".oxide\u{017f}warm_checkpoint",
        ] {
            let mixed_dir = tempfile::tempdir().unwrap();
            write(mixed_dir.path(), &format!("{variant}/secret.bin"), b"x");
            write(mixed_dir.path(), "visible.txt", b"ok");
            let desc = describe_sandbox_root(mixed_dir.path());
            assert!(
                !desc.to_ascii_lowercase().contains("oxideswarm") && !desc.contains(variant),
                "unexpected checkpoint dir variant '{variant}' in: {desc}"
            );
            assert!(desc.contains("visible.txt"), "{desc}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn ntfs_junctions_are_never_followed_for_outputs_or_inputs() {
        let (dir, sandbox, cache) = setup();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"host secret").unwrap();

        write(&sandbox, "out/real.txt", b"real");

        let mk_junction = |link: &Path, target: &Path| {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("cmd mklink /J");
            assert!(status.success(), "mklink /J failed for {}", link.display());
        };

        mk_junction(&sandbox.join("out").join("escape"), &outside);
        mk_junction(&sandbox.join("junc_dir"), &outside);

        // 1. Directory walk under `out` must skip the NTFS junction and never exfiltrate outside/secret.txt.
        let outputs = collect_outputs(
            &sandbox,
            &["out".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap();
        let paths: Vec<&str> = outputs.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(
            paths,
            ["out/real.txt"],
            "NTFS junction inside output directory must never be walked"
        );

        // 2. Literal output through an NTFS junction ancestor must fail.
        let err_ancestor = collect_outputs(
            &sandbox,
            &["junc_dir/secret.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(
            err_ancestor.contains("symbolic link") || err_ancestor.contains("reparse"),
            "unexpected ancestor error: {err_ancestor}"
        );

        // 3. Literal output naming the NTFS junction directory itself must fail.
        let err_dir = collect_outputs(
            &sandbox,
            &["junc_dir".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(
            err_dir.contains("symbolic link") || err_dir.contains("reparse"),
            "unexpected junction dir error: {err_dir}"
        );

        // 4. Materializing an input through a pre-existing NTFS junction directory must fail and never write outside.
        let payload = cache_blob(&cache, dir.path(), b"pwn");
        let mat_err = materialize_inputs(
            &sandbox,
            &[TaskInput::file("junc_dir/pwn.txt", payload, 3, false)],
            &cache,
        )
        .unwrap_err();
        assert!(
            !outside.join("pwn.txt").exists(),
            "materialize_inputs must never write through an NTFS junction (err={mat_err})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn materialize_inputs_refuses_preexisting_symlink_parent_directory() {
        let (dir, sandbox, cache) = setup();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, sandbox.join("sym_dir")).unwrap();

        let payload = cache_blob(&cache, dir.path(), b"pwn");
        let err = materialize_inputs(
            &sandbox,
            &[TaskInput::file("sym_dir/pwn.txt", payload, 3, false)],
            &cache,
        )
        .unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        assert!(!outside.join("pwn.txt").exists());
    }

    #[test]
    fn bug126_materialize_inputs_refuses_reserved_checkpoint_paths() {
        let (dir, sandbox, cache) = setup();
        let payload = cache_blob(&cache, dir.path(), b"poison");

        for rel in [
            ".oxideswarm_checkpoint/state.bin",
            ".OXIDESWARM_CHECKPOINT/state.bin",
            ".oxideswarm_chec\u{212a}point/state.bin",
            ".oxideswarm_checkpoint",
        ] {
            let err =
                materialize_inputs(&sandbox, &[TaskInput::file(rel, payload, 6, false)], &cache)
                    .unwrap_err();
            assert!(
                err.contains("reserved checkpoint directory"),
                "expected reserved checkpoint error for '{rel}', got: {err}"
            );
            assert!(
                !sandbox.join(".oxideswarm_checkpoint").exists(),
                "input '{rel}' must not create reserved checkpoint path"
            );
        }

        // Also refused inside a TreeManifest mounted at SANDBOX_ROOT or directly at the reserved dir.
        let tree = TreeManifest::new(vec![BlobFile {
            path: ".oxideswarm_checkpoint/from_tree.bin".to_string(),
            id: payload,
            size: 6,
            executable: false,
        }])
        .unwrap();
        let encoded = tree.encode();
        let manifest_id = cache_blob(&cache, dir.path(), &encoded);
        let tree_err = materialize_inputs(
            &sandbox,
            &[TaskInput::tree(
                SANDBOX_ROOT,
                manifest_id,
                encoded.len() as u64,
            )],
            &cache,
        )
        .unwrap_err();
        assert!(
            tree_err.contains("reserved checkpoint directory"),
            "tree entry under reserved checkpoint dir must be refused: {tree_err}"
        );
        assert!(!sandbox.join(".oxideswarm_checkpoint").exists());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn bug126_root_link_or_non_dir_with_trailing_sep_is_refused() {
        use std::ffi::OsString;

        let (dir, _sandbox, cache) = setup();
        let outside = dir.path().join("outside-root");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"host secret").unwrap();

        let link_root = dir.path().join("link-sandbox");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link_root).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_root)
                .arg(&outside)
                .creation_flags(rusty_grid_core::capabilities::WINDOWS_CREATE_NO_WINDOW)
                .status()
                .expect("cmd mklink /J");
            assert!(status.success(), "mklink /J failed");
        }

        let mut trailing_sep = OsString::from(link_root.as_os_str());
        trailing_sep.push(std::path::MAIN_SEPARATOR_STR);
        let trailing_dot = link_root.join(".");
        let variants = [link_root.clone(), PathBuf::from(trailing_sep), trailing_dot];

        let payload = cache_blob(&cache, dir.path(), b"pwn");
        for root_variant in &variants {
            let mat_err = materialize_inputs(
                root_variant,
                &[TaskInput::file("pwn.txt", payload, 3, false)],
                &cache,
            )
            .unwrap_err();
            assert!(
                mat_err.contains("symbolic link") || mat_err.contains("reparse"),
                "materialize_inputs must reject link root '{}': {mat_err}",
                root_variant.display()
            );
            assert!(
                !outside.join("pwn.txt").exists(),
                "materialize_inputs wrote through link root '{}'",
                root_variant.display()
            );

            let col_err = collect_outputs(
                root_variant,
                &["secret.txt".to_string()],
                &cache,
                OutputLimits::default(),
                false,
            )
            .unwrap_err();
            assert!(
                col_err.contains("symbolic link") || col_err.contains("reparse"),
                "collect_outputs must reject link root '{}': {col_err}",
                root_variant.display()
            );
        }

        // Passing a regular file as sandbox root must also be rejected clearly.
        let regular_file = dir.path().join("not-a-dir.txt");
        std::fs::write(&regular_file, b"x").unwrap();
        let file_mat_err = materialize_inputs(
            &regular_file,
            &[TaskInput::file("a.txt", payload, 3, false)],
            &cache,
        )
        .unwrap_err();
        assert!(file_mat_err.contains("not a directory"), "{file_mat_err}");
        let file_col_err = collect_outputs(
            &regular_file,
            &["a.txt".to_string()],
            &cache,
            OutputLimits::default(),
            false,
        )
        .unwrap_err();
        assert!(file_col_err.contains("not a directory"), "{file_col_err}");
    }
}
