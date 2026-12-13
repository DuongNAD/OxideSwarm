//! Content-addressed blobs: the data plane behind task inputs and output files.
//!
//! A blob is the content of one file, named by its BLAKE3 hash ([`BlobId`]). The Master keeps
//! blobs in a bounded on-disk store, every worker keeps a bounded cache, and a blob that a peer
//! already holds is never sent to it again. Design record:
//! `docs/design/0006-content-addressed-data-plane.md`.
//!
//! * **Directories** travel as a [`TreeManifest`] (relative path -> blob id, size, executable
//!   bit), which is itself stored as a blob, plus the blobs of its files.
//! * **Inputs.** A task names them with [`TaskInput`]s (`Task::inputs`): a file blob or a tree
//!   manifest, and the sandbox path to place it at. The worker fetches the blobs it lacks from the
//!   Master before the run ([`crate::blob_transfer`]).
//! * **Outputs.** A task names the files to bring back with output patterns (`Task::output_globs`,
//!   see [`OutputPattern`]). The worker stores the files that match as blobs, uploads the ones the
//!   Master lacks, and lists them in `TaskResult::outputs` as [`BlobFile`]s.
//!
//! Paths in manifests, inputs and outputs are relative, `/`-separated and canonical
//! ([`validate_blob_path`]). Whoever creates a file from one checks it again on its own platform.

use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::cluster_auth::{hex_decode, hex_encode};

/// Largest encoded [`TreeManifest`] accepted, in bytes.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
/// Most entries (`files + symlinks + empty_dirs`) one [`TreeManifest`] may list.
pub const MAX_TREE_FILES: usize = 500_000;
/// Most symbolic links one [`TreeManifest`] may list.
pub const MAX_TREE_SYMLINKS: usize = 100_000;
/// Most total path and symlink-target bytes one [`TreeManifest`] may hold.
pub const MAX_TREE_PATH_BYTES: usize = 16 * 1024 * 1024;
/// Most total path and symlink-target segments one [`TreeManifest`] may hold.
pub const MAX_TREE_SEGMENTS: usize = 8 * 1024 * 1024;
/// Most entries in `Task::inputs`.
pub const MAX_TASK_INPUTS: usize = 1024;
/// Most entries in `Task::output_globs`.
pub const MAX_OUTPUT_PATTERNS: usize = 256;
/// Longest blob path or output pattern, in bytes.
pub const MAX_BLOB_PATH_BYTES: usize = 4096;
/// Longest single path segment, in bytes (the common file-name limit).
pub const MAX_PATH_SEGMENT_BYTES: usize = 255;
/// The [`TaskInput::path`] of a tree placed at the sandbox root itself.
pub const SANDBOX_ROOT: &str = ".";

/// First bytes of a legacy v1 encoded [`TreeManifest`].
const MANIFEST_MAGIC_V1: &[u8] = b"oxideswarm-tree/1\n";
/// First bytes of every v2 encoded [`TreeManifest`] (`oxideswarm-tree/2`, design 0039 W11).
const MANIFEST_MAGIC: &[u8] = b"oxideswarm-tree/2\n";

/// Returns a case-folded and canonically decomposed (Unicode NFD) representation of `s` for
/// comparing paths across case-insensitive and normalization-insensitive filesystems (macOS
/// APFS/HFS+ and Windows NTFS).
///
/// Maps characters through `char::to_lowercase`, `char::to_uppercase`, and `char::to_lowercase`
/// between NFD passes so multi-codepoint and archaic/contextual case folds (`ſ`/`s`, `ς`/`σ`,
/// `µ`/`μ`, `ẞ`/`ß`/`ss`, `K`/`k`, `ﬀ`/`ff`, `İ`/`i\u{307}`) collapse to a single canonical
/// form using `std` case tables.
pub fn fold_blob_path(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let nfd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd();
    let folded: String = nfd
        .normalize_iter(s.chars())
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect();
    nfd.normalize_iter(folded.chars()).collect()
}

/// BLAKE3 hash of a blob's content, its name everywhere. Text form: 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlobId(pub [u8; 32]);

impl BlobId {
    /// The id of `data`.
    pub fn of(data: &[u8]) -> Self {
        Self(*blake3::hash(data).as_bytes())
    }

    /// The 64-digit lowercase hex form.
    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }

    /// The first 12 hex digits, enough to tell blobs apart in a log line.
    pub fn short(&self) -> String {
        let mut hex = self.to_hex();
        hex.truncate(12);
        hex
    }

    /// Parses the 64-digit hex form (either case).
    pub fn from_hex(text: &str) -> Result<Self, String> {
        let text = text.trim();
        match hex_decode(text) {
            Some(bytes) if bytes.len() == 32 => {
                let mut id = [0u8; 32];
                id.copy_from_slice(&bytes);
                Ok(Self(id))
            }
            _ => Err(format!(
                "'{text}' is not a blob id (64 hexadecimal digits expected)"
            )),
        }
    }
}

impl fmt::Display for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlobId({})", self.short())
    }
}

impl FromStr for BlobId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

// JSON carries the hex form, bincode the 32 raw bytes.
impl Serialize for BlobId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.to_hex())
        } else {
            self.0.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for BlobId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let text = String::deserialize(deserializer)?;
            Self::from_hex(&text).map_err(serde::de::Error::custom)
        } else {
            <[u8; 32]>::deserialize(deserializer).map(Self)
        }
    }
}

/// Incremental BLAKE3 hashing of a blob that arrives in pieces.
#[derive(Default, Clone)]
pub struct BlobHasher(blake3::Hasher);

impl BlobHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// The id of everything passed to [`BlobHasher::update`] so far.
    pub fn finish(&self) -> BlobId {
        BlobId(*self.0.finalize().as_bytes())
    }
}

/// Hashes everything `reader` yields: its blob id and its length.
pub fn hash_reader<R: Read>(mut reader: R) -> std::io::Result<(BlobId, u64)> {
    let mut hasher = BlobHasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut len = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        len += n as u64;
    }
    Ok((hasher.finish(), len))
}

/// Opens `path` for reading without following a final symbolic link (`O_NOFOLLOW | O_NONBLOCK` on
/// Unix so a FIFO cannot block the open, `FILE_FLAG_OPEN_REPARSE_POINT` on Windows) and inspects
/// the open descriptor with `fstat` (`file.metadata()`), refusing anything that is not a regular
/// file.
pub fn open_regular_file_nofollow(
    path: &Path,
) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT = 0x0020_0000
        opts.custom_flags(0x0020_0000);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "symbolic links are not sent",
            ));
        }
        #[cfg(windows)]
        Err(e) => {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if let Ok(m) = std::fs::symlink_metadata(path) {
                if m.file_type().is_symlink()
                    || (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "symbolic links are not sent",
                    ));
                }
                if !m.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "not a regular file",
                    ));
                }
            }
            return Err(e);
        }
        #[cfg(not(windows))]
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    #[cfg(windows)]
    let is_reparse = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    };
    #[cfg(not(windows))]
    let is_reparse = false;
    if meta.file_type().is_symlink() || is_reparse {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "symbolic links are not sent",
        ));
    }
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok((file, meta))
}

/// Hashes the regular file at `path` without following a final symbolic link: its blob id and its
/// length.
pub fn hash_file(path: &Path) -> std::io::Result<(BlobId, u64)> {
    let (file, _) = open_regular_file_nofollow(path)?;
    hash_reader(file)
}

/// Checks that `path` is a canonical relative blob path: `/`-separated segments that are not
/// empty, `.` or `..`, and no backslash, colon or NUL anywhere. Rules that only one platform has
/// (Windows device names such as `CON`) are checked where the file is created, not here, so a
/// Unix project with a `src/aux.rs` can still be sent to a Unix worker.
pub fn validate_blob_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("a path cannot be empty".to_string());
    }
    if path.len() > MAX_BLOB_PATH_BYTES {
        return Err(format!(
            "path '{}…' is longer than {MAX_BLOB_PATH_BYTES} bytes",
            truncate_for_message(path)
        ));
    }
    if path.starts_with('/') {
        return Err(format!("path '{path}' is absolute; it must be relative"));
    }
    if let Some(c) = path.chars().find(|c| matches!(c, '\\' | ':' | '\0')) {
        return Err(format!(
            "path '{}' contains {:?}, which is not allowed in a relative path",
            path.escape_debug(),
            c
        ));
    }
    for segment in path.split('/') {
        match segment {
            "" => return Err(format!("path '{path}' has an empty segment")),
            "." | ".." => {
                return Err(format!(
                    "path '{path}' contains '{segment}'; it must be canonical and relative"
                ))
            }
            s if s.len() > MAX_PATH_SEGMENT_BYTES => {
                return Err(format!(
                    "path '{path}' has a segment longer than {MAX_PATH_SEGMENT_BYTES} bytes"
                ))
            }
            _ => {}
        }
    }
    Ok(())
}

fn truncate_for_message(text: &str) -> &str {
    let mut end = text.len().min(64);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Joins a [`TaskInput::path`] and a path inside a tree into one sandbox-relative path.
pub fn join_blob_path(base: &str, path: &str) -> String {
    if base == SANDBOX_ROOT {
        path.to_string()
    } else {
        format!("{base}/{path}")
    }
}

/// One file of a [`TreeManifest`] or of a task's outputs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobFile {
    /// Relative, canonical path ([`validate_blob_path`]).
    pub path: String,
    /// The file's content.
    pub id: BlobId,
    /// Length of the content in bytes.
    pub size: u64,
    /// Whether the file is created executable (mode 0755 instead of 0644 on Unix).
    #[serde(default)]
    pub executable: bool,
}

/// One symbolic link of a [`TreeManifest`] (`oxideswarm-tree/2`, design 0039 W11).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobSymlink {
    /// Relative, canonical path of the link inside the tree ([`validate_blob_path`]).
    pub path: String,
    /// Relative `/`-separated link target that stays inside the tree
    /// ([`validate_symlink_target`]).
    pub target: String,
}

