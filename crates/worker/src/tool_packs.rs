//! Unpacked read-only cache for portable tool packs (`TOOL-2`, design 0110 D7).
//!
//! Verified tool-pack archives stay in [`BlobCache`] under `<sandbox base>/cache/blobs/` and are
//! extracted atomically on first use into sibling `<sandbox base>/cache/tools/<blake3>/` with
//! read-only permissions. Eviction and corruption cleanup in [`BlobCache`] invoke
//! [`remove_unpacked_for_blob`] so both caches reclaim space together.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusty_grid_core::blob::{open_regular_file_nofollow, BlobHasher, BlobId};
use rusty_grid_core::tool_pack::ToolPackRef;
use uuid::Uuid;

use crate::blob_cache::{create_private_dir_all, BlobCache};
use crate::sandbox::{is_real_owned_dir, set_permissions};

mod archives;

/// Marker file created at the root of each completed unpacked tool pack directory.
pub const READY_MARKER_NAME: &str = ".oxideswarm-tool-pack-ready";

/// Default upper bound on total uncompressed bytes extracted from one tool pack (2 GiB).
pub const DEFAULT_MAX_TOOL_PACK_EXTRACTED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Default upper bound on archive entry count per tool pack.
pub const DEFAULT_MAX_TOOL_PACK_FILES: usize = 50_000;

/// Maximum directory nesting depth allowed inside a tool pack archive.
pub const MAX_TOOL_PACK_PATH_DEPTH: usize = 64;

/// Resource limits enforced while extracting a tool pack archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolPackExtractLimits {
    pub max_extracted_bytes: u64,
    pub max_files: usize,
    pub max_depth: usize,
}

impl Default for ToolPackExtractLimits {
    fn default() -> Self {
        Self {
            max_extracted_bytes: DEFAULT_MAX_TOOL_PACK_EXTRACTED_BYTES,
            max_files: DEFAULT_MAX_TOOL_PACK_FILES,
            max_depth: MAX_TOOL_PACK_PATH_DEPTH,
        }
    }
}

/// Ready-to-run unpacked tool pack resolved for a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpackedToolPack {
    pub name: String,
    pub version: Option<String>,
    pub blob_id: BlobId,
    pub root_dir: PathBuf,
    pub path_entries: Vec<PathBuf>,
}

/// Process-local coordinator for unpacking tool packs into `<sandbox base>/cache/tools/<blake3>/`.
#[derive(Debug)]
pub struct ToolPackCache {
    root: PathBuf,
    limits: ToolPackExtractLimits,
    inflight: Mutex<HashMap<BlobId, Arc<Mutex<()>>>>,
}

impl ToolPackCache {
    /// Creates a cache controller rooted at `root` (typically `<sandbox base>/cache/tools`).
    pub fn new(root: PathBuf) -> Self {
        Self::with_limits(root, ToolPackExtractLimits::default())
    }

