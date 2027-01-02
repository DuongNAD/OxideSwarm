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
    smoke_check_binary_with_spawner(
        staged_exe,
        expected_version,
        || {
            let mut cmd = tokio::process::Command::new(staged_exe);
            cmd.arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            rusty_grid_core::process_spawn::spawn_tokio(&mut cmd)
        },
        tokio::time::sleep,
    )
    .await
}

async fn smoke_check_binary_with_spawner<F, S, Fut>(
    staged_exe: &Path,
    expected_version: &str,
    mut spawn_fn: F,
    mut sleep_fn: S,
) -> Result<String, UpdateError>
where
    F: FnMut() -> std::io::Result<tokio::process::Child>,
    S: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut attempt = 0u32;
    let child = loop {
        match spawn_fn() {
            Ok(child) => break child,
            Err(e)
                if crate::etxtbsy_retry::is_etxtbsy(&e)
                    && attempt < crate::etxtbsy_retry::ETXTBSY_MAX_RETRIES =>
            {
                sleep_fn(crate::etxtbsy_retry::etxtbsy_backoff(attempt)).await;
                attempt += 1;
            }
            Err(e) => {
                return Err(UpdateError::Verify(format!(
                    "failed to execute staged binary '{}' for --version check: {e}",
                    staged_exe.display()
                )));
            }
        }
    };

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
        // Base-256 big-endian tar extension (bit 6 is the GNU sign bit; negative sizes are refused).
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
    fn parse_tar_size_rejects_base256_overflow_and_negative_bug55() {
        // Valid base-256 sizes (256 bytes and exact u64::MAX) still decode accurately.
        let b256 = [0x80u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0x00];
        assert_eq!(parse_tar_size(&b256).unwrap(), 256);
        let max_u64 = [
            0x80u8, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ];
        assert_eq!(parse_tar_size(&max_u64).unwrap(), u64::MAX);

        // 2^64 + 16 previously wrapped silently to Ok(16) because u64::checked_shl(8)
        // only validates the shift count (< 64) and discards overflowing high bits.
        let wrap_to_16 = [0x80u8, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 16];
        let err = parse_tar_size(&wrap_to_16).unwrap_err();
        assert_eq!(
            err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Exact 2^64 must also fail closed.
        let exact_overflow = [0x80u8, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            parse_tar_size(&exact_overflow).unwrap_err().exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Negative GNU base-256 size (sign bit 0x40 set, e.g. -1) must fail closed.
        let negative_12 = [0xffu8; 12];
        assert_eq!(
            parse_tar_size(&negative_12).unwrap_err().exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
        let negative_short = [0xffu8; 4];
        assert_eq!(
            parse_tar_size(&negative_short).unwrap_err().exit_code(),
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

    #[tokio::test]
    async fn smoke_check_binary_retries_transient_etxtbsy_test120() {
        let dir = tempfile::tempdir().unwrap();
        let fake_path = dir.path().join("staged-oxideswarm");
        let mut attempts = 0u32;
        let mut sleeps = Vec::new();

        let out = smoke_check_binary_with_spawner(
            &fake_path,
            "0.4.9",
            || {
                attempts += 1;
                if attempts <= 2 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ExecutableFileBusy,
                        "Text file busy (os error 26)",
                    ));
                }
                let mut cmd = if cfg!(windows) {
                    let mut c = tokio::process::Command::new("cmd");
                    c.args(["/C", "echo oxideswarm 0.4.9"]);
                    c
                } else {
                    let mut c = tokio::process::Command::new("/bin/echo");
                    c.arg("oxideswarm 0.4.9");
                    c
                };
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                rusty_grid_core::process_spawn::spawn_tokio(&mut cmd)
            },
            |d| {
                sleeps.push(d);
                std::future::ready(())
            },
        )
        .await
        .expect("transient ETXTBSY must retry and succeed");
        assert!(out.contains("0.4.9"), "got: {out}");
        assert_eq!(attempts, 3);
        assert_eq!(
            sleeps,
            vec![Duration::from_millis(10), Duration::from_millis(20)]
        );

        // Non-ETXTBSY spawn error must fail immediately without sleeping/retrying.
        let mut non_busy_attempts = 0u32;
        let mut non_busy_sleeps = Vec::new();
        let err = smoke_check_binary_with_spawner(
            &fake_path,
            "0.4.9",
            || {
                non_busy_attempts += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "permission denied",
                ))
            },
            |d| {
                non_busy_sleeps.push(d);
                std::future::ready(())
            },
        )
        .await
        .expect_err("PermissionDenied must not retry");
        assert!(matches!(err, UpdateError::Verify(_)));
        assert_eq!(non_busy_attempts, 1);
        assert!(non_busy_sleeps.is_empty());

        // Persistent ETXTBSY must exhaust ETXTBSY_MAX_RETRIES (6 total attempts) and fail closed.
        let mut exhaust_attempts = 0u32;
        let mut exhaust_sleeps = Vec::new();
        let err = smoke_check_binary_with_spawner(
            &fake_path,
            "0.4.9",
            || {
                exhaust_attempts += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::ExecutableFileBusy,
                    "Text file busy (os error 26)",
                ))
            },
            |d| {
                exhaust_sleeps.push(d);
                std::future::ready(())
            },
        )
        .await
        .expect_err("persistent ETXTBSY must fail closed after max retries");
        assert!(matches!(err, UpdateError::Verify(ref m) if m.contains("Text file busy")));
        assert_eq!(
            exhaust_attempts,
            crate::etxtbsy_retry::ETXTBSY_MAX_RETRIES + 1
        );
        assert_eq!(
            exhaust_sleeps,
            vec![
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(40),
                Duration::from_millis(80),
                Duration::from_millis(160),
            ]
        );
    }

    use crate::update::test_server::pack_zip_symlink_entry;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn make_raw_tar_header(name: &str, size: u64, typeflag: u8) -> [u8; 512] {
        let mut header = [0u8; 512];
        let nb = name.as_bytes();
        let nlen = nb.len().min(100);
        header[0..nlen].copy_from_slice(&nb[..nlen]);
        let mode_s = format!("{:07o}\0", 0o755u32);
        header[100..108].copy_from_slice(mode_s.as_bytes());
        let size_s = format!("{size:011o}\0");
        header[124..136].copy_from_slice(size_s.as_bytes());
        header[148..156].fill(b' ');
        header[156] = typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let chksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let chk_s = format!("{chksum:06o}\0 ");
        header[148..156].copy_from_slice(chk_s.as_bytes());
        header
    }

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    fn pack_stored_zip(
        entries: &[(&str, &[u8])],
        method_override: u16,
        uncomp_override: Option<u32>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let local_offset = out.len() as u32;
            let mut crc: u32 = 0xffff_ffff;
            for &b in *data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
            let crc = !crc;
            let uncomp = uncomp_override.unwrap_or(data.len() as u32);
            let name_b = name.as_bytes();

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method_override.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&uncomp.to_le_bytes());
            out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_b);
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method_override.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&uncomp.to_le_bytes());
            central.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_b);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn extract_verified_binary_rejects_unsupported_extension() {
        let dir = tempfile::tempdir().unwrap();
        let dummy = dir.path().join("pkg.rar");
        std::fs::write(&dummy, b"not-supported").unwrap();
        let err = extract_verified_binary(&dummy, "pkg.rar", dir.path(), "oxideswarm").unwrap_err();
        assert_eq!(
            err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn zip_security_rejects_symlinks_duplicates_crc_mismatch_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();

        // 1. Too small / no EOCD.
        let tiny = dir.path().join("tiny.zip");
        std::fs::write(&tiny, b"PK").unwrap();
        assert_eq!(
            extract_verified_binary(&tiny, "tiny.zip", &out_dir, "oxideswarm.exe")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 2. Unix symlink external attribute in zip.
        let sym = dir.path().join("sym.zip");
        std::fs::write(
            &sym,
            pack_zip_symlink_entry("oxideswarm.exe", b"/etc/passwd"),
        )
        .unwrap();
        assert_eq!(
            extract_verified_binary(&sym, "sym.zip", &out_dir, "oxideswarm.exe")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 3. Duplicate target executable entries.
        let dup = dir.path().join("dup.zip");
        std::fs::write(
            &dup,
            pack_zip_entries(&[("a/oxideswarm.exe", b"one"), ("b/oxideswarm.exe", b"two")]),
        )
        .unwrap();
        assert_eq!(
            extract_verified_binary(&dup, "dup.zip", &out_dir, "oxideswarm.exe")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 4. Missing target executable.
        let missing = dir.path().join("missing.zip");
        std::fs::write(&missing, pack_zip_entries(&[("README.txt", b"hi")])).unwrap();
        assert_eq!(
            extract_verified_binary(&missing, "missing.zip", &out_dir, "oxideswarm.exe")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 5. Stored method (0) works, unsupported method (99) fails, oversized declared size fails.
        let stored_ok = dir.path().join("stored.zip");
        std::fs::write(
            &stored_ok,
            pack_stored_zip(&[("oxideswarm.exe", b"MZ-stored")], 0, None),
        )
        .unwrap();
        let stored_out = dir.path().join("out_stored");
        std::fs::create_dir(&stored_out).unwrap();
        let p = extract_verified_binary(&stored_ok, "stored.zip", &stored_out, "oxideswarm.exe")
            .unwrap();
        assert_eq!(std::fs::read(p).unwrap(), b"MZ-stored");

        let bad_method = dir.path().join("method99.zip");
        std::fs::write(
            &bad_method,
            pack_stored_zip(&[("oxideswarm.exe", b"MZ")], 99, None),
        )
        .unwrap();
        let out_m = dir.path().join("out_m");
        std::fs::create_dir(&out_m).unwrap();
        assert_eq!(
            extract_verified_binary(&bad_method, "method99.zip", &out_m, "oxideswarm.exe")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 6. Declared uncompressed size > MAX_EXTRACTED_FILE_BYTES refused before reading payload.
        let too_big = dir.path().join("toobig.zip");
        std::fs::write(
            &too_big,
            pack_stored_zip(
                &[("oxideswarm.exe", b"MZ")],
                0,
                Some((MAX_EXTRACTED_FILE_BYTES + 1) as u32),
            ),
        )
        .unwrap();
        assert_eq!(
            extract_verified_binary(&too_big, "toobig.zip", &out_dir, "oxideswarm.exe")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 7. Corrupted CRC-32 on stored payload fails closed.
        let mut bad_crc_bytes = pack_stored_zip(&[("oxideswarm.exe", b"MZ-good-crc")], 0, None);
        // Flip one byte inside the stored payload ("MZ-good-crc" sits right after 30 + 14 = 44 bytes).
        bad_crc_bytes[44] ^= 0x01;
        let bad_crc = dir.path().join("badcrc.zip");
        std::fs::write(&bad_crc, &bad_crc_bytes).unwrap();
        let out_crc = dir.path().join("out_crc");
        std::fs::create_dir(&out_crc).unwrap();
        assert_eq!(
            extract_verified_binary(&bad_crc, "badcrc.zip", &out_crc, "oxideswarm.exe")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn tar_gz_security_rejects_hardlinks_devices_duplicates_bad_checksum_pax_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();

        // 1. Valid wrapper directory + dir entry + sibling skipped file extracts cleanly.
        let good = dir.path().join("good.tar.gz");
        std::fs::write(
            &good,
            pack_tar_gz_entries(&[
                ("oxideswarm-0.4.9", b"", b'5', 0o755),
                ("oxideswarm-0.4.9/LICENSE", b"MIT", b'0', 0o644),
                ("oxideswarm-0.4.9/oxideswarm", b"ELF-ok", b'0', 0o755),
            ]),
        )
        .unwrap();
        let out_good = dir.path().join("out_good");
        std::fs::create_dir(&out_good).unwrap();
        let extracted =
            extract_verified_binary(&good, "good.tar.gz", &out_good, "oxideswarm").unwrap();
        assert_eq!(std::fs::read(extracted).unwrap(), b"ELF-ok");

        // 2. Hardlink (`1`) and FIFO (`6`) refused unconditionally.
        for (name, flag) in [("hardlink.tar.gz", b'1'), ("fifo.tar.gz", b'6')] {
            let p = dir.path().join(name);
            std::fs::write(&p, pack_tar_gz_entries(&[("oxideswarm", b"", flag, 0o644)])).unwrap();
            assert_eq!(
                extract_verified_binary(&p, name, &out_dir, "oxideswarm")
                    .unwrap_err()
                    .exit_code(),
                crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE,
                "expected refusal for {name}"
            );
        }

        // 3. Duplicate target executable refused.
        let dup = dir.path().join("dup.tar.gz");
        std::fs::write(
            &dup,
            pack_tar_gz_entries(&[
                ("a/oxideswarm", b"one", b'0', 0o755),
                ("b/oxideswarm", b"two", b'0', 0o755),
            ]),
        )
        .unwrap();
        let out_dup = dir.path().join("out_dup");
        std::fs::create_dir(&out_dup).unwrap();
        assert_eq!(
            extract_verified_binary(&dup, "dup.tar.gz", &out_dup, "oxideswarm")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 4. Corrupted tar header checksum refused.
        let mut raw_tar = make_raw_tar_header("oxideswarm", 0, b'0').to_vec();
        raw_tar[0] = b'X'; // corrupt without updating checksum
        raw_tar.resize(raw_tar.len() + 1024, 0);
        let bad_chk = dir.path().join("badchk.tar.gz");
        std::fs::write(&bad_chk, gzip_bytes(&raw_tar)).unwrap();
        assert_eq!(
            extract_verified_binary(&bad_chk, "badchk.tar.gz", &out_dir, "oxideswarm")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 5. Declared size > MAX_EXTRACTED_FILE_BYTES refused on header alone.
        let mut big_tar =
            make_raw_tar_header("oxideswarm", MAX_EXTRACTED_FILE_BYTES + 1, b'0').to_vec();
        big_tar.resize(big_tar.len() + 1024, 0);
        let big_p = dir.path().join("big.tar.gz");
        std::fs::write(&big_p, gzip_bytes(&big_tar)).unwrap();
        assert_eq!(
            extract_verified_binary(&big_p, "big.tar.gz", &out_dir, "oxideswarm")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 6. Entry count > MAX_ARCHIVE_ENTRIES refused.
        let mut many_tar = Vec::new();
        for i in 0..=MAX_ARCHIVE_ENTRIES {
            let h = make_raw_tar_header(&format!("f{i}.txt"), 0, b'0');
            many_tar.extend_from_slice(&h);
        }
        many_tar.resize(many_tar.len() + 1024, 0);
        let many_p = dir.path().join("many.tar.gz");
        std::fs::write(&many_p, gzip_bytes(&many_tar)).unwrap();
        assert_eq!(
            extract_verified_binary(&many_p, "many.tar.gz", &out_dir, "oxideswarm")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 7. PAX extended header carrying path traversal is refused.
        let pax_payload = b"19 path=../evil\n";
        let mut pax_tar =
            make_raw_tar_header("PaxHeader/oxideswarm", pax_payload.len() as u64, b'x').to_vec();
        pax_tar.extend_from_slice(pax_payload);
        pax_tar.resize(pax_tar.len() + (512 - pax_payload.len()), 0);
        pax_tar.extend_from_slice(&make_raw_tar_header("oxideswarm", 0, b'0'));
        pax_tar.resize(pax_tar.len() + 1024, 0);
        let pax_p = dir.path().join("pax_bad.tar.gz");
        std::fs::write(&pax_p, gzip_bytes(&pax_tar)).unwrap();
        assert_eq!(
            extract_verified_binary(&pax_p, "pax_bad.tar.gz", &out_dir, "oxideswarm")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 8. Base-256 tar size parsing and invalid octal guard.
        let b256 = [0x80u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0x00];
        assert_eq!(parse_tar_size(&b256).unwrap(), 256);
        assert!(parse_tar_octal(b"999\0").is_err());
    }
}
