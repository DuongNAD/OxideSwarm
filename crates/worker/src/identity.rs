//! Persistent worker identity.
//!
//! A worker that picks a fresh UUID on every start shows up as a brand-new machine after each
//! restart, reboot or service respawn: the old entry lingers as a ghost, per-machine history is
//! lost and nobody can address "the GPU PC" by a stable id. The id is therefore stored in a small
//! file and reused.
//!
//! * Created with mode `0600` (the id is an identity, not a secret, but it is also not for other
//!   local users to rewrite), inside a `0700` directory that is created on demand.
//! * Race-safe: several processes starting at once agree on one id, because the file is created
//!   with `O_EXCL` semantics and every loser reads what the winner wrote.
//! * Never fatal: if the file cannot be read or written the worker warns and carries on with an id
//!   that lives only as long as the process.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use rusty_grid_core::fs_safety::is_link_or_reparse;
use tracing::{info, warn};
use uuid::Uuid;

/// Environment variable naming the id file (takes precedence over the default location).
pub const WORKER_ID_FILE_ENV: &str = "RUSTY_GRID_WORKER_ID_FILE";

/// Maximum accepted worker-id file size (a UUID + trailing whitespace is ~37 bytes).
const MAX_WORKER_ID_FILE_BYTES: u64 = 4096;

/// How long a reader waits for a concurrent writer to finish writing the id.
const READ_RETRIES: usize = 40;
const READ_RETRY_DELAY: Duration = Duration::from_millis(25);

/// The user's home directory (`HOME`, or `USERPROFILE` on Windows).
fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Whether a worker should keep its id across restarts.
///
/// Only a worker that is told which machine it is: an explicit `name` (`--name`,
/// `RUSTY_GRID_WORKER_NAME` or the config file; its id lives in `worker_id.<name>`), or an id file
/// named in `RUSTY_GRID_WORKER_ID_FILE`. An unnamed worker would use `~/.oxideswarm/worker_id`,
/// shared by every unnamed worker under the same home directory (two terminals, an NFS home, a
/// copied `~/.oxideswarm`); the master takes the same id for one machine that reconnected and
/// closes the live session of the first, so they would kick each other forever. Those get a fresh
/// id per process instead.
pub fn persistence_wanted(name: Option<&str>, id_file_env: Option<&std::ffi::OsStr>) -> bool {
    name.is_some_and(|n| !sanitize_name(n).is_empty()) || id_file_env.is_some_and(|p| !p.is_empty())
}

