//! The client side of task input and output files (`submit --input`, `--output`,
//! `--output-dir`): hashing local files and directories into blobs, uploading the blobs the Master
//! lacks, and downloading a task's output files. Design record:
//! `docs/design/0006-content-addressed-data-plane.md`.
//!
//! * A directory becomes a `TreeManifest` of its regular files. Symbolic links, special files and
//!   names that cannot be a portable relative path are skipped and listed in
//!   [`PreparedInputs::skipped`], so nothing outside the named directory is ever sent.
//! * Only the blobs the Master does not hold are uploaded: resubmitting the same inputs costs one
//!   `Missing` round trip.
//! * Blob transfers use a connection of their own ([`BlobConnection`]), apart from the one that
//!   submits the task and waits for it.
//! * Output files are written to a temporary file, checked against their blob id, and renamed into
//!   place; a path that would lead through a symbolic link in the destination is refused.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use tokio::sync::Mutex;

use rusty_grid_core::blob::{
    fold_blob_path, hash_reader, open_regular_file_nofollow, validate_blob_path,
    validate_symlink_target, validate_task_inputs, BlobFile, BlobId, BlobSymlink, TaskInput,
    TreeManifest, SANDBOX_ROOT,
};
use rusty_grid_core::blob_transfer::{
    download_blob, for_each_concurrently, missing_blobs, upload_blob, BlobChannel, BlobError,
    BlobReply, BlobRequest, MAX_IN_FLIGHT_REQUESTS,
};
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::GridResult;
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, MessageReader, MessageTransport, MessageWriter,
};
use rusty_grid_core::transport::GridStream;

use crate::connect::connect_master;

/// Default maximum number of regular files staged in one bounded (`scan_input_paths_with_limits`)
/// scan call (used by the MCP server).
pub const DEFAULT_MAX_INPUT_FILES: usize = 1_000;
/// Default maximum aggregate byte size of regular files staged in one bounded
/// (`scan_input_paths_with_limits`) scan call (256 MiB, used by the MCP server).
pub const DEFAULT_MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;

/// Caps on the number and total size of regular files scanned into [`PreparedInputs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputLimits {
    pub max_files: usize,
    pub max_bytes: u64,
}

impl Default for InputLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_INPUT_FILES,
            max_bytes: DEFAULT_MAX_INPUT_BYTES,
        }
    }
}

/// Metadata snapshot recorded on the open file handle at scan time and re-checked when the file
/// is re-opened for upload so neither open file handles nor symlink/content swaps leak across
/// the scan-to-upload window.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    nofollow: bool,
}

impl FileFingerprint {
    fn from_metadata(meta: &std::fs::Metadata, nofollow: bool) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            nofollow,
        }
    }

    fn matches(&self, meta: &std::fs::Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if self.dev != meta.dev() || self.ino != meta.ino() {
                return false;
            }
        }
        self.len == meta.len() && self.modified == meta.modified().ok()
    }
}

/// Where the content of a blob to upload comes from.
#[derive(Clone)]
enum LocalSource {
    File {
        path: PathBuf,
        fingerprint: FileFingerprint,
    },
    Bytes(Vec<u8>),
}

#[derive(Clone)]
struct LocalBlob {
    size: u64,
    source: LocalSource,
}

/// Local files and directories turned into task inputs, ready to upload.
#[derive(Default)]
pub struct PreparedInputs {
    /// The inputs to put into `Task::inputs`.
    pub inputs: Vec<TaskInput>,
    blobs: HashMap<BlobId, LocalBlob>,
    /// Regular files sent.
    pub files: usize,
    /// Their total size in bytes.
    pub bytes: u64,
    /// Entries left out of directories, with the reason.
    pub skipped: Vec<String>,
}

impl PreparedInputs {
    /// The distinct blobs the inputs need (files and directory manifests).
    pub fn blob_count(&self) -> usize {
        self.blobs.len()
    }

    /// True if `id` is among the prepared blobs.
    pub fn has_blob(&self, id: &BlobId) -> bool {
        self.blobs.contains_key(id)
    }
}

/// What an upload did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct UploadReport {
    /// Distinct blobs the inputs need.
    pub blobs: usize,
    /// Blobs that had to be sent (the Master lacked them).
    pub uploaded: usize,
    /// Bytes sent.
    pub bytes: u64,
}

/// Splits `LOCAL[:SANDBOX]` (a Windows drive letter such as `C:\x` is part of LOCAL). The
/// sandbox path is checked later, once it is known whether LOCAL is a file or a directory.
pub fn parse_input_spec(spec: &str) -> Result<(PathBuf, Option<String>), String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("--input: the path cannot be empty".to_string());
    }
    let bytes = spec.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic();
    let search_from = if has_drive { 2 } else { 0 };
    match spec[search_from..].find(':').map(|i| i + search_from) {
        Some(pos) => {
            let (local, dest) = (spec[..pos].trim(), spec[pos + 1..].trim());
            if local.is_empty() || dest.is_empty() {
                return Err(format!(
                    "--input '{spec}': expected LOCAL or LOCAL:SANDBOX_PATH"
                ));
            }
            Ok((PathBuf::from(local), Some(dest.replace('\\', "/"))))
        }
        None => Ok((PathBuf::from(spec), None)),
    }
}

/// The sandbox path an input lands at when the user named none: the local path itself when it is
/// relative and stays below the current directory (`data/in.csv`, `./src`), else its last
/// component; the sandbox root for a directory like `.`.
fn default_destination(local: &Path, is_dir: bool) -> Result<String, String> {
    let mut parts = Vec::new();
    let mut relative = true;
    for component in local.components() {
        match component {
            Component::Normal(part) => match part.to_str() {
                Some(part) => parts.push(part.to_string()),
                None => relative = false,
            },
            Component::CurDir => {}
            _ => relative = false,
        }
    }
    if relative && !parts.is_empty() {
        let joined = parts.join("/");
        if validate_blob_path(&joined).is_ok() {
            return Ok(joined);
        }
    }
    match local.file_name().and_then(|name| name.to_str()) {
        Some(name) if validate_blob_path(name).is_ok() => Ok(name.to_string()),
        _ if is_dir => Ok(SANDBOX_ROOT.to_string()),
        _ => Err(format!(
            "--input '{}': cannot derive a sandbox path; name one with LOCAL:SANDBOX_PATH",
            local.display()
        )),
    }
}

