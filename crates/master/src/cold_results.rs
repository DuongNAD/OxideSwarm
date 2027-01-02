//! Cold out-of-band storage for aged terminal task results (`design 0050` D2.3).
//!
//! When `--state-dir` (`TaskStore`) is configured, the queue keeps full [`TaskResult`] payloads
//! (`stdout`, `stderr`, `asset_bytes`, `artifacts`) in RAM only for the newest terminal tasks
//! within [`DEFAULT_MAX_HOT_TERMINAL_TASKS`] / [`DEFAULT_MAX_HOT_TERMINAL_BYTES`]. Older terminal
//! results spill to `<state_dir>/cold_results/<xx>/<task_id>.bin` while retaining only a compact
//! [`ColdResultSummary`] in [`crate::queue::TaskEntry`].
//!
//! # File format (`OXSWCLD1`)
//!
//! `[magic 8B: "OXSWCLD1"][version u32 LE: 1][payload_len u32 LE][blake3 32B][bincode(TaskResult)]`
//!
//! Reads validate the magic, version, length bound, and BLAKE3 checksum before decoding. Writes
//! stage into a sibling temp file, fsync, and atomically rename into place inside a private
//! (`0700` / protected DACL) directory created via [`crate::store::prepare_dir`].

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use rusty_grid_core::blob::BlobId;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::task::{TaskId, TaskResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::store::{prepare_dir, storage_io, sync_dir, sync_file_all};

/// Default count of newest terminal tasks kept hot in RAM when a state store is attached.
pub const DEFAULT_MAX_HOT_TERMINAL_TASKS: usize = 1024;
/// Default byte budget for hot terminal results kept in RAM when a state store is attached (4 MiB).
pub const DEFAULT_MAX_HOT_TERMINAL_BYTES: usize = 4 * 1024 * 1024;
/// Subdirectory under `<state_dir>` holding spilled terminal results.
pub const COLD_RESULTS_DIR: &str = "cold_results";

const MAGIC: &[u8; 8] = b"OXSWCLD1";
const FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 8 + 4 + 4 + 32;
/// Defensive ceiling matching the largest TaskResult frame the wire layer can deliver (256 MiB).
const MAX_COLD_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;
/// Maximum total cold file size on disk (`HEADER_LEN + MAX_COLD_PAYLOAD_BYTES`).
const MAX_COLD_FILE_BYTES: u64 = (HEADER_LEN + MAX_COLD_PAYLOAD_BYTES) as u64;
/// Maximum concurrent worker threads used by [`ColdResultStore::put_batch`] for staging/fsync.
const PUT_BATCH_PARALLEL_THRESHOLD: usize = 4;
const PUT_BATCH_MAX_WORKERS: usize = 8;

/// Compact in-memory summary retained for a terminal task whose full [`TaskResult`] was spilled to
/// `<state_dir>/cold_results/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdResultSummary {
    pub execution_time_ms: u64,
    pub exit_code: i32,
    pub result_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_blob_ids: Vec<BlobId>,
}

impl ColdResultSummary {
    /// Builds a summary for `result` with precomputed retained byte count `result_bytes`.
    pub fn from_result(result: &TaskResult, result_bytes: usize) -> Self {
        Self {
            execution_time_ms: result.execution_time_ms,
            exit_code: result.exit_code,
            result_bytes,
            error: result.error.clone(),
            output_blob_ids: result.outputs.iter().map(|b| b.id).collect(),
        }
    }
}

/// Computes the byte size charged to a [`TaskResult`] alone (matching `queue::retained_bytes`).
pub(crate) fn task_result_bytes(r: &TaskResult) -> usize {
    let artifacts_bytes = r.artifacts.iter().fold(0usize, |acc, a| {
        acc.saturating_add(a.path.len())
            .saturating_add(a.data.len())
    });
    let outputs_bytes = r.outputs.iter().fold(0usize, |acc, o| {
        acc.saturating_add(o.path.len()).saturating_add(48)
    });
    r.stdout
        .0
        .len()
        .saturating_add(r.stderr.0.len())
        .saturating_add(r.error.as_ref().map_or(0, String::len))
        .saturating_add(r.device_name.as_ref().map_or(0, String::len))
        .saturating_add(r.asset_bytes.as_ref().map_or(0, |b| b.0.len()))
        .saturating_add(artifacts_bytes)
        .saturating_add(outputs_bytes)
}

/// Sharded file store for cold terminal [`TaskResult`] records under `<state_dir>/cold_results`.
#[derive(Debug)]
pub(crate) struct ColdResultStore {
    root: PathBuf,
    temp_seq: AtomicU64,
    prepared_shards: [AtomicBool; 256],
    shard_locks: [Mutex<()>; 256],
}

impl ColdResultStore {
    /// Opens or creates `<state_dir>/cold_results`, enforcing private ownership and directory
    /// permissions, and cleans up any leftover `.tmp` staging files from interrupted spills.
    pub(crate) fn open(state_dir: &Path) -> GridResult<Self> {
        let root = state_dir.join(COLD_RESULTS_DIR);
        prepare_dir(&root)?;
        cleanup_leftover_temps(&root);
        Ok(Self {
            root,
            temp_seq: AtomicU64::new(0),
            prepared_shards: std::array::from_fn(|_| AtomicBool::new(false)),
            shard_locks: std::array::from_fn(|_| Mutex::new(())),
        })
    }

    pub(crate) fn path_for(&self, task_id: &TaskId) -> PathBuf {
        let prefix = format!("{:02x}", task_id.0.as_bytes()[0]);
        self.root.join(prefix).join(format!("{}.bin", task_id.0))
    }

