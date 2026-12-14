//! Shared filesystem safety helpers (`P1.4`).
//!
//! Centralizes symlink and Windows reparse-point detection so path-confinement walks across
//! crates (`core`, `agent_mesh`, `cli`, `worker`) agree on what counts as an untrusted link.

/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT` flag (`0x0400`), set on NTFS directory junctions,
/// mount points, and symlinks even when `FileType::is_symlink()` is `false`.
pub const WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Returns `true` when raw Windows file attributes carry `FILE_ATTRIBUTE_REPARSE_POINT`.
#[inline]
pub const fn is_windows_reparse_attributes(file_attributes: u32) -> bool {
    (file_attributes & WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

/// Returns `true` when `meta` (obtained from [`std::fs::symlink_metadata`]) describes a symbolic
/// link on any platform or a Windows reparse point (including NTFS directory junctions and mount
/// points, which Rust's `FileType::is_symlink()` does not always flag as symlinks).
#[inline]
pub fn is_link_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        is_windows_reparse_attributes(meta.file_attributes())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Calls [`std::fs::symlink_metadata`] after stripping trailing path separators and trailing `/.`
/// components (preserving root `/` and Windows drive roots), so POSIX `lstat` inspects a symbolic
/// link itself rather than dereferencing `/path/to/symlink/`.
pub fn symlink_metadata_no_trailing_sep(
    path: &std::path::Path,
) -> std::io::Result<std::fs::Metadata> {
    let inspect = path.components().as_path();
    if inspect.as_os_str().is_empty() {
        return std::fs::symlink_metadata(path);
    }
    std::fs::symlink_metadata(inspect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_reparse_attribute_bitmask_checks_exact_bit() {
        assert!(!is_windows_reparse_attributes(0));
        assert!(!is_windows_reparse_attributes(0x0010)); // FILE_ATTRIBUTE_DIRECTORY
        assert!(!is_windows_reparse_attributes(0x0020)); // FILE_ATTRIBUTE_ARCHIVE
        assert!(!is_windows_reparse_attributes(
            !WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT
        ));
        assert!(is_windows_reparse_attributes(
            WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT
        ));
        assert!(is_windows_reparse_attributes(
            0x0010 | WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT
        ));
    }

    #[test]
    fn regular_file_and_directory_are_not_links_or_reparse_points() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("plain_dir");
        std::fs::create_dir(&sub).expect("create plain_dir");
        let file = sub.join("plain.txt");
        std::fs::write(&file, b"hello").expect("write plain.txt");

        let dir_meta = std::fs::symlink_metadata(&sub).expect("symlink_metadata plain_dir");
        let file_meta = std::fs::symlink_metadata(&file).expect("symlink_metadata plain.txt");
        assert!(!is_link_or_reparse(&dir_meta));
        assert!(!is_link_or_reparse(&file_meta));
    }

    #[cfg(unix)]
    #[test]
    fn unix_file_dir_and_dangling_symlinks_are_detected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target_dir = dir.path().join("target_dir");
        std::fs::create_dir(&target_dir).expect("create target_dir");
        let target_file = target_dir.join("target.txt");
        std::fs::write(&target_file, b"payload").expect("write target.txt");

        let file_link = dir.path().join("file_link");
        std::os::unix::fs::symlink(&target_file, &file_link).expect("symlink file");
        let dir_link = dir.path().join("dir_link");
        std::os::unix::fs::symlink(&target_dir, &dir_link).expect("symlink dir");
        let dangling_link = dir.path().join("dangling_link");
        std::os::unix::fs::symlink(dir.path().join("missing"), &dangling_link)
            .expect("symlink dangling");

        for link in [&file_link, &dir_link, &dangling_link] {
            let meta = std::fs::symlink_metadata(link).expect("symlink_metadata link");
            assert!(
                is_link_or_reparse(&meta),
                "expected symlink {} to be flagged",
                link.display()
            );
        }
        // Following the symlink via `fs::metadata` yields the regular target, not the link itself.
        let followed = std::fs::metadata(&file_link).expect("follow file_link");
        assert!(!is_link_or_reparse(&followed));
    }

    #[cfg(windows)]
    #[test]
    fn windows_ntfs_directory_junction_is_detected_as_reparse_point() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target_dir = dir.path().join("real_target");
        std::fs::create_dir(&target_dir).expect("create real_target");
        let junction = dir.path().join("dir_junction");

        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target_dir)
            .status()
            .expect("spawn cmd /C mklink /J");
        assert!(status.success(), "mklink /J failed: {status:?}");

        let meta = std::fs::symlink_metadata(&junction).expect("symlink_metadata junction");
        assert!(
            is_link_or_reparse(&meta),
            "expected NTFS directory junction {} to be flagged as reparse point",
            junction.display()
        );
    }

    #[test]
    fn bug80_symlink_metadata_no_trailing_sep_detects_trailing_sep_links() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("real_dir");
        std::fs::create_dir(&target).expect("create real_dir");
        let link = dir.path().join("dir_link");
        let created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, &link).is_ok()
            }
            #[cfg(windows)]
            {
                let status = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link)
                    .arg(&target)
                    .status();
                matches!(status, Ok(s) if s.success())
            }
        };
        if created {
            let with_sep = std::path::PathBuf::from(format!(
                "{}{}",
                link.display(),
                std::path::MAIN_SEPARATOR
            ));
            let meta_sep = symlink_metadata_no_trailing_sep(&with_sep).expect("lstat with sep");
            assert!(
                is_link_or_reparse(&meta_sep),
                "trailing-separator link must be detected"
            );
            let with_dot = link.join(".");
            let meta_dot = symlink_metadata_no_trailing_sep(&with_dot).expect("lstat with dot");
            assert!(
                is_link_or_reparse(&meta_dot),
                "trailing-dot link must be detected"
            );
        }
    }
}
