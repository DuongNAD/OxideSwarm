//! Pure-Rust ZIP, TAR, and TAR.GZ extractors for cached portable tool packs (`TOOL-2`).
//!
//! Security invariants enforced for every entry before creating anything on disk:
//! - Rejects absolute paths, drive prefixes, backslashes, NUL bytes, `..` traversal, excessive
//!   depth, duplicate entries, and file/directory collisions.
//! - Rejects symlinks, hardlinks, FIFOs, device nodes, encrypted ZIP entries, and multi-disk ZIPs.
//! - Streams decompression with strict byte-count and file-count ceilings (`O(1)` RAM per entry),
//!   plus CRC-32 and uncompressed-size verification for ZIP entries.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher as Crc32Hasher;
use flate2::read::{DeflateDecoder, GzDecoder};
use rusty_grid_core::tool_pack::ToolPackFormat;

use super::ToolPackExtractLimits;

const COPY_BUF_LEN: usize = 64 * 1024;
const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TAR_METADATA_BYTES: u64 = 64 * 1024;

pub(super) struct ExtractedManifest {
    pub exec_files: Vec<PathBuf>,
    pub non_exec_files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
}

impl ExtractedManifest {
    fn new() -> Self {
        Self {
            exec_files: Vec::new(),
            non_exec_files: Vec::new(),
            dirs: Vec::new(),
        }
    }
}

struct ExtractState {
    files_seen: usize,
    bytes_written: u64,
    seen_files: HashSet<String>,
    seen_dirs: HashSet<String>,
    manifest: ExtractedManifest,
}

impl ExtractState {
    fn new() -> Self {
        Self {
            files_seen: 0,
            bytes_written: 0,
            seen_files: HashSet::new(),
            seen_dirs: HashSet::new(),
            manifest: ExtractedManifest::new(),
        }
    }

    fn count_file(&mut self, limits: &ToolPackExtractLimits) -> Result<(), String> {
        self.files_seen += 1;
        if self.files_seen > limits.max_files {
            return Err(format!(
                "tool pack exceeds maximum entry count ({} > {})",
                self.files_seen, limits.max_files
            ));
        }
        Ok(())
    }

    fn add_bytes(&mut self, n: u64, limits: &ToolPackExtractLimits) -> Result<(), String> {
        self.bytes_written = self
            .bytes_written
            .checked_add(n)
            .ok_or_else(|| "tool pack extracted byte count overflowed".to_string())?;
        if self.bytes_written > limits.max_extracted_bytes {
            return Err(format!(
                "tool pack exceeds maximum extracted size ({} > {} bytes)",
                self.bytes_written, limits.max_extracted_bytes
            ));
        }
        Ok(())
    }

    fn ensure_dir_chain(&mut self, staging_dir: &Path, parts: &[String]) -> Result<(), String> {
        let mut cur_rel = String::new();
        let mut cur_path = staging_dir.to_path_buf();
        for part in parts {
            if !cur_rel.is_empty() {
                cur_rel.push('/');
            }
            cur_rel.push_str(part);
            let norm = cur_rel.to_ascii_lowercase();
            if self.seen_files.contains(&norm) {
                return Err(format!(
                    "tool pack archive mixes file and directory at '{cur_rel}'"
                ));
            }
            cur_path = cur_path.join(part);
            if self.seen_dirs.insert(norm) {
                match fs::symlink_metadata(&cur_path) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.is_dir() {
                            return Err(format!(
                                "unexpected non-directory at '{}'",
                                cur_path.display()
                            ));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&cur_path).map_err(|err| {
                            format!(
                                "failed to create tool pack directory '{}': {err}",
                                cur_path.display()
                            )
                        })?;
                    }
                    Err(e) => {
                        return Err(format!(
                            "failed to inspect tool pack directory '{}': {e}",
                            cur_path.display()
                        ));
                    }
                }
                self.manifest.dirs.push(cur_path.clone());
            }
        }
        Ok(())
    }

    fn create_entry_file(
        &mut self,
        staging_dir: &Path,
        parts: &[String],
    ) -> Result<(File, PathBuf), String> {
        let Some((file_name, parent_parts)) = parts.split_last() else {
            return Err("tool pack file entry has empty path".to_string());
        };
        let norm_file = parts.join("/").to_ascii_lowercase();
        if self.seen_dirs.contains(&norm_file) {
            return Err(format!(
                "tool pack archive mixes directory and file at '{}'",
                parts.join("/")
            ));
        }
        if !self.seen_files.insert(norm_file) {
            return Err(format!(
                "tool pack archive contains duplicate file '{}'",
                parts.join("/")
            ));
        }
        self.ensure_dir_chain(staging_dir, parent_parts)?;
        let mut target = staging_dir.to_path_buf();
        for part in parent_parts {
            target.push(part);
        }
        target.push(file_name);
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| {
                format!(
                    "failed to create tool pack file '{}': {e}",
                    target.display()
                )
            })?;
        Ok((file, target))
    }

    fn record_file_perms(&mut self, path: PathBuf, executable: bool) {
        if executable {
            self.manifest.exec_files.push(path);
        } else {
            self.manifest.non_exec_files.push(path);
        }
    }
}