    fn ensure_shard_prepared(&self, shard_idx: usize, shard_dir: &Path) -> GridResult<()> {
        verify_plain_dir(&self.root, "cold results root")?;
        if self.prepared_shards[shard_idx].load(Ordering::Acquire) {
            match std::fs::symlink_metadata(shard_dir) {
                Ok(meta) if !is_link_or_reparse(&meta) && meta.is_dir() => return Ok(()),
                Ok(meta) => {
                    self.prepared_shards[shard_idx].store(false, Ordering::Release);
                    return Err(non_plain_dir_error(
                        shard_dir,
                        "cold result shard directory",
                        &meta,
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.prepared_shards[shard_idx].store(false, Ordering::Release);
                }
                Err(e) => {
                    self.prepared_shards[shard_idx].store(false, Ordering::Release);
                    return Err(storage_io(shard_dir, "inspect", e));
                }
            }
        }
        let _guard = self.shard_locks[shard_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.prepared_shards[shard_idx].load(Ordering::Acquire) {
            prepare_dir(shard_dir)?;
            verify_plain_dir(shard_dir, "cold result shard directory")?;
            self.prepared_shards[shard_idx].store(true, Ordering::Release);
        } else {
            verify_plain_dir(shard_dir, "cold result shard directory")?;
        }
        Ok(())
    }

    fn write_staged_no_dir_sync(
        &self,
        task_id: &TaskId,
        shard_idx: usize,
        shard_dir: &Path,
        final_path: &Path,
        header: &[u8; HEADER_LEN],
        payload: &[u8],
    ) -> GridResult<()> {
        self.ensure_shard_prepared(shard_idx, shard_dir)?;
        verify_writable_final_path(final_path)?;
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp_path = shard_dir.join(format!("{}.tmp.{seq}", task_id.0));
        let write_res = (|| -> GridResult<()> {
            let mut file = match create_private_file_io(&tmp_path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.prepared_shards[shard_idx].store(false, Ordering::Release);
                    self.ensure_shard_prepared(shard_idx, shard_dir)?;
                    verify_writable_final_path(final_path)?;
                    create_private_file_io(&tmp_path)
                        .map_err(|err| storage_io(&tmp_path, "create", err))?
                }
                Err(e) => return Err(storage_io(&tmp_path, "create", e)),
            };
            file.write_all(header)
                .and_then(|()| file.write_all(payload))
                .and_then(|()| sync_file_all(&file, shard_dir, "cold_result"))
                .map_err(|e| storage_io(&tmp_path, "write", e))?;
            drop(file);
            verify_plain_dir(&self.root, "cold results root")?;
            verify_plain_dir(shard_dir, "cold result shard directory")?;
            verify_writable_final_path(final_path)?;
            std::fs::rename(&tmp_path, final_path)
                .map_err(|e| storage_io(final_path, "rename", e))?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_res
    }

    /// Writes `result` atomically to disk and verifies no symlink/reparse point is crossed.
    #[cfg(test)]
    pub(crate) fn put(&self, task_id: &TaskId, result: &TaskResult) -> GridResult<()> {
        let (header, payload) = encode_cold_frame(task_id, result)?;
        let shard_idx = usize::from(task_id.0.as_bytes()[0]);
        let final_path = self.path_for(task_id);
        let shard_dir = final_path
            .parent()
            .ok_or_else(|| GridError::Storage("cold result path missing shard dir".into()))?;
        self.ensure_shard_prepared(shard_idx, shard_dir)?;
        if existing_matches(&final_path, &header, &payload) {
            return Ok(());
        }
        self.write_staged_no_dir_sync(
            task_id,
            shard_idx,
            shard_dir,
            &final_path,
            &header,
            &payload,
        )?;
        sync_dir(shard_dir, "cold_result_dir")?;
        Ok(())
    }

    /// Writes (or reuses identical existing files for) a batch of cold results, returning all
    /// `(task_id, summary)` entries durably present on disk.
    pub(crate) fn put_batch(
        &self,
        batch: Vec<(TaskId, TaskResult, ColdResultSummary)>,
    ) -> Vec<(TaskId, ColdResultSummary)> {
        if batch.is_empty() {
            return Vec::new();
        }

        struct BatchWriteResult {
            tid: TaskId,
            summary: ColdResultSummary,
            touched_shard: Option<(usize, PathBuf)>,
        }

        let process_one = |tid: TaskId,
                           res: TaskResult,
                           summary: ColdResultSummary|
         -> Option<BatchWriteResult> {
            let (header, payload) = match encode_cold_frame(&tid, &res) {
                Ok(frame) => frame,
                Err(err) => {
                    tracing::warn!(
                        task_id = %tid.0,
                        error = %err,
                        "Failed to encode cold terminal result"
                    );
                    return None;
                }
            };
            let shard_idx = usize::from(tid.0.as_bytes()[0]);
            let final_path = self.path_for(&tid);
            let Some(shard_dir) = final_path.parent().map(Path::to_path_buf) else {
                tracing::warn!(task_id = %tid.0, "Cold result path missing shard dir");
                return None;
            };
            if let Err(err) = self.ensure_shard_prepared(shard_idx, &shard_dir) {
                tracing::warn!(
                    task_id = %tid.0,
                    error = %err,
                    "Failed to prepare cold result shard directory"
                );
                return None;
            }
            if existing_matches(&final_path, &header, &payload) {
                return Some(BatchWriteResult {
                    tid,
                    summary,
                    touched_shard: None,
                });
            }
            match self.write_staged_no_dir_sync(
                &tid,
                shard_idx,
                &shard_dir,
                &final_path,
                &header,
                &payload,
            ) {
                Ok(()) => Some(BatchWriteResult {
                    tid,
                    summary,
                    touched_shard: Some((shard_idx, shard_dir)),
                }),
                Err(err) => {
                    tracing::warn!(
                        task_id = %tid.0,
                        error = %err,
                        "Failed to spill cold terminal result to disk"
                    );
                    None
                }
            }
        };

        let mut results: Vec<BatchWriteResult> = Vec::with_capacity(batch.len());
        if batch.len() < PUT_BATCH_PARALLEL_THRESHOLD {
            for (tid, res, summary) in batch {
                if let Some(done) = process_one(tid, res, summary) {
                    results.push(done);
                }
            }
        } else {
            let workers = batch.len().min(PUT_BATCH_MAX_WORKERS);
            let iter = Mutex::new(batch.into_iter());
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for _ in 0..workers {
                    handles.push(scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let next = {
                                let mut guard = iter.lock().unwrap_or_else(|e| e.into_inner());
                                guard.next()
                            };
                            let Some((tid, res, summary)) = next else {
                                break;
                            };
                            if let Some(done) = process_one(tid, res, summary) {
                                local.push(done);
                            }
                        }
                        local
                    }));
                }
                for h in handles {
                    if let Ok(local) = h.join() {
                        results.extend(local);
                    }
                }
            });
        }