    /// Creates a cache controller with custom extraction limits (mainly for tests).
    pub fn with_limits(root: PathBuf, limits: ToolPackExtractLimits) -> Self {
        Self {
            root,
            limits,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Directory where unpacked tool packs are stored.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn lock_for_blob(&self, id: BlobId) -> Arc<Mutex<()>> {
        let mut map = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(map.entry(id).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    /// Ensures `pack` is verified against BLAKE3 and unpacked read-only in `<root>/<blake3>/`.
    pub fn ensure_unpacked(
        &self,
        blob_cache: &BlobCache,
        pack: &ToolPackRef,
    ) -> Result<UnpackedToolPack, String> {
        ensure_private_tools_dir(&self.root)?;
        let blob_lock = self.lock_for_blob(pack.blob_id);
        let _guard = blob_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let hex = pack.blob_id.to_hex();
        let target_dir = self.root.join(&hex);

        if is_ready_tool_pack_dir(&target_dir) && blob_cache.touch_existing(&pack.blob_id) {
            return Ok(UnpackedToolPack {
                name: pack.name.clone(),
                version: pack.version.clone(),
                blob_id: pack.blob_id,
                path_entries: detect_path_entries(&target_dir),
                root_dir: target_dir,
            });
        }

        if fs::symlink_metadata(&target_dir).is_ok() {
            remove_readonly_tree(&target_dir)?;
        }

        let archive_path = blob_cache.object_path(&pack.blob_id);
        verify_archive_blob(&archive_path, pack).inspect_err(|_| {
            blob_cache.drop_corrupt(&pack.blob_id);
        })?;
        let (archive_file, _) = open_regular_file_nofollow(&archive_path)
            .map_err(|e| format!("failed opening cached tool pack '{}': {e}", pack.name))?;

        let tmp_parent = self.root.join(".tmp");
        ensure_private_tools_dir(&tmp_parent)?;
        let staging_dir = tmp_parent.join(format!("{}-{}", hex, Uuid::new_v4().simple()));
        create_private_dir_all(&staging_dir).map_err(|e| {
            format!(
                "failed creating staging dir '{}': {e}",
                staging_dir.display()
            )
        })?;

        let extract_res = (|| -> Result<(), String> {
            let mut manifest =
                archives::extract_archive(archive_file, pack.format, &staging_dir, &self.limits)?;
            let marker_path = staging_dir.join(READY_MARKER_NAME);
            fs::write(&marker_path, format!("{hex}\n")).map_err(|e| {
                format!(
                    "failed writing tool pack ready marker '{}': {e}",
                    marker_path.display()
                )
            })?;
            manifest.non_exec_files.push(marker_path);
            apply_readonly_permissions(&staging_dir, &manifest)?;
            Ok(())
        })();

        if let Err(err) = extract_res {
            let _ = remove_readonly_tree(&staging_dir);
            return Err(format!("tool pack '{}' extract failed: {err}", pack.name));
        }

        if let Err(rename_err) = fs::rename(&staging_dir, &target_dir) {
            let _ = remove_readonly_tree(&staging_dir);
            if !is_ready_tool_pack_dir(&target_dir) {
                return Err(format!(
                    "failed finalizing tool pack '{}': {rename_err}",
                    pack.name
                ));
            }
        } else {
            if let Err(perm_err) = set_permissions(&target_dir, 0o555) {
                let _ = remove_readonly_tree(&target_dir);
                return Err(format!(
                    "failed making tool pack root '{}' read-only: {perm_err}",
                    target_dir.display()
                ));
            }
        }

        Ok(UnpackedToolPack {
            name: pack.name.clone(),
            version: pack.version.clone(),
            blob_id: pack.blob_id,
            path_entries: detect_path_entries(&target_dir),
            root_dir: target_dir,
        })
    }
}

/// Removes the unpacked directory for `id` if it exists inside `tools_dir`.
pub(crate) fn remove_unpacked_for_blob(tools_dir: &Path, id: &BlobId) {
    let target = tools_dir.join(id.to_hex());
    if fs::symlink_metadata(&target).is_ok() {
        let _ = remove_readonly_tree(&target);
    }
}

/// Removes `.tmp` leftovers and any unpacked directories whose `BlobId` is not present in
/// `live_blobs` (or lacks a valid ready marker).
pub(crate) fn sweep_orphan_tool_dirs(tools_dir: &Path, live_blobs: &HashSet<BlobId>) {
    let Ok(meta) = fs::symlink_metadata(tools_dir) else {
        return;
    };
    if !is_real_owned_dir(tools_dir, &meta) {
        return;
    }
    let tmp = tools_dir.join(".tmp");
    if fs::symlink_metadata(&tmp).is_ok() {
        let _ = remove_readonly_tree(&tmp);
    }
    let Ok(entries) = fs::read_dir(tools_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".tmp" {
            continue;
        }
        let keep = BlobId::from_hex(&name_str)
            .map(|id| live_blobs.contains(&id) && is_ready_tool_pack_dir(&path))
            .unwrap_or(false);
        if !keep {
            let _ = remove_readonly_tree(&path);
        }
    }
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    false
}

/// Removes a directory tree whose files and directories may be marked read-only, without
/// following symlinks.
pub fn remove_readonly_tree(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "failed to inspect '{}' for cleanup: {e}",
                path.display()
            ))
        }
    };
    let is_link = is_symlink_or_reparse(&meta);
    if is_link || !meta.is_dir() {
        let _ = clear_readonly_file(path);
        #[cfg(windows)]
        if is_link && meta.is_dir() {
            fs::remove_dir(path)
                .map_err(|e| format!("failed to remove symlink dir '{}': {e}", path.display()))?;
            return Ok(());
        }
        fs::remove_file(path).map_err(|e| format!("failed to remove '{}': {e}", path.display()))?;
        return Ok(());
    }

