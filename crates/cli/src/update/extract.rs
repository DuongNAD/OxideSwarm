//! Pure safe-Rust bounded archive extraction and pre-swap `--version` smoke check (`UPD-1`).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use flate2::read::{DeflateDecoder, GzDecoder};

use super::UpdateError;

/// Maximum uncompressed size allowed for a single extracted file (128 MiB).
pub const MAX_EXTRACTED_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum cumulative uncompressed bytes scanned across an archive (256 MiB).
pub const MAX_EXTRACTED_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum number of archive entries permitted.
pub const MAX_ARCHIVE_ENTRIES: usize = 256;
/// Maximum ZIP central directory buffer allocated before scanning entries (4 MiB).
const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 4 * 1024 * 1024;
/// Timeout for the pre-swap `<staged_exe> --version` smoke check.
pub const SMOKE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Validates an archive member path, refusing traversal, absolute paths, and drive prefixes.
pub fn validate_archive_entry_path(raw: &str) -> Result<PathBuf, UpdateError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(UpdateError::Verify(
            "archive contains empty or NUL-byte entry path".into(),
        ));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(UpdateError::Verify(format!(
            "refusing archive entry with absolute path '{raw}'"
        )));
    }
    if raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':' {
        return Err(UpdateError::Verify(format!(
            "refusing archive entry with Windows drive prefix '{raw}'"
        )));
    }
    let normalized = raw.replace('\\', "/");
    let mut clean = PathBuf::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(UpdateError::Verify(format!(
                "refusing archive entry with path traversal '{raw}'"
            )));
        }
        clean.push(seg);
    }
    for comp in clean.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(UpdateError::Verify(format!(
                    "refusing unsafe archive entry path '{raw}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(UpdateError::Verify(format!(
            "archive entry '{raw}' resolves to empty path"
        )));
    }
    Ok(clean)
}

/// Extracts `expected_exe_name` safely from a verified `.tar.gz` or `.zip` archive into `dest_dir`.
pub fn extract_verified_binary(
    archive_path: &Path,
    archive_name: &str,
    dest_dir: &Path,
    expected_exe_name: &str,
) -> Result<PathBuf, UpdateError> {
    if archive_name.ends_with(".tar.gz") || archive_name.ends_with(".tgz") {
        extract_from_tar_gz(archive_path, dest_dir, expected_exe_name)
    } else if archive_name.ends_with(".zip") {
        extract_from_zip(archive_path, dest_dir, expected_exe_name)
    } else {
        Err(UpdateError::Verify(format!(
            "unsupported archive format for '{archive_name}'"
        )))
    }
}