/// Checks that `target` is a safe relative symbolic link target for a link at `link_path` inside
/// a tree, and returns the lexically resolved tree-relative path. Refuses empty targets, absolute
/// targets, backslashes, colons, NUL bytes, segments longer than [`MAX_PATH_SEGMENT_BYTES`], and
/// any `..` traversal that leaves the tree root or resolves to the tree root itself.
pub fn validate_symlink_target(link_path: &str, target: &str) -> Result<String, String> {
    validate_blob_path(link_path)?;
    if target.is_empty() {
        return Err(format!("symbolic link '{link_path}' has an empty target"));
    }
    if target.len() > MAX_BLOB_PATH_BYTES {
        return Err(format!(
            "symbolic link '{link_path}' target '{}…' is longer than {MAX_BLOB_PATH_BYTES} bytes",
            truncate_for_message(target)
        ));
    }
    if target.starts_with('/') {
        return Err(format!(
            "symbolic link '{link_path}' target '{target}' is absolute and leaves the tree"
        ));
    }
    if let Some(c) = target.chars().find(|c| matches!(c, '\\' | ':' | '\0')) {
        return Err(format!(
            "symbolic link '{link_path}' target '{}' contains {:?}, which is not allowed in a relative link target",
            target.escape_debug(),
            c
        ));
    }
    let mut resolved: Vec<&str> = link_path.split('/').collect();
    resolved.pop();
    for segment in target.split('/') {
        match segment {
            "" => {
                return Err(format!(
                    "symbolic link '{link_path}' target '{target}' has an empty segment"
                ))
            }
            "." => {}
            ".." => {
                if resolved.pop().is_none() {
                    return Err(format!(
                        "symbolic link '{link_path}' target '{target}' leaves the tree"
                    ));
                }
            }
            s if s.len() > MAX_PATH_SEGMENT_BYTES => {
                return Err(format!(
                    "symbolic link '{link_path}' target '{target}' has a segment longer than {MAX_PATH_SEGMENT_BYTES} bytes"
                ))
            }
            s => resolved.push(s),
        }
    }
    if resolved.is_empty() {
        return Err(format!(
            "symbolic link '{link_path}' target '{target}' points to the tree root itself"
        ));
    }
    let joined = resolved.join("/");
    if joined == link_path {
        return Err(format!(
            "symbolic link '{link_path}' target '{target}' points to itself"
        ));
    }
    Ok(joined)
}

/// A directory tree (`oxideswarm-tree/2`, design 0039 W11) as sorted lists of its regular files,
/// in-tree symbolic links, and empty directories. Non-empty directories exist as the parents of
/// files, symbolic links, or empty directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeManifest {
    files: Vec<BlobFile>,
    symlinks: Vec<BlobSymlink>,
    empty_dirs: Vec<String>,
}

impl TreeManifest {
    /// Builds a manifest from `files` in any order (with no symbolic links or empty directories).
    /// Fails on an invalid or duplicate path, on a file that is also the parent directory of
    /// another entry, and on more than [`MAX_TREE_FILES`] entries.
    pub fn new(files: Vec<BlobFile>) -> Result<Self, String> {
        Self::with_entries(files, Vec::new(), Vec::new())
    }