pub(super) fn extract_archive(
    archive_file: File,
    format: ToolPackFormat,
    staging_dir: &Path,
    limits: &ToolPackExtractLimits,
) -> Result<ExtractedManifest, String> {
    match format {
        ToolPackFormat::Zip => extract_zip(archive_file, staging_dir, limits),
        ToolPackFormat::Tar => extract_tar(BufReader::new(archive_file), staging_dir, limits),
        ToolPackFormat::TarGz => {
            let gz = GzDecoder::new(BufReader::new(archive_file));
            extract_tar(gz, staging_dir, limits)
        }
    }
}

pub(super) fn validate_archive_rel_path(
    raw: &str,
    is_dir: bool,
    max_depth: usize,
) -> Result<Option<Vec<String>>, String> {
    if raw.contains('\0') {
        return Err("tool pack entry path contains a NUL byte".to_string());
    }
    if raw.contains('\\') {
        return Err(format!(
            "tool pack entry '{raw}' contains unsupported backslash"
        ));
    }
    if raw.starts_with('/') {
        return Err(format!(
            "tool pack entry '{raw}' must be relative (leading '/')"
        ));
    }
    if raw.contains(':') {
        return Err(format!(
            "tool pack entry '{raw}' contains forbidden ':' (drive prefix or NTFS stream)"
        ));
    }
    let mut trimmed = raw.trim_end_matches('/');
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    if trimmed.is_empty() || trimmed == "." {
        return if is_dir {
            Ok(None)
        } else {
            Err(format!("tool pack file entry '{raw}' has an empty path"))
        };
    }

    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!(
                "tool pack entry '{raw}' contains forbidden path segment '{seg}'"
            ));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Err(format!(
                "tool pack entry '{raw}' contains segment '{seg}' ending with a dot or space"
            ));
        }
        if seg.starts_with(' ')
            || seg
                .bytes()
                .any(|b| b < 0x20 || matches!(b, b'<' | b'>' | b'"' | b'|' | b'?' | b'*'))
        {
            return Err(format!(
                "tool pack entry '{raw}' contains forbidden character in segment '{seg}'"
            ));
        }
        parts.push(seg.to_string());
    }
    rusty_grid_core::task::validate_relative_sandbox_path(&parts.join("/")).map_err(|e| {
        format!("tool pack entry '{raw}' failed cross-platform path validation: {e}")
    })?;
    if parts.len() > max_depth {
        return Err(format!(
            "tool pack entry '{raw}' exceeds maximum path depth ({} > {max_depth})",
            parts.len()
        ));
    }
    Ok(Some(parts))
}

fn le_u16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

struct ZipLoc {
    entries_total: u64,
    cd_size: u64,
    cd_offset: u64,
}