/// Runs `<staged_exe> --version` with a strict timeout and verifies `expected_version` is printed.
pub async fn smoke_check_binary(
    staged_exe: &Path,
    expected_version: &str,
) -> Result<String, UpdateError> {
    let child = tokio::process::Command::new(staged_exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            UpdateError::Verify(format!(
                "failed to execute staged binary '{}' for --version check: {e}",
                staged_exe.display()
            ))
        })?;

    let out = tokio::time::timeout(SMOKE_CHECK_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            UpdateError::Verify(format!(
                "staged binary '{}' timed out during --version smoke check",
                staged_exe.display()
            ))
        })?
        .map_err(|e| {
            UpdateError::Verify(format!(
                "staged binary '{}' --version smoke check failed: {e}",
                staged_exe.display()
            ))
        })?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(UpdateError::Verify(format!(
            "staged binary --version exited with {}: {}",
            out.status,
            stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !stdout.contains(expected_version) {
        return Err(UpdateError::Verify(format!(
            "staged binary --version output '{stdout}' did not match expected version '{expected_version}'"
        )));
    }
    Ok(stdout)
}

fn is_target_exe_path(clean: &Path, expected_exe_name: &str) -> bool {
    let mut comps = clean.components();
    match (comps.next(), comps.next(), comps.next()) {
        // `<exe>` at archive root
        (Some(Component::Normal(a)), None, None) => a == expected_exe_name,
        // `<top-dir>/<exe>` inside a single wrapper directory
        (Some(Component::Normal(_)), Some(Component::Normal(b)), None) => b == expected_exe_name,
        _ => false,
    }
}

fn extract_from_tar_gz(
    archive_path: &Path,
    dest_dir: &Path,
    expected_exe_name: &str,
) -> Result<PathBuf, UpdateError> {
    let f = File::open(archive_path)
        .map_err(|e| UpdateError::Verify(format!("cannot open archive: {e}")))?;
    let mut gz = GzDecoder::new(f);
    let mut header = [0u8; 512];
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut pax_path: Option<String> = None;
    let mut extracted_path: Option<PathBuf> = None;

    loop {
        if !read_exact_or_eof(&mut gz, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        entries += 1;
        if entries > MAX_ARCHIVE_ENTRIES {
            return Err(UpdateError::Verify(format!(
                "tar.gz archive exceeds maximum {MAX_ARCHIVE_ENTRIES} entries"
            )));
        }
        verify_tar_checksum(&header)?;

        let typeflag = header[156];
        let size = parse_tar_size(&header[124..136])?;
        if size > MAX_EXTRACTED_FILE_BYTES {
            return Err(UpdateError::Verify(format!(
                "tar entry size {size} exceeds limit ({MAX_EXTRACTED_FILE_BYTES} bytes)"
            )));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_EXTRACTED_TOTAL_BYTES {
            return Err(UpdateError::Verify(format!(
                "tar archive uncompressed total exceeds limit ({MAX_EXTRACTED_TOTAL_BYTES} bytes)"
            )));
        }

        // PAX extended header (`x`) or global header (`g`)
        if typeflag == b'x' || typeflag == b'g' {
            if size > 64 * 1024 {
                return Err(UpdateError::Verify(
                    "PAX header exceeds 64 KiB limit".into(),
                ));
            }
            let mut pax_buf = vec![0u8; size as usize];
            gz.read_exact(&mut pax_buf)
                .map_err(|e| UpdateError::Verify(format!("truncated PAX header: {e}")))?;
            skip_tar_padding(&mut gz, size)?;
            if typeflag == b'x' {
                pax_path = parse_pax_path(&pax_buf);
            }
            continue;
        }

        // Refuse symlinks, hardlinks, device nodes, FIFOs unconditionally.
        match typeflag {
            b'0' | 0 => {} // regular file
            b'5' => {}     // directory
            b'1' => {
                return Err(UpdateError::Verify(
                    "refusing tar archive containing hardlink entry".into(),
                ));
            }
            b'2' => {
                return Err(UpdateError::Verify(
                    "refusing tar archive containing symlink entry".into(),
                ));
            }
            other => {
                return Err(UpdateError::Verify(format!(
                    "refusing unsupported tar entry typeflag 0x{other:02x}"
                )));
            }
        }

        let raw_name = match pax_path.take() {
            Some(p) => p,
            None => parse_tar_name(&header)?,
        };
        let clean = validate_archive_entry_path(&raw_name)?;

        if typeflag == b'5' {
            skip_tar_bytes(&mut gz, size)?;
            skip_tar_padding(&mut gz, size)?;
            continue;
        }

        if is_target_exe_path(&clean, expected_exe_name) {
            if extracted_path.is_some() {
                return Err(UpdateError::Verify(format!(
                    "tar archive contains duplicate '{expected_exe_name}' entries"
                )));
            }
            let out_path = dest_dir.join(expected_exe_name);
            let mut out_file = create_staged_exe_file(&out_path)?;
            copy_exact_bounded(&mut gz, &mut out_file, size)?;
            out_file
                .flush()
                .map_err(|e| UpdateError::General(format!("flush staged binary: {e}")))?;
            extracted_path = Some(out_path);
        } else {
            skip_tar_bytes(&mut gz, size)?;
        }
        skip_tar_padding(&mut gz, size)?;
    }

    extracted_path.ok_or_else(|| {
        UpdateError::Verify(format!(
            "executable '{expected_exe_name}' not found inside tar.gz archive"
        ))
    })
}

fn extract_from_zip(
    archive_path: &Path,
    dest_dir: &Path,
    expected_exe_name: &str,
) -> Result<PathBuf, UpdateError> {
    let mut f = File::open(archive_path)
        .map_err(|e| UpdateError::Verify(format!("cannot open zip archive: {e}")))?;
    let file_len = f
        .metadata()
        .map_err(|e| UpdateError::Verify(format!("stat zip archive: {e}")))?
        .len();
    if file_len < 22 {
        return Err(UpdateError::Verify("zip archive too small".into()));
    }

    let tail_len = file_len.min(65_557) as usize;
    f.seek(SeekFrom::End(-(tail_len as i64)))
        .map_err(|e| UpdateError::Verify(format!("seek zip EOCD: {e}")))?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail)
        .map_err(|e| UpdateError::Verify(format!("read zip EOCD: {e}")))?;

    let eocd_pos = tail
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| UpdateError::Verify("zip EOCD signature not found".into()))?;
    if eocd_pos + 22 > tail.len() {
        return Err(UpdateError::Verify("truncated zip EOCD".into()));
    }
    let eocd = &tail[eocd_pos..];
    let entry_count = u16::from_le_bytes([eocd[10], eocd[11]]) as usize;
    let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]) as u64;
    let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as u64;

    if entry_count > MAX_ARCHIVE_ENTRIES {
        return Err(UpdateError::Verify(format!(
            "zip archive has {entry_count} entries (limit {MAX_ARCHIVE_ENTRIES})"
        )));
    }
    if cd_size > MAX_ZIP_CENTRAL_DIR_BYTES {
        return Err(UpdateError::Verify(format!(
            "zip central directory size {cd_size} exceeds limit ({MAX_ZIP_CENTRAL_DIR_BYTES} bytes)"
        )));
    }
    if cd_offset.saturating_add(cd_size) > file_len {
        return Err(UpdateError::Verify(
            "zip central directory extends past end of file".into(),
        ));
    }

    f.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| UpdateError::Verify(format!("seek zip central directory: {e}")))?;
    let mut cd_buf = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd_buf)
        .map_err(|e| UpdateError::Verify(format!("read zip central directory: {e}")))?;

    let mut pos = 0usize;
    let mut total_uncompressed = 0u64;
    let mut target_entry: Option<(u16, u32, u64, u64, u64)> = None;

    for _ in 0..entry_count {
        if pos + 46 > cd_buf.len() {
            return Err(UpdateError::Verify(
                "truncated zip central directory entry".into(),
            ));
        }
        if cd_buf[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(UpdateError::Verify(
                "invalid zip central directory signature".into(),
            ));
        }
        let method = u16::from_le_bytes([cd_buf[pos + 10], cd_buf[pos + 11]]);
        let crc = u32::from_le_bytes([
            cd_buf[pos + 16],
            cd_buf[pos + 17],
            cd_buf[pos + 18],
            cd_buf[pos + 19],
        ]);
        let comp_size = u32::from_le_bytes([
            cd_buf[pos + 20],
            cd_buf[pos + 21],
            cd_buf[pos + 22],
            cd_buf[pos + 23],
        ]) as u64;
        let uncomp_size = u32::from_le_bytes([
            cd_buf[pos + 24],
            cd_buf[pos + 25],
            cd_buf[pos + 26],
            cd_buf[pos + 27],
        ]) as u64;
        let name_len = u16::from_le_bytes([cd_buf[pos + 28], cd_buf[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd_buf[pos + 30], cd_buf[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd_buf[pos + 32], cd_buf[pos + 33]]) as usize;
        let ext_attrs = u32::from_le_bytes([
            cd_buf[pos + 38],
            cd_buf[pos + 39],
            cd_buf[pos + 40],
            cd_buf[pos + 41],
        ]);
        let local_offset = u32::from_le_bytes([
            cd_buf[pos + 42],
            cd_buf[pos + 43],
            cd_buf[pos + 44],
            cd_buf[pos + 45],
        ]) as u64;

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        if name_end + extra_len + comment_len > cd_buf.len() {
            return Err(UpdateError::Verify(
                "truncated zip central directory name".into(),
            ));
        }
        let raw_name = std::str::from_utf8(&cd_buf[name_start..name_end])
            .map_err(|_| UpdateError::Verify("zip entry name is not UTF-8".into()))?;

        // Reject Unix symlinks encoded in zip external file attributes.
        let unix_mode = (ext_attrs >> 16) & 0o170_000;
        if unix_mode == 0o120_000 {
            return Err(UpdateError::Verify(format!(
                "refusing zip symlink entry '{raw_name}'"
            )));
        }
        let clean = validate_archive_entry_path(raw_name)?;
        if uncomp_size > MAX_EXTRACTED_FILE_BYTES {
            return Err(UpdateError::Verify(format!(
                "zip entry '{raw_name}' exceeds {MAX_EXTRACTED_FILE_BYTES} byte limit"
            )));
        }
        total_uncompressed = total_uncompressed.saturating_add(uncomp_size);
        if total_uncompressed > MAX_EXTRACTED_TOTAL_BYTES {
            return Err(UpdateError::Verify(format!(
                "zip total uncompressed size exceeds {MAX_EXTRACTED_TOTAL_BYTES} byte limit"
            )));
        }

        if !raw_name.ends_with('/') && is_target_exe_path(&clean, expected_exe_name) {
            if target_entry.is_some() {
                return Err(UpdateError::Verify(format!(
                    "zip archive contains duplicate '{expected_exe_name}' entries"
                )));
            }
            target_entry = Some((method, crc, comp_size, uncomp_size, local_offset));
        }

        pos = name_end + extra_len + comment_len;
    }

    let (method, expected_crc, comp_size, uncomp_size, local_offset) =
        target_entry.ok_or_else(|| {
            UpdateError::Verify(format!(
                "executable '{expected_exe_name}' not found inside zip archive"
            ))
        })?;

    f.seek(SeekFrom::Start(local_offset))
        .map_err(|e| UpdateError::Verify(format!("seek zip local header: {e}")))?;
    let mut lfh = [0u8; 30];
    f.read_exact(&mut lfh)
        .map_err(|e| UpdateError::Verify(format!("read zip local header: {e}")))?;
    if lfh[0..4] != [0x50, 0x4b, 0x03, 0x04] {
        return Err(UpdateError::Verify(
            "invalid zip local file header signature".into(),
        ));
    }
    let l_name_len = u16::from_le_bytes([lfh[26], lfh[27]]) as u64;
    let l_extra_len = u16::from_le_bytes([lfh[28], lfh[29]]) as u64;
    let data_offset = local_offset + 30 + l_name_len + l_extra_len;
    if data_offset.saturating_add(comp_size) > file_len {
        return Err(UpdateError::Verify(
            "zip entry payload extends past end of file".into(),
        ));
    }
    f.seek(SeekFrom::Start(data_offset))
        .map_err(|e| UpdateError::Verify(format!("seek zip entry data: {e}")))?;

    let out_path = dest_dir.join(expected_exe_name);
    let mut out_file = create_staged_exe_file(&out_path)?;
    let bounded_in = f.take(comp_size);
    let actual_crc = match method {
        0 => copy_and_crc32(bounded_in, &mut out_file, uncomp_size)?,
        8 => copy_and_crc32(DeflateDecoder::new(bounded_in), &mut out_file, uncomp_size)?,
        other => {
            return Err(UpdateError::Verify(format!(
                "unsupported zip compression method {other}"
            )));
        }
    };
    out_file
        .flush()
        .map_err(|e| UpdateError::General(format!("flush extracted zip binary: {e}")))?;
    if actual_crc != expected_crc {
        return Err(UpdateError::Verify(format!(
            "zip CRC-32 mismatch for '{expected_exe_name}' (got 0x{actual_crc:08x}, expected 0x{expected_crc:08x})"
        )));
    }
    Ok(out_path)
}

fn create_staged_exe_file(path: &Path) -> Result<File, UpdateError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    opts.open(path).map_err(|e| {
        UpdateError::General(format!(
            "failed to create staged executable '{}': {e}",
            path.display()
        ))
    })
}