    /// Builds a manifest from `files`, `symlinks`, and `empty_dirs` in any order.
    pub fn with_entries(
        mut files: Vec<BlobFile>,
        mut symlinks: Vec<BlobSymlink>,
        mut empty_dirs: Vec<String>,
    ) -> Result<Self, String> {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        symlinks.sort_by(|a, b| a.path.cmp(&b.path));
        empty_dirs.sort();
        let manifest = Self {
            files,
            symlinks,
            empty_dirs,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn files(&self) -> &[BlobFile] {
        &self.files
    }

    pub fn symlinks(&self) -> &[BlobSymlink] {
        &self.symlinks
    }

    pub fn empty_dirs(&self) -> &[String] {
        &self.empty_dirs
    }

    pub fn into_files(self) -> Vec<BlobFile> {
        self.files
    }

    /// Total size of the files, in bytes.
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Returns `true` if `dir` is an empty directory or the parent directory of any entry in this
    /// manifest.
    pub fn has_dir(&self, dir: &str) -> bool {
        if self
            .empty_dirs
            .binary_search_by(|e| e.as_str().cmp(dir))
            .is_ok()
        {
            return true;
        }
        let has_descendant_file = {
            let idx = self
                .files
                .partition_point(|f| less_than_dir_slash(&f.path, dir));
            idx < self.files.len() && is_dir_prefix(dir, &self.files[idx].path)
        };
        if has_descendant_file {
            return true;
        }
        let has_descendant_link = {
            let idx = self
                .symlinks
                .partition_point(|s| less_than_dir_slash(&s.path, dir));
            idx < self.symlinks.len() && is_dir_prefix(dir, &self.symlinks[idx].path)
        };
        if has_descendant_link {
            return true;
        }
        let idx = self
            .empty_dirs
            .partition_point(|d| less_than_dir_slash(d, dir));
        idx < self.empty_dirs.len() && is_dir_prefix(dir, &self.empty_dirs[idx])
    }

    /// Returns `true` if this manifest uses `oxideswarm-tree/2` features (symbolic links or empty
    /// directories).
    pub fn is_v2(&self) -> bool {
        !self.symlinks.is_empty() || !self.empty_dirs.is_empty()
    }

    /// The canonical manifest encoding (`oxideswarm-tree/1` when there are no symbolic links or
    /// empty directories, `oxideswarm-tree/2` otherwise), which is what the manifest's blob id
    /// names.
    pub fn encode(&self) -> Vec<u8> {
        if self.is_v2() {
            let mut out = MANIFEST_MAGIC.to_vec();
            bincode::serialize_into(&mut out, &(&self.files, &self.symlinks, &self.empty_dirs))
                .expect("serializing a manifest into memory cannot fail");
            out
        } else {
            let mut out = MANIFEST_MAGIC_V1.to_vec();
            bincode::serialize_into(&mut out, &self.files)
                .expect("serializing a manifest into memory cannot fail");
            out
        }
    }

    /// The blob id of [`TreeManifest::encode`].
    pub fn id(&self) -> BlobId {
        BlobId::of(&self.encode())
    }

    /// Reads an encoded manifest (`oxideswarm-tree/2` or legacy `oxideswarm-tree/1`) and checks
    /// it like [`TreeManifest::with_entries`] does, and that it is in canonical order. Anything
    /// that arrived over the network goes through here.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(format!(
                "manifest of {} bytes exceeds the limit of {MAX_MANIFEST_BYTES} bytes",
                bytes.len()
            ));
        }
        use bincode::Options;
        let (files, symlinks, empty_dirs): (Vec<BlobFile>, Vec<BlobSymlink>, Vec<String>) =
            if let Some(body) = bytes.strip_prefix(MANIFEST_MAGIC) {
                bincode::DefaultOptions::new()
                    .with_fixint_encoding()
                    .with_limit(body.len() as u64)
                    .deserialize(body)
                    .map_err(|e| format!("corrupt directory manifest: {e}"))?
            } else if let Some(body) = bytes.strip_prefix(MANIFEST_MAGIC_V1) {
                let files: Vec<BlobFile> = bincode::DefaultOptions::new()
                    .with_fixint_encoding()
                    .with_limit(body.len() as u64)
                    .deserialize(body)
                    .map_err(|e| format!("corrupt directory manifest: {e}"))?;
                (files, Vec::new(), Vec::new())
            } else {
                return Err("not a directory manifest (unknown header)".to_string());
            };
        if files.windows(2).any(|w| w[0].path >= w[1].path)
            || symlinks.windows(2).any(|w| w[0].path >= w[1].path)
            || empty_dirs.windows(2).any(|w| w[0] >= w[1])
        {
            return Err("directory manifest is not sorted by path".to_string());
        }
        let manifest = Self {
            files,
            symlinks,
            empty_dirs,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<(), String> {
        let total = self
            .files
            .len()
            .saturating_add(self.symlinks.len())
            .saturating_add(self.empty_dirs.len());
        if total > MAX_TREE_FILES {
            return Err(format!(
                "directory has {total} files; at most {MAX_TREE_FILES} can be sent",
                total = total
            ));
        }
        if self.symlinks.len() > MAX_TREE_SYMLINKS {
            return Err(format!(
                "directory has {} symbolic links; at most {MAX_TREE_SYMLINKS} can be sent",
                self.symlinks.len()
            ));
        }

        let mut total_path_bytes: usize = 0;
        let mut total_segments: usize = 0;
        let mut add_budget = |s: &str| -> Result<(), String> {
            total_path_bytes = total_path_bytes.saturating_add(s.len());
            if total_path_bytes > MAX_TREE_PATH_BYTES {
                return Err(format!(
                    "directory manifest path data exceeds the {MAX_TREE_PATH_BYTES}-byte limit"
                ));
            }
            total_segments = total_segments.saturating_add(count_path_segments(s));
            if total_segments > MAX_TREE_SEGMENTS {
                return Err(format!(
                    "directory manifest exceeds the {MAX_TREE_SEGMENTS}-segment limit"
                ));
            }
            Ok(())
        };
        for file in &self.files {
            add_budget(&file.path)?;
        }
        for link in &self.symlinks {
            add_budget(&link.path)?;
            add_budget(&link.target)?;
        }
        for dir in &self.empty_dirs {
            add_budget(dir)?;
        }

        let mut entries: Vec<(&str, ExactEntryKind)> = Vec::with_capacity(total);
        let mut symlink_trie = FoldedSymlinkTrie::new();

        for file in &self.files {
            validate_blob_path(&file.path)?;
            entries.push((file.path.as_str(), ExactEntryKind::Leaf));
        }
        for link in &self.symlinks {
            validate_blob_path(&link.path)?;
            validate_symlink_target(&link.path, &link.target)?;
            entries.push((link.path.as_str(), ExactEntryKind::Leaf));
            symlink_trie.insert(&link.path)?;
        }
        for dir in &self.empty_dirs {
            validate_blob_path(dir)?;
            entries.push((dir.as_str(), ExactEntryKind::EmptyDir));
        }

        // Segment-order sort (`'/'` compares as `0u8`, before every valid segment byte) places
        // every ancestor directory immediately before its contiguous subtree, so duplicate paths
        // and leaf/empty-directory ancestor conflicts are adjacent in `entries`.
        entries.sort_unstable_by(|a, b| cmp_path_segments(a.0, b.0));
        for w in entries.windows(2) {
            let (prev_path, prev_kind) = w[0];
            let (next_path, _) = w[1];
            if prev_path == next_path {
                return Err(format!("path '{prev_path}' is listed twice"));
            }
            if is_dir_prefix(prev_path, next_path) {
                match prev_kind {
                    ExactEntryKind::Leaf => {
                        return Err(format!(
                            "'{prev_path}' is listed as a file and as the directory of '{next_path}'"
                        ));
                    }
                    ExactEntryKind::EmptyDir => {
                        return Err(format!(
                            "'{prev_path}' is listed as an empty directory and as the parent of '{next_path}'"
                        ));
                    }
                }
            }
        }

        if !symlink_trie.is_empty() {
            let mut last_parent: Option<&str> = None;
            for &(entry_path, _) in &entries {
                if let Some((parent, _)) = entry_path.rsplit_once('/') {
                    if last_parent != Some(parent) {
                        symlink_trie.check_no_symlink_ancestor(entry_path)?;
                        last_parent = Some(parent);
                    }
                }
            }
        }
        for link in &self.symlinks {
            check_no_symlink_traversal(&link.path, &link.target, &symlink_trie)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExactEntryKind {
    Leaf,
    EmptyDir,
}

#[inline]
fn count_path_segments(s: &str) -> usize {
    if s.is_empty() {
        0
    } else {
        1 + s.as_bytes().iter().filter(|&&b| b == b'/').count()
    }
}

#[inline]
fn is_dir_prefix(dir: &str, path: &str) -> bool {
    path.len() > dir.len()
        && path.as_bytes()[dir.len()] == b'/'
        && path.as_bytes()[..dir.len()] == *dir.as_bytes()
}

#[inline]
fn less_than_dir_slash(entry: &str, dir: &str) -> bool {
    let eb = entry.as_bytes();
    let db = dir.as_bytes();
    let common = eb.len().min(db.len());
    match eb[..common].cmp(&db[..common]) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => {
            if eb.len() <= db.len() {
                true
            } else {
                eb[db.len()] < b'/'
            }
        }
    }
}

#[inline]
fn cmp_path_segments(a: &str, b: &str) -> std::cmp::Ordering {
    for (&ba, &bb) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        let ka = if ba == b'/' { 0 } else { ba };
        let kb = if bb == b'/' { 0 } else { bb };
        match ka.cmp(&kb) {
            std::cmp::Ordering::Equal => {}
            ord => return ord,
        }
    }
    a.len().cmp(&b.len())
}

const NONE_U32: u32 = u32::MAX;

#[derive(Debug, Default)]
struct SegmentInterner {
    map: std::collections::HashMap<Box<str>, u32>,
    last_short: Option<([u8; 16], u8, u32)>,
}

impl SegmentInterner {
    #[inline]
    fn is_already_folded_ascii(s: &str) -> bool {
        s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase())
    }

    #[inline]
    fn check_last_short(&self, segment: &str) -> Option<u32> {
        if let Some((buf, len, id)) = self.last_short {
            if len as usize == segment.len() && &buf[..len as usize] == segment.as_bytes() {
                return Some(id);
            }
        }
        None
    }

    #[inline]
    fn record_last_short(&mut self, segment: &str, id: u32) {
        if segment.len() <= 16 {
            let mut buf = [0u8; 16];
            buf[..segment.len()].copy_from_slice(segment.as_bytes());
            self.last_short = Some((buf, segment.len() as u8, id));
        }
    }

    fn intern_folded(&mut self, segment: &str) -> u32 {
        if let Some(id) = self.check_last_short(segment) {
            return id;
        }
        let id = if Self::is_already_folded_ascii(segment) {
            if let Some(&id) = self.map.get(segment) {
                id
            } else {
                let id = self.map.len() as u32;
                self.map.insert(segment.into(), id);
                id
            }
        } else {
            let folded = fold_blob_path(segment);
            if let Some(&id) = self.map.get(folded.as_str()) {
                id
            } else {
                let id = self.map.len() as u32;
                self.map.insert(folded.into_boxed_str(), id);
                id
            }
        };
        self.record_last_short(segment, id);
        id
    }

    fn lookup_folded(&self, segment: &str) -> Option<u32> {
        if let Some(id) = self.check_last_short(segment) {
            return Some(id);
        }
        if Self::is_already_folded_ascii(segment) {
            self.map.get(segment).copied()
        } else {
            let folded = fold_blob_path(segment);
            self.map.get(folded.as_str()).copied()
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SymlinkTrieNode {
    parent: u32,
    link_idx: u32,
    first_child_seg: u32,
    first_child_node: u32,
}

impl Default for SymlinkTrieNode {
    fn default() -> Self {
        Self {
            parent: NONE_U32,
            link_idx: NONE_U32,
            first_child_seg: NONE_U32,
            first_child_node: NONE_U32,
        }
    }
}

/// Interned prefix trie of case- and Unicode-folded symbolic link paths
/// (`(parent_id, folded_segment_id) -> id`), using a flat node arena with inline first-child slots
/// and a single shared overflow map so single-child chains allocate no hash maps.
#[derive(Debug)]
pub struct FoldedSymlinkTrie<'a> {
    nodes: Vec<SymlinkTrieNode>,
    overflow_children: std::collections::HashMap<(u32, u32), u32>,
    interner: SegmentInterner,
    links: Vec<&'a str>,
    link_parents: std::collections::HashMap<&'a str, (u32, usize)>,
    last_parent: Option<(&'a str, u32, usize)>,
}

impl<'a> Default for FoldedSymlinkTrie<'a> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> FoldedSymlinkTrie<'a> {
    /// Creates an empty folded symbolic-link trie with root node `0`.
    pub fn new() -> Self {
        Self {
            nodes: vec![SymlinkTrieNode::default()],
            overflow_children: std::collections::HashMap::new(),
            interner: SegmentInterner::default(),
            links: Vec::new(),
            link_parents: std::collections::HashMap::new(),
            last_parent: None,
        }
    }

    /// Returns `true` when no symbolic links have been inserted.
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    fn ensure_child(&mut self, parent: u32, segment: &str) -> u32 {
        let seg_id = self.interner.intern_folded(segment);
        let p = &self.nodes[parent as usize];
        if p.first_child_seg == seg_id {
            return p.first_child_node;
        }
        if p.first_child_seg != NONE_U32 {
            if let Some(&next) = self.overflow_children.get(&(parent, seg_id)) {
                return next;
            }
        }
        let next = self.nodes.len() as u32;
        self.nodes.push(SymlinkTrieNode {
            parent,
            link_idx: NONE_U32,
            first_child_seg: NONE_U32,
            first_child_node: NONE_U32,
        });
        let p_mut = &mut self.nodes[parent as usize];
        if p_mut.first_child_seg == NONE_U32 {
            p_mut.first_child_seg = seg_id;
            p_mut.first_child_node = next;
        } else {
            self.overflow_children.insert((parent, seg_id), next);
        }
        next
    }

    /// Inserts `link_path` into the trie, returning `Err` if another symbolic link already
    /// occupies the same case- and Unicode-folded path.
    pub fn insert(&mut self, link_path: &'a str) -> Result<(), String> {
        let (parent_node, parent_depth, leaf_seg) = match link_path.rsplit_once('/') {
            Some((parent_str, leaf)) => {
                let (pnode, pdepth) = match self.last_parent {
                    Some((prev_str, prev_node, prev_depth)) if prev_str == parent_str => {
                        (prev_node, prev_depth)
                    }
                    _ => {
                        let mut node = 0u32;
                        let mut depth = 0usize;
                        for seg in parent_str.split('/') {
                            node = self.ensure_child(node, seg);
                            depth += 1;
                        }
                        self.last_parent = Some((parent_str, node, depth));
                        (node, depth)
                    }
                };
                (pnode, pdepth, leaf)
            }
            None => (0u32, 0usize, link_path),
        };
        let node = self.ensure_child(parent_node, leaf_seg);
        if let Some(prev) = self.link_at(node) {
            return Err(format!(
                "symbolic link '{link_path}' collides with symbolic link '{prev}' after case/Unicode folding"
            ));
        }
        let link_idx = self.links.len() as u32;
        self.links.push(link_path);
        self.nodes[node as usize].link_idx = link_idx;
        self.link_parents
            .insert(link_path, (parent_node, parent_depth));
        Ok(())
    }

    #[inline]
    fn has_children(&self, node: u32) -> bool {
        self.nodes[node as usize].first_child_seg != NONE_U32
    }

    #[inline]
    fn child(&self, parent: u32, segment: &str) -> Option<u32> {
        let p = &self.nodes[parent as usize];
        if p.first_child_seg == NONE_U32 {
            return None;
        }
        let seg_id = self.interner.lookup_folded(segment)?;
        if p.first_child_seg == seg_id {
            Some(p.first_child_node)
        } else {
            self.overflow_children.get(&(parent, seg_id)).copied()
        }
    }

    #[inline]
    fn link_at(&self, node: u32) -> Option<&'a str> {
        let idx = self.nodes[node as usize].link_idx;
        if idx == NONE_U32 {
            None
        } else {
            Some(self.links[idx as usize])
        }
    }

    /// Checks that no proper ancestor directory of `entry_path` is a symbolic link in the trie.
    pub fn check_no_symlink_ancestor(&self, entry_path: &str) -> Result<(), String> {
        let mut node = 0u32;
        let mut segs = entry_path.split('/').peekable();
        while let Some(seg) = segs.next() {
            if segs.peek().is_none() || !self.has_children(node) {
                break;
            }
            let Some(next) = self.child(node, seg) else {
                break;
            };
            if let Some(link_path) = self.link_at(next) {
                return Err(format!(
                    "'{link_path}' is listed as a symbolic link and as the directory of '{entry_path}'"
                ));
            }
            node = next;
        }
        Ok(())
    }
}

/// Checks in $O(|\text{link\_path}| + |\text{target}|)$ time that resolving `target` from the
/// parent directory of `link_path` never steps onto or through any symbolic link in `trie`
/// (compared after [`fold_blob_path`] case-folding and Unicode NFD decomposition).
pub fn check_no_symlink_traversal(
    link_path: &str,
    target: &str,
    trie: &FoldedSymlinkTrie<'_>,
) -> Result<(), String> {
    let mut node: u32 = 0;
    let mut depth: usize = 0;
    let mut off_trie_depth: usize = 0;

    if let Some(&(parent_node, parent_depth)) = trie.link_parents.get(link_path) {
        node = parent_node;
        depth = parent_depth;
        let mut cur = parent_node;
        while trie.nodes[cur as usize].parent != NONE_U32 {
            if let Some(other) = trie.link_at(cur) {
                return Err(format!(
                    "symbolic link '{link_path}' sits under symbolic link '{other}'"
                ));
            }
            cur = trie.nodes[cur as usize].parent;
        }
    } else {
        let mut link_segs = link_path.split('/').peekable();
        while let Some(seg) = link_segs.next() {
            if link_segs.peek().is_none() {
                break;
            }
            depth += 1;
            if off_trie_depth > 0 || !trie.has_children(node) {
                off_trie_depth += 1;
            } else if let Some(next) = trie.child(node, seg) {
                if let Some(other) = trie.link_at(next) {
                    return Err(format!(
                        "symbolic link '{link_path}' sits under symbolic link '{other}'"
                    ));
                }
                node = next;
            } else {
                off_trie_depth = 1;
            }
        }
    }

    for segment in target.split('/') {
        match segment {
            "" => {
                return Err(format!(
                    "symbolic link '{link_path}' target '{target}' has an empty segment"
                ))
            }
            "." => {}
            ".." => {
                if depth == 0 {
                    return Err(format!(
                        "symbolic link '{link_path}' target '{target}' leaves the tree"
                    ));
                }
                depth -= 1;
                if off_trie_depth > 0 {
                    off_trie_depth -= 1;
                } else {
                    let parent = trie.nodes[node as usize].parent;
                    debug_assert!(parent != NONE_U32, "non-root trie node has parent");
                    node = parent;
                }
            }
            s => {
                depth += 1;
                if off_trie_depth > 0 || !trie.has_children(node) {
                    off_trie_depth += 1;
                } else if let Some(next) = trie.child(node, s) {
                    if let Some(other) = trie.link_at(next) {
                        return Err(format!(
                            "symbolic link '{link_path}' target '{target}' traverses through symbolic link '{other}'"
                        ));
                    }
                    node = next;
                } else {
                    off_trie_depth = 1;
                }
            }
        }
    }
    if depth == 0 {
        return Err(format!(
            "symbolic link '{link_path}' target '{target}' points to the tree root itself"
        ));
    }
    Ok(())
}

const PATH_NODE_NONE: u8 = 0;
const PATH_NODE_DIR: u8 = 1;
const PATH_NODE_LEAF: u8 = 2;

#[derive(Debug, Clone, Copy)]
struct PathTrieNode {
    kind: u8,
    first_child_seg: u32,
    first_child_node: u32,
}

impl Default for PathTrieNode {
    fn default() -> Self {
        Self {
            kind: PATH_NODE_NONE,
            first_child_seg: NONE_U32,
            first_child_node: NONE_U32,
        }
    }
}

/// Compact node-ID trie of case- and Unicode-folded manifest paths (`files`, `symlinks`, and
/// `empty_dirs`), used by the worker to detect case/normalization collisions and to query folded
/// manifest directories without allocating prefix strings.
#[derive(Debug)]
pub struct FoldedPathTrie {
    nodes: Vec<PathTrieNode>,
    overflow_children: std::collections::HashMap<(u32, u32), u32>,
    interner: SegmentInterner,
}

impl Default for FoldedPathTrie {
    fn default() -> Self {
        Self::new()
    }
}

impl FoldedPathTrie {
    /// Creates an empty folded path trie with root node `0`.
    pub fn new() -> Self {
        Self {
            nodes: vec![PathTrieNode::default()],
            overflow_children: std::collections::HashMap::new(),
            interner: SegmentInterner::default(),
        }
    }

    fn ensure_child(&mut self, parent: u32, segment: &str) -> u32 {
        let seg_id = self.interner.intern_folded(segment);
        let p = &self.nodes[parent as usize];
        if p.first_child_seg == seg_id {
            return p.first_child_node;
        }
        if p.first_child_seg != NONE_U32 {
            if let Some(&next) = self.overflow_children.get(&(parent, seg_id)) {
                return next;
            }
        }
        let next = self.nodes.len() as u32;
        self.nodes.push(PathTrieNode::default());
        let p_mut = &mut self.nodes[parent as usize];
        if p_mut.first_child_seg == NONE_U32 {
            p_mut.first_child_seg = seg_id;
            p_mut.first_child_node = next;
        } else {
            self.overflow_children.insert((parent, seg_id), next);
        }
        next
    }

    fn insert_path<'a>(
        &mut self,
        path: &'a str,
        is_leaf: bool,
        last_parent: &mut Option<(&'a str, u32)>,
    ) -> Result<(), (String, String)> {
        let (parent_node, final_seg) = match path.rsplit_once('/') {
            Some((parent_str, leaf_seg)) => {
                let pnode = match *last_parent {
                    Some((prev_str, prev_node)) if prev_str == parent_str => prev_node,
                    _ => {
                        let mut node = 0u32;
                        let mut pos = 0usize;
                        for seg in parent_str.split('/') {
                            let seg_end = pos + seg.len();
                            node = self.ensure_child(node, seg);
                            if self.nodes[node as usize].kind == PATH_NODE_LEAF {
                                return Err((path.to_string(), fold_blob_path(&path[..seg_end])));
                            }
                            self.nodes[node as usize].kind = PATH_NODE_DIR;
                            pos = seg_end + 1;
                        }
                        *last_parent = Some((parent_str, node));
                        node
                    }
                };
                (pnode, leaf_seg)
            }
            None => (0u32, path),
        };
        let node = self.ensure_child(parent_node, final_seg);
        if self.nodes[node as usize].kind != PATH_NODE_NONE {
            return Err((path.to_string(), fold_blob_path(path)));
        }
        self.nodes[node as usize].kind = if is_leaf {
            PATH_NODE_LEAF
        } else {
            PATH_NODE_DIR
        };
        Ok(())
    }

    /// Builds a [`FoldedPathTrie`] over all entries of `manifest`, returning `Err((path,
    /// folded_collision))` if any two entries or directory prefixes collide after case and Unicode
    /// NFD folding.
    pub fn from_manifest(manifest: &TreeManifest) -> Result<Self, (String, String)> {
        let mut trie = Self::new();
        let mut last_parent: Option<(&str, u32)> = None;
        for p in manifest
            .files()
            .iter()
            .map(|f| f.path.as_str())
            .chain(manifest.symlinks().iter().map(|s| s.path.as_str()))
        {
            trie.insert_path(p, true, &mut last_parent)?;
        }
        for d in manifest.empty_dirs() {
            trie.insert_path(d.as_str(), false, &mut last_parent)?;
        }
        Ok(trie)
    }

    /// Returns `true` if `path` matches any directory in the manifest after case and Unicode NFD
    /// folding.
    pub fn contains_dir(&self, path: &str) -> bool {
        if self.nodes.is_empty() {
            return false;
        }
        let mut node = 0u32;
        for seg in path.split('/') {
            let p = &self.nodes[node as usize];
            if p.first_child_seg == NONE_U32 {
                return false;
            }
            let Some(seg_id) = self.interner.lookup_folded(seg) else {
                return false;
            };
            if p.first_child_seg == seg_id {
                node = p.first_child_node;
            } else if let Some(&next) = self.overflow_children.get(&(node, seg_id)) {
                node = next;
            } else {
                return false;
            }
        }
        self.nodes[node as usize].kind == PATH_NODE_DIR
    }
}

/// Where a [`TaskInput`] comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputSource {
    /// One file: blob `id` of `size` bytes.
    File {
        id: BlobId,
        size: u64,
        executable: bool,
    },
    /// A directory: the [`TreeManifest`] stored as blob `manifest`, `manifest_size` bytes long.
    Tree {
        manifest: BlobId,
        manifest_size: u64,
    },
}