fn normalize_destination(dest: &str, is_dir: bool) -> Result<String, String> {
    let parts: Vec<&str> = dest
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() {
        return if is_dir {
            Ok(SANDBOX_ROOT.to_string())
        } else {
            Err(format!(
                "--input: '{dest}' is the sandbox itself; a file needs a file name"
            ))
        };
    }
    let joined = parts.join("/");
    validate_blob_path(&joined).map_err(|e| format!("--input: sandbox path '{dest}': {e}"))?;
    Ok(joined)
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

fn is_link_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Hashes the files and directories named by `specs` (`LOCAL[:SANDBOX]`) into task inputs.
/// Used by CLI `submit --input` (no file-count or byte-size limit; top-level symlinks are
/// followed while symlinks inside directories are skipped).
pub fn scan_inputs(specs: &[String]) -> Result<PreparedInputs, String> {
    let mut parsed = Vec::with_capacity(specs.len());
    for spec in specs {
        parsed.push(parse_input_spec(spec)?);
    }
    scan_input_paths(&parsed)
}

/// Hashes the pre-parsed `(local_path, optional_sandbox_dest)` pairs into task inputs without
/// file-count or byte-size caps (used by CLI callers).
pub fn scan_input_paths(specs: &[(PathBuf, Option<String>)]) -> Result<PreparedInputs, String> {
    scan_input_paths_inner(specs, None)
}

/// Hashes the pre-parsed `(local_path, optional_sandbox_dest)` pairs into task inputs, enforcing
/// `limits` on the number of regular files and their aggregate byte size and refusing symbolic
/// links at every level (`O_NOFOLLOW`). Used by the MCP server.
pub fn scan_input_paths_with_limits(
    specs: &[(PathBuf, Option<String>)],
    limits: InputLimits,
) -> Result<PreparedInputs, String> {
    scan_input_paths_inner(specs, Some(limits))
}

fn scan_input_paths_inner(
    specs: &[(PathBuf, Option<String>)],
    limits: Option<InputLimits>,
) -> Result<PreparedInputs, String> {
    let nofollow = limits.is_some();
    let mut prepared = PreparedInputs::default();
    for (local, dest) in specs {
        let meta = if nofollow {
            let symlink_meta = std::fs::symlink_metadata(local)
                .map_err(|e| format!("--input {}: {e}", local.display()))?;
            if is_link_or_reparse(&symlink_meta) {
                return Err(format!(
                    "--input {}: symbolic links are not sent",
                    local.display()
                ));
            }
            symlink_meta
        } else {
            std::fs::metadata(local).map_err(|e| format!("--input {}: {e}", local.display()))?
        };
        let is_dir = meta.is_dir();
        let dest = match dest {
            Some(dest) => normalize_destination(dest, is_dir)?,
            None => default_destination(local, is_dir)?,
        };
        if meta.is_file() {
            let (id, size, executable) = prepared.add_file_from_path(local, limits)?;
            prepared
                .inputs
                .push(TaskInput::file(&dest, id, size, executable));
        } else if is_dir {
            let files = prepared.scan_directory(local, limits)?;
            let manifest = TreeManifest::new(files)
                .map_err(|e| format!("--input {}: {e}", local.display()))?;
            let encoded = manifest.encode();
            let id = BlobId::of(&encoded);
            prepared
                .inputs
                .push(TaskInput::tree(&dest, id, encoded.len() as u64));
            prepared.blobs.insert(
                id,
                LocalBlob {
                    size: encoded.len() as u64,
                    source: LocalSource::Bytes(encoded),
                },
            );
        } else {
            return Err(format!(
                "--input {}: not a regular file or directory",
                local.display()
            ));
        }
    }
    validate_task_inputs(&prepared.inputs).map_err(|e| format!("--input: {e}"))?;
    Ok(prepared)
}

impl PreparedInputs {
    /// Opens `path` (with `O_NOFOLLOW` when `limits` or directory traversal requires it), records
    /// its `(dev, ino, len, mtime)` fingerprint via `fstat`, hashes from the open handle, and
    /// closes the file immediately so scanning thousands of files never exhausts `RLIMIT_NOFILE`.
    fn add_file_from_path(
        &mut self,
        path: &Path,
        limits: Option<InputLimits>,
    ) -> Result<(BlobId, u64, bool), String> {
        self.add_file_from_path_with_mode(path, limits, limits.is_some())
    }

    fn add_file_from_path_with_mode(
        &mut self,
        path: &Path,
        limits: Option<InputLimits>,
        nofollow: bool,
    ) -> Result<(BlobId, u64, bool), String> {
        if let Some(lim) = limits {
            if self.files >= lim.max_files {
                return Err(format!(
                    "--input {}: input count exceeds the limit of {} files",
                    path.display(),
                    lim.max_files
                ));
            }
        }
        let (mut file, meta) = if nofollow {
            open_regular_file_nofollow(path)
                .map_err(|e| format!("--input {}: {e}", path.display()))?
        } else {
            let f = std::fs::File::open(path)
                .map_err(|e| format!("--input {}: {e}", path.display()))?;
            let m = f
                .metadata()
                .map_err(|e| format!("--input {}: {e}", path.display()))?;
            if !m.is_file() {
                return Err(format!("--input {}: not a regular file", path.display()));
            }
            (f, m)
        };
        let fingerprint = FileFingerprint::from_metadata(&meta, nofollow);
        let (id, size) = if let Some(lim) = limits {
            let remaining = lim.max_bytes.saturating_sub(self.bytes);
            if meta.len() > remaining {
                return Err(format!(
                    "--input {}: total input size ({} bytes) exceeds the limit of {} bytes",
                    path.display(),
                    self.bytes.saturating_add(meta.len()),
                    lim.max_bytes
                ));
            }
            let (id, size) = hash_reader((&mut file).take(remaining.saturating_add(1)))
                .map_err(|e| format!("--input {}: {e}", path.display()))?;
            if size > remaining {
                return Err(format!(
                    "--input {}: total input size ({} bytes) exceeds the limit of {} bytes",
                    path.display(),
                    self.bytes.saturating_add(size),
                    lim.max_bytes
                ));
            }
            (id, size)
        } else {
            hash_reader(&mut file).map_err(|e| format!("--input {}: {e}", path.display()))?
        };
        drop(file);
        let executable = is_executable(&meta);
        self.files += 1;
        self.bytes = self.bytes.saturating_add(size);
        self.blobs.entry(id).or_insert_with(|| LocalBlob {
            size,
            source: LocalSource::File {
                path: path.to_path_buf(),
                fingerprint,
            },
        });
        Ok((id, size, executable))
    }

    /// The regular files below `root`, with paths relative to it.
    fn scan_directory(
        &mut self,
        root: &Path,
        limits: Option<InputLimits>,
    ) -> Result<Vec<BlobFile>, String> {
        let mut files = Vec::new();
        let mut stack = vec![(root.to_path_buf(), String::new())];
        while let Some((dir, rel_dir)) = stack.pop() {
            let entries =
                std::fs::read_dir(&dir).map_err(|e| format!("--input {}: {e}", dir.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("--input {}: {e}", dir.display()))?;
                let path = entry.path();
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    self.skipped
                        .push(format!("{} (name is not UTF-8)", path.display()));
                    continue;
                };
                let rel = if rel_dir.is_empty() {
                    name
                } else {
                    format!("{rel_dir}/{name}")
                };
                if let Err(e) = validate_blob_path(&rel) {
                    self.skipped.push(format!("{} ({e})", path.display()));
                    continue;
                }
                let file_type = entry
                    .file_type()
                    .map_err(|e| format!("--input {}: {e}", path.display()))?;
                if file_type.is_symlink() {
                    self.skipped
                        .push(format!("{} (symbolic links are not sent)", path.display()));
                } else {
                    #[cfg(windows)]
                    if !file_type.is_file() {
                        let meta = std::fs::symlink_metadata(&path)
                            .map_err(|e| format!("--input {}: {e}", path.display()))?;
                        if is_link_or_reparse(&meta) {
                            self.skipped
                                .push(format!("{} (symbolic links are not sent)", path.display()));
                            continue;
                        }
                    }
                    if file_type.is_dir() {
                        stack.push((path, rel));
                    } else if file_type.is_file() {
                        let (id, size, executable) =
                            self.add_file_from_path_with_mode(&path, limits, true)?;
                        files.push(BlobFile {
                            path: rel,
                            id,
                            size,
                            executable,
                        });
                    } else {
                        self.skipped
                            .push(format!("{} (not a regular file)", path.display()));
                    }
                }
            }
        }
        Ok(files)
    }
}

/// Default maximum number of files in a workspace source (design 0039 D5), below
/// `MAX_TREE_FILES`.
pub const DEFAULT_WORKSPACE_MAX_FILES: usize = 100_000;
/// Default maximum total size of a workspace source: 2 GiB (design 0039 D5).
pub const DEFAULT_WORKSPACE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Caps on a workspace source scanned by [`scan_workspace_source`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceLimits {
    pub max_files: usize,
    pub max_bytes: u64,
}

impl Default for WorkspaceLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_WORKSPACE_MAX_FILES,
            max_bytes: DEFAULT_WORKSPACE_MAX_BYTES,
        }
    }
}

/// A workspace source: one tree manifest plus the blobs it names, ready for [`upload_inputs`].
pub struct WorkspaceScan {
    /// The files chosen, with paths relative to the root, sorted by path.
    pub manifest: TreeManifest,
    /// Blob id of the encoded manifest.
    pub manifest_id: BlobId,
    /// Size in bytes of the encoded manifest.
    pub manifest_len: u64,
    /// The blobs to upload (`inputs` stays empty); `skipped` lists links and special files.
    pub prepared: PreparedInputs,
}