fn copy_exact_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    expected_bytes: u64,
) -> Result<(), UpdateError> {
    let mut remaining = expected_bytes;
    let mut buf = [0u8; 16 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = reader
            .read(&mut buf[..want])
            .map_err(|e| UpdateError::Verify(format!("failed reading archive payload: {e}")))?;
        if n == 0 {
            return Err(UpdateError::Verify(
                "unexpected EOF in archive payload".into(),
            ));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| UpdateError::General(format!("failed writing staged binary: {e}")))?;
        remaining -= n as u64;
    }
    Ok(())
}

fn copy_and_crc32<R: Read, W: Write>(
    mut reader: R,
    writer: &mut W,
    expected_bytes: u64,
) -> Result<u32, UpdateError> {
    let mut buf = [0u8; 16 * 1024];
    let mut written = 0u64;
    let mut crc: u32 = 0xffff_ffff;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateError::Verify(format!("zip decompression error: {e}")))?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > expected_bytes || written > MAX_EXTRACTED_FILE_BYTES {
            return Err(UpdateError::Verify(
                "zip decompressed payload exceeds declared or maximum size".into(),
            ));
        }
        for &b in &buf[..n] {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| UpdateError::General(format!("write extracted zip binary: {e}")))?;
    }
    if written != expected_bytes {
        return Err(UpdateError::Verify(format!(
            "zip decompressed size {written} did not match header {expected_bytes}"
        )));
    }
    Ok(!crc)
}