/// Content placed into the task sandbox before the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskInput {
    /// Where it goes, relative to the sandbox: the file's own path, or the directory a tree's
    /// files are placed in ([`SANDBOX_ROOT`] for the sandbox itself).
    pub path: String,
    pub source: InputSource,
}

impl TaskInput {
    pub fn file(path: impl Into<String>, id: BlobId, size: u64, executable: bool) -> Self {
        Self {
            path: path.into(),
            source: InputSource::File {
                id,
                size,
                executable,
            },
        }
    }

    pub fn tree(path: impl Into<String>, manifest: BlobId, manifest_size: u64) -> Self {
        Self {
            path: path.into(),
            source: InputSource::Tree {
                manifest,
                manifest_size,
            },
        }
    }

    /// The blob this input names directly: the file, or the tree's manifest.
    pub fn blob_id(&self) -> BlobId {
        match self.source {
            InputSource::File { id, .. } => id,
            InputSource::Tree { manifest, .. } => manifest,
        }
    }

    /// Checks the destination path ([`SANDBOX_ROOT`] is only allowed for a tree).
    pub fn validate(&self) -> Result<(), String> {
        let is_tree = matches!(self.source, InputSource::Tree { .. });
        if is_tree && self.path == SANDBOX_ROOT {
            return Ok(());
        }
        validate_blob_path(&self.path).map_err(|e| format!("input destination: {e}"))
    }
}