fn locate_zip_central_dir(file: &mut File) -> Result<ZipLoc, String> {
    let file_len = file
        .metadata()
        .map_err(|e| format!("failed to stat ZIP archive: {e}"))?
        .len();
    if file_len < 22 {
        return Err("ZIP archive is too short for End of Central Directory record".to_string());
    }
    let tail_len = file_len.min(65_557) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("failed to seek to ZIP tail: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|e| format!("failed to read ZIP tail: {e}"))?;

    let mut eocd_pos = None;
    let mut i = tail_len.saturating_sub(22);
    loop {
        if &tail[i..i + 4] == b"PK\x05\x06" {
            let comment_len = le_u16(&tail[i + 20..i + 22]) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_pos = Some(i);
                break;
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    let pos =
        eocd_pos.ok_or_else(|| "ZIP End of Central Directory record not found".to_string())?;
    let eocd = &tail[pos..pos + 22];
    let disk_num = le_u16(&eocd[4..6]);
    let cd_disk = le_u16(&eocd[6..8]);
    let entries_disk = le_u16(&eocd[8..10]);
    let entries_total_16 = le_u16(&eocd[10..12]);
    let cd_size_32 = le_u32(&eocd[12..16]);
    let cd_offset_32 = le_u32(&eocd[16..20]);

    if disk_num != 0 || cd_disk != 0 || entries_disk != entries_total_16 {
        return Err("multi-disk ZIP archives are not supported".to_string());
    }

    let has_zip64_loc = pos >= 20 && &tail[pos - 20..pos - 16] == b"PK\x06\x07";
    let needs_zip64 =
        entries_total_16 == u16::MAX || cd_size_32 == u32::MAX || cd_offset_32 == u32::MAX;

    if has_zip64_loc {
        let loc = &tail[pos - 20..pos];
        let z64_disk = le_u32(&loc[4..8]);
        let z64_off = le_u64(&loc[8..16]);
        let z64_total_disks = le_u32(&loc[16..20]);
        if z64_disk != 0 || z64_total_disks > 1 {
            return Err("multi-disk ZIP64 archives are not supported".to_string());
        }
        file.seek(SeekFrom::Start(z64_off))
            .map_err(|e| format!("failed to seek to ZIP64 EOCD: {e}"))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64)
            .map_err(|e| format!("failed to read ZIP64 EOCD: {e}"))?;
        if &z64[0..4] != b"PK\x06\x06" {
            return Err("invalid ZIP64 End of Central Directory signature".to_string());
        }
        if le_u32(&z64[16..20]) != 0 || le_u32(&z64[20..24]) != 0 {
            return Err("multi-disk ZIP64 archives are not supported".to_string());
        }
        let entries_disk_64 = le_u64(&z64[24..32]);
        let entries_total = le_u64(&z64[32..40]);
        if entries_disk_64 != entries_total {
            return Err("multi-disk ZIP64 archives are not supported".to_string());
        }
        return Ok(ZipLoc {
            entries_total,
            cd_size: le_u64(&z64[40..48]),
            cd_offset: le_u64(&z64[48..56]),
        });
    } else if needs_zip64 {
        return Err("ZIP uses 0xFFFF sentinel without ZIP64 EOCD locator".to_string());
    }

    Ok(ZipLoc {
        entries_total: u64::from(entries_total_16),
        cd_size: u64::from(cd_size_32),
        cd_offset: u64::from(cd_offset_32),
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_zip64_extra(
    extra: &[u8],
    uncomp_size: &mut u64,
    comp_size: &mut u64,
    local_offset: &mut u64,
    need_uncomp: bool,
    need_comp: bool,
    need_offset: bool,
    need_disk: bool,
) -> Result<(), String> {
    let mut idx = 0usize;
    while idx + 4 <= extra.len() {
        let id = le_u16(&extra[idx..idx + 2]);
        let sz = le_u16(&extra[idx + 2..idx + 4]) as usize;
        idx += 4;
        if idx + sz > extra.len() {
            return Err("truncated ZIP extra field".to_string());
        }
        if id == 0x0001 {
            let mut p = idx;
            let end = idx + sz;
            if need_uncomp {
                if p + 8 > end {
                    return Err("truncated ZIP64 uncompressed size".to_string());
                }
                *uncomp_size = le_u64(&extra[p..p + 8]);
                p += 8;
            }
            if need_comp {
                if p + 8 > end {
                    return Err("truncated ZIP64 compressed size".to_string());
                }
                *comp_size = le_u64(&extra[p..p + 8]);
                p += 8;
            }
            if need_offset {
                if p + 8 > end {
                    return Err("truncated ZIP64 local header offset".to_string());
                }
                *local_offset = le_u64(&extra[p..p + 8]);
                p += 8;
            }
            if need_disk {
                if p + 4 > end {
                    return Err("truncated ZIP64 disk number".to_string());
                }
                if le_u32(&extra[p..p + 4]) != 0 {
                    return Err("multi-disk ZIP64 entry is not supported".to_string());
                }
            }
            return Ok(());
        }
        idx += sz;
    }
    if need_uncomp || need_comp || need_offset {
        return Err("missing ZIP64 extra field for oversized entry".to_string());
    }
    Ok(())
}

fn extract_zip(
    mut file: File,
    staging_dir: &Path,
    limits: &ToolPackExtractLimits,
) -> Result<ExtractedManifest, String> {
    let loc = locate_zip_central_dir(&mut file)?;
    if loc.cd_size > MAX_ZIP_CENTRAL_DIR_BYTES {
        return Err(format!(
            "ZIP Central Directory is too large ({} bytes)",
            loc.cd_size
        ));
    }
    if loc.entries_total > limits.max_files as u64 {
        return Err(format!(
            "ZIP archive has {} entries, exceeding limit {}",
            loc.entries_total, limits.max_files
        ));
    }
    file.seek(SeekFrom::Start(loc.cd_offset))
        .map_err(|e| format!("failed to seek to ZIP Central Directory: {e}"))?;
    let mut cd = vec![0u8; loc.cd_size as usize];
    file.read_exact(&mut cd)
        .map_err(|e| format!("failed to read ZIP Central Directory: {e}"))?;

    let mut state = ExtractState::new();
    let mut buf = vec![0u8; COPY_BUF_LEN];
    let mut pos = 0usize;

    for _ in 0..loc.entries_total {
        if pos + 46 > cd.len() {
            return Err("truncated ZIP Central Directory header".to_string());
        }
        if &cd[pos..pos + 4] != b"PK\x01\x02" {
            return Err("invalid ZIP Central Directory header signature".to_string());
        }
        let made_by = le_u16(&cd[pos + 4..pos + 6]);
        let flags = le_u16(&cd[pos + 8..pos + 10]);
        let method = le_u16(&cd[pos + 10..pos + 12]);
        let expected_crc = le_u32(&cd[pos + 16..pos + 20]);
        let comp_32 = le_u32(&cd[pos + 20..pos + 24]);
        let uncomp_32 = le_u32(&cd[pos + 24..pos + 28]);
        let name_len = le_u16(&cd[pos + 28..pos + 30]) as usize;
        let extra_len = le_u16(&cd[pos + 30..pos + 32]) as usize;
        let comment_len = le_u16(&cd[pos + 32..pos + 34]) as usize;
        let disk_start_16 = le_u16(&cd[pos + 34..pos + 36]);
        let ext_attr = le_u32(&cd[pos + 38..pos + 42]);
        let offset_32 = le_u32(&cd[pos + 42..pos + 46]);

        let rec_end = pos + 46 + name_len + extra_len + comment_len;
        if rec_end > cd.len() {
            return Err("truncated ZIP Central Directory variable fields".to_string());
        }
        let raw_name = std::str::from_utf8(&cd[pos + 46..pos + 46 + name_len])
            .map_err(|e| format!("ZIP entry filename is not valid UTF-8: {e}"))?;
        let extra = &cd[pos + 46 + name_len..pos + 46 + name_len + extra_len];
        pos = rec_end;

        if flags & 0x0001 != 0 {
            return Err(format!("encrypted ZIP entry '{raw_name}' is not supported"));
        }
        if disk_start_16 != 0 && disk_start_16 != u16::MAX {
            return Err("multi-disk ZIP entry is not supported".to_string());
        }

        let mut comp_size = u64::from(comp_32);
        let mut uncomp_size = u64::from(uncomp_32);
        let mut local_offset = u64::from(offset_32);
        if comp_32 == u32::MAX
            || uncomp_32 == u32::MAX
            || offset_32 == u32::MAX
            || disk_start_16 == u16::MAX
        {
            apply_zip64_extra(
                extra,
                &mut uncomp_size,
                &mut comp_size,
                &mut local_offset,
                uncomp_32 == u32::MAX,
                comp_32 == u32::MAX,
                offset_32 == u32::MAX,
                disk_start_16 == u16::MAX,
            )?;
        }

        let mut is_exec = false;
        let mut unix_is_dir = false;
        if (made_by >> 8) == 3 {
            let unix_mode = (ext_attr >> 16) & 0o177777;
            let ftype = unix_mode & 0o170000;
            if ftype == 0o120000 {
                return Err(format!(
                    "tool pack contains forbidden symbolic link '{raw_name}'"
                ));
            } else if ftype != 0 && ftype != 0o100000 && ftype != 0o040000 {
                return Err(format!(
                    "tool pack entry '{raw_name}' has unsupported Unix file type 0o{ftype:06o}"
                ));
            }
            unix_is_dir = ftype == 0o040000;
            is_exec = (unix_mode & 0o111) != 0;
        }
        let is_dir = raw_name.ends_with('/') || unix_is_dir;

        let Some(parts) = validate_archive_rel_path(raw_name, is_dir, limits.max_depth)? else {
            continue;
        };
        state.count_file(limits)?;
        if is_dir {
            state.ensure_dir_chain(staging_dir, &parts)?;
            continue;
        }
        if state.bytes_written.saturating_add(uncomp_size) > limits.max_extracted_bytes {
            return Err(format!(
                "tool pack exceeds maximum extracted size ({} bytes limit)",
                limits.max_extracted_bytes
            ));
        }

        file.seek(SeekFrom::Start(local_offset))
            .map_err(|e| format!("failed to seek to ZIP local header for '{raw_name}': {e}"))?;
        let mut lfh = [0u8; 30];
        file.read_exact(&mut lfh)
            .map_err(|e| format!("failed to read ZIP local header for '{raw_name}': {e}"))?;
        if &lfh[0..4] != b"PK\x03\x04" {
            return Err(format!("invalid ZIP local file header for '{raw_name}'"));
        }
        let skip = u64::from(le_u16(&lfh[26..28])) + u64::from(le_u16(&lfh[28..30]));
        file.seek(SeekFrom::Current(skip as i64))
            .map_err(|e| format!("failed to seek past ZIP local header for '{raw_name}': {e}"))?;

        let (mut out_file, out_path) = state.create_entry_file(staging_dir, &parts)?;
        let (written, crc) = match method {
            0 => {
                if comp_size != uncomp_size {
                    return Err(format!(
                        "ZIP STORED entry '{raw_name}' has mismatched sizes ({comp_size} != {uncomp_size})"
                    ));
                }
                let mut limited = (&mut file).take(comp_size);
                stream_to_file(
                    &mut limited,
                    &mut out_file,
                    &mut buf,
                    uncomp_size,
                    &mut state,
                    limits,
                    raw_name,
                )?
            }
            8 => {
                let limited = (&mut file).take(comp_size);
                let mut decoder = DeflateDecoder::new(limited);
                stream_to_file(
                    &mut decoder,
                    &mut out_file,
                    &mut buf,
                    uncomp_size,
                    &mut state,
                    limits,
                    raw_name,
                )?
            }
            other => {
                return Err(format!(
                    "ZIP entry '{raw_name}' uses unsupported compression method {other}"
                ));
            }
        };
        if written != uncomp_size {
            return Err(format!(
                "ZIP entry '{raw_name}' uncompressed size mismatch (expected {uncomp_size}, got {written})"
            ));
        }
        if crc != expected_crc {
            return Err(format!(
                "ZIP entry '{raw_name}' CRC-32 mismatch (expected 0x{expected_crc:08x}, got 0x{crc:08x})"
            ));
        }
        state.record_file_perms(out_path, is_exec);
    }

    Ok(state.manifest)
}

fn stream_to_file<R: Read>(
    reader: &mut R,
    out_file: &mut File,
    buf: &mut [u8],
    max_entry_bytes: u64,
    state: &mut ExtractState,
    limits: &ToolPackExtractLimits,
    entry_name: &str,
) -> Result<(u64, u32), String> {
    let mut written: u64 = 0;
    let mut crc = Crc32Hasher::new();
    loop {
        let n = reader
            .read(buf)
            .map_err(|e| format!("failed to decompress '{entry_name}': {e}"))?;
        if n == 0 {
            break;
        }
        written = written
            .checked_add(n as u64)
            .ok_or_else(|| "entry size overflow".to_string())?;
        if written > max_entry_bytes {
            return Err(format!(
                "ZIP entry '{entry_name}' exceeded declared uncompressed size {max_entry_bytes}"
            ));
        }
        state.add_bytes(n as u64, limits)?;
        crc.update(&buf[..n]);
        out_file
            .write_all(&buf[..n])
            .map_err(|e| format!("failed writing tool pack entry '{entry_name}': {e}"))?;
    }
    Ok((written, crc.finalize()))
}

fn read_block_or_eof<R: Read>(reader: &mut R, block: &mut [u8; 512]) -> Result<bool, String> {
    let mut filled = 0usize;
    while filled < 512 {
        let n = reader
            .read(&mut block[filled..])
            .map_err(|e| format!("failed reading TAR stream: {e}"))?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err("unexpected truncated 512-byte TAR block".to_string());
        }
        filled += n;
    }
    Ok(true)
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, String> {
    if !field.is_empty() && (field[0] & 0x80) != 0 {
        let mut val: u64 = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = (val << 8) | u64::from(b);
        }
        return Ok(val);
    }
    let s = std::str::from_utf8(field)
        .map_err(|e| format!("invalid UTF-8 in TAR header field: {e}"))?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|e| format!("invalid TAR octal '{s}': {e}"))
}

fn verify_tar_checksum(hdr: &[u8; 512]) -> Result<(), String> {
    let expected = parse_tar_octal(&hdr[148..156])?;
    let mut unsigned_sum: u64 = 0;
    let mut signed_sum: i64 = 0;
    for (idx, &b) in hdr.iter().enumerate() {
        if (148..156).contains(&idx) {
            unsigned_sum += b' ' as u64;
            signed_sum += b' ' as i64;
        } else {
            unsigned_sum += b as u64;
            signed_sum += (b as i8) as i64;
        }
    }
    if expected == unsigned_sum || expected as i64 == signed_sum {
        Ok(())
    } else {
        Err(format!(
            "invalid TAR header checksum (expected {expected}, got {unsigned_sum})"
        ))
    }
}

fn trim_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn read_exact_bounded<R: Read>(reader: &mut R, len: u64, label: &str) -> Result<Vec<u8>, String> {
    if len > MAX_TAR_METADATA_BYTES {
        return Err(format!(
            "TAR {label} metadata exceeds {MAX_TAR_METADATA_BYTES} bytes"
        ));
    }
    let mut out = vec![0u8; len as usize];
    reader
        .read_exact(&mut out)
        .map_err(|e| format!("failed reading TAR {label} metadata: {e}"))?;
    let pad = (512 - (len % 512)) % 512;
    if pad > 0 {
        let mut sink = [0u8; 512];
        reader
            .read_exact(&mut sink[..pad as usize])
            .map_err(|e| format!("failed reading TAR {label} padding: {e}"))?;
    }
    Ok(out)
}

fn parse_pax_records(raw: &[u8]) -> Result<(Option<String>, Option<u64>), String> {
    let mut path = None;
    let mut size = None;
    let mut idx = 0usize;
    while idx < raw.len() {
        let Some(sp) = raw[idx..].iter().position(|&b| b == b' ') else {
            return Err("malformed PAX extended header record (missing length space)".to_string());
        };
        let len_str = std::str::from_utf8(&raw[idx..idx + sp])
            .map_err(|e| format!("invalid PAX record length: {e}"))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|e| format!("invalid PAX record length '{len_str}': {e}"))?;
        if rec_len == 0 || idx + rec_len > raw.len() {
            return Err("truncated PAX extended header record".to_string());
        }
        let body = &raw[idx + sp + 1..idx + rec_len];
        let body = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some(eq) = body.iter().position(|&b| b == b'=') {
            let key = &body[..eq];
            let val = &body[eq + 1..];
            if key == b"path" {
                path = Some(
                    String::from_utf8(val.to_vec())
                        .map_err(|e| format!("PAX path is not UTF-8: {e}"))?,
                );
            } else if key == b"size" {
                let s =
                    std::str::from_utf8(val).map_err(|e| format!("PAX size is not UTF-8: {e}"))?;
                size = Some(
                    s.parse::<u64>()
                        .map_err(|e| format!("invalid PAX size '{s}': {e}"))?,
                );
            }
        }
        idx += rec_len;
    }
    Ok((path, size))
}

fn extract_tar<R: Read>(
    mut reader: R,
    staging_dir: &Path,
    limits: &ToolPackExtractLimits,
) -> Result<ExtractedManifest, String> {
    let mut state = ExtractState::new();
    let mut buf = vec![0u8; COPY_BUF_LEN];
    let mut hdr = [0u8; 512];
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_longname: Option<String> = None;

    while read_block_or_eof(&mut reader, &mut hdr)? {
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        verify_tar_checksum(&hdr)?;
        let typeflag = hdr[156];
        let hdr_size = parse_tar_octal(&hdr[124..136])?;
        let mode = parse_tar_octal(&hdr[100..108])?;

        match typeflag {
            b'x' => {
                let raw = read_exact_bounded(&mut reader, hdr_size, "PAX")?;
                let (p, s) = parse_pax_records(&raw)?;
                if p.is_some() {
                    pax_path = p;
                }
                if s.is_some() {
                    pax_size = s;
                }
                continue;
            }
            b'g' => {
                let _ = read_exact_bounded(&mut reader, hdr_size, "global PAX")?;
                continue;
            }
            b'L' => {
                let raw = read_exact_bounded(&mut reader, hdr_size, "GNU LongName")?;
                gnu_longname = Some(trim_cstr(&raw));
                continue;
            }
            b'1' => return Err("tool pack TAR archive contains forbidden hardlink".to_string()),
            b'2' => return Err("tool pack TAR archive contains forbidden symlink".to_string()),
            b'3' | b'4' | b'6' => {
                return Err(format!(
                    "tool pack TAR archive contains forbidden special file (type '{}')",
                    typeflag as char
                ));
            }
            b'0' | 0 | b'5' => {}
            other => {
                return Err(format!(
                    "tool pack TAR archive contains unsupported entry type 0x{other:02x}"
                ));
            }
        }

        let size = pax_size.take().unwrap_or(hdr_size);
        let raw_name = if let Some(p) = pax_path.take() {
            gnu_longname.take();
            p
        } else if let Some(g) = gnu_longname.take() {
            g
        } else {
            let name_part = trim_cstr(&hdr[0..100]);
            let prefix_part = trim_cstr(&hdr[345..500]);
            if prefix_part.is_empty() {
                name_part
            } else {
                format!("{prefix_part}/{name_part}")
            }
        };

        let is_dir = typeflag == b'5'
            || ((typeflag == b'0' || typeflag == 0) && raw_name.ends_with('/') && size == 0);
        let Some(parts) = validate_archive_rel_path(&raw_name, is_dir, limits.max_depth)? else {
            skip_tar_payload(&mut reader, size, &mut buf)?;
            continue;
        };

        state.count_file(limits)?;
        if is_dir {
            skip_tar_payload(&mut reader, size, &mut buf)?;
            state.ensure_dir_chain(staging_dir, &parts)?;
            continue;
        }

        if state.bytes_written.saturating_add(size) > limits.max_extracted_bytes {
            return Err(format!(
                "tool pack exceeds maximum extracted size ({} bytes limit)",
                limits.max_extracted_bytes
            ));
        }

        let (mut out_file, out_path) = state.create_entry_file(staging_dir, &parts)?;
        let mut remaining = size;
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = reader
                .read(&mut buf[..want])
                .map_err(|e| format!("failed reading TAR entry '{raw_name}': {e}"))?;
            if n == 0 {
                return Err(format!("unexpected EOF inside TAR entry '{raw_name}'"));
            }
            state.add_bytes(n as u64, limits)?;
            out_file
                .write_all(&buf[..n])
                .map_err(|e| format!("failed writing TAR entry '{raw_name}': {e}"))?;
            remaining -= n as u64;
        }
        let pad = (512 - (size % 512)) % 512;
        if pad > 0 {
            reader
                .read_exact(&mut buf[..pad as usize])
                .map_err(|e| format!("failed reading TAR padding for '{raw_name}': {e}"))?;
        }
        state.record_file_perms(out_path, (mode & 0o111) != 0);
    }

    Ok(state.manifest)
}

fn skip_tar_payload<R: Read>(reader: &mut R, size: u64, buf: &mut [u8]) -> Result<(), String> {
    let total = size + ((512 - (size % 512)) % 512);
    let mut rem = total;
    while rem > 0 {
        let want = (rem as usize).min(buf.len());
        let n = reader
            .read(&mut buf[..want])
            .map_err(|e| format!("failed skipping TAR entry payload: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while skipping TAR entry payload".to_string());
        }
        rem -= n as u64;
    }
    Ok(())
}