fn read_exact_or_eof<R: Read>(reader: &mut R, dst: &mut [u8]) -> Result<bool, UpdateError> {
    let mut off = 0usize;
    while off < dst.len() {
        let n = reader
            .read(&mut dst[off..])
            .map_err(|e| UpdateError::Verify(format!("tar.gz read error: {e}")))?;
        if n == 0 {
            if off == 0 {
                return Ok(false);
            }
            return Err(UpdateError::Verify("truncated tar header block".into()));
        }
        off += n;
    }
    Ok(true)
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<(), UpdateError> {
    let stored = parse_tar_octal(&header[148..156])?;
    let mut sum_unsigned: u64 = 0;
    for (i, &b) in header.iter().enumerate() {
        let byte = if (148..156).contains(&i) { b' ' } else { b };
        sum_unsigned += u64::from(byte);
    }
    if sum_unsigned != stored {
        return Err(UpdateError::Verify(format!(
            "invalid tar header checksum (stored {stored}, computed {sum_unsigned})"
        )));
    }
    Ok(())
}

fn parse_tar_size(field: &[u8]) -> Result<u64, UpdateError> {
    if !field.is_empty() && (field[0] & 0x80) != 0 {
        // Base-256 big-endian tar extension (bit 6 indicates negative two's complement).
        if (field[0] & 0x40) != 0 {
            return Err(UpdateError::Verify("negative tar base-256 size".into()));
        }
        let mut val = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = val
                .checked_mul(256)
                .ok_or_else(|| UpdateError::Verify("tar base-256 size overflow".into()))?
                | u64::from(b);
        }
        return Ok(val);
    }
    parse_tar_octal(field)
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, UpdateError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let s = std::str::from_utf8(&field[..end])
        .map_err(|_| UpdateError::Verify("tar octal field is not UTF-8".into()))?
        .trim();
    if s.is_empty() {
        return Ok(0);
    }
    if !s.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        return Err(UpdateError::Verify(format!(
            "invalid tar octal field '{s}'"
        )));
    }
    u64::from_str_radix(s, 8)
        .map_err(|_| UpdateError::Verify(format!("invalid tar octal field '{s}'")))
}