        let mut shard_dirs: Vec<Option<PathBuf>> = vec![None; 256];
        for item in &results {
            if let Some((shard_idx, shard_dir)) = &item.touched_shard {
                if shard_dirs[*shard_idx].is_none() {
                    shard_dirs[*shard_idx] = Some(shard_dir.clone());
                }
            }
        }
        let mut shard_ok = [true; 256];
        for (shard_idx, maybe_dir) in shard_dirs.into_iter().enumerate() {
            if let Some(shard_dir) = maybe_dir {
                if let Err(err) = sync_dir(&shard_dir, "cold_result_dir") {
                    tracing::warn!(
                        shard = %format!("{shard_idx:02x}"),
                        error = %err,
                        "Failed to sync cold result shard directory"
                    );
                    shard_ok[shard_idx] = false;
                }
            }
        }

        let mut ok = Vec::with_capacity(results.len());
        for item in results {
            let synced = item
                .touched_shard
                .is_none_or(|(shard_idx, _)| shard_ok[shard_idx]);
            if synced {
                ok.push((item.tid, item.summary));
            }
        }
        ok
    }

    /// Reads and checksum-verifies the cold [`TaskResult`] for `task_id`.
    /// Returns `Ok(None)` when no cold file exists for `task_id`.
    pub(crate) fn get(&self, task_id: &TaskId) -> GridResult<Option<TaskResult>> {
        verify_plain_dir(&self.root, "cold results root")?;
        let path = self.path_for(task_id);
        let shard_dir = path
            .parent()
            .ok_or_else(|| GridError::Storage("cold result path missing shard dir".into()))?;
        match std::fs::symlink_metadata(shard_dir) {
            Ok(meta) => {
                if is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(non_plain_dir_error(
                        shard_dir,
                        "cold result shard directory",
                        &meta,
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(storage_io(shard_dir, "inspect", e)),
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(storage_io(&path, "inspect", e)),
        };
        if is_link_or_reparse(&meta) {
            return Err(GridError::Storage(format!(
                "cold result {} is a symbolic link; refusing to read",
                path.display()
            )));
        }
        if !meta.is_file() {
            return Err(GridError::Storage(format!(
                "cold result {} is not a regular file; refusing to read",
                path.display()
            )));
        }
        if meta.len() > MAX_COLD_FILE_BYTES {
            return Err(GridError::Storage(format!(
                "cold result {} ({} bytes) exceeds maximum size of {} bytes",
                path.display(),
                meta.len(),
                MAX_COLD_FILE_BYTES
            )));
        }
        let file = open_regular_nofollow(&path).map_err(|e| storage_io(&path, "open", e))?;
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        file.take(MAX_COLD_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| storage_io(&path, "read", e))?;
        if (bytes.len() as u64) > MAX_COLD_FILE_BYTES {
            return Err(GridError::Storage(format!(
                "cold result {} exceeds maximum size of {} bytes",
                path.display(),
                MAX_COLD_FILE_BYTES
            )));
        }
        let decoded = decode_cold_result_bytes(&bytes, &path)?;
        Ok(Some(decoded))
    }

    pub(crate) fn contains(&self, task_id: &TaskId) -> bool {
        if !is_plain_shard_dir(&self.root) {
            return false;
        }
        let path = self.path_for(task_id);
        if !path.parent().is_some_and(is_plain_shard_dir) {
            return false;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta.is_file() && !is_link_or_reparse(&meta),
            Err(_) => false,
        }
    }

    pub(crate) fn remove(&self, task_id: &TaskId) {
        if !is_plain_shard_dir(&self.root) {
            return;
        }
        let path = self.path_for(task_id);
        if !path.parent().is_some_and(is_plain_shard_dir) {
            return;
        }
        let _ = std::fs::remove_file(path);
    }

    #[cfg(test)]
    pub(crate) fn temp_write_count(&self) -> u64 {
        self.temp_seq.load(Ordering::Relaxed)
    }

    /// Removes any `.bin` files on disk whose `TaskId` is not in `live_ids`.
    pub(crate) fn retain_only(&self, live_ids: &HashSet<TaskId>) {
        if !is_plain_shard_dir(&self.root) {
            return;
        }
        let Ok(shards) = std::fs::read_dir(&self.root) else {
            return;
        };
        for shard_entry in shards.flatten() {
            let shard_path = shard_entry.path();
            if !is_plain_shard_dir(&shard_path) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&shard_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let path = file_entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.contains(".tmp.") {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                let Some(stem) = name.strip_suffix(".bin") else {
                    continue;
                };
                match Uuid::parse_str(stem) {
                    Ok(uuid) if live_ids.contains(&TaskId(uuid)) => {}
                    Ok(_) => {
                        let _ = std::fs::remove_file(&path);
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

fn cleanup_leftover_temps(root: &Path) {
    if !is_plain_shard_dir(root) {
        return;
    }
    let Ok(shards) = std::fs::read_dir(root) else {
        return;
    };
    for shard_entry in shards.flatten() {
        let shard_path = shard_entry.path();
        if !is_plain_shard_dir(&shard_path) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&shard_path) else {
            continue;
        };
        for file_entry in files.flatten() {
            if let Some(name) = file_entry.file_name().to_str() {
                if name.contains(".tmp.") {
                    let _ = std::fs::remove_file(file_entry.path());
                }
            }
        }
    }
}

fn encode_cold_frame(
    task_id: &TaskId,
    result: &TaskResult,
) -> GridResult<([u8; HEADER_LEN], Vec<u8>)> {
    let payload = bincode::serialize(result).map_err(|e| {
        GridError::Storage(format!(
            "failed to encode cold result for task {task_id}: {e}"
        ))
    })?;
    if payload.len() > MAX_COLD_PAYLOAD_BYTES {
        return Err(GridError::Storage(format!(
            "cold result for task {task_id} is {} bytes (limit {MAX_COLD_PAYLOAD_BYTES})",
            payload.len()
        )));
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| {
        GridError::Storage(format!(
            "cold result for task {task_id} exceeds u32 frame limit"
        ))
    })?;
    let mut header = [0u8; HEADER_LEN];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&len_u32.to_le_bytes());
    header[16..48].copy_from_slice(blake3::hash(&payload).as_bytes());
    Ok((header, payload))
}

fn existing_matches(path: &Path, header: &[u8; HEADER_LEN], payload: &[u8]) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || is_link_or_reparse(&meta) {
        return false;
    }
    let expected_len = HEADER_LEN.saturating_add(payload.len());
    if meta.len() != expected_len as u64 {
        return false;
    }
    let Ok(file) = open_regular_nofollow(path) else {
        return false;
    };
    let mut buf = Vec::with_capacity(expected_len);
    if file
        .take((expected_len as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() != expected_len
    {
        return false;
    }
    buf[..HEADER_LEN] == *header && buf[HEADER_LEN..] == *payload
}

fn open_regular_nofollow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || is_link_or_reparse(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

fn non_plain_dir_error(path: &Path, label: &str, meta: &std::fs::Metadata) -> GridError {
    if is_link_or_reparse(meta) {
        GridError::Storage(format!(
            "{label} {} is a symbolic link or reparse point; refusing to use it",
            path.display()
        ))
    } else {
        GridError::Storage(format!(
            "{label} {} is not a directory; refusing to use it",
            path.display()
        ))
    }
}

fn verify_plain_dir(path: &Path, label: &str) -> GridResult<()> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| storage_io(path, "inspect", e))?;
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return Err(non_plain_dir_error(path, label, &meta));
    }
    Ok(())
}

fn verify_writable_final_path(path: &Path) -> GridResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) {
                return Err(GridError::Storage(format!(
                    "cold result {} is a symbolic link or reparse point; refusing to overwrite",
                    path.display()
                )));
            }
            if !meta.is_file() {
                return Err(GridError::Storage(format!(
                    "cold result {} is not a regular file; refusing to overwrite",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(storage_io(path, "inspect", e)),
    }
}

fn is_plain_shard_dir(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() && !is_link_or_reparse(&meta),
        Err(_) => false,
    }
}

fn create_private_file_io(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

fn decode_cold_result_bytes(bytes: &[u8], path: &Path) -> GridResult<TaskResult> {
    if bytes.len() < HEADER_LEN || &bytes[..8] != MAGIC {
        return Err(GridError::Storage(format!(
            "cold result {} has bad magic header",
            path.display()
        )));
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != FORMAT_VERSION {
        return Err(GridError::Storage(format!(
            "cold result {} has unsupported version {version}",
            path.display()
        )));
    }
    let payload_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    if payload_len > MAX_COLD_PAYLOAD_BYTES || bytes.len() != HEADER_LEN + payload_len {
        return Err(GridError::Storage(format!(
            "cold result {} has truncated or mismatched length",
            path.display()
        )));
    }
    let expected_hash = &bytes[16..48];
    let payload = &bytes[HEADER_LEN..];
    let actual_hash = blake3::hash(payload);
    if actual_hash.as_bytes() != expected_hash {
        return Err(GridError::Storage(format!(
            "cold result {} failed BLAKE3 checksum verification",
            path.display()
        )));
    }
    TaskResult::from_bincode_bytes(payload).map_err(|e| {
        GridError::Storage(format!(
            "cold result {} failed to decode bincode payload: {e}",
            path.display()
        ))
    })
}

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    use super::*;

    /// Decodes a raw `OXCR` cold spill buffer in memory without touching disk.
    pub fn decode_raw(bytes: &[u8]) -> Result<(), String> {
        decode_cold_result_bytes(bytes, Path::new("<fuzz-cold>"))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Wraps `payload` in a valid `OXCR` header + BLAKE3 digest and runs `decode_cold_result_bytes`
    /// so libFuzzer exercises `TaskResult::from_bincode_bytes` directly.
    pub fn decode_with_valid_header(payload: &[u8]) -> Result<(), String> {
        if payload.len() > MAX_COLD_PAYLOAD_BYTES {
            return Err("payload too large".into());
        }
        let mut buf = Vec::with_capacity(HEADER_LEN + payload.len());
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(blake3::hash(payload).as_bytes());
        buf.extend_from_slice(payload);
        decode_raw(&buf)
    }

    /// Encodes a `TaskResult` as `(bincode_payload, full_oxcr_file)` for fuzz seed generation.
    pub fn encode_seed_pair(result: &TaskResult) -> (Vec<u8>, Vec<u8>) {
        let payload = bincode::serialize(result).expect("TaskResult bincode serialize");
        let mut framed = Vec::with_capacity(HEADER_LEN + payload.len());
        framed.extend_from_slice(MAGIC);
        framed.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        framed.extend_from_slice(blake3::hash(&payload).as_bytes());
        framed.extend_from_slice(&payload);
        (payload, framed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::task::{Bytes, OutputArtifact};

    #[test]
    fn put_get_remove_and_retain_only_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();

        let id1 = TaskId::new();
        let id2 = TaskId::new();
        let mut r1 = TaskResult::success(Uuid::new_v4(), id1, b"hello cold".to_vec(), 42, false);
        r1.stderr = Bytes::from_static(b"warn");
        r1.artifacts = vec![OutputArtifact::new("out.txt", vec![1, 2, 3, 4])];
        let r2 = TaskResult::success(Uuid::new_v4(), id2, b"keep".to_vec(), 7, true);

        store.put(&id1, &r1).unwrap();
        store.put(&id2, &r2).unwrap();
        assert!(store.contains(&id1));
        assert!(store.contains(&id2));
        assert_eq!(store.get(&id1).unwrap().as_ref(), Some(&r1));
        assert_eq!(store.get(&id2).unwrap().as_ref(), Some(&r2));

        let mut live = HashSet::new();
        live.insert(id2);
        store.retain_only(&live);
        assert!(!store.contains(&id1));
        assert!(store.contains(&id2));
        assert!(store.get(&id1).unwrap().is_none());

        store.remove(&id2);
        assert!(!store.contains(&id2));
    }

    #[test]
    fn corrupt_checksum_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();
        let id = TaskId::new();
        let res = TaskResult::success(Uuid::new_v4(), id, b"integrity".to_vec(), 5, false);
        store.put(&id, &res).unwrap();

        let path = store.path_for(&id);
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();

        let err = store.get(&id).unwrap_err();
        assert!(err.to_string().contains("BLAKE3"), "unexpected err: {err}");
    }

    #[test]
    fn put_batch_writes_and_reuses_identical_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();

        let mut items = Vec::new();
        let wid = Uuid::new_v4();
        for i in 0..12 {
            let tid = TaskId::new();
            let res =
                TaskResult::success(wid, tid, format!("batch-{i}").into_bytes(), i as u64, false);
            let summary = ColdResultSummary::from_result(&res, res.stdout.0.len());
            items.push((tid, res, summary));
        }

        let done1 = store.put_batch(items.clone());
        assert_eq!(done1.len(), 12);
        assert_eq!(store.temp_seq.load(Ordering::Relaxed), 12);
        for (tid, res, _) in &items {
            assert_eq!(store.get(tid).unwrap().as_ref(), Some(res));
        }

        let done2 = store.put_batch(items.clone());
        assert_eq!(done2.len(), 12);
        assert_eq!(
            store.temp_seq.load(Ordering::Relaxed),
            12,
            "identical existing cold files must be reused without temp writes"
        );

        let corrupted_path = store.path_for(&items[0].0);
        let mut bytes = std::fs::read(&corrupted_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xAA;
        std::fs::write(&corrupted_path, &bytes).unwrap();

        let done3 = store.put_batch(items.clone());
        assert_eq!(done3.len(), 12);
        assert_eq!(
            store.temp_seq.load(Ordering::Relaxed),
            13,
            "only the corrupted file should be rewritten"
        );
        assert_eq!(store.get(&items[0].0).unwrap().as_ref(), Some(&items[0].1));
    }

    #[test]
    fn get_rejects_oversized_and_non_regular_cold_entries_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();

        // 1. Directory occupying a cold result path must be rejected before File::open/read.
        let dir_id = TaskId::new();
        let dir_path = store.path_for(&dir_id);
        std::fs::create_dir_all(&dir_path).unwrap();
        let err = store.get(&dir_id).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "expected non-regular rejection, got: {err}"
        );

        // 2. Sparse oversized file (> HEADER_LEN + MAX_COLD_PAYLOAD_BYTES) must be rejected
        //    from metadata before reading into RAM.
        let big_id = TaskId::new();
        let big_path = store.path_for(&big_id);
        std::fs::create_dir_all(big_path.parent().unwrap()).unwrap();
        let f = File::create(&big_path).unwrap();
        f.set_len((HEADER_LEN + MAX_COLD_PAYLOAD_BYTES + 4096) as u64)
            .unwrap();
        drop(f);
        let err = store.get(&big_id).unwrap_err();
        assert!(
            err.to_string().contains("exceeds maximum size"),
            "expected oversized rejection before read, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn retain_only_and_open_skip_symlink_shard_directories() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim_id = TaskId::new();
        let victim_bin = outside.path().join(format!("{}.bin", victim_id.0));
        let victim_tmp = outside.path().join(format!("{}.tmp.0", victim_id.0));
        std::fs::write(&victim_bin, b"keep-bin").unwrap();
        std::fs::write(&victim_tmp, b"keep-tmp").unwrap();

        let cold_root = dir.path().join(COLD_RESULTS_DIR);
        std::fs::create_dir_all(&cold_root).unwrap();
        std::os::unix::fs::symlink(outside.path(), cold_root.join("aa")).unwrap();

        let store = ColdResultStore::open(dir.path()).unwrap();
        store.retain_only(&HashSet::new());

        assert!(
            victim_bin.exists(),
            "retain_only must not follow symlink shard dir"
        );
        assert!(
            victim_tmp.exists(),
            "cleanup_leftover_temps must not follow symlink shard dir"
        );
    }

    #[test]
    fn task_result_bytes_and_summary_account_for_all_fields() {
        let tid = TaskId::new();
        let mut r = TaskResult::success(Uuid::new_v4(), tid, b"12345".to_vec(), 99, true);
        r.stderr = Bytes::from_static(b"err");
        r.error = Some("boom".into());
        r.device_name = Some("gpu0".into());
        r.asset_bytes = Some(Bytes::from(vec![0u8; 10]));
        r.artifacts = vec![OutputArtifact::new("a.bin", vec![1, 2, 3])];
        let bid = BlobId::of(b"output-blob");
        r.outputs = vec![rusty_grid_core::blob::BlobFile {
            path: "out/file.dat".into(),
            id: bid,
            size: 11,
            executable: false,
        }];

        let expected = 5 + 3 + 4 + 4 + 10 + (5 + 3) + ("out/file.dat".len() + 48);
        assert_eq!(task_result_bytes(&r), expected);

        let summary = ColdResultSummary::from_result(&r, expected);
        assert_eq!(summary.execution_time_ms, 99);
        assert_eq!(summary.exit_code, r.exit_code);
        assert_eq!(summary.result_bytes, expected);
        assert_eq!(summary.error.as_deref(), Some("boom"));
        assert_eq!(summary.output_blob_ids, vec![bid]);
    }

    #[test]
    fn get_rejects_short_bad_magic_bad_version_bad_length_and_bad_bincode() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();
        let id = TaskId::new();
        let res = TaskResult::success(Uuid::new_v4(), id, b"ok".to_vec(), 1, false);
        store.put(&id, &res).unwrap();
        let path = store.path_for(&id);

        // 1. Shorter than HEADER_LEN -> bad magic header.
        std::fs::write(&path, b"SHORT").unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("magic"));

        // 2. Wrong magic -> bad magic header.
        let mut bad_magic = vec![0u8; HEADER_LEN + 4];
        bad_magic[..8].copy_from_slice(b"BADMAGIC");
        std::fs::write(&path, &bad_magic).unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("magic"));

        // 3. Unsupported version -> unsupported version.
        let mut bad_ver = vec![0u8; HEADER_LEN + 4];
        bad_ver[..8].copy_from_slice(MAGIC);
        bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, &bad_ver).unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("version"));

        // 4. Declared payload_len mismatch -> truncated or mismatched length.
        let mut bad_len = vec![0u8; HEADER_LEN + 4];
        bad_len[..8].copy_from_slice(MAGIC);
        bad_len[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bad_len[12..16].copy_from_slice(&100u32.to_le_bytes());
        std::fs::write(&path, &bad_len).unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("length"));

        // 5. Valid header + valid BLAKE3 over invalid bincode payload -> decode error.
        let garbage = b"\xff\xff\xff\xff";
        let mut bad_bincode = vec![0u8; HEADER_LEN + garbage.len()];
        bad_bincode[..8].copy_from_slice(MAGIC);
        bad_bincode[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bad_bincode[12..16].copy_from_slice(&(garbage.len() as u32).to_le_bytes());
        bad_bincode[16..48].copy_from_slice(blake3::hash(garbage).as_bytes());
        bad_bincode[HEADER_LEN..].copy_from_slice(garbage);
        std::fs::write(&path, &bad_bincode).unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("bincode"));
    }

    #[test]
    fn open_and_retain_only_clean_leftover_temps_and_small_put_batch_recovers_missing_shard() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();

        // Empty batch returns empty immediately.
        assert!(store.put_batch(Vec::new()).is_empty());

        // Small sequential batch (< PUT_BATCH_PARALLEL_THRESHOLD).
        let id1 = TaskId::new();
        let id2 = TaskId::new();
        let r1 = TaskResult::success(Uuid::new_v4(), id1, b"small-1".to_vec(), 3, false);
        let r2 = TaskResult::success(Uuid::new_v4(), id2, b"small-2".to_vec(), 4, false);
        let s1 = ColdResultSummary::from_result(&r1, task_result_bytes(&r1));
        let s2 = ColdResultSummary::from_result(&r2, task_result_bytes(&r2));
        let done = store.put_batch(vec![(id1, r1.clone(), s1), (id2, r2.clone(), s2)]);
        assert_eq!(done.len(), 2);
        let writes_after_batch = store.temp_write_count();

        // Idempotent put skips temp write completely.
        store.put(&id1, &r1).unwrap();
        assert_eq!(store.temp_write_count(), writes_after_batch);

        // Drop a leftover .tmp.* file and non-UUID file inside id1's shard dir, then re-open.
        let shard_dir = store.path_for(&id1).parent().unwrap().to_path_buf();
        let stale_tmp = shard_dir.join(format!("{}.tmp.999", id1.0));
        let unrelated = shard_dir.join("notes.txt");
        std::fs::write(&stale_tmp, b"partial").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        let reopened = ColdResultStore::open(dir.path()).unwrap();
        assert!(!stale_tmp.exists(), "open must sweep leftover .tmp.* files");
        assert!(unrelated.exists(), "open must preserve unrelated files");
        assert_eq!(reopened.get(&id1).unwrap().as_ref(), Some(&r1));

        // retain_only also sweeps new .tmp.* files and removes evicted UUID .bin files only.
        let stale_tmp2 = shard_dir.join(format!("{}.tmp.1000", id2.0));
        std::fs::write(&stale_tmp2, b"partial2").unwrap();
        let mut live = HashSet::new();
        live.insert(id1);
        reopened.retain_only(&live);
        assert!(!stale_tmp2.exists());
        assert!(unrelated.exists());
        assert!(reopened.contains(&id1));
        assert!(!reopened.contains(&id2));

        // Removing a previously prepared shard dir triggers NotFound recovery in write_staged_no_dir_sync.
        let id3 = TaskId(Uuid::from_bytes({
            let mut b = *id1.0.as_bytes();
            b[15] ^= 0x01; // same shard byte [0], distinct task id
            b
        }));
        let r3 = TaskResult::success(Uuid::new_v4(), id3, b"recovered".to_vec(), 9, false);
        std::fs::remove_dir_all(&shard_dir).unwrap();
        reopened.put(&id3, &r3).unwrap();
        assert_eq!(reopened.get(&id3).unwrap().as_ref(), Some(&r3));
    }

    #[test]
    fn put_batch_skips_blocked_shard_and_preserves_siblings_and_non_uuid_bins() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();

        let blocked_id = TaskId(Uuid::from_bytes([0xaa; 16]));
        let good_id = TaskId(Uuid::from_bytes([0xbb; 16]));
        // Occupy shard directory "aa" with a regular file so prepare_dir fails for blocked_id.
        let blocked_shard = dir.path().join(COLD_RESULTS_DIR).join("aa");
        std::fs::write(&blocked_shard, b"not-a-directory").unwrap();

        let wid = Uuid::new_v4();
        let r_bad = TaskResult::success(wid, blocked_id, b"blocked".to_vec(), 1, false);
        let r_good = TaskResult::success(wid, good_id, b"ok".to_vec(), 2, false);
        let s_bad = ColdResultSummary::from_result(&r_bad, task_result_bytes(&r_bad));
        let s_good = ColdResultSummary::from_result(&r_good, task_result_bytes(&r_good));

        let done = store.put_batch(vec![
            (blocked_id, r_bad, s_bad),
            (good_id, r_good.clone(), s_good),
        ]);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].0, good_id);
        assert!(!store.contains(&blocked_id));
        assert_eq!(store.get(&good_id).unwrap().as_ref(), Some(&r_good));

        // Directory at a .bin path must report contains() == false.
        let dir_entry_id = TaskId(Uuid::from_bytes([0xcc; 16]));
        std::fs::create_dir_all(store.path_for(&dir_entry_id)).unwrap();
        assert!(!store.contains(&dir_entry_id));

        // Non-UUID .bin files inside a shard directory are untouched by retain_only.
        let good_shard = store.path_for(&good_id).parent().unwrap().to_path_buf();
        let non_uuid_bin = good_shard.join("not-a-uuid.bin");
        std::fs::write(&non_uuid_bin, b"keep").unwrap();
        store.retain_only(&HashSet::new());
        assert!(!store.contains(&good_id));
        assert!(non_uuid_bin.exists());
    }

    #[test]
    fn bug118_put_refuses_non_regular_target_before_staging_temp() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();
        let id = TaskId(Uuid::from_bytes([0x11; 16]));
        let res = TaskResult::success(Uuid::new_v4(), id, b"payload".to_vec(), 5, false);

        // Pre-occupy final_path with a directory so put must refuse before allocating a temp file.
        std::fs::create_dir_all(store.path_for(&id)).unwrap();
        let err = store.put(&id, &res).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "expected non-regular target refusal, got: {err}"
        );
        assert_eq!(
            store.temp_write_count(),
            0,
            "put must refuse non-regular final_path before staging a temp file"
        );
    }

    #[test]
    fn bug118_put_get_contains_refuse_replaced_non_dir_shard_after_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();
        let id1 = TaskId(Uuid::from_bytes([0x22; 16]));
        let id2 = TaskId(Uuid::from_bytes({
            let mut b = [0x22; 16];
            b[15] = 0x23;
            b
        }));
        let wid = Uuid::new_v4();
        let r1 = TaskResult::success(wid, id1, b"first".to_vec(), 1, false);
        let r2 = TaskResult::success(wid, id2, b"second".to_vec(), 2, false);

        // Prepare shard 0x22 so prepared_shards[0x22] becomes true.
        store.put(&id1, &r1).unwrap();
        assert_eq!(store.temp_write_count(), 1);
        let shard_dir = store.path_for(&id1).parent().unwrap().to_path_buf();

        // Replace the prepared shard directory with a regular file.
        std::fs::remove_dir_all(&shard_dir).unwrap();
        std::fs::write(&shard_dir, b"not-a-directory").unwrap();

        assert!(!store.contains(&id1));
        let get_err = store.get(&id1).unwrap_err();
        assert!(
            get_err.to_string().contains("not a directory"),
            "expected non-directory shard error on get, got: {get_err}"
        );
        let put_err = store.put(&id2, &r2).unwrap_err();
        assert!(
            put_err.to_string().contains("not a directory"),
            "expected non-directory shard error on put, got: {put_err}"
        );
        assert_eq!(
            store.temp_write_count(),
            1,
            "put must refuse blocked shard before allocating a temp file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bug118_unix_open_regular_nofollow_refuses_fifo_without_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();
        let id = TaskId(Uuid::from_bytes([0x33; 16]));
        let fifo_path = store.path_for(&id);
        std::fs::create_dir_all(fifo_path.parent().unwrap()).unwrap();

        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status:?}");

        let (tx, rx) = mpsc::channel();
        let path_clone = fifo_path.clone();
        std::thread::spawn(move || {
            let _ = tx.send(open_regular_nofollow(&path_clone).is_err());
        });
        let returned_err = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("open_regular_nofollow blocked on FIFO instead of failing closed");
        assert!(returned_err, "open_regular_nofollow must reject a FIFO");

        assert!(!store.contains(&id));
        assert!(store.get(&id).is_err());
        let res = TaskResult::success(Uuid::new_v4(), id, b"no-fifo".to_vec(), 1, false);
        assert!(store.put(&id, &res).is_err());
        assert_eq!(store.temp_write_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn bug118_unix_symlink_shard_dir_refused_after_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();

        let id1 = TaskId(Uuid::from_bytes([0x44; 16]));
        let id2 = TaskId(Uuid::from_bytes({
            let mut b = [0x44; 16];
            b[15] = 0x45;
            b
        }));
        let wid = Uuid::new_v4();
        let r1 = TaskResult::success(wid, id1, b"seed".to_vec(), 1, false);
        let r2 = TaskResult::success(wid, id2, b"escaped".to_vec(), 2, false);

        // Prepare shard 0x44, then copy valid encoded file to outside dir and swap shard to symlink.
        store.put(&id1, &r1).unwrap();
        let shard_dir = store.path_for(&id1).parent().unwrap().to_path_buf();
        let outside_victim = outside.path().join(format!("{}.bin", id1.0));
        std::fs::copy(store.path_for(&id1), &outside_victim).unwrap();
        std::fs::remove_dir_all(&shard_dir).unwrap();
        std::os::unix::fs::symlink(outside.path(), &shard_dir).unwrap();

        assert!(!store.contains(&id1));
        assert!(store.get(&id1).is_err());
        assert!(store.put(&id2, &r2).is_err());
        assert!(
            !outside.path().join(format!("{}.bin", id2.0)).exists(),
            "put must not write through a symlinked shard directory"
        );
        store.remove(&id1);
        assert!(
            outside_victim.exists(),
            "remove must not delete outside files through a symlinked shard directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bug118_unix_put_refuses_symlink_final_path() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();
        let id = TaskId(Uuid::from_bytes([0x55; 16]));
        let final_path = store.path_for(&id);
        std::fs::create_dir_all(final_path.parent().unwrap()).unwrap();

        let victim = outside.path().join("victim.bin");
        std::fs::write(&victim, b"keep-me").unwrap();
        std::os::unix::fs::symlink(&victim, &final_path).unwrap();

        let res = TaskResult::success(Uuid::new_v4(), id, b"overwrite".to_vec(), 1, false);
        let err = store.put(&id, &res).unwrap_err();
        assert!(
            err.to_string().contains("symbolic link"),
            "expected symlink refusal, got: {err}"
        );
        assert_eq!(store.temp_write_count(), 0);
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep-me");
    }

    #[cfg(windows)]
    #[test]
    fn bug118_windows_junction_shard_dir_refused_after_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();

        let id1 = TaskId(Uuid::from_bytes([0x66; 16]));
        let id2 = TaskId(Uuid::from_bytes({
            let mut b = [0x66; 16];
            b[15] = 0x67;
            b
        }));
        let wid = Uuid::new_v4();
        let r1 = TaskResult::success(wid, id1, b"seed".to_vec(), 1, false);
        let r2 = TaskResult::success(wid, id2, b"escaped".to_vec(), 2, false);

        store.put(&id1, &r1).unwrap();
        let shard_dir = store.path_for(&id1).parent().unwrap().to_path_buf();
        let outside_victim = outside.path().join(format!("{}.bin", id1.0));
        std::fs::copy(store.path_for(&id1), &outside_victim).unwrap();
        std::fs::remove_dir_all(&shard_dir).unwrap();

        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&shard_dir)
            .arg(outside.path())
            .status()
            .expect("spawn cmd /C mklink /J");
        assert!(status.success(), "mklink /J failed: {status:?}");

        assert!(!store.contains(&id1));
        assert!(store.get(&id1).is_err());
        assert!(store.put(&id2, &r2).is_err());
        assert!(
            !outside.path().join(format!("{}.bin", id2.0)).exists(),
            "put must not write through an NTFS junction shard directory"
        );
        store.remove(&id1);
        assert!(
            outside_victim.exists(),
            "remove must not delete outside files through an NTFS junction shard directory"
        );
    }

    #[test]
    fn ma3_cold_results_boundary_length_and_symlink_error_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = ColdResultStore::open(dir.path()).unwrap();
        let id = TaskId::new();
        let res = TaskResult::success(Uuid::new_v4(), id, b"seed".to_vec(), 1, false);
        store.put(&id, &res).unwrap();
        let path = store.path_for(&id);

        // 1. Declared payload_len > MAX_COLD_PAYLOAD_BYTES rejected before hashing/decoding.
        let mut over_cap = vec![0u8; HEADER_LEN];
        over_cap[..8].copy_from_slice(MAGIC);
        over_cap[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        over_cap[12..16].copy_from_slice(&((MAX_COLD_PAYLOAD_BYTES + 1) as u32).to_le_bytes());
        std::fs::write(&path, &over_cap).unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("length"));

        // 2. Trailing byte appended after valid header + payload rejected as length mismatch.
        store.put(&id, &res).unwrap();
        let mut with_trailing = std::fs::read(&path).unwrap();
        with_trailing.push(0x00);
        std::fs::write(&path, &with_trailing).unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("length"));

        // 3. Zero-byte payload with valid HEADER_LEN + valid BLAKE3([]) fails in bincode decode.
        let mut empty_payload = vec![0u8; HEADER_LEN];
        empty_payload[..8].copy_from_slice(MAGIC);
        empty_payload[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        empty_payload[12..16].copy_from_slice(&0u32.to_le_bytes());
        empty_payload[16..48].copy_from_slice(blake3::hash(b"").as_bytes());
        std::fs::write(&path, &empty_payload).unwrap();
        assert!(store.get(&id).unwrap_err().to_string().contains("bincode"));

        // 4. Symlinked .bin entry is refused by get() and returns false from contains().
        #[cfg(unix)]
        {
            let real_id = TaskId::new();
            let real_res = TaskResult::success(Uuid::new_v4(), real_id, b"real".to_vec(), 2, false);
            store.put(&real_id, &real_res).unwrap();
            let sym_id = TaskId::new();
            let sym_path = store.path_for(&sym_id);
            std::fs::create_dir_all(sym_path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(store.path_for(&real_id), &sym_path).unwrap();
            assert!(!store.contains(&sym_id));
            let err = store.get(&sym_id).unwrap_err().to_string();
            assert!(
                err.contains("symbolic link"),
                "expected symbolic link refusal, got: {err}"
            );
        }
    }
}
