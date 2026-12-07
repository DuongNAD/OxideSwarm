//! Windows path normalization, reparse-point checks, and MSVC/program discovery.

use super::WINDOWS_SPAWN_LOCK;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use windows_sys::Win32::Storage::FileSystem::{GetLongPathNameW, FILE_ATTRIBUTE_REPARSE_POINT};

const WINDOWS_EXEC_EXTS: &[&str] = &[".com", ".exe", ".bat", ".cmd"];

static MSVC_ENV_CACHE: OnceLock<Option<(PathBuf, String, Vec<PathBuf>)>> = OnceLock::new();

pub(super) fn to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub(super) fn strip_verbatim_prefix(raw: PathBuf) -> PathBuf {
    let s = raw.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        raw
    }
}

pub(super) fn lexically_resolve_dots(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Only pop a normal component; never pop past RootDir or Prefix.
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

pub(super) fn abs_win_no_canon(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    strip_verbatim_prefix(abs)
}

pub(super) fn components_ci_eq(a: &Path, b: &Path) -> bool {
    let mut ia = a.components();
    let mut ib = b.components();
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return true,
            (Some(ca), Some(cb)) => {
                if !ca
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&cb.as_os_str().to_string_lossy())
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Expands 8.3 short filename components (such as `RUNNER~1`) via `GetLongPathNameW` without
/// dereferencing symlinks or NTFS junctions.
pub(super) fn expand_short_names_lexical(path: &Path) -> PathBuf {
    let wide_in = to_wide(path.as_os_str());
    let mut buf = vec![0u16; 260];
    // SAFETY: `wide_in` is a NUL-terminated UTF-16 `Vec<u16>` alive for this call, and `buf` has
    // `buf.len()` writable `u16` elements.
    let mut len = unsafe { GetLongPathNameW(wide_in.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return path.to_path_buf();
    }
    if (len as usize) >= buf.len() {
        buf.resize(len as usize + 1, 0);
        // SAFETY: `wide_in` remains NUL-terminated and `buf` was resized to hold `len` UTF-16 code units.
        len = unsafe { GetLongPathNameW(wide_in.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    }
    if len == 0 || (len as usize) >= buf.len() {
        return path.to_path_buf();
    }
    let long = OsString::from_wide(&buf[..len as usize]);
    strip_verbatim_prefix(PathBuf::from(long))
}

/// Computes the expected lexical long path for `path` (`std::path::absolute`, lexical `.` / `..`
/// resolution, and 8.3 short-name expansion) without resolving symlinks or NTFS junctions.
pub(super) fn expected_lexical_long_path(path: &Path) -> PathBuf {
    let raw_abs = abs_win_no_canon(path);
    let lex_abs = lexically_resolve_dots(&raw_abs);
    expand_short_names_lexical(&lex_abs)
}

/// Canonicalizes `p` (or its longest existing ancestor prefix when `p` does not exist yet) and
/// lexically resolves `.` and `..` components on any non-existent suffix so `<sandbox>\..\..`
/// cannot bypass `path_starts_with_ci` and 8.3 short names (`RUNNER~1`) are expanded on the
/// host before paths enter an AppContainer.
pub fn normalize_win_path(p: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(p) {
        return strip_verbatim_prefix(canon);
    }
    let lexical = lexically_resolve_dots(p);
    if let Ok(canon) = std::fs::canonicalize(&lexical) {
        return strip_verbatim_prefix(canon);
    }
    let mut tail: Vec<OsString> = Vec::new();
    let mut cur: &Path = &lexical;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if !parent.as_os_str().is_empty() {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                let mut rebuilt = strip_verbatim_prefix(canon_parent);
                for part in tail.into_iter().rev() {
                    rebuilt.push(part);
                }
                return lexically_resolve_dots(&rebuilt);
            }
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    lexical
}

/// Computes a deterministic 8-hex-character worker instance identifier from `sandbox_base` so
/// each worker instance (and each test `Rig`) namespaces its AppContainer profiles under
/// `oxideswarm.task.<worker8>.<run_token>` and never sweeps live profiles of another worker
/// or parallel test (N3).
pub fn worker_profile_prefix(sandbox_base: &Path) -> String {
    let norm = normalize_win_path(sandbox_base);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for unit in norm.as_os_str().encode_wide() {
        let lower = if (b'A' as u16..=b'Z' as u16).contains(&unit) {
            unit + 32
        } else {
            unit
        };
        hash ^= (lower & 0xff) as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        hash ^= (lower >> 8) as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let folded = ((hash >> 32) as u32) ^ (hash as u32);
    format!("oxideswarm.task.{folded:08x}")
}

/// Returns `true` if `path` itself is a symlink or NTFS junction (`FILE_ATTRIBUTE_REPARSE_POINT`).
/// Uses `symlink_metadata` so it never follows the reparse target.
pub fn is_reparse_point(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
        .unwrap_or(false)
}

/// Returns `true` if `child` is lexically or canonically inside `parent` (case-insensitive on
/// Windows).
pub fn path_starts_with_ci(child: &Path, parent: &Path) -> bool {
    if child.as_os_str().is_empty() || parent.as_os_str().is_empty() {
        return false;
    }
    let c_norm = normalize_win_path(child);
    let p_norm = normalize_win_path(parent);
    let mut c_iter = c_norm.components();
    for p_comp in p_norm.components() {
        let Some(c_comp) = c_iter.next() else {
            return false;
        };
        let p_str = p_comp.as_os_str().to_string_lossy();
        let c_str = c_comp.as_os_str().to_string_lossy();
        if !p_str.eq_ignore_ascii_case(&c_str) {
            return false;
        }
    }
    true
}

/// Queries `vswhere.exe` (when installed) for Visual Studio installation paths with VC tools.
fn query_vswhere_install_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for pf_var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(pf) = std::env::var_os(pf_var).map(PathBuf::from) {
            candidates.push(
                pf.join("Microsoft Visual Studio")
                    .join("Installer")
                    .join("vswhere.exe"),
            );
        }
    }
    candidates.push(PathBuf::from(
        r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe",
    ));
    for vswhere in candidates {
        if !vswhere.is_file() {
            continue;
        }
        let output_res = {
            let _spawn_guard = WINDOWS_SPAWN_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::process::Command::new(&vswhere)
                .args([
                    "-latest",
                    "-products",
                    "*",
                    "-requires",
                    "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                    "-property",
                    "installationPath",
                ])
                .stdin(std::process::Stdio::null())
                .output()
        };
        let Ok(output) = output_res else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let paths: Vec<PathBuf> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    Vec::new()
}

pub(super) fn discover_msvc_details() -> Option<(PathBuf, String, Vec<PathBuf>)> {
    MSVC_ENV_CACHE
        .get_or_init(|| {
            let mut vs_roots = query_vswhere_install_paths();
            vs_roots.push(PathBuf::from(r"C:\BuildTools"));
            for pf_var in ["ProgramFiles", "ProgramFiles(x86)"] {
                if let Some(pf) = std::env::var_os(pf_var).map(PathBuf::from) {
                    for year in ["2022", "2019"] {
                        for ed in ["Enterprise", "Professional", "Community", "BuildTools"] {
                            let candidate = pf.join("Microsoft Visual Studio").join(year).join(ed);
                            if !vs_roots.contains(&candidate) {
                                vs_roots.push(candidate);
                            }
                        }
                    }
                }
            }
            let mut msvc_ver_dir: Option<PathBuf> = None;
            let mut matched_vs_root: Option<PathBuf> = None;
            for root in vs_roots {
                let msvc_base = root.join("VC").join("Tools").join("MSVC");
                if let Ok(entries) = std::fs::read_dir(&msvc_base) {
                    let mut vers: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .collect();
                    vers.sort();
                    if let Some(best) = vers.into_iter().rev().find(|v| {
                        v.join("bin")
                            .join("Hostx64")
                            .join("x64")
                            .join("link.exe")
                            .is_file()
                    }) {
                        msvc_ver_dir = Some(best);
                        matched_vs_root = Some(root);
                        break;
                    }
                }
            }
            let msvc_ver_dir = msvc_ver_dir?;
            let matched_vs_root = matched_vs_root?;
            let msvc_bin = msvc_ver_dir.join("bin").join("Hostx64").join("x64");
            let msvc_lib = msvc_ver_dir.join("lib").join("x64");

            let kits_root = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10");
            let kits_base = kits_root.join("Lib");
            let mut sdk_ver_dir: Option<PathBuf> = None;
            if let Ok(entries) = std::fs::read_dir(&kits_base) {
                let mut vers: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                vers.sort();
                sdk_ver_dir = vers.into_iter().rev().find(|v| {
                    v.join("um").join("x64").join("kernel32.lib").is_file()
                        && v.join("ucrt").join("x64").join("ucrt.lib").is_file()
                });
            }
            let sdk_ver_dir = sdk_ver_dir?;
            let ucrt_lib = sdk_ver_dir.join("ucrt").join("x64");
            let um_lib = sdk_ver_dir.join("um").join("x64");
            let lib_str = format!(
                "{};{};{}",
                msvc_lib.display(),
                ucrt_lib.display(),
                um_lib.display()
            );
            let grant_roots = vec![matched_vs_root, kits_root];
            Some((msvc_bin, lib_str, grant_roots))
        })
        .clone()
}

/// Resolves the host MSVC `bin\Hostx64\x64` directory and `LIB` search path once on Windows
/// (querying `vswhere.exe` first, then standard Visual Studio installation roots) so `rustc`
/// inside an AppContainer can locate `link.exe` and Windows SDK `.lib` files via `PATH` and
/// `LIB`.
pub fn resolve_windows_msvc_env() -> Option<(PathBuf, String)> {
    let (bin, lib, _) = discover_msvc_details()?;
    Some((bin, lib))
}

/// Resolves `program` against `working_dir` (for relative paths inside `sandbox_dir`) and
/// `search_path` on Windows. Returns `Ok(None)` if the executable does not exist or fails
/// design 0025 validation, and `Err(...)` if a relative path escapes `sandbox_dir`. Expands
/// 8.3 short names on non-reparse paths so `CreateProcessW` inside an AppContainer never walks
/// denied ancestor directories with `FindFirstFileW`.
pub(in crate::isolation) fn resolve_program(
    program: &str,
    search_path: &str,
    working_dir: &Path,
    sandbox_dir: &Path,
) -> Result<Option<String>, String> {
    let norm_file = |found: &Path| -> String {
        let abs = std::path::absolute(found).unwrap_or_else(|_| found.to_path_buf());
        if !is_reparse_point(&abs) {
            normalize_win_path(&abs).to_string_lossy().into_owned()
        } else {
            abs.to_string_lossy().into_owned()
        }
    };
    let check_with_exts = |base: &Path| -> Option<String> {
        if rusty_grid_core::capabilities::is_valid_windows_executable(base) {
            return Some(norm_file(base));
        }
        for ext in WINDOWS_EXEC_EXTS {
            let mut os = base.as_os_str().to_os_string();
            os.push(ext);
            let candidate = PathBuf::from(os);
            if rusty_grid_core::capabilities::is_valid_windows_executable(&candidate) {
                return Some(norm_file(&candidate));
            }
        }
        None
    };
    let p = Path::new(program);
    let has_sep = program.contains('/') || program.contains('\\') || program.contains(':');
    if has_sep {
        if p.is_absolute() {
            return Ok(check_with_exts(p));
        }
        if program.starts_with("/bin/") || program.starts_with("/usr/bin/") {
            for seg in program.split(['/', '\\']) {
                if seg == ".." {
                    return Err(format!(
                        "program path '{program}' escapes the task sandbox ('..' traversal is not allowed)"
                    ));
                }
            }
            if let Some(found) = check_with_exts(p) {
                return Ok(Some(found));
            }
        } else {
            let (resolved, is_valid) =
                rusty_grid_core::capabilities::resolve_relative_windows_program_in_dir(
                    program,
                    working_dir,
                    Some(sandbox_dir),
                )?;
            return Ok(if is_valid {
                Some(norm_file(&resolved))
            } else {
                None
            });
        }
    }
    let abs_cwd = if working_dir.is_absolute() {
        working_dir.to_path_buf()
    } else {
        std::path::absolute(working_dir).unwrap_or_else(|_| working_dir.to_path_buf())
    };
    let bare = p.file_name().and_then(|n| n.to_str()).unwrap_or(program);
    for dir in std::env::split_paths(search_path) {
        let base = if dir.as_os_str().is_empty() {
            abs_cwd.clone()
        } else if !dir.is_absolute() {
            abs_cwd.join(&dir)
        } else {
            dir
        };
        let direct = base.join(bare);
        if let Some(found) = check_with_exts(&direct) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn test_to_wide_appends_single_nul_and_encodes_utf16() {
        assert_eq!(to_wide(OsStr::new("")), vec![0]);
        assert_eq!(to_wide(OsStr::new("Ab")), vec![b'A' as u16, b'b' as u16, 0]);
        // Non-BMP char encodes as a UTF-16 surrogate pair plus one trailing NUL.
        let wide = to_wide(OsStr::new("a\u{1F980}"));
        assert_eq!(wide, vec![b'a' as u16, 0xD83E, 0xDD80, 0]);
    }

    #[test]
    fn test_strip_verbatim_prefix_handles_unc_drive_and_plain_paths() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\alice\box")),
            PathBuf::from(r"C:\Users\alice\box")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"C:\Users\alice\box")),
            PathBuf::from(r"C:\Users\alice\box")
        );
        // Prefix `\\?\UN\` must strip `\\?\` only, not mis-rewrite as UNC.
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UN\file")),
            PathBuf::from(r"UN\file")
        );
    }

    #[test]
    fn test_lexically_resolve_dots_collapses_cur_and_parent_without_escaping_root() {
        assert_eq!(
            lexically_resolve_dots(Path::new(r"C:\a\.\b\..\c")),
            PathBuf::from(r"C:\a\c")
        );
        assert_eq!(
            lexically_resolve_dots(Path::new(r"C:\..\..\..\Windows\System32")),
            PathBuf::from(r"C:\Windows\System32")
        );
        assert_eq!(
            lexically_resolve_dots(Path::new(r"alpha\beta\..\gamma")),
            PathBuf::from(r"alpha\gamma")
        );
        assert_eq!(
            lexically_resolve_dots(Path::new(r"alpha\..\..\beta")),
            PathBuf::from(r"beta")
        );
    }

    #[test]
    fn test_components_ci_eq_is_case_insensitive_and_checks_length() {
        assert!(components_ci_eq(
            Path::new(r"C:\Oxide\Sandbox\Run1"),
            Path::new(r"c:\oxide\SANDBOX\run1")
        ));
        assert!(!components_ci_eq(
            Path::new(r"C:\Oxide\Sandbox"),
            Path::new(r"C:\Oxide\Sandbox\Extra")
        ));
        assert!(!components_ci_eq(
            Path::new(r"C:\Oxide\Sandbox\Extra"),
            Path::new(r"C:\Oxide\Sandbox")
        ));
        assert!(!components_ci_eq(
            Path::new(r"C:\Oxide\Sandbox"),
            Path::new(r"D:\Oxide\Sandbox")
        ));
    }

    #[test]
    fn test_normalize_win_path_resolves_existing_and_nonexistent_dotdot_suffix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let existing = tmp.path().join("present.txt");
        std::fs::write(&existing, b"ok").expect("write existing");

        let norm_existing = normalize_win_path(&existing);
        assert!(
            !norm_existing.to_string_lossy().starts_with(r"\\?\"),
            "verbatim prefix must be stripped: {}",
            norm_existing.display()
        );
        assert!(components_ci_eq(
            &norm_existing,
            &strip_verbatim_prefix(std::fs::canonicalize(&existing).expect("canon"))
        ));

        // Nonexistent nested path with `..` collapses against the canonical existing ancestor.
        let nested = tmp
            .path()
            .join("missing_a")
            .join("missing_b")
            .join("..")
            .join("leaf.txt");
        let norm_nested = normalize_win_path(&nested);
        let expected = strip_verbatim_prefix(std::fs::canonicalize(tmp.path()).expect("canon"))
            .join("missing_a")
            .join("leaf.txt");
        assert!(
            components_ci_eq(&norm_nested, &expected),
            "expected {}, got {}",
            expected.display(),
            norm_nested.display()
        );
    }

    #[test]
    fn test_expand_short_names_lexical_handles_missing_and_long_paths() {
        let missing = PathBuf::from(r"Z:\definitely_nonexistent_oxideswarm_dir_98765\leaf");
        assert_eq!(expand_short_names_lexical(&missing), missing);

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("RegularLongDirectoryName");
        std::fs::create_dir(&real_dir).expect("mkdir");
        let expanded = expand_short_names_lexical(&real_dir);
        assert!(
            !expanded.to_string_lossy().starts_with(r"\\?\"),
            "verbatim prefix must be stripped: {}",
            expanded.display()
        );
        assert!(expanded
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("RegularLongDirectoryName")));

        // Exercise the >260 UTF-16 code unit resize path via verbatim creation.
        let mut deep_verbatim = PathBuf::from(format!(
            r"\\?\{}",
            strip_verbatim_prefix(std::fs::canonicalize(tmp.path()).expect("canon")).display()
        ));
        for i in 0..8 {
            deep_verbatim.push(format!(
                "segment_{i:02}_abcdefghijklmnopqrstuvwxyz_0123456789"
            ));
        }
        assert!(
            deep_verbatim.as_os_str().encode_wide().count() > 260,
            "test path must exceed initial 260-u16 GetLongPathNameW buffer"
        );
        if std::fs::create_dir_all(&deep_verbatim).is_ok() {
            let expanded_long = expand_short_names_lexical(&deep_verbatim);
            let expected_stripped = strip_verbatim_prefix(deep_verbatim.clone());
            assert!(
                components_ci_eq(&expanded_long, &expected_stripped),
                "long path expansion mismatch: got {}, expected {}",
                expanded_long.display(),
                expected_stripped.display()
            );
            let _ = std::fs::remove_dir_all(&deep_verbatim);
        }
    }

    #[test]
    fn test_worker_profile_prefix_is_deterministic_case_insensitive_and_distinct() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_a = tmp.path().join("WorkerAlpha");
        let dir_b = tmp.path().join("WorkerBeta");
        std::fs::create_dir(&dir_a).expect("mkdir a");
        std::fs::create_dir(&dir_b).expect("mkdir b");

        let p_a = worker_profile_prefix(&dir_a);
        let p_a_upper = worker_profile_prefix(Path::new(&dir_a.to_string_lossy().to_uppercase()));
        let p_a_lower = worker_profile_prefix(Path::new(&dir_a.to_string_lossy().to_lowercase()));
        let p_b = worker_profile_prefix(&dir_b);

        assert!(
            p_a.starts_with("oxideswarm.task."),
            "unexpected prefix: {p_a}"
        );
        let hex = p_a.strip_prefix("oxideswarm.task.").expect("prefix");
        assert_eq!(hex.len(), 8);
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(p_a, p_a_upper);
        assert_eq!(p_a, p_a_lower);
        assert_ne!(p_a, p_b);
    }

    #[test]
    fn test_is_reparse_point_detects_ntfs_junction_without_following_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("target_dir");
        let regular_file = tmp.path().join("plain.txt");
        let missing = tmp.path().join("does_not_exist");
        let junction = tmp.path().join("junction_link");
        std::fs::create_dir(&target).expect("mkdir target");
        std::fs::write(&regular_file, b"hello").expect("write file");

        assert!(!is_reparse_point(&target));
        assert!(!is_reparse_point(&regular_file));
        assert!(!is_reparse_point(&missing));

        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let out = Command::new(sys_root.join("System32").join("cmd.exe"))
            .args([
                OsStr::new("/C"),
                OsStr::new("mklink"),
                OsStr::new("/J"),
                junction.as_os_str(),
                target.as_os_str(),
            ])
            .output()
            .expect("spawn cmd mklink /J");
        assert!(out.status.success(), "mklink /J failed: {}", out.status);

        let detected = is_reparse_point(&junction);
        // `expected_lexical_long_path` must NOT dereference the junction to `target`.
        let lexical = expected_lexical_long_path(&junction);
        let _ = std::fs::remove_dir(&junction);

        assert!(detected, "NTFS junction must be flagged as a reparse point");
        assert!(
            lexical
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("junction_link")),
            "expected_lexical_long_path must not follow junction target: {}",
            lexical.display()
        );
        assert!(
            target.is_dir(),
            "removing junction must leave target intact"
        );
    }

    #[test]
    fn test_path_starts_with_ci_blocks_empty_sibling_prefix_and_dotdot_escape() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let sibling = tmp.path().join("sandbox_evil");
        let nested = sandbox.join("sub").join("work");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        std::fs::create_dir_all(&sibling).expect("mkdir sibling");

        assert!(!path_starts_with_ci(Path::new(""), &sandbox));
        assert!(!path_starts_with_ci(&nested, Path::new("")));
        assert!(path_starts_with_ci(&sandbox, &sandbox));
        assert!(path_starts_with_ci(&nested, &sandbox));
        assert!(path_starts_with_ci(
            Path::new(&nested.to_string_lossy().to_uppercase()),
            Path::new(&sandbox.to_string_lossy().to_lowercase())
        ));
        assert!(!path_starts_with_ci(&sandbox, &nested));
        assert!(
            !path_starts_with_ci(&sibling.join("payload"), &sandbox),
            "sibling prefix must never match sandbox"
        );
        assert!(
            !path_starts_with_ci(&sandbox.join("..").join("sandbox_evil"), &sandbox),
            "dotdot escape out of sandbox must be rejected"
        );
    }

    #[test]
    fn test_resolve_program_blocks_posix_and_relative_dotdot_escapes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let workdir = sandbox.join("sub");
        std::fs::create_dir_all(&workdir).expect("mkdir workdir");

        for bad in [
            "/bin/../cmd.exe",
            "/usr/bin/..\\cmd.exe",
            r"..\..\outside.cmd",
            r"..\outside.cmd",
        ] {
            let err = resolve_program(bad, "", &workdir, &sandbox)
                .expect_err(&format!("expected traversal error for {bad}"));
            assert!(
                err.to_lowercase().contains("escape") || err.to_lowercase().contains("sandbox"),
                "unexpected error for {bad}: {err}"
            );
        }
    }

    #[test]
    fn test_resolve_program_finds_valid_executables_and_rejects_invalid_pe() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let tools = sandbox.join("tools");
        let path_dir = tmp.path().join("path_bin");
        let rel_path_dir = sandbox.join("rel_bin");
        std::fs::create_dir_all(&tools).expect("mkdir tools");
        std::fs::create_dir_all(&path_dir).expect("mkdir path_bin");
        std::fs::create_dir_all(&rel_path_dir).expect("mkdir rel_bin");

        let rel_cmd = tools.join("helper.cmd");
        std::fs::write(&rel_cmd, b"@echo off\r\n").expect("write helper.cmd");

        let valid_exe = path_dir.join("goodtool.exe");
        std::fs::write(&valid_exe, b"MZ\x90\x00").expect("write goodtool.exe");

        let bogus_exe = path_dir.join("badtool.exe");
        std::fs::write(&bogus_exe, b"NOT_A_PE").expect("write badtool.exe");

        let plain_txt = path_dir.join("notes.txt");
        std::fs::write(&plain_txt, b"hello").expect("write notes.txt");

        let cwd_cmd = sandbox.join("cwdtool.cmd");
        std::fs::write(&cwd_cmd, b"@echo off\r\n").expect("write cwdtool.cmd");

        let rel_bin_cmd = rel_path_dir.join("reltool.cmd");
        std::fs::write(&rel_bin_cmd, b"@echo off\r\n").expect("write reltool.cmd");

        // Relative path inside sandbox resolves with omitted extension.
        let found_rel = resolve_program(r"tools\helper", "", &sandbox, &sandbox)
            .expect("resolve relative")
            .expect("should find helper.cmd");
        assert!(components_ci_eq(
            Path::new(&found_rel),
            &normalize_win_path(&rel_cmd)
        ));

        // Absolute path without extension resolves via WINDOWS_EXEC_EXTS.
        let abs_no_ext = tools.join("helper");
        let found_abs = resolve_program(&abs_no_ext.to_string_lossy(), "", &sandbox, &sandbox)
            .expect("resolve abs")
            .expect("should find absolute helper.cmd");
        assert!(components_ci_eq(
            Path::new(&found_abs),
            &normalize_win_path(&rel_cmd)
        ));

        // Bare lookup via search_path finds valid MZ .exe, rejects bogus .exe and .txt.
        let search = format!(";rel_bin;{}", path_dir.display());
        let found_pe = resolve_program("goodtool", &search, &sandbox, &sandbox)
            .expect("resolve goodtool")
            .expect("should find goodtool.exe");
        assert!(components_ci_eq(
            Path::new(&found_pe),
            &normalize_win_path(&valid_exe)
        ));
        assert_eq!(
            resolve_program("badtool", &search, &sandbox, &sandbox).expect("badtool"),
            None,
            "PE file lacking MZ header must be rejected"
        );
        assert_eq!(
            resolve_program("notes.txt", &search, &sandbox, &sandbox).expect("notes.txt"),
            None,
            "non-executable .txt file must be rejected"
        );
        assert_eq!(
            resolve_program("does_not_exist_xyz", &search, &sandbox, &sandbox).expect("missing"),
            None
        );

        // Leading empty PATH segment resolves against working_dir; relative segment joins working_dir.
        let found_cwd = resolve_program("cwdtool", &search, &sandbox, &sandbox)
            .expect("resolve cwdtool")
            .expect("empty PATH segment should search working_dir");
        assert!(components_ci_eq(
            Path::new(&found_cwd),
            &normalize_win_path(&cwd_cmd)
        ));
        let found_rel_bin = resolve_program("reltool", &search, &sandbox, &sandbox)
            .expect("resolve reltool")
            .expect("relative PATH segment should join working_dir");
        assert!(components_ci_eq(
            Path::new(&found_rel_bin),
            &normalize_win_path(&rel_bin_cmd)
        ));
    }
}