fn parse_tar_name(header: &[u8; 512]) -> Result<String, UpdateError> {
    let name = cstr_utf8(&header[0..100])?;
    let prefix = cstr_utf8(&header[345..500])?;
    if prefix.is_empty() {
        Ok(name.to_string())
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

fn cstr_utf8(slice: &[u8]) -> Result<&str, UpdateError> {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    std::str::from_utf8(&slice[..end])
        .map_err(|_| UpdateError::Verify("tar entry path is not valid UTF-8".into()))
}

fn parse_pax_path(buf: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(buf).ok()?;
    for line in s.lines() {
        if let Some((_, kv)) = line.split_once(' ') {
            if let Some(path) = kv.strip_prefix("path=") {
                return Some(path.to_string());
            }
        }
    }
    None
}

fn skip_tar_bytes<R: Read>(reader: &mut R, mut remaining: u64) -> Result<(), UpdateError> {
    let mut discard = [0u8; 8192];
    while remaining > 0 {
        let want = (remaining as usize).min(discard.len());
        let n = reader
            .read(&mut discard[..want])
            .map_err(|e| UpdateError::Verify(format!("tar skip read error: {e}")))?;
        if n == 0 {
            return Err(UpdateError::Verify(
                "unexpected EOF skipping tar entry".into(),
            ));
        }
        remaining -= n as u64;
    }
    Ok(())
}

fn skip_tar_padding<R: Read>(reader: &mut R, size: u64) -> Result<(), UpdateError> {
    let rem = size % 512;
    if rem != 0 {
        skip_tar_bytes(reader, 512 - rem)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::test_server::{pack_tar_gz_entries, pack_zip_entries};

    #[test]
    fn path_validation_blocks_traversal_and_absolute_paths() {
        assert!(validate_archive_entry_path("../evil").is_err());
        assert!(validate_archive_entry_path("a/../../evil").is_err());
        assert!(validate_archive_entry_path("/etc/passwd").is_err());
        assert!(validate_archive_entry_path("C:\\Windows\\evil.exe").is_err());
        assert_eq!(
            validate_archive_entry_path("oxideswarm-0.4.9/oxideswarm").unwrap(),
            PathBuf::from("oxideswarm-0.4.9/oxideswarm")
        );
    }

    #[test]
    fn zip_extraction_roundtrips_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let good_zip = dir.path().join("good.zip");
        std::fs::write(
            &good_zip,
            pack_zip_entries(&[("oxideswarm.exe", b"MZ-test")]),
        )
        .unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        let extracted = extract_verified_binary(&good_zip, "good.zip", &out_dir, "oxideswarm.exe")
            .expect("good zip should extract");
        assert_eq!(std::fs::read(extracted).unwrap(), b"MZ-test");

        let bad_zip = dir.path().join("bad.zip");
        std::fs::write(&bad_zip, pack_zip_entries(&[("../escape", b"evil")])).unwrap();
        let err =
            extract_verified_binary(&bad_zip, "bad.zip", &out_dir, "oxideswarm.exe").unwrap_err();
        assert_eq!(
            err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn tar_gz_extraction_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let bad_tar = dir.path().join("bad.tar.gz");
        std::fs::write(
            &bad_tar,
            pack_tar_gz_entries(&[("oxideswarm", b"/etc/passwd", b'2', 0o777)]),
        )
        .unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        let err =
            extract_verified_binary(&bad_tar, "bad.tar.gz", &out_dir, "oxideswarm").unwrap_err();
        assert_eq!(
            err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn path_validation_edge_cases_target_matching_and_tar_helpers() {
        assert_eq!(MAX_EXTRACTED_FILE_BYTES, 134_217_728);
        assert_eq!(MAX_EXTRACTED_TOTAL_BYTES, 268_435_456);
        assert_eq!(MAX_ARCHIVE_ENTRIES, 256);

        for bad in ["", "a\0b", "\\unc\\path", "z:drive", ".", "./."] {
            assert!(
                validate_archive_entry_path(bad).is_err(),
                "expected error for '{bad}'"
            );
        }
        assert_eq!(
            validate_archive_entry_path("pkg\\oxideswarm.exe").unwrap(),
            PathBuf::from("pkg/oxideswarm.exe")
        );

        assert!(is_target_exe_path(Path::new("oxideswarm"), "oxideswarm"));
        assert!(is_target_exe_path(
            Path::new("pkg/oxideswarm"),
            "oxideswarm"
        ));
        assert!(!is_target_exe_path(
            Path::new("a/b/oxideswarm"),
            "oxideswarm"
        ));
        assert!(!is_target_exe_path(Path::new("pkg/other"), "oxideswarm"));

        // Unsupported archive extension rejected.
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("pkg.rar");
        std::fs::write(&fake, b"rar").unwrap();
        assert!(matches!(
            extract_verified_binary(&fake, "pkg.rar", dir.path(), "oxideswarm"),
            Err(UpdateError::Verify(_))
        ));

        // Tar base-256, octal, USTAR prefix, and PAX path parsers.
        let mut base256 = [0u8; 12];
        base256[0] = 0x80;
        base256[10] = 0x01;
        base256[11] = 0x00;
        assert_eq!(parse_tar_size(&base256).unwrap(), 256);
        assert_eq!(parse_tar_octal(b"   \0").unwrap(), 0);
        assert_eq!(parse_tar_octal(b"0000755\0").unwrap(), 0o755);
        assert!(parse_tar_octal(b"000999\0").is_err());

        let mut hdr = [0u8; 512];
        hdr[..10].copy_from_slice(b"oxideswarm");
        assert_eq!(parse_tar_name(&hdr).unwrap(), "oxideswarm");
        hdr[345..354].copy_from_slice(b"release-1");
        assert_eq!(parse_tar_name(&hdr).unwrap(), "release-1/oxideswarm");

        assert_eq!(
            parse_pax_path(b"30 mtime=12345\n25 path=pkg/oxideswarm\n").as_deref(),
            Some("pkg/oxideswarm")
        );
        assert_eq!(parse_pax_path(b"15 mtime=123\n"), None);
    }

    #[test]
    fn tar_gz_extraction_enforces_hardlinks_devices_dupes_checksum_and_extracts_wrapper() {
        let dir = tempfile::tempdir().unwrap();

        // Valid .tgz with directory entry, extra README, and wrapper-dir binary.
        let good_tgz = dir.path().join("good.tgz");
        std::fs::write(
            &good_tgz,
            pack_tar_gz_entries(&[
                ("rel", b"", b'5', 0o755),
                ("rel/README.txt", b"hello docs", b'0', 0o644),
                ("rel/oxideswarm", b"ELF-BINARY", b'0', 0o755),
            ]),
        )
        .unwrap();
        let out_ok = dir.path().join("out_ok");
        std::fs::create_dir(&out_ok).unwrap();
        let extracted =
            extract_verified_binary(&good_tgz, "good.tgz", &out_ok, "oxideswarm").unwrap();
        assert_eq!(std::fs::read(&extracted).unwrap(), b"ELF-BINARY");

        // Reject hardlink (b'1') and FIFO (b'6').
        for (tag, tf) in [("hardlink", b'1'), ("fifo", b'6')] {
            let p = dir.path().join(format!("{tag}.tar.gz"));
            std::fs::write(&p, pack_tar_gz_entries(&[("oxideswarm", b"", tf, 0o755)])).unwrap();
            let out = dir.path().join(format!("out_{tag}"));
            std::fs::create_dir(&out).unwrap();
            assert!(
                matches!(
                    extract_verified_binary(&p, "a.tar.gz", &out, "oxideswarm"),
                    Err(UpdateError::Verify(_))
                ),
                "expected Verify error for tar {tag}"
            );
        }

        // Reject duplicate target executables and missing executable.
        let dup_tar = dir.path().join("dup.tar.gz");
        std::fs::write(
            &dup_tar,
            pack_tar_gz_entries(&[
                ("oxideswarm", b"v1", b'0', 0o755),
                ("rel/oxideswarm", b"v2", b'0', 0o755),
            ]),
        )
        .unwrap();
        let out_dup = dir.path().join("out_dup");
        std::fs::create_dir(&out_dup).unwrap();
        assert!(matches!(
            extract_verified_binary(&dup_tar, "dup.tar.gz", &out_dup, "oxideswarm"),
            Err(UpdateError::Verify(_))
        ));

        let miss_tar = dir.path().join("miss.tar.gz");
        std::fs::write(
            &miss_tar,
            pack_tar_gz_entries(&[("README.txt", b"no bin", b'0', 0o644)]),
        )
        .unwrap();
        let out_miss = dir.path().join("out_miss");
        std::fs::create_dir(&out_miss).unwrap();
        assert!(matches!(
            extract_verified_binary(&miss_tar, "miss.tar.gz", &out_miss, "oxideswarm"),
            Err(UpdateError::Verify(_))
        ));

        // Corrupt tar checksum rejected.
        let mut bad_hdr = [0u8; 512];
        bad_hdr[..10].copy_from_slice(b"oxideswarm");
        bad_hdr[148..156].copy_from_slice(b"0000001\0");
        assert!(matches!(
            verify_tar_checksum(&bad_hdr),
            Err(UpdateError::Verify(_))
        ));
    }

    #[test]
    fn zip_extraction_enforces_symlinks_crc_duplicates_and_malformed_headers() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();

        // Too small / missing EOCD.
        let tiny = dir.path().join("tiny.zip");
        std::fs::write(&tiny, b"PK").unwrap();
        assert!(matches!(
            extract_verified_binary(&tiny, "tiny.zip", &out, "oxideswarm.exe"),
            Err(UpdateError::Verify(_))
        ));
        let no_eocd = dir.path().join("noeocd.zip");
        std::fs::write(&no_eocd, [0u8; 64]).unwrap();
        assert!(matches!(
            extract_verified_binary(&no_eocd, "noeocd.zip", &out, "oxideswarm.exe"),
            Err(UpdateError::Verify(_))
        ));

        // Duplicate target entries and missing executable rejected.
        let dup_zip = dir.path().join("dup.zip");
        std::fs::write(
            &dup_zip,
            pack_zip_entries(&[("oxideswarm.exe", b"a"), ("pkg/oxideswarm.exe", b"b")]),
        )
        .unwrap();
        assert!(matches!(
            extract_verified_binary(&dup_zip, "dup.zip", &out, "oxideswarm.exe"),
            Err(UpdateError::Verify(_))
        ));

        let miss_zip = dir.path().join("miss.zip");
        std::fs::write(&miss_zip, pack_zip_entries(&[("other.txt", b"x")])).unwrap();
        assert!(matches!(
            extract_verified_binary(&miss_zip, "miss.zip", &out, "oxideswarm.exe"),
            Err(UpdateError::Verify(_))
        ));

        // Corrupting the expected CRC-32 in the Central Directory triggers CRC-32 mismatch (Verify).
        let mut crc_bytes = pack_zip_entries(&[("oxideswarm.exe", b"MZ-valid-payload")]);
        let crc_cd_pos = crc_bytes
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        crc_bytes[crc_cd_pos + 16] ^= 0xff;
        let corrupt_zip = dir.path().join("corrupt-crc.zip");
        std::fs::write(&corrupt_zip, &crc_bytes).unwrap();
        let out_crc = dir.path().join("out_crc");
        std::fs::create_dir(&out_crc).unwrap();
        assert!(matches!(
            extract_verified_binary(&corrupt_zip, "corrupt-crc.zip", &out_crc, "oxideswarm.exe"),
            Err(UpdateError::Verify(ref m)) if m.contains("CRC-32 mismatch")
        ));

        // Set Unix symlink mode (0o120000 << 16) in Central Directory ext_attrs -> refused.
        let mut sym_bytes = pack_zip_entries(&[("oxideswarm.exe", b"/etc/passwd")]);
        let cd_pos = sym_bytes
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        let sym_attrs: u32 = 0o120_777 << 16;
        sym_bytes[cd_pos + 38..cd_pos + 42].copy_from_slice(&sym_attrs.to_le_bytes());
        let sym_zip = dir.path().join("sym.zip");
        std::fs::write(&sym_zip, &sym_bytes).unwrap();
        assert!(matches!(
            extract_verified_binary(&sym_zip, "sym.zip", &out, "oxideswarm.exe"),
            Err(UpdateError::Verify(ref m)) if m.contains("symlink")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn smoke_check_binary_verifies_exit_status_and_expected_version() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-oxideswarm");

        std::fs::write(&script, "#!/bin/sh\necho 'oxideswarm 0.4.9'\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = smoke_check_binary(&script, "0.4.9").await.unwrap();
        assert!(out.contains("0.4.9"));

        // Mismatched version rejected.
        assert!(matches!(
            smoke_check_binary(&script, "0.5.0").await,
            Err(UpdateError::Verify(ref m)) if m.contains("did not match expected version")
        ));

        // Non-zero exit code rejected (distinct file avoids in-place overwrite of an
        // already-executed script on Linux).
        let fail_script = dir.path().join("fake-oxideswarm-fail");
        std::fs::write(&fail_script, "#!/bin/sh\necho boom >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            smoke_check_binary(&fail_script, "0.4.9").await,
            Err(UpdateError::Verify(ref m)) if m.contains("exited with")
        ));

        // Missing binary rejected.
        assert!(matches!(
            smoke_check_binary(&dir.path().join("missing"), "0.4.9").await,
            Err(UpdateError::Verify(_))
        ));
    }

    #[test]
    fn bug62_tar_base256_overflow_negative_signed_octal_and_zip_cd_cap_are_rejected() {
        // 1. Base-256 sizes >= 2^64 must return Verify overflow error (never truncate mod 2^64).
        for overflow in [
            [0x80, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], // 2^80 (formerly truncated to 0)
            [0x80, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0], // 2^64 (formerly truncated to 0)
            [0x81, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],    // 2^88
            [0x80, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0x2a], // 2^64 + 42
        ] {
            let err = parse_tar_size(&overflow).expect_err("base-256 >= 2^64 must fail");
            assert!(
                matches!(err, UpdateError::Verify(ref m) if m.contains("overflow")),
                "expected overflow Verify error for {overflow:02x?}, got {err:?}"
            );
        }

        // 2. Negative GNU tar base-256 (bit 6 set, 0xc0..=0xff) must be rejected.
        for negative in [
            [0xff; 12],
            [0xc0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            [
                0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
            ],
        ] {
            let err = parse_tar_size(&negative).expect_err("negative base-256 size must fail");
            assert!(
                matches!(err, UpdateError::Verify(ref m) if m.contains("negative")),
                "expected negative Verify error for {negative:02x?}, got {err:?}"
            );
        }

        // 3. Valid base-256 boundary values (0, 256, u64::MAX) remain accepted.
        assert_eq!(
            parse_tar_size(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap(),
            0
        );
        assert_eq!(
            parse_tar_size(&[0x80, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])
                .unwrap(),
            u64::MAX
        );

        // 4. Signed octal fields ('+' prefix) must be rejected.
        for bad_octal in [
            b"+10\0".as_slice(),
            b" +000755\0".as_slice(),
            b"-1\0".as_slice(),
        ] {
            assert!(
                matches!(parse_tar_octal(bad_octal), Err(UpdateError::Verify(_))),
                "signed octal {bad_octal:?} must be rejected"
            );
        }

        // 5. End-to-end tar.gz with a valid checksum and base-256 2^80 size must fail with overflow.
        let dir = tempfile::tempdir().unwrap();
        let mut hdr = [0u8; 512];
        hdr[..10].copy_from_slice(b"oxideswarm");
        hdr[100..108].copy_from_slice(b"0000755\0");
        hdr[124..136].copy_from_slice(&[0x80, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        hdr[156] = b'0';
        hdr[148..156].fill(b' ');
        let csum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        let csum_str = format!("{csum:06o}\0 ");
        hdr[148..156].copy_from_slice(csum_str.as_bytes());
        let mut tar_bytes = Vec::with_capacity(1536);
        tar_bytes.extend_from_slice(&hdr);
        tar_bytes.extend_from_slice(&[0u8; 1024]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar_bytes).unwrap();
        let gz_bytes = encoder.finish().unwrap();
        let bad_tar = dir.path().join("overflow.tar.gz");
        std::fs::write(&bad_tar, gz_bytes).unwrap();
        let out_tar = dir.path().join("out_tar");
        std::fs::create_dir(&out_tar).unwrap();
        let err = extract_verified_binary(&bad_tar, "overflow.tar.gz", &out_tar, "oxideswarm")
            .unwrap_err();
        assert!(
            matches!(err, UpdateError::Verify(ref m) if m.contains("overflow")),
            "expected overflow error from tar.gz extraction, got {err:?}"
        );

        // 6. Oversized zip central directory (> 4 MiB) must be rejected before allocation.
        let cd_size: u32 = (4 * 1024 * 1024) + 1;
        let big_zip = dir.path().join("big-cd.zip");
        let mut f = File::create(&big_zip).unwrap();
        f.set_len(u64::from(cd_size) + 22).unwrap();
        f.seek(SeekFrom::Start(u64::from(cd_size))).unwrap();
        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
        eocd[16..20].copy_from_slice(&0u32.to_le_bytes());
        f.write_all(&eocd).unwrap();
        drop(f);
        let out_zip = dir.path().join("out_zip");
        std::fs::create_dir(&out_zip).unwrap();
        let zip_err = extract_verified_binary(&big_zip, "big-cd.zip", &out_zip, "oxideswarm.exe")
            .unwrap_err();
        assert!(
            matches!(zip_err, UpdateError::Verify(ref m) if m.contains("central directory") && m.contains("limit")),
            "expected zip central directory limit error, got {zip_err:?}"
        );
    }
}