    let _ = set_permissions(path, 0o700);
    let entries =
        fs::read_dir(path).map_err(|e| format!("failed to list '{}': {e}", path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed reading dir entry: {e}"))?;
        remove_readonly_tree(&entry.path())?;
    }
    let _ = set_permissions(path, 0o700);
    fs::remove_dir(path).map_err(|e| format!("failed removing dir '{}': {e}", path.display()))
}

/// Detects executable `PATH` directories for an unpacked tool pack root in priority order.
pub fn detect_path_entries(root: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = Vec::new();
    let push_unique = |entries: &mut Vec<PathBuf>, p: PathBuf| {
        if !entries.contains(&p) {
            entries.push(p);
        }
    };

    for sub in ["bin", "cmd"] {
        let candidate = root.join(sub);
        if is_real_subdir(&candidate) {
            push_unique(&mut entries, candidate);
        }
    }

    if let Some(single_sub) = find_single_subdir(root) {
        for sub in ["bin", "cmd"] {
            let candidate = single_sub.join(sub);
            if is_real_subdir(&candidate) {
                push_unique(&mut entries, candidate);
            }
        }
        if dir_has_regular_files(&single_sub, false) {
            push_unique(&mut entries, single_sub);
        }
    }

    if dir_has_regular_files(root, true) || entries.is_empty() {
        push_unique(&mut entries, root.to_path_buf());
    }

    entries
}

fn ensure_private_tools_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if !is_real_owned_dir(dir, &meta) {
            return Err(format!(
                "tool pack cache directory '{}' is a symlink or has unexpected ownership",
                dir.display()
            ));
        }
        return Ok(());
    }
    create_private_dir_all(dir)
        .map_err(|e| format!("failed creating tool pack dir '{}': {e}", dir.display()))
}

fn is_ready_tool_pack_dir(dir: &Path) -> bool {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if !is_real_owned_dir(dir, &dir_meta) {
        return false;
    }
    let marker = dir.join(READY_MARKER_NAME);
    let Ok(marker_meta) = fs::symlink_metadata(&marker) else {
        return false;
    };
    crate::sandbox::is_real_owned_file(&marker, &marker_meta)
}

fn verify_archive_blob(archive_path: &Path, pack: &ToolPackRef) -> Result<(), String> {
    let (mut file, _) = open_regular_file_nofollow(archive_path).map_err(|e| {
        format!(
            "cached blob '{}' for tool pack '{}' is unavailable: {e}",
            pack.blob_id.short(),
            pack.name
        )
    })?;
    let mut hasher = BlobHasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed reading tool pack '{}': {e}", pack.name))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    let actual_id = hasher.finish();
    if actual_id != pack.blob_id || total != pack.size_bytes {
        return Err(format!(
            "cached tool pack '{}' failed integrity check (expected {} / {} bytes, got {} / {} bytes)",
            pack.name,
            pack.blob_id.short(),
            pack.size_bytes,
            actual_id.short(),
            total
        ));
    }
    Ok(())
}