/// Walks `root` and hashes the files a workspace sync should send (`oxideswarm-tree/2`, design
/// 0039 W11). It honours `.gitignore`, `.ignore` and `.git/info/exclude` (also outside a git
/// repository, and only those found inside `root`: no parent directory and no global excludes, so
/// the result does not depend on the machine), includes hidden files and empty directories, and
/// always leaves out `.git` and `.oxideswarm/verify` (local gate state). Relative symbolic links whose target stays inside `root` without
/// traversing through another link are included in the manifest; links that leave `root`, are
/// absolute, or traverse through another link, as well as special files, are skipped and listed in
/// `prepared.skipped`. Fails when a limit of `limits` is exceeded.
pub fn scan_workspace_source(
    root: &Path,
    limits: WorkspaceLimits,
) -> Result<WorkspaceScan, String> {
    let meta = std::fs::symlink_metadata(root)
        .map_err(|e| format!("workspace source {}: {e}", root.display()))?;
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return Err(format!(
            "workspace source {}: not a directory",
            root.display()
        ));
    }
    let mut prepared = PreparedInputs::default();
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut seen_dirs = Vec::new();
    let root_for_filter = root.to_path_buf();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .parents(false)
        .git_global(false)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            if e.file_name() == ".git" {
                return false;
            }
            if let Ok(rel) = e.path().strip_prefix(&root_for_filter) {
                let mut comps = rel.components();
                if matches!(comps.next(), Some(Component::Normal(a)) if a == ".oxideswarm")
                    && matches!(comps.next(), Some(Component::Normal(b)) if b == "verify")
                {
                    return false;
                }
            }
            true
        })
        .build();
    for entry in walker {
        let entry = entry.map_err(|e| format!("workspace source {}: {e}", root.display()))?;
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let file_type = entry
            .file_type()
            .ok_or_else(|| format!("workspace source {}: unreadable entry", path.display()))?;
        let rel_path = path
            .strip_prefix(root)
            .map_err(|e| format!("workspace source {}: {e}", path.display()))?;
        let mut parts = Vec::new();
        let mut valid = true;
        for c in rel_path.components() {
            match c {
                Component::Normal(s) => match s.to_str() {
                    Some(s) => parts.push(s),
                    None => valid = false,
                },
                _ => valid = false,
            }
        }
        if !valid {
            prepared
                .skipped
                .push(format!("{} (name is not UTF-8)", path.display()));
            continue;
        }
        let rel = parts.join("/");
        if let Err(e) = validate_blob_path(&rel) {
            prepared.skipped.push(format!("{} ({e})", path.display()));
            continue;
        }
        if file_type.is_symlink() {
            let raw_target = match std::fs::read_link(path) {
                Ok(t) => t,
                Err(e) => {
                    prepared.skipped.push(format!(
                        "{} (unreadable symbolic link: {e})",
                        path.display()
                    ));
                    continue;
                }
            };
            let Some(raw_str) = raw_target.to_str() else {
                prepared.skipped.push(format!(
                    "{} (symbolic link target is not UTF-8)",
                    path.display()
                ));
                continue;
            };
            #[cfg(windows)]
            let target = raw_str.replace('\\', "/");
            #[cfg(not(windows))]
            let target = raw_str.to_string();
            if let Err(e) = validate_symlink_target(&rel, &target) {
                prepared.skipped.push(format!("{} ({e})", path.display()));
                continue;
            }
            symlinks.push((path.to_path_buf(), BlobSymlink { path: rel, target }));
            continue;
        }
        #[cfg(windows)]
        if let Ok(sym_meta) = std::fs::symlink_metadata(path) {
            if is_link_or_reparse(&sym_meta) {
                prepared
                    .skipped
                    .push(format!("{} (symbolic links are not sent)", path.display()));
                continue;
            }
        }
        if file_type.is_dir() {
            seen_dirs.push(rel);
            continue;
        }
        if !file_type.is_file() {
            prepared
                .skipped
                .push(format!("{} (not a regular file)", path.display()));
            continue;
        }
        if prepared.files >= limits.max_files {
            return Err(format!(
                "workspace source {}: more than {} files; raise --workspace-max-files or add the \
                 build output to .gitignore",
                root.display(),
                limits.max_files
            ));
        }
        let len = entry
            .metadata()
            .map_err(|e| format!("workspace source {}: {e}", path.display()))?
            .len();
        if prepared.bytes.saturating_add(len) > limits.max_bytes {
            return Err(format!(
                "workspace source {}: more than {} bytes in total (at {}); raise \
                 --workspace-max-mb or add large files to .gitignore",
                root.display(),
                limits.max_bytes,
                path.display()
            ));
        }
        let remaining = limits.max_bytes - prepared.bytes;
        let (id, size, executable) = prepared.add_file_from_path_with_mode(
            path,
            Some(InputLimits {
                max_files: limits.max_files,
                max_bytes: limits.max_bytes,
            }),
            true,
        )?;
        debug_assert!(size <= remaining);
        files.push(BlobFile {
            path: rel,
            id,
            size,
            executable,
        });
    }
    let mut folded_links = rusty_grid_core::blob::FoldedSymlinkTrie::new();
    let mut deduplicated_indices = Vec::with_capacity(symlinks.len());
    for (idx, (full_path, link)) in symlinks.iter().enumerate() {
        if let Err(e) = folded_links.insert(&link.path) {
            prepared
                .skipped
                .push(format!("{} ({e})", full_path.display()));
            continue;
        }
        deduplicated_indices.push(idx);
    }
    let mut keep = vec![false; symlinks.len()];
    for idx in deduplicated_indices {
        let (full_path, link) = &symlinks[idx];
        match rusty_grid_core::blob::check_no_symlink_traversal(
            &link.path,
            &link.target,
            &folded_links,
        ) {
            Ok(()) => keep[idx] = true,
            Err(e) => prepared
                .skipped
                .push(format!("{} ({e})", full_path.display())),
        }
    }
    let symlinks: Vec<BlobSymlink> = symlinks
        .into_iter()
        .enumerate()
        .filter_map(|(idx, (_, link))| keep[idx].then_some(link))
        .collect();
    let mut non_empty_dirs = std::collections::HashSet::new();
    for entry_path in files
        .iter()
        .map(|f| f.path.as_str())
        .chain(symlinks.iter().map(|s| s.path.as_str()))
        .chain(seen_dirs.iter().map(|d| d.as_str()))
    {
        for (pos, _) in entry_path.match_indices('/') {
            non_empty_dirs.insert(entry_path[..pos].to_string());
        }
    }
    let empty_dirs: Vec<String> = seen_dirs
        .into_iter()
        .filter(|d| !non_empty_dirs.contains(d))
        .collect();
    let manifest = TreeManifest::with_entries(files, symlinks, empty_dirs)
        .map_err(|e| format!("workspace source {}: {e}", root.display()))?;
    let encoded = manifest.encode();
    let manifest_id = BlobId::of(&encoded);
    let manifest_len = encoded.len() as u64;
    prepared.blobs.insert(
        manifest_id,
        LocalBlob {
            size: manifest_len,
            source: LocalSource::Bytes(encoded),
        },
    );
    Ok(WorkspaceScan {
        manifest,
        manifest_id,
        manifest_len,
        prepared,
    })
}

/// What a caller of [`BlobConnection::call`] waits on.
type ReplySlot = tokio::sync::oneshot::Sender<Result<BlobReply, BlobError>>;

/// State shared by the senders and the reader task of a [`BlobConnection`].
#[derive(Default)]
struct Pipeline {
    /// One slot per request sent and not yet answered, oldest first. The Master answers the
    /// requests of one connection in the order it received them, so the n-th reply belongs to
    /// the n-th slot. A slot is pushed under the writer lock, in the order the frames are written.
    waiting: std::collections::VecDeque<ReplySlot>,
    /// Set once the connection is unusable (closed, protocol error, or a send that did not
    /// finish): every later call fails with it.
    broken: Option<String>,
}

impl Pipeline {
    /// Marks the connection broken and fails everything still waiting.
    fn break_with(&mut self, reason: String) {
        for slot in self.waiting.drain(..) {
            let _ = slot.send(Err(BlobError::Transport(reason.clone())));
        }
        self.broken.get_or_insert(reason);
    }
}

type SharedPipeline = std::sync::Arc<std::sync::Mutex<Pipeline>>;

fn lock_pipeline(p: &SharedPipeline) -> std::sync::MutexGuard<'_, Pipeline> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection to the Master used only for blob requests. Up to [`MAX_IN_FLIGHT_REQUESTS`]
/// requests are in flight at the same time: they are written back to back and a reader task hands
/// each reply, in arrival order, to the oldest waiting call. Nothing else is needed to match
/// them, because the Master answers the requests of one connection in order (it reads one
/// request, answers it, then reads the next; a client that sends faster is held back by the
/// socket buffers, so the Master never queues more than it is reading).
pub struct BlobConnection {
    writer: Mutex<MessageWriter<tokio::io::WriteHalf<GridStream>>>,
    pipeline: SharedPipeline,
    permits: tokio::sync::Semaphore,
    reader: tokio::task::JoinHandle<()>,
    p2p_guard: Option<std::sync::Arc<rusty_grid_core::transport::P2pClientGuard>>,
}

impl Drop for BlobConnection {
    fn drop(&mut self) {
        self.reader.abort();
        if let Some(ref guard) = self.p2p_guard {
            guard.start_close();
        }
    }
}

/// What a master that predates blob transfer does with a `BlobRequest`: it cannot decode it and
/// drops the connection.
const OLD_MASTER_HINT: &str = "if the master runs an older version, restart it with this one \
     (it cannot move files and closes the connection)";

/// Reads replies and completes the oldest waiting call with each, until the connection ends.
async fn run_blob_reader(
    mut reader: MessageReader<tokio::io::ReadHalf<GridStream>>,
    pipeline: SharedPipeline,
) {
    loop {
        let received = reader.recv_msg::<ClientResponse>().await;
        let mut p = lock_pipeline(&pipeline);
        let outcome = match received {
            Ok(Some(ClientResponse::BlobReply { reply })) => Ok(reply),
            Ok(Some(ClientResponse::Error { message })) => Err(BlobError::Refused(message)),
            Ok(Some(other)) => {
                p.break_with(format!("unexpected answer from the master: {other:?}"));
                return;
            }
            Ok(None) => {
                p.break_with(format!(
                    "the master closed the connection; {OLD_MASTER_HINT}"
                ));
                return;
            }
            Err(e) => {
                p.break_with(format!(
                    "reading from the master failed: {e}; {OLD_MASTER_HINT}"
                ));
                return;
            }
        };
        match p.waiting.pop_front() {
            Some(slot) => {
                let _ = slot.send(outcome);
            }
            None => {
                p.break_with("the master sent an answer nobody asked for".to_string());
                return;
            }
        }
    }
}

impl BlobConnection {
    pub fn new(transport: MessageTransport<GridStream>) -> Self {
        let p2p_guard = transport.get_ref().p2p_guard();
        let (writer, reader) = transport.split();
        let pipeline = SharedPipeline::default();
        let reader = tokio::spawn(run_blob_reader(reader, std::sync::Arc::clone(&pipeline)));
        Self {
            writer: Mutex::new(writer),
            pipeline,
            permits: tokio::sync::Semaphore::new(MAX_IN_FLIGHT_REQUESTS),
            reader,
            p2p_guard,
        }
    }

    /// Opens a new authenticated connection to the Master at `addr` for blob transfers.
    pub async fn connect(addr: &str, secret: Option<&ClusterSecret>) -> GridResult<Self> {
        Ok(Self::new(connect_master(addr, secret).await?))
    }

    /// Gracefully closes the blob connection and awaits shutdown of any underlying client P2P
    /// endpoint.
    pub async fn close(mut self) {
        self.permits.close();
        self.reader.abort();
        let _ = (&mut self.reader).await;
        if let Some(guard) = self.p2p_guard.take() {
            guard.close().await;
        }
    }
}

/// Breaks the connection when a send is abandoned half way (the calling future was dropped):
/// the Master would otherwise see a torn frame or the pipeline would lose track of its slots.
struct SendGuard<'a> {
    pipeline: &'a SharedPipeline,
    armed: bool,
}

impl Drop for SendGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            lock_pipeline(self.pipeline)
                .break_with("a blob request was abandoned while it was being sent".to_string());
        }
    }
}

