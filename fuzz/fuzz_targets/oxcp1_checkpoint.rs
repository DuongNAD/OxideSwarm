#![no_main]

use std::path::Path;
use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use rusty_grid_worker::runner::checkpoint_fuzzing::{build_signed_payload, unpack_payload};

static SCRATCH_ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();

fn clean_work_dir(root: &Path) -> std::path::PathBuf {
    let work = root.join("work");
    if work.exists() {
        let _ = std::fs::remove_dir_all(&work);
    }
    std::fs::create_dir(&work).expect("create fuzz checkpoint work dir");
    work
}

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > 64 * 1024 {
        return;
    }
    let root = SCRATCH_ROOT.get_or_init(|| tempfile::tempdir().expect("tempdir"));
    let mode = data[0] & 1;
    let rest = &data[1..];

    let work = clean_work_dir(root.path());
    if mode == 0 {
        let _ = unpack_payload(&work, rest);
    } else if rest.len() >= 6 {
        let flags = u16::from_le_bytes([rest[0], rest[1]]);
        let entry_count = u32::from_le_bytes([rest[2], rest[3], rest[4], rest[5]]);
        let payload = build_signed_payload(flags, entry_count, &rest[6..]);
        let _ = unpack_payload(&work, &payload);
    } else {
        let payload = build_signed_payload(0, 1, rest);
        let _ = unpack_payload(&work, &payload);
    }

    // Security invariant: unpacking untrusted checkpoint bytes must never create entries
    // outside `work` in the parent directory.
    let sibling_count = std::fs::read_dir(root.path())
        .expect("read scratch root")
        .count();
    assert_eq!(
        sibling_count, 1,
        "OXCP1 unpack escaped destination directory"
    );
});