/// Checks a task's inputs: at most [`MAX_TASK_INPUTS`], valid destinations, no destination used
/// twice.
pub fn validate_task_inputs(inputs: &[TaskInput]) -> Result<(), String> {
    if inputs.len() > MAX_TASK_INPUTS {
        return Err(format!(
            "a task can have at most {MAX_TASK_INPUTS} inputs, this one has {}",
            inputs.len()
        ));
    }
    let mut seen = HashSet::with_capacity(inputs.len());
    for input in inputs {
        input.validate()?;
        if !seen.insert(input.path.as_str()) {
            return Err(format!("input destination '{}' is used twice", input.path));
        }
    }
    Ok(())
}

/// One segment of an [`OutputPattern`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum PatternSegment {
    /// Matches exactly this name.
    Literal(String),
    /// A name with `*` (any run of characters, possibly empty) and `?` (one character).
    Wildcard(String),
    /// `**`: any number of directories, including none.
    AnyDepth,
}

/// A sandbox-relative pattern naming output files (`Task::output_globs`).
///
/// Segments are separated by `/` (a `\` counts as `/`). In a segment `*` matches any run of
/// characters and `?` one character, `/` excepted; a segment that is exactly `**` matches any
/// number of directories. `*` also matches names that start with a dot. A pattern selects every
/// file it matches **and every file inside a directory it matches**, so `target/release` brings
/// back that whole directory and `logs/*.txt` only the text files directly in `logs`.
///
/// Patterns are relative: a leading `/`, a drive letter or `:`, NUL and `..` are refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPattern {
    text: String,
    segments: Vec<PatternSegment>,
}

impl OutputPattern {
    pub fn parse(pattern: &str) -> Result<Self, String> {
        let text = pattern.trim();
        if text.is_empty() {
            return Err("an output pattern cannot be empty".to_string());
        }
        if text.len() > MAX_BLOB_PATH_BYTES {
            return Err(format!(
                "output pattern '{}…' is longer than {MAX_BLOB_PATH_BYTES} bytes",
                truncate_for_message(text)
            ));
        }
        if text.contains('\0') {
            return Err("an output pattern cannot contain NUL".to_string());
        }
        let normalized = text.replace('\\', "/");
        if normalized.starts_with('/') {
            return Err(format!(
                "output pattern '{text}' is absolute; it must be relative to the task sandbox"
            ));
        }
        if normalized.contains(':') {
            return Err(format!(
                "output pattern '{text}' contains ':' (drive letters are not allowed)"
            ));
        }
        let mut segments = Vec::new();
        for raw in normalized.split('/') {
            match raw {
                "" | "." => continue,
                ".." => {
                    return Err(format!(
                        "output pattern '{text}' contains '..'; it must stay in the sandbox"
                    ))
                }
                "**" => {
                    // `**/**` matches what one `**` matches.
                    if segments.last() != Some(&PatternSegment::AnyDepth) {
                        segments.push(PatternSegment::AnyDepth);
                    }
                }
                s if s.contains(['*', '?']) => segments.push(PatternSegment::Wildcard(s.into())),
                s => segments.push(PatternSegment::Literal(s.into())),
            }
        }
        if segments.is_empty() {
            return Err(format!(
                "output pattern '{text}' names the sandbox itself; name the files or directories to bring back"
            ));
        }
        Ok(Self {
            text: text.to_string(),
            segments,
        })
    }

    /// The pattern as given.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// True when the pattern has no wildcard: it names one file or directory.
    pub fn is_literal(&self) -> bool {
        self.segments
            .iter()
            .all(|s| matches!(s, PatternSegment::Literal(_)))
    }

    /// The leading segments without wildcards, joined with `/` (empty when the first segment has
    /// one): the directory below which every selected file lies.
    pub fn literal_prefix(&self) -> String {
        let mut prefix = Vec::new();
        for segment in &self.segments {
            match segment {
                PatternSegment::Literal(name) => prefix.push(name.as_str()),
                _ => break,
            }
        }
        prefix.join("/")
    }

    /// Whether the canonical relative file path `path` is selected: matched by the pattern
    /// itself, or inside a directory the pattern matches.
    pub fn selects(&self, path: &str) -> bool {
        let parts: Vec<&str> = path.split('/').collect();
        match_any_prefix(&self.segments, &parts)
    }
}

impl fmt::Display for OutputPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// Checks a task's output patterns: at most [`MAX_OUTPUT_PATTERNS`], each one valid.
pub fn validate_output_patterns(patterns: &[String]) -> Result<(), String> {
    if patterns.len() > MAX_OUTPUT_PATTERNS {
        return Err(format!(
            "a task can have at most {MAX_OUTPUT_PATTERNS} output patterns, this one has {}",
            patterns.len()
        ));
    }
    for pattern in patterns {
        OutputPattern::parse(pattern)?;
    }
    Ok(())
}

/// Returns `true` iff `pattern` matches some non-empty prefix `parts[..len]` (`1 <= len <= parts.len()`).
///
/// Uses iterative `O(|pattern| * |parts|)` dynamic programming with `O(|parts|)` scratch space so
/// patterns with multiple non-adjacent `**` segments cannot trigger exponential backtracking or
/// deep call-stack recursion.
fn match_any_prefix(pattern: &[PatternSegment], parts: &[&str]) -> bool {
    let n = parts.len();
    if n == 0 {
        return false;
    }
    // `dp[j]` is `true` iff the processed prefix of `pattern` matches `parts[..j]`.
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for seg in pattern {
        match seg {
            PatternSegment::AnyDepth => {
                let mut reachable = false;
                for slot in &mut dp {
                    if *slot {
                        reachable = true;
                    } else if reachable {
                        *slot = true;
                    }
                }
            }
            PatternSegment::Literal(_) | PatternSegment::Wildcard(_) => {
                for j in (1..=n).rev() {
                    dp[j] = dp[j - 1] && match_segment(seg, parts[j - 1]);
                }
                dp[0] = false;
            }
        }
        if !dp.iter().any(|&matched| matched) {
            return false;
        }
    }
    dp[1..].iter().any(|&matched| matched)
}

fn match_segment(segment: &PatternSegment, name: &str) -> bool {
    match segment {
        PatternSegment::Literal(literal) => literal == name,
        PatternSegment::Wildcard(wildcard) => wildcard_match(wildcard, name),
        PatternSegment::AnyDepth => true,
    }
}