impl BlobChannel for BlobConnection {
    async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| BlobError::Transport("the blob connection is closed".to_string()))?;
        let (slot, answer) = tokio::sync::oneshot::channel();
        {
            let mut writer = self.writer.lock().await;
            {
                let mut p = lock_pipeline(&self.pipeline);
                if let Some(reason) = &p.broken {
                    return Err(BlobError::Transport(reason.clone()));
                }
                p.waiting.push_back(slot);
            }
            let mut guard = SendGuard {
                pipeline: &self.pipeline,
                armed: true,
            };
            let sent = writer
                .send_msg(&ClientMessage::BlobRequest { request })
                .await;
            guard.armed = false;
            if let Err(e) = sent {
                let reason = format!("sending to the master failed: {e}");
                lock_pipeline(&self.pipeline).break_with(reason.clone());
                return Err(BlobError::Transport(reason));
            }
        }
        match answer.await {
            Ok(outcome) => outcome,
            Err(_) => Err(BlobError::Transport(
                "the blob connection ended before the master answered".to_string(),
            )),
        }
    }
}

/// Uploads the blobs of `prepared` that the Master lacks.
pub async fn upload_inputs<C: BlobChannel>(
    channel: &C,
    prepared: &PreparedInputs,
) -> Result<UploadReport, String> {
    let ids: Vec<BlobId> = prepared.blobs.keys().copied().collect();
    let missing = missing_blobs(channel, &ids)
        .await
        .map_err(|e| e.to_string())?;
    let mut seen = HashSet::with_capacity(missing.len());
    let mut jobs: Vec<(BlobId, LocalBlob)> = Vec::with_capacity(missing.len());
    for id in missing {
        if !seen.insert(id) {
            continue;
        }
        let Some(blob) = prepared.blobs.get(&id) else {
            return Err(format!("master asked to upload unknown blob {id}"));
        };
        jobs.push((id, blob.clone()));
    }
    let uploaded = jobs.len();
    let bytes = for_each_concurrently(jobs, |(id, blob)| async move {
        match blob.source {
            LocalSource::File { path, fingerprint } => {
                let (std_file, meta) = if fingerprint.nofollow {
                    open_regular_file_nofollow(&path)?
                } else {
                    let f = std::fs::File::open(&path)?;
                    let m = f.metadata()?;
                    if !m.is_file() {
                        return Err(BlobError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "input file '{}' is no longer a regular file",
                                path.display()
                            ),
                        )));
                    }
                    (f, m)
                };
                if !fingerprint.matches(&meta) {
                    return Err(BlobError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "input file '{}' changed on disk between scan and upload",
                            path.display()
                        ),
                    )));
                }
                let tokio_file = tokio::fs::File::from_std(std_file);
                upload_blob(channel, id, blob.size, tokio_file).await
            }
            LocalSource::Bytes(bytes) => {
                upload_blob(channel, id, blob.size, std::io::Cursor::new(bytes)).await
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(UploadReport {
        blobs: ids.len(),
        uploaded,
        bytes,
    })
}

/// Creates the directories of `rel` below `root`, refusing to go through a symbolic link or a
/// file, and returns the path the file goes to.
pub(crate) fn prepare_destination(root: &Path, rel: &str) -> Result<PathBuf, String> {
    validate_blob_path(rel).map_err(|e| format!("output '{rel}': {e}"))?;
    #[cfg(windows)]
    rusty_grid_core::task::validate_relative_sandbox_path(rel)
        .map_err(|e| format!("output '{rel}': {e}"))?;
    let parts: Vec<&str> = rel.split('/').collect();
    let mut dir = root.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        dir.push(part);
        loop {
            match std::fs::symlink_metadata(&dir) {
                Ok(meta) if is_link_or_reparse(&meta) => {
                    return Err(format!(
                        "output '{rel}': '{}' is a symbolic link; refusing to write through it",
                        dir.display()
                    ))
                }
                Ok(meta) if meta.is_dir() => break,
                Ok(_) => {
                    return Err(format!(
                        "output '{rel}': '{}' exists and is not a directory",
                        dir.display()
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::create_dir(&dir) {
                        Ok(()) => break,
                        // Created meanwhile by a parallel download: look again.
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(format!("output '{rel}': {e}")),
                    }
                }
                Err(e) => return Err(format!("output '{rel}': {e}")),
            }
        }
    }
    let target = dir.join(parts[parts.len() - 1]);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if is_link_or_reparse(&meta) {
            return Err(format!(
                "output '{rel}': '{}' is a symbolic link; refusing to write through it",
                target.display()
            ));
        }
        if meta.is_dir() {
            return Err(format!(
                "output '{rel}': '{}' is a directory",
                target.display()
            ));
        }
    }
    Ok(target)
}

/// Validates that `outputs` has no invalid paths, case-folded duplicate destinations, or
/// file-vs-directory prefix conflicts before creating directories or transferring blobs.
fn validate_output_batch(outputs: &[BlobFile]) -> Result<(), String> {
    let mut seen_files: HashMap<String, &str> = HashMap::with_capacity(outputs.len());
    let mut seen_dirs: HashMap<String, &str> = HashMap::new();
    for output in outputs {
        let rel = output.path.as_str();
        validate_blob_path(rel).map_err(|e| format!("output '{rel}': {e}"))?;
        #[cfg(windows)]
        rusty_grid_core::task::validate_relative_sandbox_path(rel)
            .map_err(|e| format!("output '{rel}': {e}"))?;

        let folded = fold_blob_path(rel);
        if let Some(prev) = seen_files.get(&folded) {
            return Err(format!(
                "output '{rel}' conflicts with duplicate output path '{prev}'"
            ));
        }
        if let Some(child) = seen_dirs.get(&folded) {
            return Err(format!(
                "output '{rel}' conflicts with directory prefix of output '{child}'"
            ));
        }
        for (pos, _) in rel.match_indices('/') {
            let parent_folded = fold_blob_path(&rel[..pos]);
            if let Some(file_path) = seen_files.get(&parent_folded) {
                return Err(format!(
                    "output '{rel}' conflicts with output file '{file_path}' as a directory prefix"
                ));
            }
            seen_dirs.entry(parent_folded).or_insert(rel);
        }
        seen_files.insert(folded, rel);
    }
    Ok(())
}

struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Downloads `outputs` into `dest_dir` (created if needed) and returns where each one went, in
/// the same order.
pub async fn download_outputs<C: BlobChannel>(
    channel: &C,
    outputs: &[BlobFile],
    dest_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    validate_output_batch(outputs)?;
    if let Ok(meta) = std::fs::metadata(dest_dir) {
        if !meta.is_dir() {
            return Err(format!(
                "cannot use output directory '{}': exists and is not a directory",
                dest_dir.display()
            ));
        }
    }
    std::fs::create_dir_all(dest_dir).map_err(|e| {
        format!(
            "cannot create the output directory '{}': {e}",
            dest_dir.display()
        )
    })?;
    let mut targets = Vec::with_capacity(outputs.len());
    for output in outputs {
        targets.push(prepare_destination(dest_dir, &output.path)?);
    }
    let jobs: Vec<(BlobFile, PathBuf)> = outputs
        .iter()
        .cloned()
        .zip(targets.iter().cloned())
        .collect();
    for_each_concurrently(jobs, |(output, target)| async move {
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("output");
        let tmp = target.with_file_name(format!(".{name}.{}.part", uuid::Uuid::new_v4()));
        // Declared before the open file handle so dropping this future on cancellation closes
        // `file` first and then removes `.part` (required on Windows).
        let mut part_guard = PartFileGuard {
            path: tmp.clone(),
            armed: true,
        };
        let outcome = async {
            let mut opts = tokio::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                opts.custom_flags(libc::O_NOFOLLOW);
            }
            let mut file = opts.open(&tmp).await?;
            let bytes = download_blob(channel, output.id, Some(output.size), &mut file).await?;
            file.sync_all().await?;
            drop(file);
            rusty_grid_worker::sandbox::set_permissions(
                &tmp,
                if output.executable { 0o755 } else { 0o644 },
            )?;
            // Re-verify the destination chain immediately before rename so a mid-transfer
            // symlink, reparse point, or directory swap cannot hijack the rename.
            prepare_destination(dest_dir, &output.path).map_err(|e| {
                BlobError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })?;
            tokio::fs::rename(&tmp, &target).await?;
            Ok::<u64, BlobError>(bytes)
        }
        .await;
        if outcome.is_ok() {
            part_guard.armed = false;
        }
        outcome.map_err(|e| match e {
            BlobError::NotFound(id) => BlobError::Refused(format!(
                "output '{}' (blob {id}) is no longer on the master; it was evicted from the \
                 blob store (run the task again, or raise `master --blob-store-mb`)",
                output.path
            )),
            other => other,
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_specs_split_on_the_colon_but_keep_drive_letters() {
        assert_eq!(
            parse_input_spec("data.csv").unwrap(),
            (PathBuf::from("data.csv"), None)
        );
        assert_eq!(
            parse_input_spec("local/dir:remote/dir").unwrap(),
            (PathBuf::from("local/dir"), Some("remote/dir".to_string()))
        );
        assert_eq!(
            parse_input_spec("C:\\proj:src").unwrap(),
            (PathBuf::from("C:\\proj"), Some("src".to_string()))
        );
        assert_eq!(
            parse_input_spec(".:.").unwrap(),
            (PathBuf::from("."), Some(".".to_string()))
        );
        assert!(parse_input_spec("").is_err());
        assert!(parse_input_spec("data:").is_err(), "an empty sandbox path");
        assert_eq!(
            parse_input_spec("x:").unwrap().0,
            PathBuf::from("x:"),
            "a bare drive letter is a local path"
        );
    }

    #[test]
    fn destinations_default_to_the_relative_path_or_the_last_component() {
        assert_eq!(
            default_destination(Path::new("./data/in.csv"), false).unwrap(),
            "data/in.csv"
        );
        assert_eq!(default_destination(Path::new("src/"), true).unwrap(), "src");
        assert_eq!(
            default_destination(Path::new("/abs/path/proj"), true).unwrap(),
            "proj"
        );
        assert_eq!(
            default_destination(Path::new("../sibling"), true).unwrap(),
            "sibling"
        );
        assert_eq!(
            default_destination(Path::new("."), true).unwrap(),
            SANDBOX_ROOT
        );
        assert!(default_destination(Path::new("."), false).is_err());
        assert_eq!(normalize_destination("./a//b/", false).unwrap(), "a/b");
        assert_eq!(normalize_destination(".", true).unwrap(), SANDBOX_ROOT);
        assert!(normalize_destination(".", false).is_err());
        assert!(normalize_destination("../x", true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn scanning_a_directory_skips_links_and_hashes_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("Cargo.toml"), b"[package]").unwrap();
        std::fs::write(proj.join("src/main.rs"), b"fn main() {}").unwrap();
        std::fs::write(proj.join("src/copy.rs"), b"fn main() {}").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", proj.join("passwd")).unwrap();

        let spec = format!("{}:work", proj.display());
        let prepared = scan_inputs(&[spec]).unwrap();
        assert_eq!(prepared.inputs.len(), 1);
        assert_eq!(prepared.inputs[0].path, "work");
        assert_eq!(prepared.files, 3);
        assert_eq!(prepared.bytes, 9 + 12 + 12);
        // Two identical files are one blob, plus the manifest and Cargo.toml.
        assert_eq!(prepared.blob_count(), 3);
        assert_eq!(prepared.skipped.len(), 1);
        assert!(prepared.skipped[0].contains("symbolic link"));

        // The same tree scanned again has the same id: nothing would be uploaded twice.
        let again = scan_inputs(&[format!("{}:work", proj.display())]).unwrap();
        assert_eq!(again.inputs, prepared.inputs);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_once_handle_prevents_symlink_swap_between_scan_and_upload() {
        struct RecordingChannel {
            received: std::sync::Mutex<Vec<u8>>,
        }
        impl BlobChannel for RecordingChannel {
            async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
                match request {
                    BlobRequest::Missing { ids } => Ok(BlobReply::Missing { ids }),
                    BlobRequest::Write {
                        id,
                        total_size,
                        offset,
                        data,
                    } => {
                        let received = offset + data.len() as u64;
                        self.received
                            .lock()
                            .unwrap()
                            .extend_from_slice(data.as_bytes());
                        Ok(BlobReply::Written {
                            id,
                            received,
                            complete: received >= total_size,
                        })
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("input.txt");
        let secret_path = dir.path().join("secret.txt");
        std::fs::write(&file_path, b"original-safe-bytes").unwrap();
        std::fs::write(&secret_path, b"swapped-secret-bytes").unwrap();

        // Direct symlink is refused at scan time when using scan_input_paths_with_limits (MCP).
        let link_path = dir.path().join("direct_link.txt");
        std::os::unix::fs::symlink(&secret_path, &link_path).unwrap();
        let direct_err = scan_input_paths_with_limits(
            &[(link_path, Some("link.txt".to_string()))],
            InputLimits::default(),
        )
        .err()
        .expect("direct symlink must be refused");
        assert!(direct_err.contains("symbolic link"), "{direct_err}");

        // Scan regular file, then swap the path on disk with a symlink to `secret.txt` before uploading.
        let prepared = scan_input_paths_with_limits(
            &[(file_path.clone(), Some("input.txt".to_string()))],
            InputLimits::default(),
        )
        .expect("regular file scan succeeds");
        std::fs::remove_file(&file_path).unwrap();
        std::os::unix::fs::symlink(&secret_path, &file_path).unwrap();

        let channel = RecordingChannel {
            received: std::sync::Mutex::new(Vec::new()),
        };
        let swap_err = upload_inputs(&channel, &prepared)
            .await
            .expect_err("re-opening a swapped-in symlink with O_NOFOLLOW must fail");
        assert!(swap_err.contains("symbolic link"), "{swap_err}");
        assert!(
            channel.received.lock().unwrap().is_empty(),
            "swapped-in symlink target must never be uploaded"
        );

        // Also verify that swapping for another regular file is caught by the (dev, ino, len, mtime) fingerprint check.
        std::fs::remove_file(&file_path).unwrap();
        std::fs::write(&file_path, b"different-regular-file").unwrap();
        let repl_err = upload_inputs(&channel, &prepared)
            .await
            .expect_err("re-opening a replaced regular file must fail fingerprint check");
        assert!(repl_err.contains("changed on disk"), "{repl_err}");
    }

    #[cfg(unix)]
    #[test]
    fn cli_scan_inputs_allows_over_256mib_and_top_level_symlinked_directory() {
        let dir = tempfile::tempdir().unwrap();

        // 1. CLI `scan_inputs` follows a top-level symlinked directory (`--input ./data`).
        let real_data = dir.path().join("real_data");
        std::fs::create_dir_all(&real_data).unwrap();
        std::fs::write(real_data.join("item.txt"), b"hello-cli").unwrap();
        let symlink_data = dir.path().join("data");
        std::os::unix::fs::symlink(&real_data, &symlink_data).unwrap();

        let sym_prepared = scan_inputs(&[format!("{}:data", symlink_data.display())])
            .expect("CLI scan_inputs must allow a top-level symlinked directory");
        assert_eq!(sym_prepared.files, 1);
        assert_eq!(sym_prepared.inputs[0].path, "data");

        // 2. CLI `scan_inputs` allows a single file over 256 MiB (300 MiB sparse file).
        let big_path = dir.path().join("big.bin");
        let big_file = std::fs::File::create(&big_path).unwrap();
        let three_hundred_mib = 300 * 1024 * 1024;
        big_file.set_len(three_hundred_mib).unwrap();
        drop(big_file);

        let big_prepared = scan_inputs(&[format!("{}:big.bin", big_path.display())])
            .expect("CLI scan_inputs must allow files > 256 MiB");
        assert_eq!(big_prepared.files, 1);
        assert_eq!(big_prepared.bytes, three_hundred_mib);
    }

    #[cfg(unix)]
    #[test]
    fn scan_and_upload_1000_files_under_ulimit_n_256() {
        const CHILD_ENV: &str = "OXIDESWARM_TEST_ULIMIT_256_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                struct SinkChannel;
                impl BlobChannel for SinkChannel {
                    async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
                        match request {
                            BlobRequest::Missing { ids } => Ok(BlobReply::Missing { ids }),
                            BlobRequest::Write {
                                id,
                                total_size,
                                offset,
                                data,
                            } => {
                                let received = offset + data.len() as u64;
                                Ok(BlobReply::Written {
                                    id,
                                    received,
                                    complete: received >= total_size,
                                })
                            }
                            other => panic!("unexpected {other:?}"),
                        }
                    }
                }

                let dir = tempfile::tempdir().unwrap();
                for i in 0..1_000usize {
                    std::fs::write(
                        dir.path().join(format!("f_{i:04}.txt")),
                        format!("file-content-{i}").as_bytes(),
                    )
                    .unwrap();
                }

                let prepared = scan_input_paths_with_limits(
                    &[(dir.path().to_path_buf(), Some(".".to_string()))],
                    InputLimits::default(),
                )
                .expect("1,000 files must scan under ulimit -n 256");
                assert_eq!(prepared.files, 1_000);

                let report = upload_inputs(&SinkChannel, &prepared)
                    .await
                    .expect("1,000 files must upload under ulimit -n 256");
                // 1,000 distinct file blobs + 1 tree manifest blob
                assert_eq!(report.uploaded, 1_001);
            });
            return;
        }

        let current_exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "ulimit -n 256 && exec \"$1\" --exact blobs::tests::scan_and_upload_1000_files_under_ulimit_n_256 --nocapture",
                "sh",
            ])
            .arg(&current_exe)
            .env(CHILD_ENV, "1")
            .status()
            .expect("spawn /bin/sh with ulimit -n 256");
        assert!(status.success(), "ulimit -n 256 child process failed");
    }

    #[test]
    fn input_limits_cap_file_count_and_aggregate_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"0123456789").unwrap();

        let specs = vec![
            (dir.path().join("a.txt"), Some("a.txt".to_string())),
            (dir.path().join("b.txt"), Some("b.txt".to_string())),
        ];

        let err_count = scan_input_paths_with_limits(
            &specs,
            InputLimits {
                max_files: 1,
                max_bytes: 1024,
            },
        )
        .err()
        .expect("exceeding max_files must fail");
        assert!(err_count.contains("limit of 1 files"), "{err_count}");

        let err_bytes = scan_input_paths_with_limits(
            &specs,
            InputLimits {
                max_files: 10,
                max_bytes: 15,
            },
        )
        .err()
        .expect("exceeding max_bytes must fail");
        assert!(err_bytes.contains("limit of 15 bytes"), "{err_bytes}");
    }

    #[cfg(unix)]
    #[test]
    fn downloads_never_write_through_a_symbolic_link() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, out.join("reports")).unwrap();
        let err = prepare_destination(&out, "reports/summary.txt").unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        assert!(prepare_destination(&out, "../escape.txt").is_err());
        let ok = prepare_destination(&out, "a/b/c.txt").unwrap();
        assert_eq!(ok, out.join("a").join("b").join("c.txt"));
        assert!(out.join("a/b").is_dir());
    }

    #[cfg(test)]
    mod workspace_scan {
        use super::super::*;
        use std::fs;

        fn write(root: &Path, rel: &str, body: &str) {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }

        fn paths(scan: &WorkspaceScan) -> Vec<String> {
            scan.manifest
                .files()
                .iter()
                .map(|f| f.path.clone())
                .collect()
        }

        #[test]
        fn gitignore_nested_negation_and_git_dir() {
            let dir = tempfile::tempdir().unwrap();
            let r = dir.path();
            write(r, ".gitignore", "target/\n*.log\n!keep.log\n");
            write(r, "src/main.rs", "fn main() {}");
            write(r, "target/debug/x", "bin");
            write(r, "a.log", "x");
            write(r, "keep.log", "x");
            write(r, "sub/.gitignore", "secret.txt\n!/target/\n");
            write(r, "sub/secret.txt", "s");
            write(r, "sub/ok.txt", "o");
            write(r, "sub/target/inner", "i");
            write(r, ".git/config", "[core]");
            write(r, ".git/info/exclude", "excluded.txt\n");
            write(r, "excluded.txt", "e");
            write(r, ".ignore", "tool.tmp\n");
            write(r, "tool.tmp", "t");
            write(r, ".hidden", "h");
            let scan = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(
                paths(&scan),
                vec![
                    ".gitignore",
                    ".hidden",
                    ".ignore",
                    "keep.log",
                    "src/main.rs",
                    "sub/.gitignore",
                    "sub/ok.txt",
                    "sub/target/inner",
                ]
            );
            assert_eq!(scan.prepared.files, 8);
            assert!(scan.prepared.has_blob(&scan.manifest_id));
        }

        #[test]
        fn git_file_and_dir_are_left_out_and_order_is_deterministic() {
            let dir = tempfile::tempdir().unwrap();
            let r = dir.path();
            write(r, ".git", "gitdir: elsewhere");
            for n in ["z.txt", "a.txt", "m/b.txt", "m/a.txt"] {
                write(r, n, n);
            }
            let a = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            let b = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(paths(&a), vec!["a.txt", "m/a.txt", "m/b.txt", "z.txt"]);
            assert_eq!(a.manifest_id, b.manifest_id);
            assert!(paths(&a).iter().all(|p| !p.contains('\\')));
        }

        #[test]
        fn limits_are_refused_with_a_clear_error() {
            let dir = tempfile::tempdir().unwrap();
            let r = dir.path();
            write(r, "a", "12345");
            write(r, "b", "12345");
            let e = scan_workspace_source(
                r,
                WorkspaceLimits {
                    max_files: 1,
                    max_bytes: 100,
                },
            )
            .err()
            .unwrap();
            assert!(
                e.contains("more than 1 files") && e.contains("--workspace-max-files"),
                "{e}"
            );
            let e = scan_workspace_source(
                r,
                WorkspaceLimits {
                    max_files: 10,
                    max_bytes: 8,
                },
            )
            .err()
            .unwrap();
            assert!(
                e.contains("more than 8 bytes") && e.contains("--workspace-max-mb"),
                "{e}"
            );
            assert!(scan_workspace_source(&r.join("a"), WorkspaceLimits::default()).is_err());
        }

        fn try_create_test_symlink_file(target: &Path, link: &Path) -> bool {
            #[cfg(unix)]
            let res = std::os::unix::fs::symlink(target, link);
            #[cfg(windows)]
            let res = std::os::windows::fs::symlink_file(target, link);
            match res {
                Ok(()) => true,
                #[cfg(windows)]
                Err(e)
                    if e.raw_os_error() == Some(1314)
                        && std::env::var("RUSTY_GRID_REQUIRE_SYMLINKS").as_deref() != Ok("1") =>
                {
                    false
                }
                Err(e) => panic!("failed to create test file symlink {}: {e}", link.display()),
            }
        }

        #[test]
        fn in_tree_links_and_empty_dirs_are_kept_and_escaping_links_are_skipped() {
            let dir = tempfile::tempdir().unwrap();
            let r = dir.path();
            write(r, "run.sh", "#!/bin/sh");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(r.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            }
            write(r, "sub/plain.txt", "p");
            fs::create_dir_all(r.join("empty/leaf")).unwrap();

            let scan_no_links = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(paths(&scan_no_links), vec!["run.sh", "sub/plain.txt"]);
            assert_eq!(scan_no_links.manifest.empty_dirs(), &["empty/leaf"]);
            #[cfg(unix)]
            assert!(scan_no_links.manifest.files()[0].executable);
            assert!(!scan_no_links.manifest.files()[1].executable);

            if !try_create_test_symlink_file(Path::new("../run.sh"), &r.join("sub/alias.sh")) {
                return;
            }
            let scan = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(
                scan.manifest.symlinks(),
                &[BlobSymlink {
                    path: "sub/alias.sh".to_string(),
                    target: "../run.sh".to_string(),
                }]
            );
            assert_eq!(scan.manifest.empty_dirs(), &["empty/leaf"]);
            assert!(scan.prepared.skipped.is_empty());

            // Relative link that leaves the tree is skipped (not fatal) and reported in `skipped`.
            assert!(try_create_test_symlink_file(
                Path::new("../../outside"),
                &r.join("sub/escape"),
            ));
            let scan_esc = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(
                scan_esc.manifest.symlinks(),
                &[BlobSymlink {
                    path: "sub/alias.sh".to_string(),
                    target: "../run.sh".to_string(),
                }]
            );
            assert_eq!(scan_esc.prepared.skipped.len(), 1);
            assert!(
                scan_esc.prepared.skipped[0].contains("leaves the tree"),
                "{:?}",
                scan_esc.prepared.skipped
            );
            let _ = fs::remove_file(r.join("sub/escape"));

            // Absolute link is also skipped and reported in `skipped`.
            let outside = tempfile::tempdir().unwrap();
            let outside_secret = outside.path().join("secret");
            fs::write(&outside_secret, "s").unwrap();
            assert!(try_create_test_symlink_file(
                &outside_secret,
                &r.join("abs_link"),
            ));
            let scan_abs = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(
                scan_abs.manifest.symlinks(),
                &[BlobSymlink {
                    path: "sub/alias.sh".to_string(),
                    target: "../run.sh".to_string(),
                }]
            );
            assert_eq!(scan_abs.prepared.skipped.len(), 1);
            assert!(
                scan_abs.prepared.skipped[0].contains("leaves the tree")
                    || scan_abs.prepared.skipped[0].contains("not allowed"),
                "{:?}",
                scan_abs.prepared.skipped
            );
            let _ = fs::remove_file(r.join("abs_link"));

            // Link traversing through another link is also skipped and reported in `skipped`.
            assert!(try_create_test_symlink_file(
                Path::new("alias.sh"),
                &r.join("sub/chained.sh"),
            ));
            let scan_chain = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(
                scan_chain.manifest.symlinks(),
                &[BlobSymlink {
                    path: "sub/alias.sh".to_string(),
                    target: "../run.sh".to_string(),
                }]
            );
            assert_eq!(scan_chain.prepared.skipped.len(), 1);
            assert!(
                scan_chain.prepared.skipped[0].contains("traverses through symbolic link"),
                "{:?}",
                scan_chain.prepared.skipped
            );
            let _ = fs::remove_file(r.join("sub/chained.sh"));

            // Unicode case-folded chain (`s/b/up -> ..` with `hop -> ſ/b/up/../..` and deeper
            // `s/b/c/up -> ../..` with `hop_deep -> ſ/b/c/up/../../..`) is also skipped.
            fs::create_dir_all(r.join("s/b/c")).unwrap();
            assert!(try_create_test_symlink_file(
                Path::new(".."),
                &r.join("s/b/up"),
            ));
            assert!(try_create_test_symlink_file(
                Path::new("ſ/b/up/../.."),
                &r.join("hop"),
            ));
            assert!(try_create_test_symlink_file(
                Path::new("../.."),
                &r.join("s/b/c/up"),
            ));
            assert!(try_create_test_symlink_file(
                Path::new("ſ/b/c/up/../../.."),
                &r.join("hop_deep"),
            ));
            let scan_folded = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(scan_folded.prepared.skipped.len(), 2);
            assert!(
                scan_folded
                    .prepared
                    .skipped
                    .iter()
                    .all(|s| s.contains("traverses through symbolic link")),
                "{:?}",
                scan_folded.prepared.skipped
            );
        }

        #[test]
        fn scan_workspace_source_excludes_oxideswarm_verify_state_and_keeps_plan() {
            let dir = tempfile::tempdir().unwrap();
            let r = dir.path();
            write(r, ".oxideswarm/plan.toml", "[project]\nbase = \"master\"\n");
            write(r, "src/lib.rs", "pub fn ok() {}");

            let scan1 = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(paths(&scan1), vec![".oxideswarm/plan.toml", "src/lib.rs"]);

            write(r, ".oxideswarm/verify/rate_limit.json", "{\"agents\":{}}");
            write(r, ".oxideswarm/verify/T-1.json", "{\"ok\":true}");

            let scan2 = scan_workspace_source(r, WorkspaceLimits::default()).unwrap();
            assert_eq!(scan2.manifest_id, scan1.manifest_id);
            assert_eq!(paths(&scan2), vec![".oxideswarm/plan.toml", "src/lib.rs"]);
        }
    }

    #[tokio::test]
    async fn upload_inputs_rejects_unknown_missing_blob_id_without_panicking() {
        struct BogusMissingChannel {
            bogus: BlobId,
        }
        impl BlobChannel for BogusMissingChannel {
            async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
                match request {
                    BlobRequest::Missing { .. } => Ok(BlobReply::Missing {
                        ids: vec![self.bogus],
                    }),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        let prepared = scan_input_paths(&[(file, Some("a.txt".to_string()))]).unwrap();
        let bogus = BlobId::of(b"never-scanned");
        let err = upload_inputs(&BogusMissingChannel { bogus }, &prepared)
            .await
            .expect_err("unknown missing blob id must return an error instead of panicking");
        assert!(err.contains("unknown"), "{err}");
    }

    #[tokio::test]
    async fn upload_inputs_deduplicates_repeated_missing_blob_ids() {
        struct DuplicateMissingChannel {
            writes: std::sync::atomic::AtomicUsize,
        }
        impl BlobChannel for DuplicateMissingChannel {
            async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
                match request {
                    BlobRequest::Missing { ids } => {
                        let mut doubled = ids.clone();
                        doubled.extend(ids);
                        Ok(BlobReply::Missing { ids: doubled })
                    }
                    BlobRequest::Write {
                        id,
                        total_size,
                        offset,
                        data,
                    } => {
                        self.writes
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let received = offset + data.len() as u64;
                        Ok(BlobReply::Written {
                            id,
                            received,
                            complete: received >= total_size,
                        })
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        let prepared = scan_input_paths(&[(file, Some("a.txt".to_string()))]).unwrap();
        let channel = DuplicateMissingChannel {
            writes: std::sync::atomic::AtomicUsize::new(0),
        };
        let report = upload_inputs(&channel, &prepared).await.unwrap();
        assert_eq!(report.uploaded, 1);
        assert_eq!(report.bytes, 5);
        assert_eq!(
            channel.writes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "duplicate Missing id must not upload the same blob twice"
        );
    }

    #[cfg(windows)]
    #[test]
    fn ntfs_junctions_are_rejected_across_scan_and_download() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"top-secret").unwrap();

        let make_junction = |link: &Path, target: &Path| -> bool {
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output();
            matches!(out, Ok(o) if o.status.success())
        };

        // 1. prepare_destination must refuse NTFS junctions both as intermediate dir and leaf.
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let junc_out = out.join("reports");
        if !make_junction(&junc_out, &outside) {
            return;
        }
        let err_dir = prepare_destination(&out, "reports/summary.txt")
            .expect_err("junction intermediate directory must be refused");
        assert!(err_dir.contains("symbolic link"), "{err_dir}");
        let err_leaf =
            prepare_destination(&out, "reports").expect_err("junction leaf target must be refused");
        assert!(err_leaf.contains("symbolic link"), "{err_leaf}");

        // 2. MCP bounded scan_input_paths_with_limits must refuse a top-level NTFS junction.
        let err_top = scan_input_paths_with_limits(
            &[(junc_out.clone(), Some("reports".to_string()))],
            InputLimits::default(),
        )
        .err()
        .expect("top-level junction must be refused when nofollow is enabled");
        assert!(err_top.contains("symbolic links are not sent"), "{err_top}");

        // 3. scan_directory must skip an NTFS junction with symbolic-link reason and never descend.
        let tree = dir.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("ok.txt"), b"ok").unwrap();
        let tree_junc = tree.join("junc");
        assert!(make_junction(&tree_junc, &outside));
        let scanned = scan_inputs(&[format!("{}:tree", tree.display())]).unwrap();
        assert_eq!(scanned.files, 1);
        assert_eq!(scanned.skipped.len(), 1, "{:?}", scanned.skipped);
        assert!(
            scanned.skipped[0].contains("symbolic links are not sent"),
            "{:?}",
            scanned.skipped
        );

        // 4. scan_workspace_source must refuse junction root and never descend into junction child.
        let err_ws_root = scan_workspace_source(&junc_out, WorkspaceLimits::default())
            .err()
            .expect("junction workspace root must be refused");
        assert!(
            err_ws_root.contains("symbolic link") || err_ws_root.contains("not a directory"),
            "{err_ws_root}"
        );
        let ws = scan_workspace_source(&tree, WorkspaceLimits::default()).unwrap();
        let ws_paths: Vec<&str> = ws
            .manifest
            .files()
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(ws_paths, vec!["ok.txt"]);
        assert!(
            ws.prepared
                .skipped
                .iter()
                .any(|s| s.contains("junc") && s.contains("symbolic link")),
            "{:?}",
            ws.prepared.skipped
        );
    }

    #[tokio::test]
    async fn download_outputs_rejects_conflicting_paths_before_downloading() {
        struct PanicOnReadChannel;
        impl BlobChannel for PanicOnReadChannel {
            async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
                panic!("conflicting outputs must fail before issuing blob requests: {request:?}");
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let out_dup = dir.path().join("dup");
        let dup_outputs = vec![
            BlobFile {
                path: "Report.txt".to_string(),
                id: BlobId::of(b"first"),
                size: 5,
                executable: false,
            },
            BlobFile {
                path: "report.txt".to_string(),
                id: BlobId::of(b"second"),
                size: 6,
                executable: false,
            },
        ];
        let dup_err = download_outputs(&PanicOnReadChannel, &dup_outputs, &out_dup)
            .await
            .expect_err("case-folded duplicate output paths must be rejected");
        assert!(
            dup_err.contains("duplicate") || dup_err.contains("conflict"),
            "{dup_err}"
        );

        let out_prefix = dir.path().join("prefix");
        let prefix_outputs = vec![
            BlobFile {
                path: "sub".to_string(),
                id: BlobId::of(b"file"),
                size: 4,
                executable: false,
            },
            BlobFile {
                path: "sub/child.txt".to_string(),
                id: BlobId::of(b"child"),
                size: 5,
                executable: false,
            },
        ];
        let prefix_err = download_outputs(&PanicOnReadChannel, &prefix_outputs, &out_prefix)
            .await
            .expect_err("file/directory prefix conflict must be rejected");
        assert!(
            prefix_err.contains("conflict") || prefix_err.contains("directory"),
            "{prefix_err}"
        );
        assert!(
            !out_prefix.join("sub").exists(),
            "conflicting output batch must not pre-create subdirectories before failing"
        );
    }

    #[tokio::test]
    async fn download_outputs_refuses_destination_swapped_during_transfer() {
        struct SwapMidDownloadChannel {
            payload: Vec<u8>,
            target: PathBuf,
            victim: PathBuf,
        }
        impl BlobChannel for SwapMidDownloadChannel {
            async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
                match request {
                    BlobRequest::Read {
                        id,
                        offset,
                        max_len,
                    } => {
                        #[cfg(unix)]
                        {
                            let _ = std::os::unix::fs::symlink(&self.victim, &self.target);
                        }
                        #[cfg(windows)]
                        {
                            let _ = std::process::Command::new("cmd")
                                .args(["/C", "mklink", "/J"])
                                .arg(&self.target)
                                .arg(&self.victim)
                                .status();
                        }
                        let start = offset as usize;
                        let end = (start + max_len as usize).min(self.payload.len());
                        Ok(BlobReply::Chunk {
                            id,
                            total_size: self.payload.len() as u64,
                            offset,
                            data: self.payload[start..end].to_vec().into(),
                        })
                    }
                    other => panic!("unexpected blob request: {other:?}"),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dest_dir = dir.path().join("out");
        let victim = dir.path().join("victim");
        #[cfg(unix)]
        std::fs::write(&victim, b"untouched").unwrap();
        #[cfg(windows)]
        std::fs::create_dir_all(&victim).unwrap();

        let payload = b"downloaded-output".to_vec();
        let output = BlobFile {
            path: "result.txt".to_string(),
            id: BlobId::of(&payload),
            size: payload.len() as u64,
            executable: false,
        };
        let channel = SwapMidDownloadChannel {
            payload,
            target: dest_dir.join("result.txt"),
            victim: victim.clone(),
        };
        let err = download_outputs(&channel, &[output], &dest_dir)
            .await
            .expect_err("mid-transfer destination swap to symlink/reparse must be refused");
        assert!(
            err.contains("symbolic link") || err.contains("reparse") || err.contains("directory"),
            "unexpected error: {err}"
        );
        // Ensure no stray .part temp files remain.
        let leftover: Vec<_> = std::fs::read_dir(&dest_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".part"))
            .collect();
        assert!(
            leftover.is_empty(),
            "stray .part files left behind: {leftover:?}"
        );
        #[cfg(windows)]
        let _ = std::fs::remove_dir(dest_dir.join("result.txt"));
    }

    #[tokio::test]
    async fn download_outputs_cleans_up_part_file_when_cancelled_mid_transfer() {
        struct HangingChannel {
            entered: tokio::sync::Notify,
        }
        impl BlobChannel for HangingChannel {
            async fn call(&self, _request: BlobRequest) -> Result<BlobReply, BlobError> {
                self.entered.notify_one();
                std::future::pending::<Result<BlobReply, BlobError>>().await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dest_dir = dir.path().join("out");
        let output = BlobFile {
            path: "hung.bin".to_string(),
            id: BlobId::of(b"payload"),
            size: 7,
            executable: false,
        };
        let channel = HangingChannel {
            entered: tokio::sync::Notify::new(),
        };
        {
            let outputs = [output];
            let fut = download_outputs(&channel, &outputs, &dest_dir);
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("hanging channel must not finish"),
                _ = channel.entered.notified() => {}
            }
            // Drop `fut` mid-transfer while the `.part` file is open.
        }
        let leftover: Vec<_> = std::fs::read_dir(&dest_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".part"))
            .collect();
        assert!(
            leftover.is_empty(),
            "dropping download_outputs mid-transfer must remove open .part files: {leftover:?}"
        );
    }

    #[test]
    fn default_input_and_workspace_byte_limits_match_documented_sizes() {
        assert_eq!(DEFAULT_MAX_INPUT_BYTES, 268_435_456);
        assert_eq!(DEFAULT_WORKSPACE_MAX_BYTES, 2_147_483_648);
        assert_eq!(InputLimits::default().max_bytes, 268_435_456);
        assert_eq!(WorkspaceLimits::default().max_bytes, 2_147_483_648);
    }

    #[test]
    fn file_fingerprint_detects_inode_and_size_changes_and_has_blob_distinguishes_absent() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        std::fs::write(&a, b"12345").unwrap();
        std::fs::write(&b, b"12345").unwrap();

        let meta_a = std::fs::metadata(&a).unwrap();
        let meta_b = std::fs::metadata(&b).unwrap();
        let fp_a = FileFingerprint::from_metadata(&meta_a, false);
        assert!(fp_a.matches(&meta_a));
        #[cfg(unix)]
        {
            assert!(
                !fp_a.matches(&meta_b),
                "different inode on same device must not match"
            );
            let mut diff_dev = fp_a.clone();
            diff_dev.dev = diff_dev.dev.wrapping_add(1);
            assert!(
                !diff_dev.matches(&meta_a),
                "different dev with identical ino/len/mtime must not match"
            );
            let mut diff_ino = fp_a.clone();
            diff_ino.ino = diff_ino.ino.wrapping_add(1);
            assert!(
                !diff_ino.matches(&meta_a),
                "different ino with identical dev/len/mtime must not match"
            );
        }

        // Single-field length and mtime mismatches must each independently invalidate match.
        let mut diff_len = fp_a.clone();
        diff_len.len = diff_len.len.wrapping_add(1);
        assert!(
            !diff_len.matches(&meta_a),
            "different length with identical mtime must not match"
        );
        let mut diff_mtime = fp_a.clone();
        diff_mtime.modified = Some(std::time::UNIX_EPOCH);
        assert!(
            !diff_mtime.matches(&meta_a),
            "different mtime with identical length must not match"
        );

        // Overwrite `a` in place with a different length (same inode on Unix).
        std::fs::write(&a, b"123456789").unwrap();
        let meta_a2 = std::fs::metadata(&a).unwrap();
        assert!(
            !fp_a.matches(&meta_a2),
            "length change must invalidate match"
        );

        // Verify `PreparedInputs::has_blob` returns true only for staged blobs.
        let prepared = scan_inputs(&[a.to_string_lossy().into_owned()]).unwrap();
        assert!(prepared.has_blob(&BlobId::of(b"123456789")));
        assert!(!prepared.has_blob(&BlobId::of(b"never-staged")));
    }

    #[test]
    fn default_destination_rejects_invalid_last_component_for_files() {
        // Backslash in filename is rejected by `validate_blob_path` on Unix and triggers fallback.
        let bad = Path::new("/abs/dir/bad\\name");
        assert!(default_destination(bad, false).is_err());
        assert_eq!(default_destination(bad, true).unwrap(), SANDBOX_ROOT);
    }

    #[test]
    fn input_and_workspace_limits_accept_exact_byte_boundary_and_reject_one_byte_over() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("exact.bin");
        std::fs::write(&f, b"0123456789").unwrap(); // 10 bytes

        let exact = InputLimits {
            max_files: 1,
            max_bytes: 10,
        };
        let ok = scan_input_paths_with_limits(&[(f.clone(), None)], exact).unwrap();
        assert_eq!(ok.bytes, 10);

        let too_small = InputLimits {
            max_files: 1,
            max_bytes: 9,
        };
        assert!(scan_input_paths_with_limits(&[(f, None)], too_small).is_err());

        // Workspace scan exact byte boundary (10 bytes == max_bytes).
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.txt"), b"12345").unwrap();
        std::fs::write(ws_dir.path().join("b.txt"), b"67890").unwrap();
        let ws_ok = scan_workspace_source(
            ws_dir.path(),
            WorkspaceLimits {
                max_files: 2,
                max_bytes: 10,
            },
        )
        .unwrap();
        assert_eq!(ws_ok.prepared.bytes, 10);
        assert!(scan_workspace_source(
            ws_dir.path(),
            WorkspaceLimits {
                max_files: 2,
                max_bytes: 9,
            },
        )
        .is_err());
    }

    #[test]
    fn prepare_destination_handles_existing_dir_and_rejects_file_parent() {
        let dir = tempfile::tempdir().unwrap();
        // Pre-existing regular directory along parent path must be accepted cleanly.
        let sub = dir.path().join("existing_sub");
        std::fs::create_dir(&sub).unwrap();
        let ok_target = prepare_destination(dir.path(), "existing_sub/out.bin").unwrap();
        assert_eq!(ok_target, sub.join("out.bin"));

        // Pre-existing regular file along parent path must fail.
        let file_parent = dir.path().join("file_parent");
        std::fs::write(&file_parent, b"not-a-dir").unwrap();
        let err = prepare_destination(dir.path(), "file_parent/out.bin").unwrap_err();
        assert!(err.contains("not a directory"), "{err}");

        // Root itself being a regular file triggers non-NotFound error on symlink_metadata.
        let err_root = prepare_destination(&file_parent, "a/b.bin").unwrap_err();
        assert!(err_root.contains("output 'a/b.bin'"), "{err_root}");
    }

    #[tokio::test]
    async fn download_outputs_accepts_existing_dir_and_rejects_regular_file_dest_dir() {
        struct EmptyChannel;
        impl BlobChannel for EmptyChannel {
            async fn call(&self, _request: BlobRequest) -> Result<BlobReply, BlobError> {
                unreachable!("no blobs requested")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file_dest = dir.path().join("not_a_dir");
        std::fs::write(&file_dest, b"x").unwrap();
        let err = download_outputs(&EmptyChannel, &[], &file_dest)
            .await
            .unwrap_err();
        assert!(err.contains("not a directory"), "{err}");

        let real_dir = dir.path().join("real_dir");
        std::fs::create_dir(&real_dir).unwrap();
        let res = download_outputs(&EmptyChannel, &[], &real_dir)
            .await
            .expect("existing directory must succeed");
        assert!(res.is_empty());
    }

    #[tokio::test]
    async fn blob_connection_roundtrips_breaks_on_eof_aborts_on_drop_and_send_guard_arms() {
        // 1. Happy roundtrip through `BlobConnection` + `run_blob_reader`, then EOF triggers `break_with`.
        let (c, s) = tokio::io::duplex(8192);
        let conn = BlobConnection::new(MessageTransport::new(GridStream::Mock(c)));
        let mut srv = MessageTransport::new(GridStream::Mock(s));
        let want_id = BlobId::of(b"probe");

        let server_task = tokio::spawn(async move {
            let ClientMessage::BlobRequest { request } = srv.recv_msg().await.unwrap().unwrap()
            else {
                panic!("expected BlobRequest");
            };
            let BlobRequest::Missing { ids } = request else {
                panic!("expected Missing");
            };
            srv.send_msg(&ClientResponse::BlobReply {
                reply: BlobReply::Missing { ids },
            })
            .await
            .unwrap();
            // Wait for the second request, then drop server stream without replying (triggers EOF).
            let _: Option<ClientMessage> = srv.recv_msg().await.unwrap();
            drop(srv);
        });

        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            conn.call(BlobRequest::Missing { ids: vec![want_id] }),
        )
        .await
        .expect("first blob call must not hang")
        .expect("first blob call should succeed");
        assert_eq!(reply, BlobReply::Missing { ids: vec![want_id] });

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            conn.call(BlobRequest::Missing { ids: vec![want_id] }),
        )
        .await
        .expect("EOF must wake pending blob call via break_with")
        .unwrap_err();
        assert!(matches!(err, BlobError::Transport(_)), "{err:?}");
        server_task.await.unwrap();

        // Subsequent call must observe `pipeline.broken` set by `break_with`.
        let err2 = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            conn.call(BlobRequest::Missing { ids: vec![want_id] }),
        )
        .await
        .expect("subsequent call on broken pipeline must fail promptly")
        .unwrap_err();
        assert!(matches!(err2, BlobError::Transport(_)), "{err2:?}");

        // 2. `close()` shuts down cleanly; `Drop` aborts reader task.
        conn.close().await;

        let (c2, s2) = tokio::io::duplex(4096);
        let conn2 = BlobConnection::new(MessageTransport::new(GridStream::Mock(c2)));
        let mut srv2 = MessageTransport::new(GridStream::Mock(s2));
        drop(conn2);
        // Once `conn2` is dropped, reader + writer halves drop so server sees EOF promptly.
        let eof = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            srv2.recv_msg::<ClientMessage>(),
        )
        .await
        .expect("server must observe EOF after BlobConnection drop");
        assert!(matches!(eof, Ok(None) | Err(_)));

        // 3. `SendGuard::drop` breaks pipeline when dropped while armed.
        let p = SharedPipeline::default();
        {
            let _guard = SendGuard {
                pipeline: &p,
                armed: true,
            };
        }
        assert!(
            lock_pipeline(&p).broken.is_some(),
            "armed SendGuard::drop must mark pipeline broken"
        );
    }
}