/// Reduces a worker name to a file-name-safe suffix (`[A-Za-z0-9._-]`, at most 64 bytes).
pub(crate) fn sanitize_name(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

/// Where the id of a worker is stored when nothing says otherwise.
///
/// `RUSTY_GRID_WORKER_ID_FILE` wins if set. Otherwise it is `~/.oxideswarm/worker_id`; a worker
/// started with an explicit `name` gets `~/.oxideswarm/worker_id.<name>`, so that several named
/// workers on one machine (a local test cluster, a GPU and a CPU worker side by side) each keep
/// their own identity instead of all collapsing into one. Returns `None` if there is neither the
/// variable nor a home directory.
pub fn default_worker_id_path(name: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(WORKER_ID_FILE_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let dir = if let Some(custom) = std::env::var_os("OXIDESWARM_HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(custom)
    } else {
        home_dir()?.join(".oxideswarm")
    };
    let file = match name.map(sanitize_name).filter(|n| !n.is_empty()) {
        Some(n) => format!("worker_id.{n}"),
        None => "worker_id".to_string(),
    };
    Some(dir.join(file))
}

fn parse_id(text: &str) -> Option<Uuid> {
    Uuid::parse_str(text.trim()).ok().filter(|id| !id.is_nil())
}

fn is_non_regular_or_link(meta: &std::fs::Metadata) -> bool {
    is_link_or_reparse(meta) || !meta.file_type().is_file()
}

/// Returns `true` when `path` is empty, ends with a path separator, or ends with a `.` or `..`
/// component. Refusing these before `symlink_metadata` / `parent` prevents trailing-separator
/// link traversal and avoids creating parent directories for malformed paths.
fn has_trailing_sep_or_dot(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return true;
    }
    let is_sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    if is_sep(bytes[bytes.len() - 1]) {
        return true;
    }
    if bytes == b"." || bytes == b".." {
        return true;
    }
    if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'.' && is_sep(bytes[bytes.len() - 2]) {
        return true;
    }
    if bytes.len() >= 3
        && bytes[bytes.len() - 1] == b'.'
        && bytes[bytes.len() - 2] == b'.'
        && is_sep(bytes[bytes.len() - 3])
    {
        return true;
    }
    false
}

fn is_macos_root_alias_path(cur: &Path) -> bool {
    cfg!(target_os = "macos") && matches!(cur.to_str(), Some("/var" | "/tmp" | "/etc"))
}

/// Walks every parent component of `path`, refusing symlinks, Windows reparse points/junctions,
/// and non-directory components. When `create_missing` is `true`, missing parent directories are
/// created one component at a time (setting mode `0700` on Unix at creation time for a final
/// `.oxideswarm` directory) and re-verified with `symlink_metadata`.
fn ensure_parent_dirs_no_links(path: &Path, create_missing: bool) -> std::io::Result<()> {
    if has_trailing_sep_or_dot(path) || path.file_name().is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "worker id path has a trailing separator or missing file name",
        ));
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let comps: Vec<Component<'_>> = parent.components().collect();
    let last_idx = comps.len().saturating_sub(1);
    let mut cur = PathBuf::new();
    for (idx, comp) in comps.into_iter().enumerate() {
        cur.push(comp);
        match comp {
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => continue,
            Component::Normal(_) => {}
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let is_macos_alias = is_macos_root_alias_path(&cur);
                if is_link_or_reparse(&meta) && !is_macos_alias {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "worker id parent directory traverses a symlink or reparse point",
                    ));
                }
                if !(meta.is_dir() || (is_macos_alias && cur.is_dir())) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "worker id parent component is not a directory",
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !create_missing {
                    return Err(e);
                }
                let create_res = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        let mut builder = std::fs::DirBuilder::new();
                        if idx == last_idx && cur.file_name().is_some_and(|n| n == ".oxideswarm") {
                            builder.mode(0o700);
                        }
                        builder.create(&cur)
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = idx;
                        let _ = last_idx;
                        std::fs::create_dir(&cur)
                    }
                };
                match create_res {
                    Ok(()) => {}
                    Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(ce) => return Err(ce),
                }
                let meta = std::fs::symlink_metadata(&cur)?;
                if is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "worker id parent directory is a symlink, reparse point, or non-directory",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Opens `path` as a regular file without following symlinks/reparse points or blocking on FIFOs.
fn open_regular_nofollow_nonblock(path: &Path) -> std::io::Result<std::fs::File> {
    ensure_parent_dirs_no_links(path, false)?;
    let lmeta = std::fs::symlink_metadata(path)?;
    if is_non_regular_or_link(&lmeta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "worker id path is a symlink, reparse point, or non-regular file",
        ));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if is_non_regular_or_link(&fmeta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "worker id path is not a regular file",
        ));
    }
    Ok(file)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadIdStatus {
    Valid(Uuid),
    Missing,
    Refused,
    CorruptOrOversized,
}

fn read_id_checked(path: &Path) -> ReadIdStatus {
    for attempt in 0..READ_RETRIES {
        let file = match open_regular_nofollow_nonblock(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ReadIdStatus::Missing,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => return ReadIdStatus::Refused,
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return ReadIdStatus::Refused,
            Err(_) => return ReadIdStatus::Refused,
        };
        if file
            .metadata()
            .is_ok_and(|m| m.len() > MAX_WORKER_ID_FILE_BYTES)
        {
            return ReadIdStatus::CorruptOrOversized;
        }
        let mut buf = Vec::with_capacity(64);
        match file
            .take(MAX_WORKER_ID_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut buf)
        {
            Ok(_) => {
                if (buf.len() as u64) > MAX_WORKER_ID_FILE_BYTES {
                    return ReadIdStatus::CorruptOrOversized;
                }
                if let Ok(text) = std::str::from_utf8(&buf) {
                    if let Some(id) = parse_id(text) {
                        return ReadIdStatus::Valid(id);
                    }
                }
            }
            Err(_) => return ReadIdStatus::Refused,
        }
        if attempt + 1 < READ_RETRIES {
            std::thread::sleep(READ_RETRY_DELAY);
        }
    }
    ReadIdStatus::CorruptOrOversized
}

/// Reads the id stored at `path`, waiting briefly for a concurrent creator to finish writing it.
#[cfg(test)]
fn read_id(path: &Path) -> Option<Uuid> {
    match read_id_checked(path) {
        ReadIdStatus::Valid(id) => Some(id),
        ReadIdStatus::Missing | ReadIdStatus::Refused | ReadIdStatus::CorruptOrOversized => None,
    }
}

