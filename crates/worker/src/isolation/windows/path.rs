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
    if program.contains('\0') {
        return Err(format!("program path '{program}' contains a NUL byte"));
    }
    if program == ".." {
        return Err(format!(
            "program path '{program}' escapes the task sandbox ('..' traversal is not allowed)"
        ));
    }
    if program.is_empty() || program == "." {
        return Ok(None);
    }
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
            if program.ends_with('/') || program.ends_with('\\') {
                return Ok(None);
            }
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
            let last_seg = program.rsplit(['/', '\\']).next().unwrap_or("");
            if last_seg.is_empty() || last_seg == "." {
                return Ok(None);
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

    #[test]
    fn test_strip_verbatim_prefix_and_lexically_resolve_dots_boundaries() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Windows\System32")),
            PathBuf::from(r"C:\Windows\System32")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"C:\plain\path")),
            PathBuf::from(r"C:\plain\path")
        );

        assert_eq!(
            lexically_resolve_dots(Path::new(r"C:\a\b\..\c\.")),
            PathBuf::from(r"C:\a\c")
        );
        assert_eq!(
            lexically_resolve_dots(Path::new(r"C:\..\..\Windows\System32")),
            PathBuf::from(r"C:\Windows\System32"),
            "ParentDir must never pop past RootDir or Prefix"
        );

        assert!(components_ci_eq(
            Path::new(r"C:\Users\Alpha\Sandbox"),
            Path::new(r"c:\users\ALPHA\sandbox")
        ));
        assert!(!components_ci_eq(
            Path::new(r"C:\Users\Alpha"),
            Path::new(r"C:\Users\Alpha\Extra")
        ));
        assert!(!components_ci_eq(
            Path::new(r"C:\Users\Alpha"),
            Path::new(r"C:\Users\Beta")
        ));
    }

    #[test]
    fn test_path_starts_with_ci_and_worker_profile_prefix_boundaries() {
        assert!(!path_starts_with_ci(Path::new(""), Path::new(r"C:\sb")));
        assert!(!path_starts_with_ci(Path::new(r"C:\sb\a"), Path::new("")));
        assert!(!path_starts_with_ci(Path::new(""), Path::new("")));
        assert!(
            !path_starts_with_ci(Path::new(r"C:\sb_other\file"), Path::new(r"C:\sb")),
            "sibling prefix C:\\sb_other must not match C:\\sb"
        );
        assert!(path_starts_with_ci(
            Path::new(r"C:\SB\Sub\File"),
            Path::new(r"c:\sb")
        ));

        let p_upper = worker_profile_prefix(Path::new(r"C:\NonExistent\Oxide\SandboxBase"));
        let p_lower = worker_profile_prefix(Path::new(r"c:\nonexistent\oxide\sandboxbase"));
        let p_other = worker_profile_prefix(Path::new(r"C:\NonExistent\Oxide\OtherBase"));
        assert_eq!(
            p_upper, p_lower,
            "worker_profile_prefix must be case-insensitive"
        );
        assert_ne!(
            p_upper, p_other,
            "distinct sandbox bases must produce distinct profile prefixes"
        );
        let hex = p_upper
            .strip_prefix("oxideswarm.task.")
            .expect("prefix format");
        assert_eq!(hex.len(), 8);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_is_reparse_point_distinguishes_missing_regular_and_junction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("does_not_exist");
        let regular_dir = tmp.path().join("regular_dir");
        let regular_file = regular_dir.join("file.txt");
        let junction = tmp.path().join("dir_junction");
        std::fs::create_dir(&regular_dir).expect("mkdir");
        std::fs::write(&regular_file, b"hello").expect("write");

        assert!(!is_reparse_point(&missing));
        assert!(!is_reparse_point(&regular_dir));
        assert!(!is_reparse_point(&regular_file));

        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let out = std::process::Command::new(sys_root.join("System32").join("cmd.exe"))
            .args([
                OsStr::new("/C"),
                OsStr::new("mklink"),
                OsStr::new("/J"),
                junction.as_os_str(),
                regular_dir.as_os_str(),
            ])
            .output()
            .expect("spawn mklink /J");
        assert!(out.status.success(), "mklink /J failed: {}", out.status);

        let detected = is_reparse_point(&junction);
        let _ = std::fs::remove_dir(&junction);
        assert!(detected, "NTFS junction must be flagged as a reparse point");
    }

    #[test]
    fn test_resolve_program_rejects_empty_dot_nul_and_trailing_slash_bug59() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let tools = tmp.path().join("tools");
        std::fs::create_dir_all(&sandbox).expect("mkdir sandbox");
        std::fs::create_dir_all(&tools).expect("mkdir tools");

        // Plant `tools\.cmd`, sibling `tools.cmd`, `tools\bin.cmd`, `tools\..cmd`, and
        // `tools\...cmd`. None of these may be resolved by empty, dot, or trailing-slash names.
        std::fs::write(tools.join(".cmd"), b"@echo empty\r\n").expect("write");
        std::fs::write(tmp.path().join("tools.cmd"), b"@echo sibling\r\n").expect("write");
        std::fs::write(tools.join("bin.cmd"), b"@echo bin\r\n").expect("write");
        std::fs::write(tools.join("..cmd"), b"@echo dot\r\n").expect("write");
        std::fs::write(tools.join("...cmd"), b"@echo dotdot\r\n").expect("write");

        let search_path = tools.to_string_lossy().into_owned();
        let abs_dir_trailing = format!("{}\\", tools.display());

        assert_eq!(
            resolve_program("", &search_path, &sandbox, &sandbox),
            Ok(None),
            "empty program must never resolve tools\\.cmd or sibling tools.cmd"
        );
        assert_eq!(
            resolve_program(&abs_dir_trailing, &search_path, &sandbox, &sandbox),
            Ok(None),
            "absolute directory path with trailing slash must never resolve tools\\.cmd"
        );
        assert_eq!(
            resolve_program(".", &search_path, &sandbox, &sandbox),
            Ok(None),
            "bare '.' must not resolve '..cmd' inside PATH directory"
        );
        assert_eq!(
            resolve_program("/bin/", &search_path, &sandbox, &sandbox),
            Ok(None),
            "trailing-slash '/bin/' must not resolve 'bin.cmd' from PATH"
        );
        assert_eq!(
            resolve_program("/bin/.", &search_path, &sandbox, &sandbox),
            Ok(None),
            "'/bin/.' must not resolve 'bin.cmd' from PATH"
        );
        assert_eq!(
            resolve_program("/usr/bin/", &search_path, &sandbox, &sandbox),
            Ok(None),
            "trailing-slash '/usr/bin/' must not resolve 'bin.cmd' from PATH"
        );

        let err_dotdot = resolve_program("..", &search_path, &sandbox, &sandbox)
            .expect_err("bare '..' must be rejected as path traversal");
        assert!(err_dotdot.contains(".."), "unexpected error: {err_dotdot}");

        let err_nul = resolve_program("bin\0.cmd", &search_path, &sandbox, &sandbox)
            .expect_err("program containing NUL byte must be rejected");
        assert!(err_nul.contains("NUL"), "unexpected error: {err_nul}");
    }

    #[test]
    fn test_resolve_program_enforces_sandbox_and_search_path_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let sub = sandbox.join("sub");
        let bad_dir = tmp.path().join("path_bad");
        let good_dir = tmp.path().join("path_good");
        let rel_path_dir = sandbox.join("rel_bin");
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        std::fs::create_dir_all(bad_dir.join("mytool.cmd")).expect("mkdir dir named mytool.cmd");
        std::fs::create_dir_all(&good_dir).expect("mkdir good_dir");
        std::fs::create_dir_all(&rel_path_dir).expect("mkdir rel_bin");

        // Outside-sandbox executable that relative escapes must never reach.
        std::fs::write(tmp.path().join("outside.cmd"), b"@echo outside\r\n").expect("write");
        // Fake .exe without MZ header and non-executable .txt must both be rejected.
        std::fs::write(bad_dir.join("mytool.exe"), b"not-a-pe-file").expect("write fake exe");
        std::fs::write(bad_dir.join("plain.txt"), b"not-exec").expect("write txt");
        // Valid executables inside sandbox and PATH.
        let good_tool = good_dir.join("mytool.cmd");
        std::fs::write(&good_tool, b"@echo good\r\n").expect("write good tool");
        let local_tool = sub.join("local_tool.cmd");
        std::fs::write(&local_tool, b"@echo local\r\n").expect("write local tool");
        let rel_tool = rel_path_dir.join("reltool.cmd");
        std::fs::write(&rel_tool, b"@echo rel\r\n").expect("write rel tool");
        let cwd_tool = sandbox.join("cwdtool.cmd");
        std::fs::write(&cwd_tool, b"@echo cwd\r\n").expect("write cwd tool");

        // 1. POSIX `/bin/` and `/usr/bin/` traversal must be rejected.
        for bad in ["/bin/../outside.cmd", "/usr/bin/a/../../outside.cmd"] {
            let err = resolve_program(bad, "", &sandbox, &sandbox)
                .expect_err("POSIX prefix with '..' traversal must fail");
            assert!(err.contains(".."), "unexpected error for {bad}: {err}");
        }

        // 2. Relative sandbox escapes and drive-relative paths must be rejected.
        for bad in [
            r"..\outside.cmd",
            r"sub\..\..\outside.cmd",
            r"C:relative.cmd",
        ] {
            assert!(
                resolve_program(bad, "", &sandbox, &sandbox).is_err(),
                "path '{bad}' must be rejected"
            );
        }

        // 3. Absolute path resolution: valid (exact + ext probe) vs missing / invalid PE / .txt.
        let found_abs = resolve_program(&good_tool.to_string_lossy(), "", &sandbox, &sandbox)
            .expect("abs ok")
            .expect("abs found");
        assert!(!found_abs.starts_with(r"\\?\"));
        assert!(components_ci_eq(
            Path::new(&found_abs),
            &normalize_win_path(&good_tool)
        ));

        let good_no_ext = good_dir.join("mytool");
        let found_ext = resolve_program(&good_no_ext.to_string_lossy(), "", &sandbox, &sandbox)
            .expect("abs ext probe ok")
            .expect("abs ext probe found");
        assert!(components_ci_eq(
            Path::new(&found_ext),
            &normalize_win_path(&good_tool)
        ));

        assert_eq!(
            resolve_program(
                &tmp.path().join("missing_tool.exe").to_string_lossy(),
                "",
                &sandbox,
                &sandbox,
            ),
            Ok(None)
        );
        assert_eq!(
            resolve_program(
                &bad_dir.join("mytool.exe").to_string_lossy(),
                "",
                &sandbox,
                &sandbox,
            ),
            Ok(None),
            "PE candidate without MZ header must be rejected"
        );
        assert_eq!(
            resolve_program(
                &bad_dir.join("plain.txt").to_string_lossy(),
                "",
                &sandbox,
                &sandbox,
            ),
            Ok(None),
            "non-executable .txt file must be rejected"
        );

        // 4. Relative executable inside sandbox succeeds.
        let found_rel = resolve_program(r"sub\local_tool", "", &sandbox, &sandbox)
            .expect("relative inside sandbox ok")
            .expect("relative inside sandbox found");
        assert!(components_ci_eq(
            Path::new(&found_rel),
            &normalize_win_path(&local_tool)
        ));

        // 5. Bare search_path skips directories + invalid PE files, resolves relative entries and
        //    empty entries against working_dir, and returns Ok(None) when absent.
        let search_path = format!("{};{};rel_bin;", bad_dir.display(), good_dir.display());
        let found_path = resolve_program("mytool", &search_path, &sandbox, &sandbox)
            .expect("PATH search ok")
            .expect("PATH search found");
        assert!(components_ci_eq(
            Path::new(&found_path),
            &normalize_win_path(&good_tool)
        ));

        let found_rel_path = resolve_program("reltool", &search_path, &sandbox, &sandbox)
            .expect("relative PATH entry ok")
            .expect("relative PATH entry found");
        assert!(components_ci_eq(
            Path::new(&found_rel_path),
            &normalize_win_path(&rel_tool)
        ));

        let found_empty_seg = resolve_program("cwdtool", &search_path, &sandbox, &sandbox)
            .expect("empty PATH segment ok")
            .expect("empty PATH segment found");
        assert!(components_ci_eq(
            Path::new(&found_empty_seg),
            &normalize_win_path(&cwd_tool)
        ));

        assert_eq!(
            resolve_program("definitely_missing_xyz", &search_path, &sandbox, &sandbox),
            Ok(None)
        );
    }
}