/// `*` / `?` matching of one name, with the usual single backtracking point.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((star_p, star_n)) = star {
            p = star_p + 1;
            n = star_n + 1;
            star = Some((star_p, star_n + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

// LV-4: cfg(unix) libc::mkfifo fixture in tests (production code in blob.rs stays denied).
#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;

    fn file(path: &str, content: &[u8]) -> BlobFile {
        BlobFile {
            path: path.to_string(),
            id: BlobId::of(content),
            size: content.len() as u64,
            executable: false,
        }
    }

    #[test]
    fn blob_id_is_blake3_and_round_trips_through_hex() {
        let id = BlobId::of(b"abc");
        assert_eq!(
            id.to_hex(),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85",
            "BLAKE3 test vector for \"abc\""
        );
        assert_eq!(BlobId::from_hex(&id.to_hex()).unwrap(), id);
        assert_eq!(BlobId::from_hex(&id.to_hex().to_uppercase()).unwrap(), id);
        assert_eq!(id.short().len(), 12);
        assert!(BlobId::from_hex("abcd").is_err());
        assert!(BlobId::from_hex(&"g".repeat(64)).is_err());
    }

    #[test]
    fn blob_id_is_hex_in_json_and_32_raw_bytes_in_bincode() {
        let id = BlobId::of(b"payload");
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{}\"", id.to_hex()));
        assert_eq!(serde_json::from_str::<BlobId>(&json).unwrap(), id);

        let bin = bincode::serialize(&id).unwrap();
        assert_eq!(bin.len(), 32);
        assert_eq!(bincode::deserialize::<BlobId>(&bin).unwrap(), id);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: too slow under the interpreter")]
    fn streaming_hash_matches_one_shot_hash() {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let (id, len) = hash_reader(std::io::Cursor::new(&data)).unwrap();
        assert_eq!(id, BlobId::of(&data));
        assert_eq!(len, data.len() as u64);

        let mut hasher = BlobHasher::new();
        for piece in data.chunks(7919) {
            hasher.update(piece);
        }
        assert_eq!(hasher.finish(), id);
    }

    #[test]
    fn blob_paths_must_be_canonical_and_relative() {
        for good in [
            "a",
            "src/main.rs",
            "dir/sub/file.tar.gz",
            ".hidden",
            "src/aux.rs",
        ] {
            assert!(validate_blob_path(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "a//b",
            "a/",
            "./a",
            "a/./b",
            "../a",
            "a/../b",
            "a\\b",
            "C:/x",
            "a:b",
            "nul\0byte",
        ] {
            assert!(validate_blob_path(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(validate_blob_path(&"x".repeat(MAX_PATH_SEGMENT_BYTES + 1)).is_err());
        let long = vec!["seg"; MAX_BLOB_PATH_BYTES / 4 + 1].join("/");
        assert!(validate_blob_path(&long).is_err());
    }

    #[test]
    fn manifest_round_trips_and_its_id_names_the_canonical_encoding() {
        let a = TreeManifest::new(vec![
            file("src/main.rs", b"fn main() {}"),
            file("Cargo.toml", b"[package]"),
            file("src/lib/mod.rs", b""),
        ])
        .unwrap();
        // Input order does not matter: the manifest is sorted, so its id is stable.
        let b = TreeManifest::new(vec![
            file("src/lib/mod.rs", b""),
            file("src/main.rs", b"fn main() {}"),
            file("Cargo.toml", b"[package]"),
        ])
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(a.id(), b.id());
        assert_eq!(a.files()[0].path, "Cargo.toml");
        assert_eq!(a.total_size(), 12 + 9);

        let decoded = TreeManifest::decode(&a.encode()).unwrap();
        assert_eq!(decoded, a);

        let changed = TreeManifest::new(vec![
            file("src/main.rs", b"fn main() { }"),
            file("Cargo.toml", b"[package]"),
            file("src/lib/mod.rs", b""),
        ])
        .unwrap();
        assert_ne!(changed.id(), a.id(), "a changed file changes the tree id");
    }

    #[test]
    fn manifest_refuses_duplicates_escapes_and_file_directory_clashes() {
        assert!(TreeManifest::new(vec![file("a", b"1"), file("a", b"2")]).is_err());
        assert!(TreeManifest::new(vec![file("../a", b"1")]).is_err());
        assert!(TreeManifest::new(vec![file("/a", b"1")]).is_err());
        let clash = TreeManifest::new(vec![file("a", b"1"), file("a/b", b"2")]).unwrap_err();
        assert!(clash.contains("directory"), "{clash}");
        // `a.txt` sorts between `a` and `a/b`; the clash must still be found.
        assert!(TreeManifest::new(vec![
            file("a", b"1"),
            file("a.txt", b"3"),
            file("a/b", b"2")
        ])
        .is_err());
        assert!(TreeManifest::new(vec![file("a.txt", b"3"), file("a/b", b"2")]).is_ok());
    }

    #[test]
    fn manifest_decode_refuses_tampered_input() {
        let manifest = TreeManifest::new(vec![file("x", b"1"), file("y", b"2")]).unwrap();
        let encoded = manifest.encode();
        assert!(encoded.starts_with(b"oxideswarm-tree/1\n"));
        assert!(!manifest.is_v2());

        assert!(TreeManifest::decode(b"not a manifest").is_err());
        assert!(TreeManifest::decode(&encoded[..encoded.len() - 3]).is_err());

        // Legacy v1 manifests still decode cleanly.
        let mut v1 = MANIFEST_MAGIC_V1.to_vec();
        bincode::serialize_into(&mut v1, &manifest.files()).unwrap();
        assert_eq!(TreeManifest::decode(&v1).unwrap(), manifest);

        // Unsorted lists are refused, so one tree has exactly one id.
        let mut unsorted = MANIFEST_MAGIC.to_vec();
        bincode::serialize_into(
            &mut unsorted,
            &(
                vec![manifest.files()[1].clone(), manifest.files()[0].clone()],
                Vec::<BlobSymlink>::new(),
                Vec::<String>::new(),
            ),
        )
        .unwrap();
        assert!(TreeManifest::decode(&unsorted)
            .unwrap_err()
            .contains("sorted"));

        // A path that escapes is refused even when it arrives encoded.
        let mut escaping = MANIFEST_MAGIC.to_vec();
        bincode::serialize_into(
            &mut escaping,
            &(
                vec![file("../../etc/passwd", b"x")],
                Vec::<BlobSymlink>::new(),
                Vec::<String>::new(),
            ),
        )
        .unwrap();
        assert!(TreeManifest::decode(&escaping).is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: asserts a wall-clock bound")]
    fn manifest_v2_symlinks_and_empty_dirs_round_trip_and_refuse_escapes() {
        let m = TreeManifest::with_entries(
            vec![file("src/lib.rs", b"pub fn f() {}")],
            vec![
                BlobSymlink {
                    path: "src/alias.rs".to_string(),
                    target: "lib.rs".to_string(),
                },
                BlobSymlink {
                    path: "sub/deep/up.rs".to_string(),
                    target: "../../src/lib.rs".to_string(),
                },
            ],
            vec!["empty/leaf".to_string(), "scratch".to_string()],
        )
        .unwrap();
        let encoded = m.encode();
        assert!(encoded.starts_with(b"oxideswarm-tree/2\n"));
        assert!(m.is_v2());
        let decoded = TreeManifest::decode(&encoded).unwrap();
        assert_eq!(decoded, m);
        assert_eq!(decoded.symlinks().len(), 2);
        assert_eq!(decoded.empty_dirs(), &["empty/leaf", "scratch"]);

        // Links that leave the tree are refused.
        for (link_path, bad_target) in [
            ("escape", "../outside"),
            ("a/b/escape", "../../../outside"),
            ("abs", "/etc/passwd"),
            ("win", "C:/Windows/System32"),
            ("backslash", "..\\outside"),
            ("root_self", "."),
            ("sub/root", ".."),
            ("self_link", "self_link"),
            ("sub/self_link", "../sub/self_link"),
        ] {
            let res = TreeManifest::with_entries(
                vec![],
                vec![BlobSymlink {
                    path: link_path.to_string(),
                    target: bad_target.to_string(),
                }],
                vec![],
            );
            assert!(
                res.is_err(),
                "expected ({link_path} -> {bad_target}) to be refused"
            );
        }

        // Multi-hop symlink chain that escapes when followed step-by-step is refused.
        let chain_escape = TreeManifest::with_entries(
            vec![],
            vec![
                BlobSymlink {
                    path: "a/b/up".to_string(),
                    target: "..".to_string(), // resolves to "a" (depth 1)
                },
                BlobSymlink {
                    path: "hop".to_string(),
                    target: "a/b/up/../..".to_string(),
                },
            ],
            vec![],
        );
        assert!(chain_escape.is_err(), "multi-hop escape must be refused");

        // Case-folded multi-hop symlink chain (`a/b/up -> ..` and `hop -> A/B/UP/../..`) is refused.
        let case_chain_escape = TreeManifest::with_entries(
            vec![],
            vec![
                BlobSymlink {
                    path: "a/b/up".to_string(),
                    target: "..".to_string(),
                },
                BlobSymlink {
                    path: "hop".to_string(),
                    target: "A/B/UP/../..".to_string(),
                },
            ],
            vec![],
        );
        assert!(
            case_chain_escape.is_err(),
            "case-folded link traversal must be refused"
        );

        // Unicode NFC/NFD multi-hop symlink traversal (`caf\u{00e9}/up -> ..` and
        // `hop -> cafe\u{0301}/up/../..`) is refused.
        let unicode_chain_escape = TreeManifest::with_entries(
            vec![],
            vec![
                BlobSymlink {
                    path: "caf\u{00e9}/up".to_string(),
                    target: "..".to_string(),
                },
                BlobSymlink {
                    path: "hop".to_string(),
                    target: "cafe\u{0301}/up/../..".to_string(),
                },
            ],
            vec![],
        );
        assert!(
            unicode_chain_escape.is_err(),
            "Unicode NFC/NFD link traversal must be refused"
        );

        // Symlink loop is refused.
        let loop_res = TreeManifest::with_entries(
            vec![],
            vec![
                BlobSymlink {
                    path: "a".to_string(),
                    target: "b".to_string(),
                },
                BlobSymlink {
                    path: "b".to_string(),
                    target: "a".to_string(),
                },
            ],
            vec![],
        );
        assert!(loop_res.is_err(), "symlink loop must be refused");

        // DoS regression: 40 chained links + 1,000 compound links must be refused. Without the
        // resolution budget this is exponential (never finishes), so a multi-second bound separates
        // "bounded" from "unbounded" without racing a starved CPU (TEST-36).
        let mut dos_links = Vec::with_capacity(1040);
        for i in 0..39 {
            dos_links.push(BlobSymlink {
                path: format!("l{i}"),
                target: format!("l{}", i + 1),
            });
        }
        dos_links.push(BlobSymlink {
            path: "l39".to_string(),
            target: "real".to_string(),
        });
        for i in 0..1000 {
            dos_links.push(BlobSymlink {
                path: format!("p{i:04}"),
                target: "l0/l0/l0/l0/l0".to_string(),
            });
        }
        let t0 = std::time::Instant::now();
        let dos_res = TreeManifest::with_entries(vec![], dos_links, vec![]);
        let elapsed = t0.elapsed();
        assert!(
            dos_res.is_err(),
            "chained link DoS manifest must be refused"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "validation took {elapsed:?}, expected well under 10 s"
        );

        // Non-empty directory listed in empty_dirs or colliding with file/symlink is refused.
        assert!(TreeManifest::with_entries(
            vec![file("dir/file.txt", b"x")],
            vec![],
            vec!["dir".to_string()],
        )
        .is_err());
        assert!(TreeManifest::with_entries(
            vec![file("same", b"x")],
            vec![BlobSymlink {
                path: "same".to_string(),
                target: "other".to_string(),
            }],
            vec![],
        )
        .is_err());
    }

    #[test]
    fn inputs_validate_destinations() {
        let id = BlobId::of(b"x");
        assert!(TaskInput::file("data/in.csv", id, 1, false)
            .validate()
            .is_ok());
        assert!(TaskInput::tree(SANDBOX_ROOT, id, 1).validate().is_ok());
        assert!(TaskInput::tree("project", id, 1).validate().is_ok());
        assert!(
            TaskInput::file(SANDBOX_ROOT, id, 1, false)
                .validate()
                .is_err(),
            "a file cannot be the sandbox root"
        );
        assert!(TaskInput::file("../x", id, 1, false).validate().is_err());
        assert!(TaskInput::tree("/abs", id, 1).validate().is_err());

        let dup = vec![
            TaskInput::file("a", id, 1, false),
            TaskInput::tree("a", id, 1),
        ];
        assert!(validate_task_inputs(&dup).unwrap_err().contains("twice"));
        assert_eq!(join_blob_path(SANDBOX_ROOT, "x/y"), "x/y");
        assert_eq!(join_blob_path("proj", "x/y"), "proj/x/y");
    }

    #[test]
    fn output_patterns_select_files_and_whole_directories() {
        let p = OutputPattern::parse("out.txt").unwrap();
        assert!(p.is_literal());
        assert!(p.selects("out.txt"));
        assert!(!p.selects("out.txt.bak"));
        assert!(!p.selects("sub/out.txt"));

        let dir = OutputPattern::parse("target/release/").unwrap();
        assert!(dir.selects("target/release/app"));
        assert!(dir.selects("target/release/deps/libx.rlib"));
        assert!(!dir.selects("target/debug/app"));
        assert_eq!(dir.literal_prefix(), "target/release");

        let star = OutputPattern::parse("logs/*.txt").unwrap();
        assert!(!star.is_literal());
        assert_eq!(star.literal_prefix(), "logs");
        assert!(star.selects("logs/a.txt"));
        assert!(star.selects("logs/.hidden.txt"));
        assert!(!star.selects("logs/a.log"));
        assert!(!star.selects("logs/sub/a.txt"), "* does not cross '/'");

        let deep = OutputPattern::parse("**/*.rlib").unwrap();
        assert_eq!(deep.literal_prefix(), "");
        assert!(deep.selects("x.rlib"));
        assert!(deep.selects("target/debug/deps/libfoo.rlib"));
        assert!(!deep.selects("target/debug/libfoo.so"));

        let mid = OutputPattern::parse("a/**/b?.bin").unwrap();
        assert!(mid.selects("a/b1.bin"));
        assert!(mid.selects("a/x/y/b2.bin"));
        assert!(!mid.selects("a/x/b10.bin"));

        let win = OutputPattern::parse("out\\*.csv").unwrap();
        assert!(win.selects("out/r.csv"));
    }

    #[test]
    fn output_patterns_refuse_escapes() {
        for bad in [
            "",
            "   ",
            "/etc/*",
            "\\abs",
            "../x",
            "a/../../x",
            "C:\\x",
            "c:x",
            ".",
            "./",
            "a\0b",
        ] {
            assert!(
                OutputPattern::parse(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        let too_many: Vec<String> = (0..=MAX_OUTPUT_PATTERNS).map(|i| format!("f{i}")).collect();
        assert!(validate_output_patterns(&too_many).is_err());
        assert!(validate_output_patterns(&["a".into(), "b/**".into()]).is_ok());
    }

    #[test]
    fn wildcard_matching_backtracks_correctly() {
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("a*b*c", "aXbYbZc"));
        assert!(!wildcard_match("a*b*c", "aXbYbZ"));
        assert!(wildcard_match("*.tar.gz", "x.tar.gz"));
        assert!(wildcard_match("??.rs", "ab.rs"));
        assert!(!wildcard_match("??.rs", "abc.rs"));
        assert!(wildcard_match("ü*", "über"), "matching is per character");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: too slow under the interpreter")]
    fn manifest_v2_unicode_case_fold_pairs_and_deep_prefix_trie_performance() {
        for (a, b) in [
            ("s", "\u{017f}"),
            ("σ", "ς"),
            ("μ", "\u{00b5}"),
            ("ss", "ß"),
            ("ẞ", "ß"),
            ("ẞ", "ss"),
            ("\u{212a}", "k"),
            ("ff", "\u{fb00}"),
            ("caf\u{00e9}", "CAFE\u{0301}"),
        ] {
            assert_eq!(
                fold_blob_path(a),
                fold_blob_path(b),
                "fold_blob_path({a:?}) must equal fold_blob_path({b:?})"
            );
        }

        // Long-s (`ſ`, U+017F) pair: `s/b/up -> ..` and `hop -> ſ/b/up/../..`
        let err = TreeManifest::with_entries(
            vec![],
            vec![
                BlobSymlink {
                    path: "s/b/up".to_string(),
                    target: "..".to_string(),
                },
                BlobSymlink {
                    path: "hop".to_string(),
                    target: "\u{017f}/b/up/../..".to_string(),
                },
            ],
            vec![],
        )
        .unwrap_err();
        assert!(err.contains("traverses through symbolic link"), "{err}");

        // Deeper variant: `s/b/c/up -> ../..` and `hop -> ſ/b/c/up/../../..`
        let err_deep = TreeManifest::with_entries(
            vec![],
            vec![
                BlobSymlink {
                    path: "s/b/c/up".to_string(),
                    target: "../..".to_string(),
                },
                BlobSymlink {
                    path: "hop".to_string(),
                    target: "\u{017f}/b/c/up/../../..".to_string(),
                },
            ],
            vec![],
        )
        .unwrap_err();
        assert!(
            err_deep.contains("traverses through symbolic link"),
            "{err_deep}"
        );

        // Capital sharp-S (`ẞ`, U+1E9E) and Kelvin sign (`K`, U+212A):
        // `ss/k/up -> ..` and `hop -> ẞ/K/up/../..`
        let err_sharp_s = TreeManifest::with_entries(
            vec![],
            vec![
                BlobSymlink {
                    path: "ss/k/up".to_string(),
                    target: "..".to_string(),
                },
                BlobSymlink {
                    path: "hop".to_string(),
                    target: "ẞ/\u{212a}/up/../..".to_string(),
                },
            ],
            vec![],
        )
        .unwrap_err();
        assert!(
            err_sharp_s.contains("traverses through symbolic link"),
            "{err_sharp_s}"
        );

        // Linear-time prefix interning: 2,000 symlinks in a ~4,000-byte directory with a 2,040x
        // `./` target (~16.2 MB manifest) must decode and validate without quadratic prefix hashing.
        let deep_dir = vec!["dir"; 1_000].join("/");
        let dot_slash_target = format!("{}leaf.txt", "./".repeat(2_040));
        let links: Vec<BlobSymlink> = (0..2_000)
            .map(|i| BlobSymlink {
                path: format!("{deep_dir}/link_{i:04}"),
                target: dot_slash_target.clone(),
            })
            .collect();
        let m = TreeManifest::with_entries(vec![], links, vec![]).unwrap();
        let encoded = m.encode();
        let decoded = TreeManifest::decode(&encoded).unwrap();
        assert_eq!(decoded.symlinks().len(), 2_000);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: too slow under the interpreter")]
    fn manifest_v2_unshared_deep_symlinks_and_files_and_budgets() {
        assert_eq!(std::mem::size_of::<SymlinkTrieNode>(), 16);

        // Item 2 shape: 1,000 symlinks x 2,041 one-byte segments with distinct first segments
        // (~4 MiB manifest).
        let tail_2040 = vec!["a"; 2_040].join("/");
        let unshared_links: Vec<BlobSymlink> = (0..1_000)
            .map(|i| BlobSymlink {
                path: format!("s{i:03}/{tail_2040}"),
                target: "leaf".to_string(),
            })
            .collect();
        let t_item2 = std::time::Instant::now();
        let m_links = TreeManifest::with_entries(vec![], unshared_links, vec![]).unwrap();
        let enc_links = m_links.encode();
        let dec_links = TreeManifest::decode(&enc_links).unwrap();
        let elapsed_item2 = t_item2.elapsed();
        assert_eq!(dec_links.symlinks().len(), 1_000);
        println!(
            "Item 2 (1000 x 2041 symlinks, {} bytes encoded): {:?}",
            enc_links.len(),
            elapsed_item2
        );

        // Item 3 shape: 1,000 regular files x depth 2,041 with distinct first segments (~4 MiB
        // manifest).
        let dummy_id = BlobId::of(b"x");
        let unshared_files: Vec<BlobFile> = (0..1_000)
            .map(|i| BlobFile {
                path: format!("f{i:03}/{tail_2040}"),
                id: dummy_id,
                size: 1,
                executable: false,
            })
            .collect();
        let t_item3 = std::time::Instant::now();
        let m_files = TreeManifest::with_entries(unshared_files, vec![], vec![]).unwrap();
        let enc_files = m_files.encode();
        let dec_files = TreeManifest::decode(&enc_files).unwrap();
        let elapsed_item3 = t_item3.elapsed();
        assert_eq!(dec_files.files().len(), 1_000);
        println!(
            "Item 3 (1000 x 2041 files, {} bytes encoded): {:?}",
            enc_files.len(),
            elapsed_item3
        );

        // Segment-order parent conflict check even when `a-1` sorts between `a` and `a/b` in
        // plain ASCII order.
        let err_leaf_parent = TreeManifest::with_entries(
            vec![file("a", b"1"), file("a-1", b"2"), file("a/b", b"3")],
            vec![],
            vec![],
        )
        .unwrap_err();
        assert!(
            err_leaf_parent.contains("'a' is listed as a file and as the directory of 'a/b'"),
            "{err_leaf_parent}"
        );
        let err_empty_parent = TreeManifest::with_entries(
            vec![file("d-1", b"1"), file("d/sub/f", b"2")],
            vec![],
            vec!["d".to_string()],
        )
        .unwrap_err();
        assert!(
            err_empty_parent
                .contains("'d' is listed as an empty directory and as the parent of 'd/sub/f'"),
            "{err_empty_parent}"
        );

        // Budget caps: MAX_TREE_SYMLINKS and MAX_TREE_PATH_BYTES.
        let too_many_links: Vec<BlobSymlink> = (0..=MAX_TREE_SYMLINKS)
            .map(|i| BlobSymlink {
                path: format!("l{i}"),
                target: "x".to_string(),
            })
            .collect();
        let err_links = TreeManifest::with_entries(vec![], too_many_links, vec![]).unwrap_err();
        assert!(err_links.contains("symbolic links"), "{err_links}");

        let long_seg = "x".repeat(200);
        let long_rel = vec![long_seg.as_str(); 20].join("/");
        let over_byte_budget: Vec<BlobFile> = (0..4_200)
            .map(|i| BlobFile {
                path: format!("b{i:04}/{long_rel}"),
                id: dummy_id,
                size: 1,
                executable: false,
            })
            .collect();
        let err_bytes = TreeManifest::with_entries(over_byte_budget, vec![], vec![]).unwrap_err();
        assert!(err_bytes.contains("byte limit"), "{err_bytes}");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri: creates and opens a FIFO")]
    fn open_regular_file_nofollow_refuses_symlinks_and_fifos_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("regular.txt");
        std::fs::write(&regular, b"hello").unwrap();
        let (f, meta) = open_regular_file_nofollow(&regular).unwrap();
        assert_eq!(meta.len(), 5);
        assert_eq!(hash_reader(f).unwrap(), (BlobId::of(b"hello"), 5));

        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        let link_err = open_regular_file_nofollow(&link).unwrap_err();
        assert_eq!(link_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(link_err.to_string().contains("symbolic link"), "{link_err}");
        assert!(hash_file(&link).is_err());

        let fifo = dir.path().join("pipe.fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_c` is a valid NUL-terminated path in a private tempdir.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let fifo_err = open_regular_file_nofollow(&fifo).unwrap_err();
        assert_eq!(fifo_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            fifo_err.to_string().contains("not a regular file"),
            "{fifo_err}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn open_regular_file_nofollow_refuses_ntfs_junction() {
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("regular.txt");
        std::fs::write(&regular, b"hello").unwrap();
        let (f, meta) = open_regular_file_nofollow(&regular).unwrap();
        assert_eq!(meta.len(), 5);
        assert_eq!(hash_reader(f).unwrap(), (BlobId::of(b"hello"), 5));

        let target_dir = dir.path().join("target_dir");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(target_dir.join("inside.txt"), b"secret").unwrap();

        let link = dir.path().join("junction_dir");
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

        let junc_err = open_regular_file_nofollow(&link).unwrap_err();
        assert_eq!(junc_err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(junc_err.to_string().contains("symbolic link"), "{junc_err}");
        assert!(hash_file(&link).is_err());
    }

    #[test]
    fn validate_blob_path_and_symlink_target_enforce_exact_byte_and_segment_limits() {
        // Exact MAX_PATH_SEGMENT_BYTES (255) succeeds; +2 bytes fails.
        let exact_seg = "a".repeat(MAX_PATH_SEGMENT_BYTES);
        assert!(validate_blob_path(&exact_seg).is_ok());
        assert_eq!(
            validate_symlink_target("link", &exact_seg).unwrap(),
            exact_seg
        );

        let over_seg = "a".repeat(MAX_PATH_SEGMENT_BYTES + 2);
        assert!(validate_blob_path(&over_seg).is_err());
        let err_link_seg = validate_symlink_target("link", &over_seg).unwrap_err();
        assert!(
            err_link_seg.contains("segment longer than"),
            "{err_link_seg}"
        );

        // Build an exact MAX_BLOB_PATH_BYTES (4096) relative path using <= 255-byte segments:
        // 17 segments of 240 bytes + 16 '/' separators = 4096 bytes.
        let exact_path = vec!["b".repeat(240); 17].join("/");
        assert_eq!(exact_path.len(), MAX_BLOB_PATH_BYTES);
        assert!(validate_blob_path(&exact_path).is_ok());
        assert_eq!(
            validate_symlink_target("link", &exact_path).unwrap(),
            exact_path
        );

        // Over MAX_BLOB_PATH_BYTES by +2 bytes (4098) fails for both path and symlink target.
        let over_path = format!("{exact_path}/x");
        assert_eq!(over_path.len(), MAX_BLOB_PATH_BYTES + 2);
        assert!(validate_blob_path(&over_path).is_err());
        let err_link_len = validate_symlink_target("link", &over_path).unwrap_err();
        assert!(err_link_len.contains("longer than"), "{err_link_len}");
    }

    #[test]
    fn tree_manifest_rejects_case_folded_symlink_ancestor_after_distinct_parent() {
        let dummy_id = BlobId::of(b"x");
        // Put a normal nested file under `a/` first so `last_parent` starts as `Some("a")` before
        // checking `link/escape.txt`, whose parent `link` case-folds to symlink `Link`.
        let err = TreeManifest::with_entries(
            vec![
                BlobFile {
                    path: "a/ok.txt".to_string(),
                    id: dummy_id,
                    size: 1,
                    executable: false,
                },
                BlobFile {
                    path: "link/escape.txt".to_string(),
                    id: dummy_id,
                    size: 1,
                    executable: false,
                },
            ],
            vec![BlobSymlink {
                path: "Link".to_string(),
                target: "a/ok.txt".to_string(),
            }],
            vec![],
        )
        .unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains("symbolic link"),
            "expected symlink-ancestor refusal for case-folded parent, got: {err}"
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "Miri: tests MAX_TREE_FILES and MAX_TREE_SEGMENTS bounds"
    )]
    fn tree_manifest_validate_rejects_over_file_and_segment_limits() {
        // Total entries > MAX_TREE_FILES (by +2 so `>` vs `==` is also distinguished).
        let over_files = TreeManifest {
            files: vec![],
            symlinks: vec![],
            empty_dirs: vec![String::new(); MAX_TREE_FILES + 2],
        };
        let err_files = over_files.validate().unwrap_err();
        assert!(err_files.contains("at most"), "{err_files}");

        // Total segments > MAX_TREE_SEGMENTS while keeping total_path_bytes <= MAX_TREE_PATH_BYTES
        // and never hitting `== MAX_TREE_SEGMENTS` on an intermediate step (so `>` vs `==` is also
        // distinguished): 4095 * 2048 = 8,386,560 segments, then +2050 segments = 8,388,610.
        let dense_seg_path = vec!["a"; 2048].join("/");
        assert_eq!(dense_seg_path.len(), 4095);
        assert_eq!(count_path_segments(&dense_seg_path), 2048);
        let jump_over_path = vec!["a"; 2050].join("/");
        assert_eq!(count_path_segments(&jump_over_path), 2050);
        let mut empty_dirs = vec![dense_seg_path; 4095];
        empty_dirs.push(jump_over_path);
        let over_segments = TreeManifest {
            files: vec![],
            symlinks: vec![],
            empty_dirs,
        };
        let err_segs = over_segments.validate().unwrap_err();
        assert!(err_segs.contains("segment limit"), "{err_segs}");
    }

    #[test]
    fn bug74_output_pattern_selects_dp_equivalence_and_repeated_any_depth_bounds() {
        fn naive_match(pattern: &[PatternSegment], path: &[&str]) -> bool {
            match pattern.split_first() {
                None => path.is_empty(),
                Some((PatternSegment::AnyDepth, rest)) => {
                    (0..=path.len()).any(|skip| naive_match(rest, &path[skip..]))
                }
                Some((segment, rest)) => match path.split_first() {
                    Some((name, tail)) => match_segment(segment, name) && naive_match(rest, tail),
                    None => false,
                },
            }
        }
        fn naive_selects(pat: &OutputPattern, path: &str) -> bool {
            let parts: Vec<&str> = path.split('/').collect();
            (1..=parts.len()).any(|len| naive_match(&pat.segments, &parts[..len]))
        }

        let patterns = [
            "a",
            "a/b",
            "*",
            "**",
            "**/*",
            "**/a",
            "a/**",
            "a/**/b",
            "**/a/**/b",
            "a/**/b/**/c",
            "**/a/**/a/**/a",
            "a/*/b",
            "a/**/b?.bin",
            "?/a/**",
            "logs/*.txt",
            "**/target/release",
        ];
        let paths = [
            "a",
            "b",
            "a/b",
            "a/a",
            "a/a/a",
            "a/a/a/a",
            "a/b/c",
            "a/x/b/c",
            "x/a/y/b/z/c",
            "a/b1.bin",
            "a/sub/b2.bin/nested",
            "x/a/deep/file",
            "logs/app.txt",
            "logs/sub/app.txt",
            "pkg/target/release/bin",
            "pkg/target/debug/bin",
        ];
        for raw_pat in patterns {
            let pat = OutputPattern::parse(raw_pat).unwrap();
            for path in paths {
                assert_eq!(
                    pat.selects(path),
                    naive_selects(&pat, path),
                    "mismatch for pattern {raw_pat:?} on path {path:?}"
                );
            }
        }

        // Repeated non-adjacent `**` segments would trigger C(48, 24) ~ 3.2e13 recursive
        // calls under unmemoized backtracking; iterative DP completes in linear space and
        // O(|pattern| * |path|) time.
        let pat_str = format!("{}/x", "**/a".repeat(24));
        let pat = OutputPattern::parse(&pat_str).unwrap();
        let miss_path = format!("{}/b", vec!["a"; 48].join("/"));
        let hit_path = format!("{}/x/leaf.txt", vec!["a"; 48].join("/"));
        assert!(!pat.selects(&miss_path));
        assert!(pat.selects(&hit_path));

        #[cfg(not(miri))]
        {
            // Near-MAX_BLOB_PATH_BYTES deep pattern and path must finish cleanly without
            // recursion or stack overflow.
            let deep_pat_str = format!("{}/z", "**/a".repeat(500));
            assert!(deep_pat_str.len() <= MAX_BLOB_PATH_BYTES);
            let deep_pat = OutputPattern::parse(&deep_pat_str).unwrap();
            let deep_miss = format!("{}/b", vec!["a"; 1000].join("/"));
            let deep_hit = format!("{}/z/file", vec!["a"; 1000].join("/"));
            assert!(deep_miss.len() <= MAX_BLOB_PATH_BYTES);
            assert!(!deep_pat.selects(&deep_miss));
            assert!(deep_pat.selects(&deep_hit));
        }
    }
}