fn clear_readonly_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        set_permissions(path, 0o600)
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::symlink_metadata(path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(path, perms)
    }
}

fn set_readonly_file(path: &Path, executable: bool) -> Result<(), String> {
    #[cfg(unix)]
    {
        let mode = if executable { 0o555 } else { 0o444 };
        set_permissions(path, mode)
            .map_err(|e| format!("failed setting mode on '{}': {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
        let mut perms = fs::symlink_metadata(path)
            .map_err(|e| format!("failed inspecting '{}': {e}", path.display()))?
            .permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms)
            .map_err(|e| format!("failed marking '{}' read-only: {e}", path.display()))
    }
}

fn apply_readonly_permissions(
    _staging_dir: &Path,
    manifest: &archives::ExtractedManifest,
) -> Result<(), String> {
    for file in &manifest.exec_files {
        set_readonly_file(file, true)?;
    }
    for file in &manifest.non_exec_files {
        set_readonly_file(file, false)?;
    }
    let mut dirs = manifest.dirs.clone();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs {
        set_permissions(&dir, 0o555)
            .map_err(|e| format!("failed making dir '{}' read-only: {e}", dir.display()))?;
    }
    Ok(())
}

fn is_real_subdir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

fn find_single_subdir(root: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    let mut found: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == READY_MARKER_NAME || name_str == ".DS_Store" || name_str == "__MACOSX" {
            continue;
        }
        let path = entry.path();
        if is_real_subdir(&path) {
            if found.is_some() {
                return None;
            }
            found = Some(path);
        }
    }
    found
}