#[cfg(unix)]
fn create_exclusive(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn create_exclusive(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

fn create_parent_dir(path: &Path) -> std::io::Result<()> {
    ensure_parent_dirs_no_links(path, true)
}

/// Replaces a corrupt regular id file atomically (write a unique sibling temp file, rename over it).
/// Refuses symlinks, Windows reparse points, and non-regular files (such as directories).
fn replace_corrupt(path: &Path, id: Uuid) -> std::io::Result<()> {
    ensure_parent_dirs_no_links(path, false)?;
    let lmeta = std::fs::symlink_metadata(path)?;
    if is_non_regular_or_link(&lmeta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to replace symlink, reparse point, or non-regular worker id path",
        ));
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("worker_id");
    let tmp_name = format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    );
    let tmp = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };
    let mut file = create_exclusive(&tmp)?;
    let written = file
        .write_all(id.to_string().as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Loads the worker id stored at `path`, creating it (with a fresh random id) if it does not
/// exist. Returns `None` if the file can neither be read nor written; the caller then warns and
/// falls back to an id that is not persisted.
pub fn load_or_create_worker_id(path: &Path) -> Option<Uuid> {
    match read_id_checked(path) {
        ReadIdStatus::Valid(id) => return Some(id),
        ReadIdStatus::Refused => {
            warn!(path = %path.display(), "Refusing unreadable, non-regular, or symlink worker id path");
            return None;
        }
        ReadIdStatus::Missing | ReadIdStatus::CorruptOrOversized => {}
    }
    if let Err(e) = create_parent_dir(path) {
        warn!(path = %path.display(), error = %e, "Cannot create the worker id directory");
        return None;
    }

    let fresh = Uuid::new_v4();
    match create_exclusive(path) {
        Ok(mut file) => {
            let written = file
                .write_all(fresh.to_string().as_bytes())
                .and_then(|_| file.sync_all());
            if let Err(e) = written {
                // Do not leave an empty file behind: it would look like a corrupt id to the next start.
                drop(file);
                let _ = std::fs::remove_file(path);
                warn!(path = %path.display(), error = %e, "Cannot write the worker id file");
                return None;
            }
            info!(path = %path.display(), worker_id = %fresh, "Created persistent worker id");
            Some(fresh)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another process created it between our read and our create: use its id.
            match read_id_checked(path) {
                ReadIdStatus::Valid(id) => return Some(id),
                ReadIdStatus::Refused => {
                    warn!(path = %path.display(), "Refusing non-regular or symlink worker id path");
                    return None;
                }
                ReadIdStatus::Missing | ReadIdStatus::CorruptOrOversized => {}
            }
            // Still unreadable after waiting: the file is corrupt (or truncated). Replace it.
            match replace_corrupt(path, fresh) {
                Ok(()) => {
                    warn!(path = %path.display(), worker_id = %fresh, "Replaced a corrupt worker id file");
                    Some(fresh)
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "Cannot replace the corrupt worker id file");
                    None
                }
            }
        }
        Err(e) => {
            warn!(path = %path.display(), error = %e, "Cannot create the worker id file");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn test_only_a_named_worker_or_an_explicit_id_file_keeps_its_id() {
        use std::ffi::OsStr;
        assert!(persistence_wanted(Some("gpu-pc"), None));
        assert!(persistence_wanted(None, Some(OsStr::new("/var/lib/ox/id"))));
        assert!(persistence_wanted(
            Some("gpu-pc"),
            Some(OsStr::new("/var/lib/ox/id"))
        ));
        // Nothing says which machine this is: it would share ~/.oxideswarm/worker_id with the others.
        assert!(!persistence_wanted(None, None));
        assert!(!persistence_wanted(Some(""), None));
        assert!(!persistence_wanted(Some("   "), Some(OsStr::new(""))));
    }

    #[test]
    fn test_id_is_created_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("worker_id");
        let first = load_or_create_worker_id(&path).expect("created");
        assert!(path.is_file());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            first.to_string()
        );
        assert_eq!(
            load_or_create_worker_id(&path),
            Some(first),
            "second start reuses it"
        );
        assert_eq!(load_or_create_worker_id(&path), Some(first));
    }

    #[cfg(unix)]
    #[test]
    fn test_id_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".oxideswarm").join("worker_id");
        load_or_create_worker_id(&path).unwrap();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "id file mode");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "directory mode");
    }

    #[test]
    fn test_concurrent_starts_agree_on_one_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("worker_id"));
        let threads = 16;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (path, barrier) = (Arc::clone(&path), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    load_or_create_worker_id(&path)
                })
            })
            .collect();
        let ids: Vec<Option<Uuid>> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let first = ids[0].expect("an id");
        assert!(
            ids.iter().all(|id| *id == Some(first)),
            "every concurrent starter must see the same id, got {ids:?}"
        );
        assert_eq!(
            parse_id(&std::fs::read_to_string(&*path).unwrap()),
            Some(first)
        );
    }

    #[test]
    fn test_corrupt_file_is_replaced_and_then_stable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker_id");
        std::fs::write(&path, "this is not a uuid").unwrap();
        let id = load_or_create_worker_id(&path).expect("replaced");
        assert_eq!(parse_id(&std::fs::read_to_string(&path).unwrap()), Some(id));
        assert_eq!(load_or_create_worker_id(&path), Some(id));

        // The nil UUID is not an identity either.
        std::fs::write(&path, Uuid::nil().to_string()).unwrap();
        let replaced = load_or_create_worker_id(&path).expect("replaced nil");
        assert_ne!(replaced, Uuid::nil());
    }

    #[test]
    fn test_unwritable_location_falls_back_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where a directory is needed: neither readable nor creatable.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        assert_eq!(load_or_create_worker_id(&blocker.join("worker_id")), None);
        // A directory in place of the file.
        let as_dir = dir.path().join("is_a_dir");
        std::fs::create_dir(&as_dir).unwrap();
        assert_eq!(load_or_create_worker_id(&as_dir), None);
    }

    #[test]
    fn test_default_path_is_per_name_and_sanitised() {
        // The env override is process-global; this test only inspects the name handling when it
        // is unset, which is the case for every test in this crate.
        if std::env::var_os(WORKER_ID_FILE_ENV).is_some() {
            return;
        }
        let Some(plain) = default_worker_id_path(None) else {
            return; // no home directory in this environment
        };
        assert!(
            plain.ends_with(".oxideswarm/worker_id") || plain.ends_with(".oxideswarm\\worker_id")
        );
        let named = default_worker_id_path(Some("gpu node/1")).unwrap();
        assert_eq!(named.file_name().unwrap(), "worker_id.gpu_node_1");
        let other = default_worker_id_path(Some("cpu-2")).unwrap();
        assert_ne!(named, other, "different names must not share an id file");
        assert_eq!(default_worker_id_path(Some("   ")).unwrap(), plain);
    }

    #[test]
    fn test_read_id_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker_id");
        let mut oversized = Uuid::new_v4().to_string();
        oversized.push_str(&" ".repeat(8192));
        std::fs::write(&path, &oversized).unwrap();
        assert_eq!(
            read_id(&path),
            None,
            "worker id files larger than the bounded cap must be rejected"
        );
    }

    #[test]
    fn test_replace_corrupt_dotted_names_do_not_collide_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("worker_id.gpu.1");
        let p2 = dir.path().join("worker_id.gpu.2");
        std::fs::write(&p1, "corrupt-1").unwrap();
        std::fs::write(&p2, "corrupt-2").unwrap();

        // Repeatedly replace both dotted files in parallel; `with_extension("tmp<pid>")`
        // maps both `worker_id.gpu.1` and `worker_id.gpu.2` to the exact same temp path
        // `worker_id.gpu.tmp<pid>` and fails with AlreadyExists under contention.
        let rounds = 40;
        let barrier = Arc::new(Barrier::new(2));
        let (p1_c, b1) = (p1.clone(), Arc::clone(&barrier));
        let (p2_c, b2) = (p2.clone(), Arc::clone(&barrier));
        let h1 = std::thread::spawn(move || {
            for _ in 0..rounds {
                b1.wait();
                replace_corrupt(&p1_c, Uuid::new_v4()).expect("replace p1 must not collide");
            }
        });
        let h2 = std::thread::spawn(move || {
            for _ in 0..rounds {
                b2.wait();
                replace_corrupt(&p2_c, Uuid::new_v4()).expect("replace p2 must not collide");
            }
        });
        h1.join().unwrap();
        h2.join().unwrap();

        assert!(parse_id(&std::fs::read_to_string(&p1).unwrap()).is_some());
        assert!(parse_id(&std::fs::read_to_string(&p2).unwrap()).is_some());
        // No leftover temp files in directory.
        let count = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(count, 2, "only the two worker_id files should remain");
    }

    #[cfg(unix)]
    #[test]
    fn test_load_or_create_refuses_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real_target");
        let real_id = Uuid::new_v4();
        std::fs::write(&target, real_id.to_string()).unwrap();
        let link = dir.path().join("worker_id");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            load_or_create_worker_id(&link),
            None,
            "symlink worker_id must be refused without following or overwriting"
        );
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            real_id.to_string()
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_load_or_create_refuses_windows_junction() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("target_dir");
        std::fs::create_dir(&target_dir).unwrap();
        let junction = dir.path().join("worker_id_junction");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J must succeed");
        assert_eq!(
            load_or_create_worker_id(&junction),
            None,
            "Windows junction must be refused without overwriting"
        );
        assert!(
            replace_corrupt(&junction, Uuid::new_v4()).is_err(),
            "replace_corrupt must refuse Windows junction"
        );
        let _ = std::fs::remove_dir(&junction);
    }

    #[test]
    fn bug107_trailing_separator_does_not_create_parent_dirs_or_read_id() {
        let dir = tempfile::tempdir().unwrap();
        let nested_missing = dir.path().join("should_not_be_created");
        let trailing_slash =
            PathBuf::from(format!("{}/", nested_missing.join("worker_id").display()));
        assert_eq!(load_or_create_worker_id(&trailing_slash), None);
        assert!(
            !nested_missing.exists(),
            "trailing-separator worker_id path must be refused before creating parent directories"
        );

        let trailing_dot =
            PathBuf::from(format!("{}/.", nested_missing.join("worker_id").display()));
        assert_eq!(load_or_create_worker_id(&trailing_dot), None);
        assert!(
            !nested_missing.exists(),
            "trailing '/.' worker_id path must be refused before creating parent directories"
        );

        #[cfg(windows)]
        {
            let trailing_bslash =
                PathBuf::from(format!("{}\\", nested_missing.join("worker_id").display()));
            assert_eq!(load_or_create_worker_id(&trailing_bslash), None);
            assert!(
                !nested_missing.exists(),
                "trailing-backslash worker_id path must be refused before creating parent directories"
            );
        }

        // Also ensure an existing valid worker_id cannot be read/replaced via trailing separator.
        let valid = dir.path().join("valid_id");
        let id = load_or_create_worker_id(&valid).expect("create valid id");
        let valid_trailing = PathBuf::from(format!("{}/", valid.display()));
        assert_eq!(read_id(&valid_trailing), None);
        assert_eq!(load_or_create_worker_id(&valid_trailing), None);
        assert!(replace_corrupt(&valid_trailing, Uuid::new_v4()).is_err());
        assert_eq!(read_id(&valid), Some(id));
    }

    #[cfg(unix)]
    #[test]
    fn bug107_refuses_symlink_parent_dir_without_writing_or_chmodding_target() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();

        let link_parent = dir.path().join(".oxideswarm");
        std::os::unix::fs::symlink(&outside, &link_parent).unwrap();

        // Direct child under symlinked parent must be refused without creating outside/worker_id.
        let via_link = link_parent.join("worker_id");
        assert_eq!(load_or_create_worker_id(&via_link), None);
        assert!(
            !outside.join("worker_id").exists(),
            "load_or_create_worker_id must not create a file inside a symlinked parent dir"
        );
        // Nested missing subdir under symlinked parent must also be refused.
        let nested_via_link = link_parent.join("sub").join("worker_id");
        assert_eq!(load_or_create_worker_id(&nested_via_link), None);
        assert!(
            !outside.join("sub").exists(),
            "load_or_create_worker_id must not create subdirectories through a symlinked parent"
        );
        // Existing corrupt file inside symlinked parent must not be replaced.
        std::fs::write(outside.join("corrupt_id"), "not-a-uuid").unwrap();
        assert_eq!(
            load_or_create_worker_id(&link_parent.join("corrupt_id")),
            None
        );
        assert!(replace_corrupt(&link_parent.join("corrupt_id"), Uuid::new_v4()).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("corrupt_id")).unwrap(),
            "not-a-uuid"
        );
        // Outside directory mode must not have been altered by `.oxideswarm` chmod logic.
        let outside_mode = std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
        assert_eq!(outside_mode, 0o755);
    }

    #[cfg(windows)]
    #[test]
    fn bug107_refuses_windows_junction_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let junc_parent = dir.path().join("junc_parent");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junc_parent.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J must succeed");

        let via_junc = junc_parent.join("worker_id");
        assert_eq!(
            load_or_create_worker_id(&via_junc),
            None,
            "junction parent must be refused without writing to target dir"
        );
        assert!(!outside.join("worker_id").exists());

        let nested_via_junc = junc_parent.join("sub").join("worker_id");
        assert_eq!(load_or_create_worker_id(&nested_via_junc), None);
        assert!(!outside.join("sub").exists());

        std::fs::write(outside.join("corrupt_id"), "not-a-uuid").unwrap();
        assert_eq!(
            load_or_create_worker_id(&junc_parent.join("corrupt_id")),
            None
        );
        assert!(replace_corrupt(&junc_parent.join("corrupt_id"), Uuid::new_v4()).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("corrupt_id")).unwrap(),
            "not-a-uuid"
        );
        let _ = std::fs::remove_dir(&junc_parent);
    }

    #[test]
    fn test_home_dir_and_default_worker_id_path_resolve_when_env_present() {
        let expected_home = ["HOME", "USERPROFILE"]
            .iter()
            .filter_map(std::env::var_os)
            .find(|v| !v.is_empty())
            .map(PathBuf::from);
        if let Some(expected) = expected_home {
            let resolved = home_dir().expect("home_dir must return Some when HOME/USERPROFILE set");
            assert!(!resolved.as_os_str().is_empty());
            assert_eq!(resolved, expected);

            let default_path = default_worker_id_path(None)
                .expect("default_worker_id_path must return Some when home env is set");
            assert!(!default_path.as_os_str().is_empty());
        }
    }

    #[test]
    fn test_is_non_regular_or_link_read_id_checked_and_replace_corrupt_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("regular_id");
        let subdir = dir.path().join("dir_id");
        let missing = dir.path().join("missing_id");
        let valid_id = Uuid::new_v4();
        std::fs::write(&regular, valid_id.to_string()).unwrap();
        std::fs::create_dir(&subdir).unwrap();

        assert!(
            !is_non_regular_or_link(&std::fs::symlink_metadata(&regular).unwrap()),
            "regular file must be accepted"
        );
        assert!(
            is_non_regular_or_link(&std::fs::symlink_metadata(&subdir).unwrap()),
            "directory must be classified as non-regular"
        );
        assert_eq!(read_id_checked(&missing), ReadIdStatus::Missing);
        assert_eq!(read_id_checked(&regular), ReadIdStatus::Valid(valid_id));
        assert_eq!(read_id_checked(&subdir), ReadIdStatus::Refused);
        let err_dir = replace_corrupt(&subdir, Uuid::new_v4())
            .expect_err("replace_corrupt must refuse a directory");
        assert_eq!(err_dir.kind(), std::io::ErrorKind::InvalidInput);

        #[cfg(unix)]
        {
            let link = dir.path().join("symlink_id");
            std::os::unix::fs::symlink(&regular, &link).unwrap();
            assert!(
                is_non_regular_or_link(&std::fs::symlink_metadata(&link).unwrap()),
                "symlink must be classified as non-regular/link"
            );
            assert_eq!(read_id_checked(&link), ReadIdStatus::Refused);
            let err_link = replace_corrupt(&link, Uuid::new_v4())
                .expect_err("replace_corrupt must refuse a symlink");
            assert_eq!(err_link.kind(), std::io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn test_read_id_checked_exact_max_bytes_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let id_str = id.to_string();

        // Exact cap (4096 bytes) must be accepted.
        let at_cap = dir.path().join("at_cap");
        let mut exact_content = id_str.clone();
        exact_content.push_str(&" ".repeat((MAX_WORKER_ID_FILE_BYTES as usize) - id_str.len()));
        assert_eq!(exact_content.len() as u64, MAX_WORKER_ID_FILE_BYTES);
        std::fs::write(&at_cap, &exact_content).unwrap();
        assert_eq!(read_id_checked(&at_cap), ReadIdStatus::Valid(id));

        // Cap + 1 (4097 bytes) must be rejected as CorruptOrOversized.
        let over_cap = dir.path().join("over_cap");
        let mut over_content = exact_content;
        over_content.push(' ');
        assert_eq!(over_content.len() as u64, MAX_WORKER_ID_FILE_BYTES + 1);
        std::fs::write(&over_cap, &over_content).unwrap();
        assert_eq!(read_id_checked(&over_cap), ReadIdStatus::CorruptOrOversized);
    }
}