fn dir_has_regular_files(dir: &Path, ignore_marker: bool) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if ignore_marker && entry.file_name() == READY_MARKER_NAME {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
            if !meta.file_type().is_symlink() && meta.is_file() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::io::ErrorKind;
    use std::io::Write;
    use std::time::Duration;

    use crc32fast::Hasher as Crc32Hasher;
    use flate2::write::{DeflateEncoder, GzEncoder};
    use flate2::Compression;
    use rusty_grid_core::tool_pack::ToolPackFormat;

    use super::*;

    fn build_zip(entries: &[(&str, &[u8], bool, u32, bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        struct CdRec {
            name: Vec<u8>,
            crc: u32,
            comp_len: u32,
            uncomp_len: u32,
            method: u16,
            offset: u32,
            ext_attr: u32,
        }
        let mut cd_recs = Vec::new();

        for &(name, data, deflate, unix_mode, is_dir) in entries {
            let offset = out.len() as u32;
            let mut crc_h = Crc32Hasher::new();
            crc_h.update(data);
            let crc = crc_h.finalize();
            let comp = if deflate && !is_dir {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(data).unwrap();
                enc.finish().unwrap()
            } else {
                data.to_vec()
            };
            let method: u16 = if deflate && !is_dir { 8 } else { 0 };
            let name_bytes = name.as_bytes();
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&comp);

            let ext_attr = unix_mode << 16;
            cd_recs.push(CdRec {
                name: name_bytes.to_vec(),
                crc,
                comp_len: comp.len() as u32,
                uncomp_len: data.len() as u32,
                method,
                offset,
                ext_attr,
            });
        }

        let cd_offset = out.len() as u32;
        for r in &cd_recs {
            out.extend_from_slice(b"PK\x01\x02");
            out.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&r.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&r.crc.to_le_bytes());
            out.extend_from_slice(&r.comp_len.to_le_bytes());
            out.extend_from_slice(&r.uncomp_len.to_le_bytes());
            out.extend_from_slice(&(r.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&r.ext_attr.to_le_bytes());
            out.extend_from_slice(&r.offset.to_le_bytes());
            out.extend_from_slice(&r.name);
        }
        let cd_size = (out.len() as u32) - cd_offset;
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(cd_recs.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd_recs.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn build_tar(entries: &[(&str, &[u8], u8, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, data, typeflag, mode) in entries {
            let mut hdr = [0u8; 512];
            let nb = name.as_bytes();
            hdr[..nb.len()].copy_from_slice(nb);
            let mode_s = format!("{mode:07o}\0");
            hdr[100..108].copy_from_slice(mode_s.as_bytes());
            hdr[108..116].copy_from_slice(b"0000000\0");
            hdr[116..124].copy_from_slice(b"0000000\0");
            let sz_s = format!("{:011o}\0", data.len());
            hdr[124..136].copy_from_slice(sz_s.as_bytes());
            hdr[136..148].copy_from_slice(b"00000000000\0");
            hdr[148..156].fill(b' ');
            hdr[156] = typeflag;
            hdr[257..263].copy_from_slice(b"ustar\0");
            hdr[263..265].copy_from_slice(b"00");
            let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
            let sum_s = format!("{sum:06o}\0 ");
            hdr[148..156].copy_from_slice(sum_s.as_bytes());
            out.extend_from_slice(&hdr);
            out.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                out.resize(out.len() + (512 - rem), 0);
            }
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(raw).unwrap();
        gz.finish().unwrap()
    }

    fn put_pack(
        blob_cache: &BlobCache,
        name: &str,
        format: ToolPackFormat,
        bytes: &[u8],
    ) -> ToolPackRef {
        let id = BlobId::of(bytes);
        let tmp = blob_cache.temp_path();
        fs::write(&tmp, bytes).expect("write tmp blob");
        blob_cache
            .adopt(&tmp, id, bytes.len() as u64)
            .expect("adopt blob");
        ToolPackRef {
            name: name.to_string(),
            version: Some("1.0".to_string()),
            blob_id: id,
            size_bytes: bytes.len() as u64,
            format,
        }
    }

    #[test]
    fn zip_unpacks_read_only_exec_and_hits_cache_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let blob_cache = BlobCache::open(&tmp.path().join("blobs"), 16 * 1024 * 1024).unwrap();
        let tool_cache = ToolPackCache::new(tmp.path().join("tools"));

        let bytes = build_zip(&[
            ("bin/", b"", false, 0o040755, true),
            ("bin/mytool", b"#!/bin/sh\necho hi\n", true, 0o100755, false),
            ("share/data.txt", b"hello", false, 0o100644, false),
        ]);
        let pack = put_pack(&blob_cache, "mytool", ToolPackFormat::Zip, &bytes);
        let unpacked = tool_cache
            .ensure_unpacked(&blob_cache, &pack)
            .expect("unpack");

        let bin_dir = unpacked.root_dir.join("bin");
        assert!(unpacked.path_entries.contains(&bin_dir));
        assert!(unpacked.root_dir.join(READY_MARKER_NAME).is_file());
        let tool_file = bin_dir.join("mytool");
        assert!(tool_file.is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&tool_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o555);
            let data_mode = fs::metadata(unpacked.root_dir.join("share/data.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(data_mode, 0o444);
            assert_eq!(
                fs::write(&tool_file, b"tamper").unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
            assert_eq!(
                fs::write(bin_dir.join("injected"), b"bad")
                    .unwrap_err()
                    .kind(),
                ErrorKind::PermissionDenied
            );
        }

        let marker_mtime_1 = fs::metadata(unpacked.root_dir.join(READY_MARKER_NAME))
            .unwrap()
            .modified()
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let unpacked2 = tool_cache
            .ensure_unpacked(&blob_cache, &pack)
            .expect("cache hit");
        let marker_mtime_2 = fs::metadata(unpacked2.root_dir.join(READY_MARKER_NAME))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(marker_mtime_1, marker_mtime_2);
        assert_eq!(unpacked.path_entries, unpacked2.path_entries);
    }

    #[test]
    fn targz_with_single_top_dir_detects_nested_bin_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let blob_cache = BlobCache::open(&tmp.path().join("blobs"), 16 * 1024 * 1024).unwrap();
        let tool_cache = ToolPackCache::new(tmp.path().join("tools"));

        let tar = build_tar(&[
            ("./", b"", b'5', 0o755),
            ("rust-1.85/", b"", b'5', 0o755),
            ("rust-1.85/bin/", b"", b'5', 0o755),
            (
                "rust-1.85/bin/cargo",
                b"#!/bin/sh\necho cargo-ok\n",
                b'0',
                0o755,
            ),
        ]);
        let targz = gzip_bytes(&tar);
        let pack = put_pack(&blob_cache, "rust", ToolPackFormat::TarGz, &targz);
        let unpacked = tool_cache
            .ensure_unpacked(&blob_cache, &pack)
            .expect("unpack tar.gz");

        let expected_bin = unpacked.root_dir.join("rust-1.85/bin");
        assert!(unpacked.path_entries.contains(&expected_bin));
        assert!(expected_bin.join("cargo").is_file());

        remove_readonly_tree(&unpacked.root_dir).expect("remove read-only tree");
        assert!(!unpacked.root_dir.exists());
    }

    #[test]
    fn rejects_traversal_symlinks_hardlinks_crc_corrupt_and_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let blob_cache = BlobCache::open(&tmp.path().join("blobs"), 16 * 1024 * 1024).unwrap();

        // Zip-slip
        let slip_zip = build_zip(&[("../escape.txt", b"bad", false, 0o100644, false)]);
        let p = put_pack(&blob_cache, "slip", ToolPackFormat::Zip, &slip_zip);
        let tc = ToolPackCache::new(tmp.path().join("tools"));
        assert!(tc.ensure_unpacked(&blob_cache, &p).is_err());

        // Unix symlink inside ZIP
        let sym_zip = build_zip(&[("bin/link", b"/etc/passwd", false, 0o120777, false)]);
        let p = put_pack(&blob_cache, "symz", ToolPackFormat::Zip, &sym_zip);
        assert!(tc.ensure_unpacked(&blob_cache, &p).is_err());

        // Symlink and hardlink inside TAR
        let sym_tar = build_tar(&[("bin/link", b"", b'2', 0o777)]);
        let p = put_pack(&blob_cache, "symt", ToolPackFormat::Tar, &sym_tar);
        assert!(tc.ensure_unpacked(&blob_cache, &p).is_err());

        let hard_tar = build_tar(&[("bin/hard", b"", b'1', 0o644)]);
        let p = put_pack(&blob_cache, "hardt", ToolPackFormat::Tar, &hard_tar);
        assert!(tc.ensure_unpacked(&blob_cache, &p).is_err());

        // Zip bomb byte limit
        let big = vec![b'A'; 4096];
        let bomb_zip = build_zip(&[("bin/big", &big, true, 0o100755, false)]);
        let p = put_pack(&blob_cache, "bomb", ToolPackFormat::Zip, &bomb_zip);
        let small_tc = ToolPackCache::with_limits(
            tmp.path().join("tools"),
            ToolPackExtractLimits {
                max_extracted_bytes: 1024,
                max_files: 100,
                max_depth: 16,
            },
        );
        assert!(small_tc.ensure_unpacked(&blob_cache, &p).is_err());

        // Max files limit
        let many_zip = build_zip(&[
            ("a", b"1", false, 0o100644, false),
            ("b", b"2", false, 0o100644, false),
            ("c", b"3", false, 0o100644, false),
        ]);
        let p = put_pack(&blob_cache, "many", ToolPackFormat::Zip, &many_zip);
        let few_tc = ToolPackCache::with_limits(
            tmp.path().join("tools"),
            ToolPackExtractLimits {
                max_extracted_bytes: 1024 * 1024,
                max_files: 2,
                max_depth: 16,
            },
        );
        assert!(few_tc.ensure_unpacked(&blob_cache, &p).is_err());

        // CRC-32 corruption
        let mut bad_crc = build_zip(&[("bin/a", b"hello", false, 0o100755, false)]);
        let pos = bad_crc.windows(5).position(|w| w == b"hello").unwrap();
        bad_crc[pos] ^= 0xff;
        let p = put_pack(&blob_cache, "crc", ToolPackFormat::Zip, &bad_crc);
        assert!(tc.ensure_unpacked(&blob_cache, &p).is_err());

        // BLAKE3 mismatch drops corrupt blob from BlobCache
        let valid_zip = build_zip(&[("bin/ok", b"ok", false, 0o100755, false)]);
        let wrong_id = BlobId::of(b"different-blob-bytes");
        let p_wrong = ToolPackRef {
            name: "corrupt".to_string(),
            version: None,
            blob_id: wrong_id,
            size_bytes: valid_zip.len() as u64,
            format: ToolPackFormat::Zip,
        };
        let valid_id = BlobId::of(&valid_zip);
        let tmp_blob = blob_cache.temp_path();
        fs::write(&tmp_blob, &valid_zip).unwrap();
        blob_cache
            .adopt(&tmp_blob, valid_id, valid_zip.len() as u64)
            .unwrap();
        let wrong_obj = blob_cache.object_path(&wrong_id);
        fs::create_dir_all(wrong_obj.parent().unwrap()).unwrap();
        fs::rename(blob_cache.object_path(&valid_id), &wrong_obj).unwrap();
        drop(blob_cache);
        let blob_cache = BlobCache::open(&tmp.path().join("blobs"), 16 * 1024 * 1024).unwrap();
        assert!(blob_cache.contains(&wrong_id));
        assert!(tc.ensure_unpacked(&blob_cache, &p_wrong).is_err());
        assert!(!blob_cache.contains(&wrong_id));
    }

    #[test]
    fn rejects_windows_unsafe_archive_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let blob_cache = BlobCache::open(&tmp.path().join("blobs"), 16 * 1024 * 1024).unwrap();
        let tc = ToolPackCache::new(tmp.path().join("tools"));

        let bad_entries = [
            "bin/tool:stream",
            "bin/tool.exe:$DATA",
            "C:/Windows/win.ini",
            "C:tool.exe",
            "bin/foo.",
            "bin/foo ",
            "bin/ foo",
            "bin/bad|name",
            "bin/CON",
            "bin/nul.txt",
            "bin/COM1.exe",
            "bin/lpt9.cmd",
            "PRN",
            "aux.bin",
        ];
        for bad in bad_entries {
            let bad_zip = build_zip(&[(bad, b"x", false, 0o100644, false)]);
            let p_zip = put_pack(&blob_cache, "badz", ToolPackFormat::Zip, &bad_zip);
            assert!(
                tc.ensure_unpacked(&blob_cache, &p_zip).is_err(),
                "zip must reject unsafe entry '{bad}'"
            );

            let bad_tar = build_tar(&[(bad, b"x", b'0', 0o644)]);
            let p_tar = put_pack(&blob_cache, "badt", ToolPackFormat::Tar, &bad_tar);
            assert!(
                tc.ensure_unpacked(&blob_cache, &p_tar).is_err(),
                "tar must reject unsafe entry '{bad}'"
            );
        }

        // Internal spaces remain valid on all platforms.
        let ok_zip = build_zip(&[(
            "My Tool/bin/run.cmd",
            b"@echo ok\r\n",
            false,
            0o100644,
            false,
        )]);
        let p_ok = put_pack(&blob_cache, "ok", ToolPackFormat::Zip, &ok_zip);
        let unpacked = tc
            .ensure_unpacked(&blob_cache, &p_ok)
            .expect("internal space allowed");
        assert!(unpacked.root_dir.join("My Tool/bin/run.cmd").is_file());
    }
}
