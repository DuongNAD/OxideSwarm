//! Durable task store: an append-only journal plus a self-describing snapshot (design 0046 D1-D2).
//!
//! `TaskStore` backs `TaskQueue` and `MasterServer` when `master --state-dir`
//! (`RUSTY_GRID_STATE_DIR` / `[master].state_dir`) is configured.
//!
//! # Files under `<state_dir>`
//!
//! * `store.lock`: exclusive advisory lock held for the lifetime of the `TaskStore`.
//! * `journal.bin`: 24-byte header, then frames `[payload_len u32 LE][len_check u32 LE][blake3 32B][payload]`, where
//!   the payload is the bincode form of a [`JournalRecord`].
//! * `snapshot.bin`: 24-byte header, then one frame `[payload_len u64 LE][blake3 32B][payload]`
//!   whose payload is the JSON form of a [`SnapshotImage`] (human-readable serde representations,
//!   so it survives protocol bumps). The length is `u64` and bounded by [`SNAPSHOT_MAX_BYTES`].
//!
//! `len_check` is a bijective mix of `payload_len` ([`len_check`]), so a damaged length is detected
//! without reading the payload. The header is `[magic 8B][store_format_version u32 LE][protocol_version u32 LE][generation u64 LE]`.
//!
//! **A change to the bincode layout of [`JournalRecord`] or of any type it contains (`Task`,
//! `TaskState`, `RetryAttempt`, `CheckpointData`, `TaskResult`) is a change of the journal format:
//! bump [`STORE_FORMAT_VERSION`].** `store_layout_is_frozen` guards this with recorded bytes.
//!
//! # Generations
//!
//! Compaction writes the snapshot with generation `g + 1`, then resets the journal to a header with
//! generation `g + 1`. A journal whose generation is older than the snapshot's is what a crash
//! between those two steps leaves behind; `open` discards its records, because the snapshot
//! already holds them (replaying them would, for example, duplicate retry history).
//!
//! # Durability and ordering
//!
//! [`TaskStore::append_durable`] enqueues the record **synchronously** (so the on-disk order is the
//! order of the calls) and returns a [`DurableAck`] that resolves after a `sync_data()` covering
//! the record. Durable appends arriving within [`GROUP_COMMIT_WINDOW`] (up to [`MAX_GROUP_BATCH`]
//! records) share one `sync_data()`. [`TaskStore::append`] enqueues without waiting for a sync.
//!
//! The intended pattern for a queue guarded by a lock is: enqueue under the lock, drop the lock,
//! then await the ack. Awaiting while holding the lock serializes every commit behind its own
//! `sync_data()` and defeats the group commit.
//!
//! Known limits (documented, not bugs): a lone durable append waits up to the 5 ms window for
//! companions; the command channel to the writer is unbounded; `open` reads whole files into
//! memory; dropping the store joins the writer thread (it drains and syncs first, normally
//! milliseconds), so drop it from a shutdown path or `spawn_blocking`, not from a hot async path.
//!
//! # Compaction contract
//!
//! The store cannot see the queue, so the caller builds the [`SnapshotImage`]. The image must
//! cover exactly the records appended before the `compact` call: build it, enqueue `compact`, and
//! enqueue appends under the same lock.
//!
//! # Torn tails and corruption
//!
//! A frame whose header check is valid but whose payload runs past the end of the file is a torn
//! write: it is truncated, with no scan. A frame whose header check is invalid (bit rot in the
//! length, a zero-filled tail) or whose BLAKE3 does not match is classified by looking for a valid
//! frame after it, probing only offsets whose header check passes (linear in the tail size, with a
//! bounded hashing budget). If one exists the bad frame is in the middle of acknowledged history
//! and `open` refuses; otherwise it is a torn tail and is truncated. A torn payload that happens
//! to contain journal bytes is therefore still a torn tail.
//!
//! The snapshot's `Bytes` fields keep the core JSON representation (a string if UTF-8, otherwise
//! a number array, up to 4x the raw size), hence the 4 GiB snapshot bound. Moving them to base64
//! later is a format change (the current reader takes a JSON string as raw UTF-8): bump
//! [`STORE_FORMAT_VERSION`]. `compact` takes the image by value and encodes it on the writer
//! thread, so the caller only enqueues.

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusty_grid_core::blob::{BlobId, InputSource, TreeManifest, MAX_MANIFEST_BYTES};
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::handover::{
    blocking_snapshot_header, is_blocking_snapshot_header, moved_snapshot_filename, HandoverRole,
    HandoverState,
};
use rusty_grid_core::protocol::{MAX_FRAME_SIZE, PROTOCOL_VERSION_CURRENT};
use rusty_grid_core::task::{CheckpointData, Task, TaskId, TaskResult};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::{error, warn};
use uuid::Uuid;

use crate::queue::{RetryAttempt, TaskState};

/// Magic bytes at the start of `journal.bin`.
pub const JOURNAL_MAGIC: &[u8; 8] = b"OXSWJRN1";
/// Magic bytes at the start of `snapshot.bin`.
pub const SNAPSHOT_MAGIC: &[u8; 8] = b"OXSWSNP1";
/// On-disk layout version written by this module. Version 2 appended `Task::workspace` to the
/// bincode form of `Task` (protocol version 6), version 3 appended `TaskRequirements::vram_mb`
/// (protocol version 9), version 4 appended `Task::extensions` and
/// `TaskRequirements::extensions` (protocol version 10, design 0082), version 5 added trailing
/// `JournalRecord::TaskSubmitterRecorded` plus optional `PersistedTaskEntry::submitter_member_id`
/// (design 0051 `ENROLL-1c` step 2), and version 6 appended `TaskResult::cached` inside
/// `JournalRecord::TaskCompleted` (protocol version 12, design 0100 `CACHE-1`).
pub const STORE_FORMAT_VERSION: u32 = 6;
/// Oldest store format whose uncompacted bincode journal records decode identically under
/// [`STORE_FORMAT_VERSION`] at [`PROTOCOL_VERSION_CURRENT`]. Format 6 appended
/// `TaskResult::cached` inside `JournalRecord::TaskCompleted`, so uncompacted format 1..=5
/// journals are refused (operators compact via clean shutdown before upgrading per
/// `DEPLOYMENT.md` 3.5); format 1..=5 JSON snapshots carry over unchanged with `cached`
/// defaulting to `false`.
const MIN_COMPATIBLE_JOURNAL_FORMAT: u32 = 6;
/// Oldest protocol version whose uncompacted bincode journal records decode identically under
/// [`STORE_FORMAT_VERSION`] (format 6). Protocol 13 (design 0131) adds only new wire enum
/// variants and does not change `Task`, `TaskResult`, or `JournalRecord`, so an uncompacted
/// format-6 journal written by protocol 12 (v0.5.1) opens cleanly and upgrades its 24-byte header
/// to [`PROTOCOL_VERSION_CURRENT`]; protocol 11 and below (as well as future protocol versions
/// above [`PROTOCOL_VERSION_CURRENT`]) remain refused.
const MIN_COMPATIBLE_JOURNAL_PROTOCOL: u32 = 12;
/// Oldest layout version this module still opens. A version 1..=5 journal can only hold records of
/// an older `Task`/`TaskResult` layout and is refused if uncompacted (`parse_journal`); a snapshot
/// is JSON and carries over unchanged, as does a header-only journal of a clean shutdown, so the
/// clean-shutdown upgrade of `DEPLOYMENT.md` 3.5 keeps working.
pub const MIN_STORE_FORMAT_VERSION: u32 = 1;
/// Size of the file header in bytes.
pub const HEADER_LEN: usize = 24;
/// Size of a journal frame header: `payload_len` (4), `len_check` (4) and the BLAKE3 hash (32).
pub const FRAME_HEADER_LEN: usize = 4 + 4 + 32;
/// Size of the snapshot frame header: `payload_len` (8) plus the BLAKE3 hash (32).
pub const SNAPSHOT_FRAME_HEADER_LEN: usize = 8 + 32;
/// Upper bound of the snapshot payload (JSON) in bytes.
pub const SNAPSHOT_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Group commit window: a durable append waits at most this long for companions.
pub const GROUP_COMMIT_WINDOW: Duration = Duration::from_millis(5);
/// A group commit never batches more than this many records.
pub const MAX_GROUP_BATCH: usize = 256;
/// Journal size above which [`TaskStore::needs_compaction`] turns true.
pub const DEFAULT_COMPACT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Journal record count above which [`TaskStore::needs_compaction`] turns true.
pub const DEFAULT_COMPACT_MAX_RECORDS: u64 = 10_000;

const LOCK_FILE: &str = "store.lock";
const JOURNAL_FILE: &str = "journal.bin";
const SNAPSHOT_FILE: &str = "snapshot.bin";
const SNAPSHOT_TMP_FILE: &str = "snapshot.bin.tmp";

/// One persisted event in `journal.bin` (design 0046 D2.2).
// The shape is fixed by the design; records are short-lived values, not stored in bulk.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JournalRecord {
    TaskSubmitted {
        task: Box<Task>,
        priority: u32,
        sequence: u64,
        submitted_at_utc: u64,
    },
    TaskDispatched {
        task_id: TaskId,
        worker_id: Uuid,
        timestamp_utc: u64,
    },
    TaskRunning {
        task_id: TaskId,
        worker_id: Uuid,
        timestamp_utc: u64,
    },
    CheckpointRecorded {
        task_id: TaskId,
        checkpoint: CheckpointData,
    },
    TaskRequeued {
        task_id: TaskId,
        /// `Queued` or `Retrying`.
        state: TaskState,
        retry_count: u32,
        failover_count: u32,
        evacuation_count: u32,
        rejection_count: u32,
        avoid_workers: Vec<Uuid>,
        retry_attempt: Option<RetryAttempt>,
        retry_delay_ms: Option<u64>,
    },
    TaskAdopted {
        task_id: TaskId,
        worker_id: Uuid,
        timestamp_utc: u64,
    },
    TaskTerminal {
        task_id: TaskId,
        /// `Completed`, `Failed` or `Cancelled`.
        state: TaskState,
        assigned_worker_id: Option<Uuid>,
        retry_count: u32,
        failover_count: u32,
        evacuation_count: u32,
        rejection_count: u32,
        retry_attempt: Option<RetryAttempt>,
        result: Option<TaskResult>,
        error_message: Option<String>,
        timestamp_utc: u64,
    },
    TaskEvicted {
        task_id: TaskId,
    },
    /// Records the enrolled OXS-AUTH v3 member ID that submitted `task_id` (`ENROLL-1c` step 2,
    /// design 0051 D5). Appended right after `TaskSubmitted` in the same durable group commit.
    TaskSubmitterRecorded {
        task_id: TaskId,
        member_id: String,
    },
}

/// One task as stored in a snapshot. Counters and optional fields default so that a snapshot
/// written by an older binary still loads after a field is added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedTaskEntry {
    pub task: Task,
    pub priority: u32,
    pub sequence: u64,
    pub state: TaskState,
    #[serde(default)]
    pub assigned_worker_id: Option<Uuid>,
    #[serde(default)]
    pub submitted_at_utc: u64,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub failover_count: u32,
    #[serde(default)]
    pub evacuation_count: u32,
    #[serde(default)]
    pub rejection_count: u32,
    #[serde(default)]
    pub avoid_workers: Vec<Uuid>,
    #[serde(default)]
    pub adoptable_by_worker: Option<Uuid>,
    #[serde(default)]
    pub fail_if_not_adopted: bool,
    #[serde(default)]
    pub retry_history: Vec<RetryAttempt>,
    #[serde(default)]
    pub result: Option<TaskResult>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_result: Option<crate::cold_results::ColdResultSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitter_member_id: Option<String>,
}

/// Point-in-time image of the queue written by compaction.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SnapshotImage {
    /// Next queue sequence number to hand out.
    pub next_sequence: u64,
    /// All non-evicted tasks.
    #[serde(default)]
    pub tasks: Vec<PersistedTaskEntry>,
    /// Terminal tasks, oldest first (eviction order).
    #[serde(default)]
    pub terminal_order: Vec<TaskId>,
}

/// Everything `TaskStore::open` read back from disk.
#[derive(Debug, Default)]
pub struct Recovered {
    /// The latest snapshot, if one exists.
    pub snapshot: Option<SnapshotImage>,
    /// Journal records written after that snapshot, in append order.
    pub records: Vec<JournalRecord>,
    /// True if a torn final journal frame was cut off.
    pub truncated_tail: bool,
    /// True if a journal older than the snapshot (crash during compaction) was discarded.
    pub stale_journal_discarded: bool,
}

/// Tuning knobs; [`StoreOptions::default`] gives the design values.
#[derive(Debug, Clone)]
pub struct StoreOptions {
    pub compact_max_bytes: u64,
    pub compact_max_records: u64,
    pub group_commit_window: Duration,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            compact_max_bytes: DEFAULT_COMPACT_MAX_BYTES,
            compact_max_records: DEFAULT_COMPACT_MAX_RECORDS,
            group_commit_window: GROUP_COMMIT_WINDOW,
        }
    }
}

type Ack = oneshot::Sender<GridResult<()>>;

/// Resolves when the record it was returned for is on disk (a `sync_data()` covered it), or with
/// the error that stopped the writer. Dropping it does not cancel the write.
#[derive(Debug)]
pub struct DurableAck(oneshot::Receiver<GridResult<()>>);

impl DurableAck {
    /// Blocks the calling thread until the record is durable. Must not be called from inside a
    /// tokio runtime worker; `.await` the ack there.
    pub fn wait(self) -> GridResult<()> {
        self.0
            .blocking_recv()
            .unwrap_or_else(|_| Err(writer_stopped()))
    }
}

impl Future for DurableAck {
    type Output = GridResult<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|r| r.unwrap_or_else(|_| Err(writer_stopped())))
    }
}

fn writer_stopped() -> GridError {
    GridError::Storage("the store writer stopped".into())
}

enum Cmd {
    Append {
        frame: Vec<u8>,
        records: u64,
        ack: Option<Ack>,
    },
    Compact {
        image: SnapshotImage,
        ack: Ack,
    },
}

#[derive(Default)]
struct Shared {
    sync_calls: AtomicU64,
    generation: AtomicU64,
    journal_bytes: AtomicU64,
    journal_records: AtomicU64,
    pending_compactions: AtomicU64,
    compaction_due: AtomicBool,
    failed: Mutex<Option<String>>,
    fsync_duration: crate::metrics::Histogram,
    /// Test-only fault injection: 1 = `sync_data` fails, 2 = the writer panics at the sync.
    #[cfg(test)]
    inject: std::sync::atomic::AtomicU8,
}

/// Handle to the on-disk store. Dropping it flushes pending records, stops the writer thread and
/// releases `store.lock`.
pub struct TaskStore {
    dir: PathBuf,
    cold_results: Arc<crate::cold_results::ColdResultStore>,
    tx: Option<mpsc::Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
    /// Held for the lifetime of `TaskStore` and explicitly unlocked in `Drop` after `thread.join()`.
    lock: Option<File>,
    shared: Arc<Shared>,
}

/// Exclusive advisory lock guard on `<state_dir>/store.lock` for offline administrative tools
/// (such as `oxideswarm members owner --offline`, design 0130 D2).
pub struct StateDirLockGuard {
    file: File,
}

impl Drop for StateDirLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquires `<state_dir>/store.lock` without blocking, returning `Ok(None)` when a running master
/// or another offline tool currently holds it.
pub fn try_acquire_state_dir_lock(state_dir: &Path) -> GridResult<Option<StateDirLockGuard>> {
    prepare_dir(state_dir)?;
    let lock_path = state_dir.join(LOCK_FILE);
    let file = open_rw(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(StateDirLockGuard { file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(storage_io(&lock_path, "lock", e)),
    }
}

impl std::fmt::Debug for TaskStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskStore").field("dir", &self.dir).finish()
    }
}

impl TaskStore {
    /// Opens (creating if needed) the store in `state_dir` with default options.
    pub fn open(state_dir: impl AsRef<Path>) -> GridResult<(TaskStore, Recovered)> {
        Self::open_with(state_dir, StoreOptions::default())
    }

    /// Opens the store with explicit options.
    pub fn open_with(
        state_dir: impl AsRef<Path>,
        options: StoreOptions,
    ) -> GridResult<(TaskStore, Recovered)> {
        let dir = state_dir.as_ref().to_path_buf();
        prepare_dir(&dir)?;

        // Enforce `handover.json` role before taking ownership of an active master store
        // (design 0127 D5). `role: moved` also repairs any crash window between commit steps
        // (2) and (3) by ensuring `snapshot.bin` carries the `0xFFFF_FFFF` blocking header.
        let handover = HandoverState::load(&dir).map_err(|e| {
            GridError::Config(format!("invalid handover state in {}: {e}", dir.display()))
        })?;
        match handover.role {
            HandoverRole::Active => {}
            HandoverRole::Incoming => {
                return Err(GridError::Config(format!(
                    "state directory {} holds an unfinished handover (epoch {}); run `oxideswarm handover take --finish` if the old master committed, or `oxideswarm handover cancel` to discard it",
                    dir.display(),
                    handover.epoch
                )));
            }
            HandoverRole::Moved => {
                let _ = ensure_blocking_snapshot_header(&dir);
                return Err(GridError::Config(format!(
                    "state directory {} was moved to {} (epoch {}); refusing to start an active master",
                    dir.display(),
                    handover.moved_to.join(", "),
                    handover.epoch
                )));
            }
        }

        let cold_results = Arc::new(crate::cold_results::ColdResultStore::open(&dir)?);

        let lock_path = dir.join(LOCK_FILE);
        let lock = open_rw(&lock_path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(GridError::Config(format!(
                    "the state directory is in use: {} is locked by another master process",
                    lock_path.display()
                )));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(storage_io(&lock_path, "lock", e));
            }
        }

        // A leftover temp file is an interrupted compaction; the old snapshot is still valid.
        let tmp_path = dir.join(SNAPSHOT_TMP_FILE);
        verify_writable_store_file(&tmp_path)?;
        let _ = std::fs::remove_file(&tmp_path);

        let snapshot_path = dir.join(SNAPSHOT_FILE);
        let snapshot = read_snapshot(&snapshot_path)?;
        let snapshot_generation = snapshot.as_ref().map_or(0, |s| s.generation);

        let journal_path = dir.join(JOURNAL_FILE);
        let loaded = read_journal(&journal_path, snapshot_generation)?;
        if let Some(s) = &snapshot {
            if s.version != PROTOCOL_VERSION_CURRENT || s.format != STORE_FORMAT_VERSION {
                // Self-describing JSON: carry it over to the current format and protocol version.
                write_snapshot_file(&dir, s.generation, &s.image)?;
            }
        }

        let mut journal = open_rw(&journal_path)?;
        let journal_len = if loaded.reset {
            reset_journal(&mut journal, &dir, snapshot_generation, "journal_header")?;
            sync_dir(&dir, "journal_dir")?;
            HEADER_LEN as u64
        } else {
            if loaded.truncated_tail {
                journal
                    .set_len(loaded.valid_len)
                    .and_then(|()| sync_file_all(&journal, &dir, "journal_tail"))
                    .map_err(|e| storage_io(&journal_path, "truncate", e))?;
            }
            if loaded.format != STORE_FORMAT_VERSION || loaded.protocol != PROTOCOL_VERSION_CURRENT
            {
                // Additive format or protocol upgrade (e.g. protocol 12 -> 13 at format 6):
                // existing frames decode identically, so stamp the current format and protocol
                // version in the 24-byte header and sync before any new frame is appended.
                journal
                    .seek(SeekFrom::Start(0))
                    .and_then(|_| {
                        journal.write_all(&header_bytes(JOURNAL_MAGIC, snapshot_generation))
                    })
                    .and_then(|()| sync_file_all(&journal, &dir, "journal_header"))
                    .map_err(|e| storage_io(&journal_path, "upgrade header", e))?;
            }
            journal
                .seek(SeekFrom::End(0))
                .map_err(|e| storage_io(&journal_path, "seek in", e))?;
            loaded.valid_len
        };

        let shared = Arc::new(Shared::default());
        shared
            .generation
            .store(snapshot_generation, Ordering::Relaxed);
        shared.journal_bytes.store(journal_len, Ordering::Relaxed);
        shared
            .journal_records
            .store(loaded.records.len() as u64, Ordering::Relaxed);
        let writer = Writer {
            dir: dir.clone(),
            journal,
            generation: snapshot_generation,
            bytes: journal_len,
            records: loaded.records.len() as u64,
            options,
            shared: Arc::clone(&shared),
        };
        writer.update_due();

        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("task-store-writer".into())
            .spawn(move || writer.run(rx))
            .map_err(|e| GridError::Storage(format!("cannot start the store writer: {e}")))?;

        let store = TaskStore {
            dir,
            cold_results,
            tx: Some(tx),
            thread: Some(thread),
            lock: Some(lock),
            shared,
        };
        let recovered = Recovered {
            snapshot: snapshot.map(|s| s.image),
            records: loaded.records,
            truncated_tail: loaded.truncated_tail,
            stale_journal_discarded: loaded.stale,
        };
        Ok((store, recovered))
    }

    /// The out-of-band cold terminal result store under `<state_dir>/cold_results`.
    pub(crate) fn cold_results(&self) -> &Arc<crate::cold_results::ColdResultStore> {
        &self.cold_results
    }

    /// The state directory this store owns.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Enqueues `record` without waiting for a sync.
    pub fn append(&self, record: &JournalRecord) -> GridResult<()> {
        let frame = encode_record_frame(record)?;
        self.send(Cmd::Append {
            frame,
            records: 1,
            ack: None,
        })
    }

    /// Enqueues `record` now (fixing its place in the journal) and returns an ack that resolves
    /// once a `sync_data()` covering it has completed. Call it under the lock that orders your
    /// mutations, then drop the lock and await the ack.
    pub fn append_durable(&self, record: &JournalRecord) -> GridResult<DurableAck> {
        let frame = encode_record_frame(record)?;
        let (ack, rx) = oneshot::channel();
        self.send(Cmd::Append {
            frame,
            records: 1,
            ack: Some(ack),
        })?;
        Ok(DurableAck(rx))
    }

    /// Enqueues every record in `records` atomically (in slice order) and returns an ack that
    /// resolves once a `sync_data()` covering the whole batch has completed.
    ///
    /// Every record is encoded and validated up front before anything is sent to the writer, so an
    /// encoding or frame-size error (such as [`GridError::FrameTooLarge`]) leaves the journal
    /// untouched. On the writer thread the concatenated frames are written in a single `write_all`
    /// call before `sync_data()`, preventing paired records (such as `TaskSubmitted` and
    /// `TaskSubmitterRecorded`) from splitting across writer loop turns.
    pub fn append_durable_batch(&self, records: &[&JournalRecord]) -> GridResult<DurableAck> {
        let mut frames = Vec::new();
        for record in records {
            let frame = encode_record_frame(record)?;
            frames.extend_from_slice(&frame);
        }
        let (ack, rx) = oneshot::channel();
        self.send(Cmd::Append {
            frame: frames,
            records: records.len() as u64,
            ack: Some(ack),
        })?;
        Ok(DurableAck(rx))
    }

    /// `append_durable(record)?.wait()` for non-async callers.
    pub fn append_durable_blocking(&self, record: &JournalRecord) -> GridResult<()> {
        self.append_durable(record)?.wait()
    }

    /// Enqueues a compaction to `image` (see the module docs for the contract) and returns an ack
    /// that resolves when the snapshot is installed and the journal reset. The image is encoded
    /// on the writer thread.
    pub fn compact(&self, image: SnapshotImage) -> GridResult<DurableAck> {
        let (ack, rx) = oneshot::channel();
        self.shared
            .pending_compactions
            .fetch_add(1, Ordering::AcqRel);
        self.shared.compaction_due.store(false, Ordering::Release);
        if let Err(err) = self.send(Cmd::Compact { image, ack }) {
            self.shared
                .pending_compactions
                .fetch_sub(1, Ordering::AcqRel);
            return Err(err);
        }
        Ok(DurableAck(rx))
    }

    /// `compact(image)?.wait()` for non-async callers.
    pub fn compact_blocking(&self, image: SnapshotImage) -> GridResult<()> {
        self.compact(image)?.wait()
    }

    /// True once the journal passed the size or record-count threshold.
    pub fn needs_compaction(&self) -> bool {
        self.shared.compaction_due.load(Ordering::Relaxed)
    }

    /// Number of `sync_data()` calls the writer has made (test hook for group commit).
    pub fn sync_count(&self) -> u64 {
        self.shared.sync_calls.load(Ordering::Relaxed)
    }

    /// Records currently in the journal (written so far, not necessarily synced).
    pub fn journal_records(&self) -> u64 {
        self.shared.journal_records.load(Ordering::Relaxed)
    }

    /// Current journal size in bytes.
    pub fn journal_bytes(&self) -> u64 {
        self.shared.journal_bytes.load(Ordering::Relaxed)
    }

    /// Current snapshot/journal generation number.
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Commits a planned master handover on the old machine while keeping `store.lock` held
    /// across all three durability barriers of design 0127 D5:
    ///
    /// 1. Saves the compacted `snapshot.bin` beside it as `snapshot.moved-<epoch>.bin` (synced).
    /// 2. Atomically writes and durably syncs `handover.json` with `role: moved` (the commit
    ///    point; on Windows uses `MOVEFILE_WRITE_THROUGH` + reopen + `sync_all`).
    /// 3. Replaces `snapshot.bin` with the 24-byte `0xFFFF_FFFF` blocking header (synced) so
    ///    older releases refuse to start this directory as an active master.
    ///
    /// If step (1) or step (2) fails, `handover.json` is not committed and the old master may be
    /// started again on this state directory.
    pub fn commit_handover_moved(
        mut self,
        epoch: u64,
        moved_state: &HandoverState,
    ) -> GridResult<()> {
        if moved_state.role != HandoverRole::Moved || moved_state.epoch != epoch {
            return Err(GridError::Config(
                "commit_handover_moved requires a validated Moved HandoverState matching epoch"
                    .into(),
            ));
        }
        moved_state
            .validate()
            .map_err(|e| GridError::Config(e.to_string()))?;

        // Drain and stop the writer thread first while keeping `self.lock` held exclusively.
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(reason) = self.shared.failed.lock().unwrap().clone() {
            return Err(GridError::Storage(reason));
        }

        let dir = self.dir.clone();
        verify_plain_store_dir(&dir)?;

        // Barrier 1: persist backup copy `snapshot.moved-<epoch>.bin` before mutating state.
        let snap_path = dir.join(SNAPSHOT_FILE);
        let backup_path = dir.join(moved_snapshot_filename(epoch));
        if let Some((mut file, _)) = open_regular_read_nofollow(&snap_path)? {
            let mut snap_bytes = Vec::new();
            file.read_to_end(&mut snap_bytes)
                .map_err(|e| storage_io(&snap_path, "read", e))?;
            write_durable_file_in_dir(&dir, &backup_path, &snap_bytes, "handover_backup")?;
        }

        // Barrier 2 (THE COMMIT POINT): durably write `handover.json` (`role: moved`).
        moved_state.save(&dir).map_err(|e| {
            GridError::Storage(format!(
                "failed to commit handover.json in {}: {e}",
                dir.display()
            ))
        })?;

        // Barrier 3: replace `snapshot.bin` with the `0xFFFF_FFFF` blocking header.
        let blocking = blocking_snapshot_header(self.generation().saturating_add(1));
        write_durable_file_in_dir(&dir, &snap_path, &blocking, "handover_blocking_header")?;

        Ok(())
    }

    /// Lock-free histogram of durable `sync_data` / `compact` fsync durations.
    pub fn fsync_histogram(&self) -> &crate::metrics::Histogram {
        &self.shared.fsync_duration
    }

    /// Returns the error reason if the store writer has failed since [`TaskStore::open`], or
    /// `None` while durability is healthy. Once set, durability is gone until the master restarts.
    pub fn failure_reason(&self) -> Option<String> {
        self.shared.failed.lock().unwrap().clone()
    }

    #[cfg(feature = "test-hooks")]
    pub(crate) fn record_failure_for_test(&self, reason: impl Into<String>) {
        let mut slot = self.shared.failed.lock().unwrap();
        if slot.is_none() {
            *slot = Some(reason.into());
        }
    }

    /// Injects a sync failure (`1`) or writer panic (`2`) for fault-injection tests.
    #[cfg(test)]
    pub(crate) fn set_inject(&self, mode: u8) {
        self.shared.inject.store(mode, Ordering::SeqCst);
    }

    fn send(&self, cmd: Cmd) -> GridResult<()> {
        if let Some(reason) = self.shared.failed.lock().unwrap().clone() {
            return Err(GridError::Storage(reason));
        }
        self.tx
            .as_ref()
            .ok_or_else(|| GridError::Storage("the store is closed".into()))?
            .send(cmd)
            .map_err(|_| writer_stopped())
    }
}

impl Drop for TaskStore {
    fn drop(&mut self) {
        // Closing the channel makes the writer drain and sync before we release `store.lock`.
        // The join blocks the caller for that drain (normally milliseconds).
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Unlock `store.lock` explicitly on the kernel open file description so a concurrent
        // `fork()` in another thread of the same process (before `execve` closes `O_CLOEXEC`
        // descriptors) cannot keep `flock` held past `Drop`.
        if let Some(lock) = self.lock.take() {
            let _ = lock.unlock();
        }
    }
}

struct Writer {
    dir: PathBuf,
    /// Positioned at the end of the journal; only this thread writes.
    journal: File,
    generation: u64,
    bytes: u64,
    records: u64,
    options: StoreOptions,
    shared: Arc<Shared>,
}

impl Writer {
    fn run(mut self, rx: mpsc::Receiver<Cmd>) {
        let mut next = rx.recv().ok();
        while let Some(cmd) = next {
            next = match cmd {
                Cmd::Append {
                    frame,
                    records,
                    ack,
                } => self.handle_append(frame, records, ack, &rx),
                Cmd::Compact { image, ack } => {
                    let res = self.check_failed().and_then(|()| self.compact(&image));
                    self.shared
                        .pending_compactions
                        .fetch_sub(1, Ordering::AcqRel);
                    self.update_due();
                    self.finish(res, std::iter::once(ack));
                    rx.recv().ok()
                }
            };
        }
        // Channel closed: make anything written without a sync durable before the lock goes away.
        if self.check_failed().is_ok() {
            if let Err(e) = self.sync() {
                error!("task store: final sync failed: {e}");
            }
        }
    }

    /// Writes one record (or atomic batch of records). When it (or a companion arriving within
    /// the window) wants durability, syncs once for the whole group. Returns a command read ahead
    /// that is not an append.
    fn handle_append(
        &mut self,
        frame: Vec<u8>,
        records: u64,
        ack: Option<Ack>,
        rx: &mpsc::Receiver<Cmd>,
    ) -> Option<Cmd> {
        let mut waiters: Vec<Ack> = Vec::new();
        let mut result = self
            .check_failed()
            .and_then(|()| self.write_frames(&frame, records));
        waiters.extend(ack);
        if waiters.is_empty() {
            if let Err(e) = result {
                self.fail(&e);
            }
            return rx.recv().ok();
        }

        let mut count = usize::try_from(records.max(1)).unwrap_or(MAX_GROUP_BATCH);
        let mut deferred = None;
        let deadline = Instant::now() + self.options.group_commit_window;
        while count < MAX_GROUP_BATCH {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(Cmd::Append {
                    frame,
                    records,
                    ack,
                }) => {
                    count = count
                        .saturating_add(usize::try_from(records.max(1)).unwrap_or(MAX_GROUP_BATCH));
                    if result.is_ok() {
                        result = self.write_frames(&frame, records);
                    }
                    waiters.extend(ack);
                }
                Ok(other) => {
                    deferred = Some(other);
                    break;
                }
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let result = result.and_then(|()| self.sync());
        self.finish(result, waiters);
        match deferred {
            Some(cmd) => Some(cmd),
            None => rx.recv().ok(),
        }
    }

    fn write_frames(&mut self, frames: &[u8], record_count: u64) -> GridResult<()> {
        if !frames.is_empty() {
            let path = self.dir.join(JOURNAL_FILE);
            self.journal
                .write_all(frames)
                .map_err(|e| storage_io(&path, "append to", e))?;
            self.bytes += frames.len() as u64;
        }
        self.records += record_count;
        self.publish_counters();
        Ok(())
    }

    fn sync(&mut self) -> GridResult<()> {
        #[cfg(test)]
        match self.shared.inject.load(Ordering::SeqCst) {
            1 => return Err(GridError::Storage("injected sync failure".into())),
            2 => panic!("injected writer panic"),
            _ => {}
        }
        self.shared.sync_calls.fetch_add(1, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let res = sync_file_data(&self.journal, &self.dir, "journal_data")
            .map_err(|e| storage_io(&self.dir.join(JOURNAL_FILE), "sync", e));
        self.shared.fsync_duration.observe(started.elapsed());
        res
    }

    fn compact(&mut self, image: &SnapshotImage) -> GridResult<()> {
        let next = self.generation + 1;
        let started = std::time::Instant::now();
        let res = (|| {
            write_snapshot_file(&self.dir, next, image)?;
            reset_journal(&mut self.journal, &self.dir, next, "journal_reset")
        })();
        self.shared.fsync_duration.observe(started.elapsed());
        res?;
        self.generation = next;
        self.shared.generation.store(next, Ordering::Release);
        self.bytes = HEADER_LEN as u64;
        self.records = 0;
        self.publish_counters();
        Ok(())
    }

    fn publish_counters(&self) {
        self.shared
            .journal_bytes
            .store(self.bytes, Ordering::Relaxed);
        self.shared
            .journal_records
            .store(self.records, Ordering::Relaxed);
        self.update_due();
    }

    fn update_due(&self) {
        let due = self.shared.pending_compactions.load(Ordering::Acquire) == 0
            && (self.bytes > self.options.compact_max_bytes
                || self.records > self.options.compact_max_records);
        self.shared.compaction_due.store(due, Ordering::Release);
    }

    fn check_failed(&self) -> GridResult<()> {
        match self.shared.failed.lock().unwrap().as_ref() {
            Some(reason) => Err(GridError::Storage(reason.clone())),
            None => Ok(()),
        }
    }

    /// Marks the store failed: the journal tail is unknown after a failed write, so every later
    /// operation is refused rather than risking a gap.
    fn fail(&self, err: &GridError) {
        error!("task store: {err}; refusing further writes");
        let mut failed = self.shared.failed.lock().unwrap();
        if failed.is_none() {
            *failed = Some(err.to_string());
        }
    }

    fn finish(&self, result: GridResult<()>, acks: impl IntoIterator<Item = Ack>) {
        match result {
            Ok(()) => {
                for ack in acks {
                    let _ = ack.send(Ok(()));
                }
            }
            Err(e) => {
                self.fail(&e);
                let msg = e.to_string();
                for ack in acks {
                    let _ = ack.send(Err(GridError::Storage(msg.clone())));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Directory, file and frame helpers
// ---------------------------------------------------------------------------------------------

/// Test-only record of fsync calls as `(state dir, kind)`, so tests can check that each
/// durability step happens and in which order.
#[cfg(test)]
static FSYNC_LOG: Mutex<Vec<(PathBuf, &'static str)>> = Mutex::new(Vec::new());

fn note_fsync(_dir: &Path, _kind: &'static str) {
    #[cfg(test)]
    FSYNC_LOG.lock().unwrap().push((_dir.to_path_buf(), _kind));
}

/// The only places that call `sync_all` / `sync_data`: each syncs and then records `kind`, so a
/// test that expects a log entry fails when the sync is skipped.
pub(crate) fn sync_file_all(file: &File, dir: &Path, kind: &'static str) -> std::io::Result<()> {
    file.sync_all()?;
    note_fsync(dir, kind);
    Ok(())
}

fn sync_file_data(file: &File, dir: &Path, kind: &'static str) -> std::io::Result<()> {
    file.sync_data()?;
    note_fsync(dir, kind);
    Ok(())
}

/// `fsync` of a directory so a create or rename in it survives a crash. A no-op on Windows,
/// which has no directory fsync.
pub(crate) fn sync_dir(dir: &Path, kind: &'static str) -> GridResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(dir)
            .and_then(|d| sync_file_all(&d, dir, kind))
            .map_err(|e| storage_io(dir, "sync", e))?;
    }
    #[cfg(not(unix))]
    let _ = (dir, kind);
    Ok(())
}

pub(crate) fn storage_io(path: &Path, what: &str, err: std::io::Error) -> GridError {
    GridError::Storage(format!("cannot {what} {}: {err}", path.display()))
}

fn verify_plain_store_dir(dir: &Path) -> GridResult<()> {
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| storage_io(dir, "inspect the state directory", e))?;
    if is_link_or_reparse(&meta) {
        return Err(GridError::Storage(format!(
            "the state directory {} is a symbolic link or reparse point; refusing to use it",
            dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(GridError::Storage(format!(
            "the state directory {} is not a directory",
            dir.display()
        )));
    }
    Ok(())
}

fn verify_writable_store_file(path: &Path) -> GridResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) {
                return Err(GridError::Storage(format!(
                    "{} is a symbolic link or reparse point; refusing to use it",
                    path.display()
                )));
            }
            if !meta.is_file() {
                return Err(GridError::Storage(format!(
                    "{} is not a regular file; refusing to use it",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(storage_io(path, "inspect", e)),
    }
}

/// Creates `dir` (mode 0700 on Unix) and verifies it is a real directory owned by this user.
pub(crate) fn prepare_dir(dir: &Path) -> GridResult<()> {
    // Refuse pre-existing symlinks, reparse points, or non-directories before recursive creation.
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) {
                return Err(GridError::Storage(format!(
                    "the state directory {} is a symbolic link or reparse point; refusing to use it",
                    dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(GridError::Storage(format!(
                    "the state directory {} is not a directory",
                    dir.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(storage_io(dir, "inspect the state directory", e)),
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| storage_io(dir, "create the state directory", e))?;
    }
    // Windows: a new directory gets a protected DACL for the current user, SYSTEM and
    // Administrators (SEC-9, design 0047); the files created in it inherit it.
    #[cfg(windows)]
    rusty_grid_core::private_file::create_private_dir_all(dir)
        .map_err(|e| storage_io(dir, "create the state directory", e))?;
    #[cfg(not(any(unix, windows)))]
    std::fs::create_dir_all(dir).map_err(|e| storage_io(dir, "create the state directory", e))?;

    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| storage_io(dir, "inspect the state directory", e))?;
    if is_link_or_reparse(&meta) {
        return Err(GridError::Storage(format!(
            "the state directory {} is a symbolic link or reparse point; refusing to use it",
            dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(GridError::Storage(format!(
            "the state directory {} is not a directory",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: `geteuid()` is thread-safe and has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(GridError::Storage(format!(
                "the state directory {} is owned by uid {}, not by this user (uid {euid})",
                dir.display(),
                meta.uid()
            )));
        }
        if meta.mode() & 0o077 != 0 {
            warn!(
                "task store: tightening permissions of {} to 0700",
                dir.display()
            );
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| storage_io(dir, "restrict", e))?;
        }
    }
    #[cfg(windows)]
    {
        // An existing directory keeps its DACL; warn (never refuse) when it is open to others,
        // as Unix tightens a wide mode (design 0046 D1.3, design 0047).
        rusty_grid_core::private_file::warn_if_readable_by_others(dir, "task store directory");
    }
    Ok(())
}

/// Opens `path` read-write (not append: Windows append handles cannot `set_len`), creating it with
/// mode 0600 on Unix. Refuses symlinks, reparse points, and non-regular files (including FIFOs).
fn open_rw(path: &Path) -> GridResult<File> {
    verify_writable_store_file(path)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|e| storage_io(path, "open", e))?;
    let meta = file
        .metadata()
        .map_err(|e| storage_io(path, "inspect", e))?;
    if !meta.is_file() || is_link_or_reparse(&meta) {
        return Err(GridError::Storage(format!(
            "{} is not a regular file; refusing to use it",
            path.display()
        )));
    }
    Ok(file)
}

fn open_regular_read_nofollow(path: &Path) -> GridResult<Option<(File, u64)>> {
    let pre_meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(storage_io(path, "inspect", e)),
    };
    if is_link_or_reparse(&pre_meta) {
        return Err(GridError::Storage(format!(
            "{} is a symbolic link or reparse point; refusing to read",
            path.display()
        )));
    }
    if !pre_meta.is_file() {
        return Err(GridError::Storage(format!(
            "{} is not a regular file; refusing to read",
            path.display()
        )));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(storage_io(path, "open", e)),
    };
    let meta = file
        .metadata()
        .map_err(|e| storage_io(path, "inspect", e))?;
    if !meta.is_file() || is_link_or_reparse(&meta) {
        return Err(GridError::Storage(format!(
            "{} is not a regular file; refusing to read",
            path.display()
        )));
    }
    Ok(Some((file, meta.len())))
}

fn header_bytes(magic: &[u8; 8], generation: u64) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[..8].copy_from_slice(magic);
    h[8..12].copy_from_slice(&STORE_FORMAT_VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&PROTOCOL_VERSION_CURRENT.to_le_bytes());
    h[16..24].copy_from_slice(&generation.to_le_bytes());
    h
}

/// Empties the journal and writes a fresh header, leaving the position after it; fsyncs the file.
fn reset_journal(
    journal: &mut File,
    dir: &Path,
    generation: u64,
    kind: &'static str,
) -> GridResult<()> {
    let path = dir.join(JOURNAL_FILE);
    journal
        .set_len(0)
        .and_then(|()| journal.seek(SeekFrom::Start(0)))
        .and_then(|_| journal.write_all(&header_bytes(JOURNAL_MAGIC, generation)))
        .and_then(|()| sync_file_all(journal, dir, kind))
        .map_err(|e| storage_io(&path, "reset", e))
}

struct Header {
    format: u32,
    protocol: u32,
    generation: u64,
}

/// Validates the magic and format version of a complete header.
fn parse_header(path: &Path, magic: &[u8; 8], bytes: &[u8]) -> GridResult<Header> {
    if bytes.len() < HEADER_LEN || &bytes[..8] != magic {
        return Err(GridError::Storage(format!(
            "{} is not a task store file (bad magic); refusing to open",
            path.display()
        )));
    }
    let format = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if !(MIN_STORE_FORMAT_VERSION..=STORE_FORMAT_VERSION).contains(&format) {
        return Err(GridError::Storage(format!(
            "{} has store format version {format}; this binary reads versions {MIN_STORE_FORMAT_VERSION} to {STORE_FORMAT_VERSION}",
            path.display()
        )));
    }
    Ok(Header {
        format,
        protocol: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        generation: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
    })
}

fn encode_frame(payload: &[u8]) -> GridResult<Vec<u8>> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(GridError::FrameTooLarge {
            size: payload.len(),
            max: MAX_FRAME_SIZE,
        });
    }
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&len_check(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(blake3::hash(payload).as_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// Header check of a frame length: the murmur3 32-bit finalizer of the length (a bijection, so
/// any change of the length alone is detected) xor a constant (so a zeroed header never passes).
/// Cheap enough to probe every byte offset of a damaged tail.
pub fn len_check(len: u32) -> u32 {
    let mut x = len ^ 0x9E37_79B9;
    x ^= x >> 16;
    x = x.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 13;
    x = x.wrapping_mul(0xC2B2_AE35);
    x ^ (x >> 16)
}

fn encode_record_frame(record: &JournalRecord) -> GridResult<Vec<u8>> {
    let payload = bincode::serialize(record)
        .map_err(|e| GridError::Storage(format!("cannot encode a journal record: {e}")))?;
    encode_frame(&payload)
}

/// Encodes `image` and writes `snapshot.bin.tmp` (header, `[len u64][blake3][json]`), syncs it,
/// renames it over `snapshot.bin`, and syncs the directory. The JSON is not copied into a frame.
fn write_snapshot_file(dir: &Path, generation: u64, image: &SnapshotImage) -> GridResult<()> {
    verify_plain_store_dir(dir)?;
    let payload = serde_json::to_vec(image)?;
    if payload.len() as u64 > SNAPSHOT_MAX_BYTES {
        return Err(GridError::Storage(format!(
            "the snapshot is {} bytes, above the {SNAPSHOT_MAX_BYTES} byte bound",
            payload.len()
        )));
    }
    let tmp = dir.join(SNAPSHOT_TMP_FILE);
    let dest = dir.join(SNAPSHOT_FILE);
    verify_writable_store_file(&dest)?;
    verify_writable_store_file(&tmp)?;
    let _ = std::fs::remove_file(&tmp);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(&tmp).map_err(|e| storage_io(&tmp, "create", e))?;
    let write_res = file
        .write_all(&header_bytes(SNAPSHOT_MAGIC, generation))
        .and_then(|()| file.write_all(&(payload.len() as u64).to_le_bytes()))
        .and_then(|()| file.write_all(blake3::hash(&payload).as_bytes()))
        .and_then(|()| file.write_all(&payload))
        .and_then(|()| sync_file_all(&file, dir, "snapshot_file"))
        .map_err(|e| storage_io(&tmp, "write", e));
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = verify_plain_store_dir(dir).and_then(|()| verify_writable_store_file(&dest)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &dest).map_err(|e| storage_io(&dest, "install", e)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir, "snapshot_dir")
}

struct LoadedSnapshot {
    image: SnapshotImage,
    format: u32,
    version: u32,
    generation: u64,
}

/// Reads and verifies `snapshot.bin`. It is installed by rename, so it has no torn-tail
/// tolerance: any damage is an error.
fn read_snapshot(path: &Path) -> GridResult<Option<LoadedSnapshot>> {
    let max_file_bytes = (HEADER_LEN as u64)
        .saturating_add(SNAPSHOT_FRAME_HEADER_LEN as u64)
        .saturating_add(SNAPSHOT_MAX_BYTES);
    read_snapshot_bounded(path, max_file_bytes)
}

fn read_snapshot_bounded(path: &Path, max_file_bytes: u64) -> GridResult<Option<LoadedSnapshot>> {
    let Some((file, file_len)) = open_regular_read_nofollow(path)? else {
        return Ok(None);
    };
    if file_len > max_file_bytes {
        return Err(GridError::Storage(format!(
            "{} is {file_len} bytes, exceeding the maximum snapshot size of {max_file_bytes} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| storage_io(path, "read", e))?;
    if (bytes.len() as u64) > max_file_bytes {
        return Err(GridError::Storage(format!(
            "{} exceeds the maximum snapshot size of {max_file_bytes} bytes",
            path.display()
        )));
    }
    parse_snapshot(path, &bytes).map(Some)
}

/// Verifies and decodes the bytes of `snapshot.bin`; `path` only names the file in errors.
fn parse_snapshot(path: &Path, bytes: &[u8]) -> GridResult<LoadedSnapshot> {
    let header = parse_header(path, SNAPSHOT_MAGIC, bytes)?;
    let corrupt = |why: &str| GridError::Storage(format!("{} is corrupt: {why}", path.display()));
    let body = &bytes[HEADER_LEN..];
    if body.len() < SNAPSHOT_FRAME_HEADER_LEN {
        return Err(corrupt("truncated frame header"));
    }
    let len = u64::from_le_bytes(body[..8].try_into().unwrap());
    if len > SNAPSHOT_MAX_BYTES {
        return Err(corrupt("frame length exceeds the maximum"));
    }
    if body.len() as u64 != SNAPSHOT_FRAME_HEADER_LEN as u64 + len {
        return Err(corrupt("frame length does not match the file size"));
    }
    let payload = &body[SNAPSHOT_FRAME_HEADER_LEN..];
    if blake3::hash(payload).as_bytes() != &body[8..SNAPSHOT_FRAME_HEADER_LEN] {
        return Err(corrupt("checksum mismatch"));
    }
    let image = serde_json::from_slice(payload)
        .map_err(|e| corrupt(&format!("cannot decode the snapshot: {e}")))?;
    Ok(LoadedSnapshot {
        image,
        format: header.format,
        version: header.protocol,
        generation: header.generation,
    })
}

struct LoadedJournal {
    records: Vec<JournalRecord>,
    /// Store format version read from the journal header (`STORE_FORMAT_VERSION` when recreated).
    format: u32,
    /// Protocol version read from the journal header (`PROTOCOL_VERSION_CURRENT` when recreated).
    protocol: u32,
    /// Length of the valid prefix (header plus whole frames).
    valid_len: u64,
    truncated_tail: bool,
    /// The file must be recreated with a fresh header (missing, torn or all-zero header, a
    /// header-only journal of an incompatible format or protocol version, or a stale generation).
    reset: bool,
    /// The records were discarded because the journal predates the snapshot.
    stale: bool,
}

enum Scan {
    Nothing,
    Found(usize),
    /// Too much hashing would be needed to classify the tail; treated as corruption.
    TooCostly,
}

/// Looks for a complete valid frame at or after `from`, probing only offsets whose header check
/// passes. Used to tell a torn tail (nothing valid follows) from damage in the middle of the
/// history. Hashing work is capped at a few times the file size.
fn valid_frame_follows(bytes: &[u8], from: usize) -> Scan {
    valid_frame_follows_counted(bytes, from, &mut ScanWork::default())
}

/// Work done by one [`valid_frame_follows`] call (offsets probed, bytes hashed); a test reads it
/// to check the scan is linear without depending on wall-clock time.
#[derive(Default, Debug, Clone, Copy)]
struct ScanWork {
    probes: usize,
    hashed_bytes: usize,
}

fn valid_frame_follows_counted(bytes: &[u8], from: usize, work: &mut ScanWork) -> Scan {
    let total = bytes.len();
    let mut budget = 4 * total + (1 << 20);
    let mut o = from;
    while o + FRAME_HEADER_LEN <= total {
        work.probes += 1;
        let len = u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        let chk = u32::from_le_bytes(bytes[o + 4..o + 8].try_into().unwrap());
        if chk == len_check(len) && len as usize <= MAX_FRAME_SIZE {
            let end = o + FRAME_HEADER_LEN + len as usize;
            if end <= total {
                if len as usize > budget {
                    return Scan::TooCostly;
                }
                budget -= len as usize;
                work.hashed_bytes += len as usize;
                if blake3::hash(&bytes[o + FRAME_HEADER_LEN..end]).as_bytes()
                    == &bytes[o + 8..o + FRAME_HEADER_LEN]
                {
                    return Scan::Found(o);
                }
            }
        }
        o += 1;
    }
    Scan::Nothing
}

fn read_journal(path: &Path, snapshot_generation: u64) -> GridResult<LoadedJournal> {
    let mut bytes = Vec::new();
    if let Some((mut f, _)) = open_regular_read_nofollow(path)? {
        f.read_to_end(&mut bytes)
            .map_err(|e| storage_io(path, "read", e))?;
    }
    parse_journal(path, &bytes, snapshot_generation)
}

/// Reads the bytes of `journal.bin` (empty when the file does not exist) next to a snapshot of
/// generation `snapshot_generation`; `path` only names the file in errors and warnings.
fn parse_journal(path: &Path, bytes: &[u8], snapshot_generation: u64) -> GridResult<LoadedJournal> {
    let mut out = LoadedJournal {
        records: Vec::new(),
        format: STORE_FORMAT_VERSION,
        protocol: PROTOCOL_VERSION_CURRENT,
        valid_len: HEADER_LEN as u64,
        truncated_tail: false,
        reset: false,
        stale: false,
    };
    if bytes.len() < HEADER_LEN {
        // Empty, or the process died while writing the header: only a prefix of ours (or zeros,
        // when the OS extended the file) is allowed.
        let n = bytes.len().min(8);
        let zeros = bytes.iter().all(|b| *b == 0);
        if !zeros && bytes[..n] != JOURNAL_MAGIC[..n] {
            return Err(GridError::Storage(format!(
                "{} is not a task store file (bad magic); refusing to open",
                path.display()
            )));
        }
        out.reset = true;
        return Ok(out);
    }
    if bytes[..HEADER_LEN].iter().all(|b| *b == 0) && bytes.iter().all(|b| *b == 0) {
        warn!("task store: {} is all zeros; recreating it", path.display());
        out.reset = true;
        return Ok(out);
    }
    let header = parse_header(path, JOURNAL_MAGIC, bytes)?;
    out.format = header.format;
    out.protocol = header.protocol;
    if header.generation < snapshot_generation {
        warn!(
            "task store: {} (generation {}) predates the snapshot (generation {}); a compaction \
             was interrupted, so its records are already in the snapshot and are discarded",
            path.display(),
            header.generation,
            snapshot_generation
        );
        out.reset = true;
        out.stale = true;
        return Ok(out);
    }
    if header.generation > snapshot_generation {
        return Err(GridError::Storage(format!(
            "{} has generation {} but the snapshot has generation {snapshot_generation}; the \
             snapshot is missing or was replaced; refusing to open",
            path.display(),
            header.generation
        )));
    }
    if bytes.len() == HEADER_LEN {
        out.reset = header.protocol != PROTOCOL_VERSION_CURRENT
            || header.format < MIN_COMPATIBLE_JOURNAL_FORMAT;
        return Ok(out);
    }
    if header.protocol < MIN_COMPATIBLE_JOURNAL_PROTOCOL
        || header.protocol > PROTOCOL_VERSION_CURRENT
        || header.format < MIN_COMPATIBLE_JOURNAL_FORMAT
    {
        return Err(GridError::Storage(format!(
            "{} holds uncompacted records written by store format {} / protocol version {}, but \
             this binary is store format {STORE_FORMAT_VERSION} / protocol version \
             {PROTOCOL_VERSION_CURRENT}; start the previous binary and stop it cleanly (which \
             compacts the journal) before upgrading",
            path.display(),
            header.format,
            header.protocol
        )));
    }

    let total = bytes.len();
    let mut off = HEADER_LEN;
    while off < total {
        // `scan_from` is where to look for later valid frames when this one is bad.
        let bad: Option<(&str, usize)> = if total - off < FRAME_HEADER_LEN {
            Some(("short frame header", off + 1))
        } else {
            let len = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
            let chk = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap());
            if chk != len_check(len) {
                Some(("damaged frame header", off + 1))
            } else if len as usize > MAX_FRAME_SIZE {
                return Err(GridError::Storage(format!(
                    "{} is corrupt: the frame at offset {off} claims {len} bytes (maximum {MAX_FRAME_SIZE})",
                    path.display()
                )));
            } else {
                let end = off + FRAME_HEADER_LEN + len as usize;
                if end > total {
                    // A torn write: the header is intact and the payload never fully landed.
                    warn!(
                        "task store: short frame payload at offset {off} of {}; discarding the torn tail ({} records kept)",
                        path.display(),
                        out.records.len()
                    );
                    out.valid_len = off as u64;
                    out.truncated_tail = true;
                    return Ok(out);
                } else if blake3::hash(&bytes[off + FRAME_HEADER_LEN..end]).as_bytes()
                    != &bytes[off + 8..off + FRAME_HEADER_LEN]
                {
                    Some(("checksum mismatch", end))
                } else {
                    None
                }
            }
        };
        if let Some((why, scan_from)) = bad {
            let detail = match valid_frame_follows(bytes, scan_from) {
                Scan::Nothing => None,
                Scan::Found(later) => Some(format!("a valid frame follows at offset {later}")),
                Scan::TooCostly => Some("the damaged tail is too large to classify".to_string()),
            };
            if let Some(detail) = detail {
                return Err(GridError::Storage(format!(
                    "{} is corrupt: the frame at offset {off} is bad ({why}) and {detail}; \
                     refusing to drop acknowledged history",
                    path.display()
                )));
            }
            warn!(
                "task store: {why} at offset {off} of {}; discarding the torn tail ({} records kept)",
                path.display(),
                out.records.len()
            );
            out.valid_len = off as u64;
            out.truncated_tail = true;
            return Ok(out);
        }
        let len = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        let end = off + FRAME_HEADER_LEN + len;
        let record = bincode::deserialize(&bytes[off + FRAME_HEADER_LEN..end]).map_err(|e| {
            GridError::Storage(format!(
                "{} is corrupt: the frame at offset {off} does not decode: {e}",
                path.display()
            ))
        })?;
        out.records.push(record);
        off = end;
        out.valid_len = off as u64;
    }
    Ok(out)
}

/// Writes `bytes` to `dest` inside `dir` atomically and durably (mode `0600` + `sync_all` +
/// rename + `sync_dir` on Unix; `write_private_replace_durable` with `MOVEFILE_WRITE_THROUGH` +
/// reopen + `sync_all` on Windows).
fn write_durable_file_in_dir(
    dir: &Path,
    dest: &Path,
    bytes: &[u8],
    kind: &'static str,
) -> GridResult<()> {
    verify_plain_store_dir(dir)?;
    verify_writable_store_file(dest)?;
    #[cfg(windows)]
    {
        let _ = kind;
        rusty_grid_core::private_file::write_private_replace_durable(dest, bytes)
            .map_err(|e| storage_io(dest, "durably write", e))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_else(|| "handover.bin".into());
        let tmp = dir.join(format!(".{name}.tmp.{}", std::process::id()));
        verify_writable_store_file(&tmp)?;
        let _ = std::fs::remove_file(&tmp);
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let mut file = opts.open(&tmp).map_err(|e| storage_io(&tmp, "create", e))?;
        let res = file
            .write_all(bytes)
            .and_then(|()| sync_file_all(&file, dir, kind))
            .map_err(|e| storage_io(&tmp, "write", e));
        drop(file);
        if let Err(e) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = verify_plain_store_dir(dir).and_then(|()| verify_writable_store_file(dest))
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, dest).map_err(|e| storage_io(dest, "install", e)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        sync_dir(dir, kind)
    }
}

/// Ensures `<state_dir>/snapshot.bin` carries the `0xFFFF_FFFF` blocking handover header when
/// `handover.json` has `role: moved`, repairing any crash between commit steps (2) and (3)
/// (design 0127 D5).
pub fn ensure_blocking_snapshot_header(state_dir: &Path) -> GridResult<()> {
    verify_plain_store_dir(state_dir)?;
    let snap_path = state_dir.join(SNAPSHOT_FILE);
    if let Some((file, _)) = open_regular_read_nofollow(&snap_path)? {
        let mut head = Vec::with_capacity(HEADER_LEN);
        file.take(HEADER_LEN as u64)
            .read_to_end(&mut head)
            .map_err(|e| storage_io(&snap_path, "read header of", e))?;
        if is_blocking_snapshot_header(&head) {
            return Ok(());
        }
    }
    let blocking = blocking_snapshot_header(u64::MAX);
    write_durable_file_in_dir(state_dir, &snap_path, &blocking, "handover_blocking_header")
}

/// Purely folds a [`Recovered`] snapshot and journal into one compacted [`SnapshotImage`] without
/// altering in-flight `Scheduled` / `Running` task states or `assigned_worker_id` (unlike
/// `TaskQueue::attach_store_and_replay`, which opens an adoption hold and fails unadopted
/// `max_retries = 0` tasks). Used by `handover give` step 4 so the new master opens the adoption
/// window once on startup (design 0127 D3/G2).
pub fn fold_recovered_to_snapshot(recovered: Recovered) -> SnapshotImage {
    let mut persisted: std::collections::HashMap<TaskId, PersistedTaskEntry> =
        std::collections::HashMap::new();
    let mut terminal_order: Vec<TaskId> = Vec::new();
    let mut max_seq: u64 = 1;

    if let Some(snapshot) = recovered.snapshot {
        max_seq = snapshot.next_sequence.max(1);
        for entry in snapshot.tasks {
            max_seq = max_seq.max(entry.sequence.saturating_add(1));
            persisted.insert(entry.task.id, entry);
        }
        terminal_order = snapshot.terminal_order;
    }

    for record in recovered.records {
        apply_journal_record_for_snapshot(
            &mut persisted,
            &mut terminal_order,
            &mut max_seq,
            record,
        );
    }

    let mut tasks: Vec<PersistedTaskEntry> = persisted.into_values().collect();
    tasks.sort_unstable_by_key(|e| e.sequence);
    terminal_order.retain(|id| tasks.iter().any(|t| t.task.id == *id));
    SnapshotImage {
        next_sequence: max_seq.max(1),
        tasks,
        terminal_order,
    }
}

fn apply_journal_record_for_snapshot(
    persisted: &mut std::collections::HashMap<TaskId, PersistedTaskEntry>,
    terminal_order: &mut Vec<TaskId>,
    max_seq: &mut u64,
    record: JournalRecord,
) {
    match record {
        JournalRecord::TaskSubmitted {
            task,
            priority,
            sequence,
            submitted_at_utc,
        } => {
            *max_seq = (*max_seq).max(sequence.saturating_add(1));
            let task_id = task.id;
            persisted.insert(
                task_id,
                PersistedTaskEntry {
                    task: *task,
                    priority,
                    sequence,
                    state: TaskState::Queued,
                    assigned_worker_id: None,
                    submitted_at_utc,
                    retry_count: 0,
                    failover_count: 0,
                    evacuation_count: 0,
                    rejection_count: 0,
                    avoid_workers: Vec::new(),
                    adoptable_by_worker: None,
                    fail_if_not_adopted: false,
                    retry_history: Vec::new(),
                    result: None,
                    cold_result: None,
                    error_message: None,
                    submitter_member_id: None,
                },
            );
        }
        JournalRecord::TaskDispatched {
            task_id, worker_id, ..
        } => {
            if let Some(entry) = persisted.get_mut(&task_id) {
                if !entry.state.is_terminal() {
                    entry.state = TaskState::Scheduled;
                    entry.assigned_worker_id = Some(worker_id);
                    entry.adoptable_by_worker = None;
                    entry.fail_if_not_adopted = false;
                }
            }
        }
        JournalRecord::TaskRunning {
            task_id, worker_id, ..
        }
        | JournalRecord::TaskAdopted {
            task_id, worker_id, ..
        } => {
            if let Some(entry) = persisted.get_mut(&task_id) {
                if !entry.state.is_terminal() {
                    entry.state = TaskState::Running;
                    entry.assigned_worker_id = Some(worker_id);
                    entry.adoptable_by_worker = None;
                    entry.fail_if_not_adopted = false;
                }
            }
        }
        JournalRecord::CheckpointRecorded {
            task_id,
            checkpoint,
        } => {
            if let Some(entry) = persisted.get_mut(&task_id) {
                if !entry.state.is_terminal()
                    && entry
                        .task
                        .latest_checkpoint
                        .as_ref()
                        .is_none_or(|c| checkpoint.sequence > c.sequence)
                {
                    entry.task.update_checkpoint(checkpoint);
                }
            }
        }
        JournalRecord::TaskRequeued {
            task_id,
            state,
            retry_count,
            failover_count,
            evacuation_count,
            rejection_count,
            avoid_workers,
            retry_attempt,
            ..
        } => {
            if let Some(entry) = persisted.get_mut(&task_id) {
                if !entry.state.is_terminal() {
                    entry.state = if state == TaskState::Retrying {
                        TaskState::Retrying
                    } else {
                        TaskState::Queued
                    };
                    entry.assigned_worker_id = None;
                    entry.adoptable_by_worker = None;
                    entry.fail_if_not_adopted = false;
                    entry.retry_count = retry_count;
                    entry.failover_count = failover_count;
                    entry.evacuation_count = evacuation_count;
                    entry.rejection_count = rejection_count;
                    entry.avoid_workers = avoid_workers;
                    if let Some(attempt) = retry_attempt {
                        entry.retry_history.push(attempt);
                    }
                }
            }
        }
        JournalRecord::TaskTerminal {
            task_id,
            state,
            assigned_worker_id,
            retry_count,
            failover_count,
            evacuation_count,
            rejection_count,
            retry_attempt,
            result,
            error_message,
            ..
        } => {
            if let Some(entry) = persisted.get_mut(&task_id) {
                entry.state = state;
                entry.assigned_worker_id = assigned_worker_id;
                entry.adoptable_by_worker = None;
                entry.fail_if_not_adopted = false;
                entry.retry_count = retry_count;
                entry.failover_count = failover_count;
                entry.evacuation_count = evacuation_count;
                entry.rejection_count = rejection_count;
                if let Some(attempt) = retry_attempt {
                    entry.retry_history.push(attempt);
                }
                entry.result = result;
                entry.cold_result = None;
                entry.error_message = error_message;
                if !terminal_order.contains(&task_id) {
                    terminal_order.push(task_id);
                }
            }
        }
        JournalRecord::TaskEvicted { task_id } => {
            persisted.remove(&task_id);
            terminal_order.retain(|id| *id != task_id);
        }
        JournalRecord::TaskSubmitterRecorded { task_id, member_id } => {
            if let Some(entry) = persisted.get_mut(&task_id) {
                entry.submitter_member_id = Some(member_id);
            }
        }
    }
}

/// Reads the current snapshot + journal of `state_dir` without acquiring `store.lock` (best-effort
/// read-only peek used by `handover give` before stopping the running master in step 3).
pub fn peek_state_dir_snapshot(state_dir: &Path) -> GridResult<SnapshotImage> {
    verify_plain_store_dir(state_dir)?;
    let snapshot = read_snapshot(&state_dir.join(SNAPSHOT_FILE))?;
    let snap_gen = snapshot.as_ref().map_or(0, |s| s.generation);
    let journal = read_journal(&state_dir.join(JOURNAL_FILE), snap_gen)?;
    Ok(fold_recovered_to_snapshot(Recovered {
        snapshot: snapshot.map(|s| s.image),
        records: journal.records,
        truncated_tail: journal.truncated_tail,
        stale_journal_discarded: journal.stale,
    }))
}

/// Installs a received [`SnapshotImage`] and a matching header-only `journal.bin` into a staged
/// handover state directory (`<state_dir>.incoming-<epoch>`), durably synced (design 0127 D3).
pub fn write_handover_snapshot_and_empty_journal(
    dir: &Path,
    image: &SnapshotImage,
) -> GridResult<()> {
    prepare_dir(dir)?;
    write_snapshot_file(dir, 1, image)?;
    let mut journal = open_rw(&dir.join(JOURNAL_FILE))?;
    reset_journal(&mut journal, dir, 1, "handover_journal_reset")?;
    sync_dir(dir, "handover_staged_dir")
}

/// Minimal deserialization view of `action_cache.json` to discover referenced output blob IDs.
#[derive(Deserialize)]
struct ActionCacheBlobView {
    #[serde(default)]
    entries: Vec<ActionCacheEntryBlobView>,
}

#[derive(Deserialize)]
struct ActionCacheEntryBlobView {
    result: TaskResult,
}

/// Collects every unique [`BlobId`] and cold-result [`TaskId`] referenced by `image` (task inputs,
/// `TreeManifest` leaf blobs, hot results, cold-result summaries) and `<state_dir>/action_cache.json`
/// (design 0127 D1).
pub fn collect_referenced_blobs_and_cold_results(
    state_dir: &Path,
    blob_dir: Option<&Path>,
    image: &SnapshotImage,
) -> (Vec<BlobId>, Vec<TaskId>) {
    let mut blob_set = std::collections::HashSet::new();
    let mut blobs = Vec::new();
    let mut cold_ids = Vec::new();
    let mut push_blob = |id: BlobId| {
        if blob_set.insert(id) {
            blobs.push(id);
        }
    };

    for entry in &image.tasks {
        for input in &entry.task.inputs {
            match &input.source {
                InputSource::File { id, .. } => push_blob(*id),
                InputSource::Tree { manifest, .. } => {
                    push_blob(*manifest);
                    if let Some(bdir) = blob_dir {
                        collect_tree_manifest_leaf_blobs(bdir, *manifest, &mut push_blob);
                    }
                }
            }
        }
        if let Some(res) = &entry.result {
            for out in &res.outputs {
                push_blob(out.id);
            }
        }
        if let Some(cold) = &entry.cold_result {
            cold_ids.push(entry.task.id);
            for id in &cold.output_blob_ids {
                push_blob(*id);
            }
        }
    }

    let cache_path = state_dir.join(crate::action_cache::ACTION_CACHE_FILE);
    if let Ok(Some((file, _))) = open_regular_read_nofollow(&cache_path) {
        let mut raw = Vec::new();
        if file.take(64 * 1024 * 1024).read_to_end(&mut raw).is_ok() {
            if let Ok(view) = serde_json::from_slice::<ActionCacheBlobView>(&raw) {
                for entry in view.entries {
                    for out in entry.result.outputs {
                        push_blob(out.id);
                    }
                }
            }
        }
    }

    (blobs, cold_ids)
}

/// Returns the on-disk path `<blob_dir>/objects/<xx>/<64-hex>` for a content-addressed blob.
pub fn blob_object_path(blob_dir: &Path, id: &BlobId) -> PathBuf {
    let hex = id.to_hex();
    blob_dir.join("objects").join(&hex[..2]).join(&hex)
}

fn collect_tree_manifest_leaf_blobs(
    blob_dir: &Path,
    manifest_id: BlobId,
    push_blob: &mut impl FnMut(BlobId),
) {
    let path = blob_object_path(blob_dir, &manifest_id);
    let Ok(Some((file, len))) = open_regular_read_nofollow(&path) else {
        return;
    };
    if len > MAX_MANIFEST_BYTES {
        return;
    }
    let mut raw = Vec::new();
    if file
        .take(MAX_MANIFEST_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .is_err()
    {
        return;
    }
    if let Ok(manifest) = TreeManifest::decode(&raw) {
        for file_entry in manifest.files() {
            push_blob(file_entry.id);
        }
    }
}

#[cfg(feature = "fuzzing")]
#[forbid(unsafe_code)]
pub mod fuzzing;

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::join_all;
    use rusty_grid_core::task::{TaskRequirements, TaskSpec};

    fn task(name: &str) -> Task {
        Task::new(
            TaskSpec::command("echo", vec![name.into()]),
            TaskRequirements::generic(1, 10),
        )
    }

    fn submitted(name: &str, sequence: u64) -> JournalRecord {
        JournalRecord::TaskSubmitted {
            task: Box::new(task(name)),
            priority: 5,
            sequence,
            submitted_at_utc: 1_700_000_000 + sequence,
        }
    }

    fn marker(i: u64) -> JournalRecord {
        JournalRecord::TaskEvicted {
            task_id: TaskId(Uuid::from_u128(i as u128)),
        }
    }

    fn attempt() -> RetryAttempt {
        RetryAttempt {
            attempt: 1,
            timestamp_utc: 42,
            failed_worker_id: Some(Uuid::new_v4()),
            reason: "worker lost".into(),
            exit_code: Some(137),
            error: Some("killed".into()),
        }
    }

    fn all_records() -> Vec<JournalRecord> {
        let t = task("all");
        let id = t.id;
        let worker = Uuid::new_v4();
        vec![
            JournalRecord::TaskSubmitted {
                task: Box::new(t),
                priority: 9,
                sequence: 7,
                submitted_at_utc: 11,
            },
            JournalRecord::TaskDispatched {
                task_id: id,
                worker_id: worker,
                timestamp_utc: 12,
            },
            JournalRecord::TaskRunning {
                task_id: id,
                worker_id: worker,
                timestamp_utc: 13,
            },
            JournalRecord::CheckpointRecorded {
                task_id: id,
                checkpoint: CheckpointData::new(3, vec![1u8, 2, 3]),
            },
            JournalRecord::TaskRequeued {
                task_id: id,
                state: TaskState::Retrying,
                retry_count: 2,
                failover_count: 1,
                evacuation_count: 3,
                rejection_count: 4,
                avoid_workers: vec![worker],
                retry_attempt: Some(attempt()),
                retry_delay_ms: Some(250),
            },
            JournalRecord::TaskAdopted {
                task_id: id,
                worker_id: worker,
                timestamp_utc: 14,
            },
            JournalRecord::TaskTerminal {
                task_id: id,
                state: TaskState::Failed,
                assigned_worker_id: Some(worker),
                retry_count: 2,
                failover_count: 1,
                evacuation_count: 3,
                rejection_count: 4,
                retry_attempt: Some(attempt()),
                result: Some(TaskResult::failure(
                    worker,
                    id,
                    1,
                    "out",
                    "err",
                    9,
                    Some("boom".into()),
                )),
                error_message: Some("boom".into()),
                timestamp_utc: 15,
            },
            JournalRecord::TaskEvicted { task_id: id },
        ]
    }

    fn journal_path(dir: &Path) -> PathBuf {
        dir.join(JOURNAL_FILE)
    }

    fn write_all(dir: &Path, records: &[JournalRecord]) {
        let (store, _) = TaskStore::open(dir).unwrap();
        for r in records {
            store.append_durable_blocking(r).unwrap();
        }
    }

    fn expect_storage_err(res: GridResult<(TaskStore, Recovered)>) -> String {
        match res {
            Err(GridError::Storage(msg)) => msg,
            Err(other) => panic!("expected a Storage error, got {other:?}"),
            Ok(_) => panic!("expected an error, but open succeeded"),
        }
    }

    #[test]
    fn round_trips_every_record_type() {
        let dir = tempfile::tempdir().unwrap();
        let records = all_records();
        write_all(dir.path(), &records);

        let (_store, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.snapshot.is_none());
        assert!(!rec.truncated_tail);
        assert_eq!(rec.records, records);
    }

    #[test]
    fn non_durable_appends_survive_a_clean_close() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            for i in 0..20 {
                store.append(&marker(i)).unwrap();
            }
        }
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.records.len(), 20);
    }

    #[test]
    fn torn_tail_short_payload_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let records: Vec<_> = (0..5).map(|i| submitted("t", i)).collect();
        write_all(dir.path(), &records);

        let path = journal_path(dir.path());
        let full = std::fs::metadata(&path).unwrap().len();
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(full - 7).unwrap();
        drop(f);

        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.truncated_tail);
        assert_eq!(rec.records, records[..4]);
        let boundary: u64 = HEADER_LEN as u64
            + records[..4]
                .iter()
                .map(|r| encode_record_frame(r).unwrap().len() as u64)
                .sum::<u64>();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), boundary);
    }

    #[test]
    fn torn_tail_flipped_byte_in_last_frame_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let records: Vec<_> = (0..4).map(|i| submitted("t", i)).collect();
        write_all(dir.path(), &records);

        let path = journal_path(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 3;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();

        let (store, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.truncated_tail);
        assert_eq!(rec.records, records[..3]);
        // The store keeps working after the repair.
        store
            .append_durable_blocking(&submitted("again", 9))
            .unwrap();
        drop(store);
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.records.len(), 4);
        assert!(!rec.truncated_tail);
    }

    #[test]
    fn torn_tail_short_frame_header_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1), marker(2)]);
        let path = journal_path(dir.path());
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&[9, 9, 9]).unwrap();
        drop(f);
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.truncated_tail);
        assert_eq!(rec.records.len(), 2);
    }

    #[test]
    fn corrupt_middle_frame_refuses_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let records: Vec<_> = (0..4).map(|i| submitted("t", i)).collect();
        write_all(dir.path(), &records);

        let path = journal_path(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        let first = encode_record_frame(&records[0]).unwrap().len();
        // A byte inside the 2nd frame's payload.
        bytes[HEADER_LEN + first + FRAME_HEADER_LEN + 2] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();

        let msg = expect_storage_err(TaskStore::open(dir.path()));
        assert!(msg.contains("journal.bin"), "{msg}");
    }

    #[test]
    fn oversized_frame_length_bad_magic_and_format_are_refused() {
        // payload_len above the bound.
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1), marker(2)]);
        let path = journal_path(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        let huge = (MAX_FRAME_SIZE as u32) + 1;
        bytes[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&huge.to_le_bytes());
        bytes[HEADER_LEN + 4..HEADER_LEN + 8].copy_from_slice(&len_check(huge).to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        expect_storage_err(TaskStore::open(dir.path()));

        // Bad magic.
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1)]);
        let path = journal_path(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] = b'X';
        std::fs::write(&path, &bytes).unwrap();
        expect_storage_err(TaskStore::open(dir.path()));

        // Unknown store format version.
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1)]);
        let path = journal_path(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let msg = expect_storage_err(TaskStore::open(dir.path()));
        assert!(msg.contains("99"), "{msg}");
    }

    fn image_with(n: u64) -> SnapshotImage {
        let tasks: Vec<_> = (0..n)
            .map(|i| PersistedTaskEntry {
                task: task("snap"),
                priority: 1,
                sequence: i,
                state: TaskState::Queued,
                assigned_worker_id: None,
                submitted_at_utc: 5,
                retry_count: 1,
                failover_count: 2,
                evacuation_count: 0,
                rejection_count: 0,
                avoid_workers: vec![],
                adoptable_by_worker: None,
                fail_if_not_adopted: false,
                retry_history: vec![attempt()],
                result: None,
                error_message: None,
                cold_result: None,
                submitter_member_id: None,
            })
            .collect();
        SnapshotImage {
            next_sequence: n,
            terminal_order: vec![],
            tasks,
        }
    }

    #[test]
    fn compaction_then_appends_then_reopen_gives_full_state() {
        let dir = tempfile::tempdir().unwrap();
        let image = image_with(3);
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            for i in 0..5 {
                store.append_durable_blocking(&marker(i)).unwrap();
            }
            store.compact_blocking(image.clone()).unwrap();
            assert_eq!(store.journal_records(), 0);
            assert_eq!(store.journal_bytes(), HEADER_LEN as u64);
            store
                .append_durable_blocking(&submitted("after", 3))
                .unwrap();
            store.append(&marker(77)).unwrap();
        }
        assert!(!dir.path().join(SNAPSHOT_TMP_FILE).exists());
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.snapshot.as_ref(), Some(&image));
        assert_eq!(rec.records.len(), 2);
        assert_eq!(rec.records[1], marker(77));
    }

    #[test]
    fn compaction_thresholds_flag_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let opts = StoreOptions {
            compact_max_records: 3,
            ..StoreOptions::default()
        };
        let (store, _) = TaskStore::open_with(dir.path(), opts).unwrap();
        for i in 0..3 {
            store.append_durable_blocking(&marker(i)).unwrap();
        }
        assert!(!store.needs_compaction());
        store.append_durable_blocking(&marker(3)).unwrap();
        assert!(store.needs_compaction());
        store.compact_blocking(SnapshotImage::default()).unwrap();
        assert!(!store.needs_compaction());
    }

    #[test]
    fn second_open_fails_while_the_first_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let (first, _) = TaskStore::open(dir.path()).unwrap();
        let err = TaskStore::open(dir.path()).unwrap_err();
        match err {
            GridError::Config(msg) => assert!(msg.contains("store.lock"), "{msg}"),
            other => panic!("unexpected error {other:?}"),
        }
        drop(first);
        TaskStore::open(dir.path()).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn group_commit_shares_syncs_between_enqueued_appends() {
        const N: u64 = 1_000;
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = TaskStore::open(dir.path()).unwrap();
        let acks: Vec<_> = (0..N)
            .map(|i| store.append_durable(&marker(i)).unwrap())
            .collect();
        for res in join_all(acks).await {
            res.unwrap();
        }
        let syncs = store.sync_count();
        assert_eq!(store.journal_records(), N);
        assert!(syncs >= 1, "no sync happened");
        assert!(syncs <= N / 10, "{syncs} syncs for {N} appends");
        drop(store);
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.records.len() as u64, N);
    }

    #[test]
    fn a_durable_append_is_covered_by_a_sync_before_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = TaskStore::open(dir.path()).unwrap();
        let before = store.sync_count();
        store.append_durable_blocking(&marker(1)).unwrap();
        assert!(store.sync_count() > before);
        let before = store.sync_count();
        store.append(&marker(2)).unwrap();
        // A non-durable append alone never triggers a sync from the caller's side.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(store.sync_count(), before);
    }

    fn set_header_version(path: &Path, version: u32) {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[12..16].copy_from_slice(&version.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn journal_with_another_protocol_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1)]);
        let path = journal_path(dir.path());
        set_header_version(&path, PROTOCOL_VERSION_CURRENT + 1);

        let msg = expect_storage_err(TaskStore::open(dir.path()));
        assert!(msg.contains("journal.bin"), "{msg}");
        assert!(
            msg.contains(&format!(
                "protocol version {}",
                PROTOCOL_VERSION_CURRENT + 1
            )),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("protocol version {PROTOCOL_VERSION_CURRENT}")),
            "{msg}"
        );
    }

    #[test]
    fn empty_journal_and_snapshot_with_another_protocol_version_load() {
        let dir = tempfile::tempdir().unwrap();
        let image = image_with(2);
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            store.compact_blocking(image.clone()).unwrap();
        }
        let old = PROTOCOL_VERSION_CURRENT.saturating_sub(1);
        set_header_version(&dir.path().join(SNAPSHOT_FILE), old);
        set_header_version(&journal_path(dir.path()), old);

        let (store, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.snapshot.as_ref(), Some(&image));
        assert!(rec.records.is_empty());
        drop(store);

        // Both headers now carry the current version.
        for name in [SNAPSHOT_FILE, JOURNAL_FILE] {
            let bytes = std::fs::read(dir.path().join(name)).unwrap();
            let v = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
            assert_eq!(v, PROTOCOL_VERSION_CURRENT, "{name}");
        }
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.snapshot.as_ref(), Some(&image));
    }

    fn set_header_format(path: &Path, format: u32) {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[8..12].copy_from_slice(&format.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    /// Store format 2 appended `Task::workspace` (protocol 6), format 3 appended
    /// `TaskRequirements::vram_mb` (protocol 9) and format 4 appended the two `extensions` lists
    /// (protocol 10), so a clean shutdown under format 1, 2 or 3 still upgrades, and records of
    /// any old layout are refused.
    #[test]
    fn format_1_files_of_a_clean_shutdown_load_and_format_1_records_are_refused() {
        let old = PROTOCOL_VERSION_CURRENT - 1;
        for old_format in [1_u32, 2_u32, 3_u32] {
            let dir = tempfile::tempdir().unwrap();
            let image = image_with(2);
            {
                let (store, _) = TaskStore::open(dir.path()).unwrap();
                store.compact_blocking(image.clone()).unwrap();
            }
            for name in [SNAPSHOT_FILE, JOURNAL_FILE] {
                let path = dir.path().join(name);
                set_header_format(&path, old_format);
                set_header_version(&path, old);
            }
            let (store, rec) = TaskStore::open(dir.path()).unwrap();
            assert_eq!(rec.snapshot.as_ref(), Some(&image));
            assert!(rec.records.is_empty());
            drop(store);
            for name in [SNAPSHOT_FILE, JOURNAL_FILE] {
                let bytes = std::fs::read(dir.path().join(name)).unwrap();
                let format = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
                assert_eq!(format, STORE_FORMAT_VERSION, "{name} was rewritten");
            }

            // A journal that still holds old-format records is refused with the protocol message.
            let dir = tempfile::tempdir().unwrap();
            write_all(dir.path(), &[marker(1)]);
            let path = journal_path(dir.path());
            set_header_format(&path, old_format);
            set_header_version(&path, old);
            let msg = expect_storage_err(TaskStore::open(dir.path()));
            assert!(msg.contains("uncompacted records"), "{msg}");
        }

        // Neither a format of the future nor 0 is read.
        for format in [0, STORE_FORMAT_VERSION + 1] {
            let dir = tempfile::tempdir().unwrap();
            write_all(dir.path(), &[marker(1)]);
            set_header_format(&journal_path(dir.path()), format);
            let msg = expect_storage_err(TaskStore::open(dir.path()));
            assert!(msg.contains("store format version"), "{msg}");
        }
    }

    /// Format 4 -> 5 is purely additive at protocol version 10 (trailing
    /// `JournalRecord::TaskSubmitterRecorded` + optional JSON `submitter_member_id`). Both a
    /// clean-shutdown format-4 store and an uncompacted format-4 journal must open cleanly and
    /// upgrade their on-disk headers to format 5 before appending v5 records, while uncompacted
    /// format 1..=3 journals stay refused even if their protocol field says 10.
    #[test]
    fn format_4_clean_shutdown_and_uncompacted_journal_upgrade_to_format_5() {
        // 1. Clean shutdown at format 4, protocol 10 (and JSON snapshot lacking submitter_member_id).
        let dir = tempfile::tempdir().unwrap();
        let image = image_with(2);
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            store.compact_blocking(image.clone()).unwrap();
        }
        // Rewrite snapshot payload stripping optional `submitter_member_id` (simulating a v4 writer)
        // and stamp format = 4 on both snapshot.bin and journal.bin.
        {
            let mut v: serde_json::Value = serde_json::to_value(&image).unwrap();
            for entry in v["tasks"].as_array_mut().unwrap() {
                entry.as_object_mut().unwrap().remove("submitter_member_id");
            }
            let payload = serde_json::to_vec(&v).unwrap();
            let mut snap_bytes = header_bytes(SNAPSHOT_MAGIC, 1).to_vec();
            snap_bytes[8..12].copy_from_slice(&4u32.to_le_bytes());
            snap_bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
            snap_bytes.extend_from_slice(blake3::hash(&payload).as_bytes());
            snap_bytes.extend_from_slice(&payload);
            std::fs::write(dir.path().join(SNAPSHOT_FILE), snap_bytes).unwrap();
            set_header_format(&journal_path(dir.path()), 4);
        }
        {
            let (store, rec) = TaskStore::open(dir.path()).unwrap();
            assert_eq!(rec.snapshot.as_ref(), Some(&image));
            assert!(rec.records.is_empty());
            drop(store);
        }
        for name in [SNAPSHOT_FILE, JOURNAL_FILE] {
            let bytes = std::fs::read(dir.path().join(name)).unwrap();
            let format = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
            assert_eq!(
                format, STORE_FORMAT_VERSION,
                "{name} header was not upgraded from format 4 to {STORE_FORMAT_VERSION}"
            );
        }

        // 2. Uncompacted format 1..=5 journals stay refused even if protocol header claims current
        //    (format 6 changed `TaskResult` inside `JournalRecord::TaskCompleted`).
        for old_format in [1_u32, 2_u32, 3_u32, 4_u32, 5_u32] {
            let dir = tempfile::tempdir().unwrap();
            write_all(dir.path(), &[marker(1)]);
            set_header_format(&journal_path(dir.path()), old_format);
            let msg = expect_storage_err(TaskStore::open(dir.path()));
            assert!(msg.contains("uncompacted records"), "{msg}");
        }
    }

    /// Protocol 13 (design 0131) adds only new wire enum variants and keeps `Task`, `TaskResult`,
    /// and `JournalRecord` unchanged at store format 6. An uncompacted format-6 journal written by
    /// protocol 12 (v0.5.1) must open cleanly, keep every record, and upgrade its header to
    /// `PROTOCOL_VERSION_CURRENT` (13), while protocol 11 and protocol 14 stay refused.
    #[test]
    fn uncompacted_protocol_12_format_6_journal_upgrades_while_11_and_14_stay_refused() {
        let dir = tempfile::tempdir().unwrap();
        let records = [marker(10), marker(20), marker(30)];
        write_all(dir.path(), &records);
        let jpath = journal_path(dir.path());
        set_header_format(&jpath, STORE_FORMAT_VERSION);
        set_header_version(&jpath, MIN_COMPATIBLE_JOURNAL_PROTOCOL);

        {
            let (store, rec) = TaskStore::open(dir.path()).unwrap();
            assert_eq!(rec.records, records);
            assert!(!rec.truncated_tail);
            assert!(!rec.stale_journal_discarded);
            store.append_durable_blocking(&marker(40)).unwrap();
        }

        // On-disk header was stamped and synced to PROTOCOL_VERSION_CURRENT.
        let bytes = std::fs::read(&jpath).unwrap();
        assert_eq!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            STORE_FORMAT_VERSION
        );
        assert_eq!(
            u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            PROTOCOL_VERSION_CURRENT
        );
        let (_store, rec2) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(
            rec2.records,
            [marker(10), marker(20), marker(30), marker(40)]
        );

        // Protocol 11 (below MIN_COMPATIBLE_JOURNAL_PROTOCOL) and protocol 14 (future) stay refused.
        for bad_proto in [
            MIN_COMPATIBLE_JOURNAL_PROTOCOL - 1,
            PROTOCOL_VERSION_CURRENT + 1,
        ] {
            let bad_dir = tempfile::tempdir().unwrap();
            write_all(bad_dir.path(), &[marker(1)]);
            let p = journal_path(bad_dir.path());
            set_header_format(&p, STORE_FORMAT_VERSION);
            set_header_version(&p, bad_proto);
            let msg = expect_storage_err(TaskStore::open(bad_dir.path()));
            assert!(msg.contains("uncompacted records"), "{bad_proto}: {msg}");
            assert!(
                msg.contains(&format!("protocol version {bad_proto}")),
                "{bad_proto}: {msg}"
            );
        }
    }

    #[test]
    fn corrupt_snapshot_refuses_to_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            store.compact_blocking(image_with(1)).unwrap();
        }
        let path = dir.path().join(SNAPSHOT_FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 2;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        let msg = expect_storage_err(TaskStore::open(dir.path()));
        assert!(msg.contains("snapshot.bin"), "{msg}");
    }

    #[cfg(windows)]
    #[test]
    fn state_dir_gets_a_protected_dacl_and_its_files_inherit_it() {
        use rusty_grid_core::private_file::{current_user_sid, open_grants, read_dacl};
        let base = tempfile::tempdir().unwrap();
        // Like a home folder: Everyone and Users can read, with inheritance.
        let status = std::process::Command::new("icacls")
            .arg(base.path())
            .args(["/grant", "*S-1-1-0:(OI)(CI)R", "*S-1-5-32-545:(OI)(CI)R"])
            .status()
            .expect("icacls");
        assert!(status.success());
        let dir = base.path().join("state");
        let (store, _) = TaskStore::open(&dir).unwrap();
        store.compact_blocking(image_with(1)).unwrap();
        drop(store);

        let user = current_user_sid().unwrap();
        let (aces, protected) = read_dacl(&dir).unwrap();
        assert!(protected, "the state directory must not inherit");
        assert!(open_grants(&aces, &user).is_empty(), "{aces:?}");
        for name in [LOCK_FILE, JOURNAL_FILE, SNAPSHOT_FILE] {
            let (aces, _) = read_dacl(&dir.join(name)).unwrap();
            assert!(open_grants(&aces, &user).is_empty(), "{name}: {aces:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn state_dir_is_private_and_symlinks_are_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("state");
        let (store, _) = TaskStore::open(&dir).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(LOCK_FILE)), 0o600);
        assert_eq!(mode(&dir.join(JOURNAL_FILE)), 0o600);
        drop(store);

        let link = base.path().join("link");
        symlink(&dir, &link).unwrap();
        let msg = expect_storage_err(TaskStore::open(&link));
        assert!(msg.contains("symbolic link"), "{msg}");
    }

    // ---- review fixes -------------------------------------------------------------------

    fn rec_kinds(rec: &Recovered) -> Vec<&'static str> {
        rec.records
            .iter()
            .map(|r| match r {
                JournalRecord::TaskSubmitted { .. } => "TaskSubmitted",
                JournalRecord::TaskEvicted { .. } => "TaskEvicted",
                _ => "other",
            })
            .collect()
    }

    fn header_generation(path: &Path) -> u64 {
        let bytes = std::fs::read(path).unwrap();
        u64::from_le_bytes(bytes[16..24].try_into().unwrap())
    }

    fn fsync_kinds(dir: &Path) -> Vec<&'static str> {
        FSYNC_LOG
            .lock()
            .unwrap()
            .iter()
            .filter(|(d, _)| d == dir)
            .map(|(_, k)| *k)
            .collect()
    }

    fn assert_subsequence(log: &[&str], wanted: &[&str]) {
        let mut it = log.iter();
        for w in wanted {
            assert!(
                it.any(|k| k == w),
                "fsync kind {w:?} missing or out of order in {log:?}"
            );
        }
    }

    // A flipped bit in the length of a MIDDLE frame must not silently drop later frames.
    #[test]
    fn middle_frame_length_bitrot_is_refused_and_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let records: Vec<_> = (0..4).map(|i| submitted("t", i)).collect();
        write_all(dir.path(), &records);
        let path = journal_path(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        let first = encode_record_frame(&records[0]).unwrap().len();
        bytes[HEADER_LEN + first + 2] ^= 0x10; // length ~1 MiB, below MAX_FRAME_SIZE
        std::fs::write(&path, &bytes).unwrap();
        let msg = expect_storage_err(TaskStore::open(dir.path()));
        assert!(msg.contains("valid frame"), "{msg}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn zero_filled_tail_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1), marker(2)]);
        let path = journal_path(dir.path());
        let good = std::fs::metadata(&path).unwrap().len();
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&[0u8; 4096]).unwrap();
        drop(f);
        let (s, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.truncated_tail);
        assert_eq!(rec.records.len(), 2);
        drop(s);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), good);
    }

    #[test]
    fn hash_valid_undecodable_frame_is_refused_last_and_middle() {
        let bad = encode_frame(&[0xFFu8; 12]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1)]);
        let mut f = OpenOptions::new()
            .append(true)
            .open(journal_path(dir.path()))
            .unwrap();
        f.write_all(&bad).unwrap();
        drop(f);
        expect_storage_err(TaskStore::open(dir.path()));

        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1)]);
        let mut f = OpenOptions::new()
            .append(true)
            .open(journal_path(dir.path()))
            .unwrap();
        f.write_all(&bad).unwrap();
        f.write_all(&encode_record_frame(&marker(2)).unwrap())
            .unwrap();
        drop(f);
        expect_storage_err(TaskStore::open(dir.path()));
    }

    #[test]
    fn torn_or_zeroed_journal_headers_are_recreated() {
        for keep in [0usize, 3, 8, 10, 15, 23] {
            let dir = tempfile::tempdir().unwrap();
            drop(TaskStore::open(dir.path()).unwrap());
            let path = journal_path(dir.path());
            let f = OpenOptions::new().write(true).open(&path).unwrap();
            f.set_len(keep as u64).unwrap();
            drop(f);
            let (s, rec) = TaskStore::open(dir.path()).unwrap_or_else(|e| panic!("{keep}: {e}"));
            assert!(rec.records.is_empty());
            s.append_durable_blocking(&marker(1)).unwrap();
            drop(s);
            let (_s, rec) = TaskStore::open(dir.path()).unwrap();
            assert_eq!(rec.records.len(), 1, "keep={keep}");
        }
        for zeros in [16usize, HEADER_LEN, 4096] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(journal_path(dir.path()), vec![0u8; zeros]).unwrap();
            let (s, rec) = TaskStore::open(dir.path()).unwrap_or_else(|e| panic!("{zeros}: {e}"));
            assert!(rec.records.is_empty());
            s.append_durable_blocking(&marker(1)).unwrap();
        }
    }

    #[test]
    fn crash_after_tmp_before_rename_keeps_the_old_state() {
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1), marker(2)]);
        std::fs::write(dir.path().join(SNAPSHOT_TMP_FILE), b"half a snapshot").unwrap();
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.snapshot.is_none());
        assert_eq!(rec.records, vec![marker(1), marker(2)]);
        assert!(!dir.path().join(SNAPSHOT_TMP_FILE).exists());
    }

    #[test]
    fn crash_after_rename_before_reset_discards_the_stale_journal() {
        let dir = tempfile::tempdir().unwrap();
        let image = SnapshotImage {
            next_sequence: 3,
            ..Default::default()
        };
        let saved;
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            for i in 0..3 {
                store.append_durable_blocking(&submitted("x", i)).unwrap();
            }
            saved = std::fs::read(journal_path(dir.path())).unwrap();
            store.compact_blocking(image.clone()).unwrap();
        }
        assert_eq!(header_generation(&dir.path().join(SNAPSHOT_FILE)), 1);
        assert_eq!(header_generation(&journal_path(dir.path())), 1);
        // Put the pre-compaction journal (generation 0) back: the crash window.
        std::fs::write(journal_path(dir.path()), &saved).unwrap();
        let (store, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.snapshot.as_ref(), Some(&image));
        assert!(rec.records.is_empty());
        assert!(rec.stale_journal_discarded);
        store.append_durable_blocking(&marker(5)).unwrap();
        drop(store);
        assert_eq!(header_generation(&journal_path(dir.path())), 1);
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.records, vec![marker(5)]);
        assert!(!rec.stale_journal_discarded);
    }

    #[test]
    fn a_journal_newer_than_the_snapshot_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            store.compact_blocking(image_with(1)).unwrap();
            store.append_durable_blocking(&marker(1)).unwrap();
        }
        std::fs::remove_file(dir.path().join(SNAPSHOT_FILE)).unwrap();
        let msg = expect_storage_err(TaskStore::open(dir.path()));
        assert!(msg.contains("generation"), "{msg}");
    }

    #[tokio::test]
    async fn a_durable_future_created_first_lands_on_disk_first() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            let ack = store.append_durable(&submitted("first", 1)).unwrap();
            store.append(&marker(2)).unwrap();
            ack.await.unwrap();
        }
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec_kinds(&rec), ["TaskSubmitted", "TaskEvicted"]);
    }

    async fn every_waiter_gets_an_error(mode: u8) {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = TaskStore::open(dir.path()).unwrap();
        let store = Arc::new(store);
        store.shared.inject.store(mode, Ordering::SeqCst);
        let mut handles = Vec::new();
        for i in 0..600u64 {
            let s = Arc::clone(&store);
            handles.push(tokio::spawn(
                async move { s.append_durable(&marker(i))?.await },
            ));
        }
        for h in handles {
            let r = tokio::time::timeout(Duration::from_secs(10), h)
                .await
                .expect("a waiter hung")
                .unwrap();
            assert!(r.is_err(), "mode {mode}: a durable append succeeded");
        }
        let later = match store.append_durable(&marker(9999)) {
            Ok(ack) => ack.await,
            Err(e) => Err(e),
        };
        assert!(later.is_err());
        assert!(store.append(&marker(10000)).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_sync_failure_reaches_every_waiter() {
        every_waiter_gets_an_error(1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_writer_panic_reaches_every_waiter() {
        every_waiter_gets_an_error(2).await;
    }

    #[test]
    fn a_snapshot_with_a_20_mib_binary_result_compacts_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let t = task("big");
        let id = t.id;
        let result = TaskResult::success(Uuid::new_v4(), id, vec![0xFFu8; 20 << 20], 1, false);
        let image = SnapshotImage {
            next_sequence: 1,
            tasks: vec![PersistedTaskEntry {
                task: t,
                priority: 0,
                sequence: 0,
                state: TaskState::Completed,
                assigned_worker_id: None,
                submitted_at_utc: 0,
                retry_count: 0,
                failover_count: 0,
                evacuation_count: 0,
                rejection_count: 0,
                avoid_workers: vec![],
                adoptable_by_worker: None,
                fail_if_not_adopted: false,
                retry_history: vec![],
                result: Some(result),
                error_message: None,
                cold_result: None,
                submitter_member_id: None,
            }],
            terminal_order: vec![id],
        };
        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();
            store.compact_blocking(image.clone()).unwrap();
        }
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.snapshot.as_ref() == Some(&image));
    }

    // The documented pattern: enqueue under the lock, await after dropping it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn enqueue_under_a_lock_and_await_outside_batches_commits() {
        const N: u64 = 1_000;
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = TaskStore::open(dir.path()).unwrap();
        let store = Arc::new(store);
        let lock = Arc::new(Mutex::new(()));
        let mut hs = Vec::new();
        for i in 0..N {
            let (s, l) = (Arc::clone(&store), Arc::clone(&lock));
            hs.push(tokio::spawn(async move {
                let ack = {
                    let _g = l.lock().unwrap();
                    s.append_durable(&marker(i)).unwrap()
                };
                ack.await.unwrap();
            }));
        }
        for h in hs {
            h.await.unwrap();
        }
        let syncs = store.sync_count();
        assert!(syncs <= N / 2, "{syncs} syncs for {N} appends");
        drop(store);
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(rec.records.len() as u64, N);
    }

    #[test]
    fn fresh_open_syncs_the_journal_header_then_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        drop(TaskStore::open(dir.path()).unwrap());
        let log = fsync_kinds(dir.path());
        #[cfg(unix)]
        assert_subsequence(&log, &["journal_header", "journal_dir"]);
        #[cfg(not(unix))]
        assert_subsequence(&log, &["journal_header"]);
    }

    #[test]
    fn compaction_syncs_snapshot_then_directory_then_journal_reset() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = TaskStore::open(dir.path()).unwrap();
        store.append_durable_blocking(&marker(1)).unwrap();
        store.compact_blocking(image_with(1)).unwrap();
        let log = fsync_kinds(dir.path());
        #[cfg(unix)]
        assert_subsequence(
            &log,
            &[
                "journal_data",
                "snapshot_file",
                "snapshot_dir",
                "journal_reset",
            ],
        );
        #[cfg(not(unix))]
        assert_subsequence(&log, &["journal_data", "snapshot_file", "journal_reset"]);
    }

    // ---- recorded byte layout of the journal --------------------------------------------

    fn layout_task() -> Task {
        let mut t = Task::new(
            TaskSpec::command("echo", vec!["hi".into()]),
            TaskRequirements::generic(1, 10),
        );
        t.id = TaskId(Uuid::from_u128(1));
        t.created_at_utc = 1_700_000_000;
        t
    }

    fn layout_records() -> Vec<(&'static str, JournalRecord)> {
        let id = TaskId(Uuid::from_u128(1));
        let w = Uuid::from_u128(2);
        let attempt = RetryAttempt {
            attempt: 1,
            timestamp_utc: 42,
            failed_worker_id: Some(w),
            reason: "lost".into(),
            exit_code: Some(137),
            error: Some("killed".into()),
        };
        vec![
            (
                "TaskSubmitted",
                JournalRecord::TaskSubmitted {
                    task: Box::new(layout_task()),
                    priority: 9,
                    sequence: 7,
                    submitted_at_utc: 11,
                },
            ),
            (
                "TaskDispatched",
                JournalRecord::TaskDispatched {
                    task_id: id,
                    worker_id: w,
                    timestamp_utc: 12,
                },
            ),
            (
                "TaskRunning",
                JournalRecord::TaskRunning {
                    task_id: id,
                    worker_id: w,
                    timestamp_utc: 13,
                },
            ),
            (
                "CheckpointRecorded",
                JournalRecord::CheckpointRecorded {
                    task_id: id,
                    checkpoint: CheckpointData {
                        sequence: 3,
                        delta_state: vec![1u8, 2, 3].into(),
                        timestamp: 5,
                    },
                },
            ),
            (
                "TaskRequeued",
                JournalRecord::TaskRequeued {
                    task_id: id,
                    state: TaskState::Retrying,
                    retry_count: 2,
                    failover_count: 1,
                    evacuation_count: 3,
                    rejection_count: 4,
                    avoid_workers: vec![w],
                    retry_attempt: Some(attempt.clone()),
                    retry_delay_ms: Some(250),
                },
            ),
            (
                "TaskAdopted",
                JournalRecord::TaskAdopted {
                    task_id: id,
                    worker_id: w,
                    timestamp_utc: 14,
                },
            ),
            (
                "TaskTerminal",
                JournalRecord::TaskTerminal {
                    task_id: id,
                    state: TaskState::Failed,
                    assigned_worker_id: Some(w),
                    retry_count: 2,
                    failover_count: 1,
                    evacuation_count: 3,
                    rejection_count: 4,
                    retry_attempt: Some(attempt),
                    result: Some(TaskResult::failure(
                        w,
                        id,
                        1,
                        "out",
                        "err",
                        9,
                        Some("boom".into()),
                    )),
                    error_message: Some("boom".into()),
                    timestamp_utc: 15,
                },
            ),
            ("TaskEvicted", JournalRecord::TaskEvicted { task_id: id }),
            (
                "TaskSubmitterRecorded",
                JournalRecord::TaskSubmitterRecorded {
                    task_id: id,
                    member_id: "0123456789abcdef".into(),
                },
            ),
        ]
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Recorded bincode bytes of every `JournalRecord` variant (plus the file header). If this
    /// fails you changed the on-disk format: bump `STORE_FORMAT_VERSION`, then regenerate the
    /// file with `OX_BLESS_JOURNAL_LAYOUT=1 cargo test -p rusty_grid_master --lib store_layout`.
    #[test]
    fn store_layout_is_frozen() {
        let mut lines = vec![format!(
            "header {}",
            hex(&header_bytes(JOURNAL_MAGIC, 0)[..12])
        )];
        let states = [
            TaskState::Submitted,
            TaskState::Queued,
            TaskState::Scheduled,
            TaskState::Running,
            TaskState::Completed,
            TaskState::Failed,
            TaskState::Cancelled,
            TaskState::Retrying,
        ];
        lines.push(format!(
            "TaskState {}",
            hex(&bincode::serialize(&states).unwrap())
        ));
        for (name, rec) in layout_records() {
            lines.push(format!(
                "{name} {}",
                hex(&bincode::serialize(&rec).unwrap())
            ));
        }
        let actual = lines.join("\n") + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/journal_layout.txt");
        if std::env::var_os("OX_BLESS_JOURNAL_LAYOUT").is_some() {
            std::fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
            std::fs::write(path, &actual).unwrap();
        }
        let expected = include_str!("../tests/data/journal_layout.txt");
        assert_eq!(
            actual.replace("\r\n", "\n"),
            expected.replace("\r\n", "\n"),
            "journal byte layout changed: bump STORE_FORMAT_VERSION and re-bless"
        );
    }

    // A torn final frame whose payload embeds a valid frame is still a torn tail.
    #[test]
    fn torn_frame_with_an_embedded_frame_is_still_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1), marker(2)]);
        let inner = encode_record_frame(&marker(9)).unwrap();
        let outer = encode_record_frame(&JournalRecord::CheckpointRecorded {
            task_id: TaskId(Uuid::from_u128(7)),
            checkpoint: CheckpointData {
                sequence: 1,
                delta_state: inner.into(),
                timestamp: 5,
            },
        })
        .unwrap();
        let path = journal_path(dir.path());
        let good = std::fs::metadata(&path).unwrap().len();
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&outer[..outer.len() - 4]).unwrap();
        drop(f);
        let (s, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.truncated_tail);
        assert_eq!(rec.records.len(), 2);
        drop(s);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), good);
    }

    /// Builds the journal of `torn_tail_open_time`'s kind (one good record, then a damaged frame
    /// header and `tail`), opens it, and returns what the classification of the tail cost.
    fn torn_tail_scan_work(tail: &[u8]) -> (ScanWork, usize) {
        let dir = tempfile::tempdir().unwrap();
        write_all(dir.path(), &[marker(1)]);
        let mut damaged = Vec::new();
        // A damaged frame header (no valid check), then garbage.
        damaged.extend_from_slice(&((tail.len() + 1024) as u32).to_le_bytes());
        damaged.extend_from_slice(&[0xAB; 36]);
        damaged.extend_from_slice(tail);
        let mut f = OpenOptions::new()
            .append(true)
            .open(journal_path(dir.path()))
            .unwrap();
        f.write_all(&damaged).unwrap();
        drop(f);
        // The real open must still classify it as a torn tail.
        let (_s, rec) = TaskStore::open(dir.path()).unwrap();
        assert!(rec.truncated_tail);
        let mut work = ScanWork::default();
        let scan = valid_frame_follows_counted(&damaged, 0, &mut work);
        assert!(matches!(scan, Scan::Nothing), "no valid frame may follow");
        (work, damaged.len())
    }

    // Asserts the algorithm's cost (probes and hashed bytes), not wall-clock time: a timing
    // bound is flaky on a loaded CI host and says nothing about the complexity.
    #[test]
    fn classifying_a_damaged_tail_is_linear() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rnd = |n: usize| {
            (0..n)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect::<Vec<u8>>()
        };
        let patterned =
            |n: usize| -> Vec<u8> { [0u8, 0, 1, 0].iter().copied().cycle().take(n).collect() };
        let small = 2usize << 20;
        let cases: [(&str, Vec<u8>, Vec<u8>); 2] = [
            ("random", rnd(small), rnd(small * 4)),
            ("patterned", patterned(small), patterned(small * 4)),
        ];
        for (name, n_tail, n4_tail) in &cases {
            let (w1, len1) = torn_tail_scan_work(n_tail);
            let (w4, len4) = torn_tail_scan_work(n4_tail);
            for (w, len) in [(w1, len1), (w4, len4)] {
                // One probe per offset at most; hashing is capped at 4x the file plus 1 MiB.
                assert!(
                    w.probes <= len,
                    "{name}: {} probes over {len} bytes",
                    w.probes
                );
                assert!(
                    w.hashed_bytes <= 4 * len + (1 << 20),
                    "{name}: hashed {} bytes over {len} bytes",
                    w.hashed_bytes
                );
            }
            // Work on 4N bytes stays within a generous multiple of the work on N bytes
            // (4x expected; 8x allows for the constant 1 MiB budget term).
            assert!(
                w4.probes <= 8 * w1.probes.max(1),
                "{name}: probes grew {} -> {}",
                w1.probes,
                w4.probes
            );
            assert!(
                w4.hashed_bytes <= 8 * w1.hashed_bytes.max(1 << 20),
                "{name}: hashed bytes grew {} -> {}",
                w1.hashed_bytes,
                w4.hashed_bytes
            );
        }
    }

    #[test]
    fn append_durable_batch_writes_atomically_and_rejects_oversized_without_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let valid_task = submitted("batch-ok", 1);
        let valid_task_id = match &valid_task {
            JournalRecord::TaskSubmitted { task, .. } => task.id,
            _ => unreachable!(),
        };
        let valid_sub = JournalRecord::TaskSubmitterRecorded {
            task_id: valid_task_id,
            member_id: "aaaa111122223333".into(),
        };

        let oversized_task = JournalRecord::TaskSubmitted {
            task: Box::new(Task::new(
                rusty_grid_core::task::TaskSpec::Command {
                    program: "echo".into(),
                    args: vec!["x".repeat(MAX_FRAME_SIZE + 1024)],
                    env: std::collections::HashMap::new(),
                    working_dir: None,
                    stdin: None,
                },
                rusty_grid_core::task::TaskRequirements::generic(1, 60),
            )),
            priority: 0,
            sequence: 2,
            submitted_at_utc: 2,
        };
        let oversized_task_id = match &oversized_task {
            JournalRecord::TaskSubmitted { task, .. } => task.id,
            _ => unreachable!(),
        };
        let orphan_sub = JournalRecord::TaskSubmitterRecorded {
            task_id: oversized_task_id,
            member_id: "bbbb444455556666".into(),
        };

        {
            let (store, _) = TaskStore::open(dir.path()).unwrap();

            // Oversized first record must fail before sending anything (zero orphan second record).
            let err1 = store
                .append_durable_batch(&[&oversized_task, &orphan_sub])
                .expect_err("oversized first record must fail");
            assert!(matches!(err1, GridError::FrameTooLarge { .. }));
            assert_eq!(store.journal_records(), 0);
            assert_eq!(store.sync_count(), 0);

            // Oversized second record must also fail before sending anything (zero orphan first record).
            let err2 = store
                .append_durable_batch(&[&valid_task, &oversized_task])
                .expect_err("oversized second record must fail");
            assert!(matches!(err2, GridError::FrameTooLarge { .. }));
            assert_eq!(store.journal_records(), 0);
            assert_eq!(store.sync_count(), 0);

            // Valid paired batch writes both frames in one writer command and one sync.
            store
                .append_durable_batch(&[&valid_task, &valid_sub])
                .unwrap()
                .wait()
                .unwrap();
            assert_eq!(store.journal_records(), 2);
            assert_eq!(store.sync_count(), 1);
        }

        let (_store, recovered) = TaskStore::open(dir.path()).unwrap();
        assert_eq!(recovered.records, vec![valid_task, valid_sub]);
    }

    #[test]
    fn bug119_open_refuses_directory_at_lock_snapshot_tmp_or_journal_path() {
        for filename in [LOCK_FILE, SNAPSHOT_TMP_FILE, SNAPSHOT_FILE, JOURNAL_FILE] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(filename)).unwrap();
            let msg = expect_storage_err(TaskStore::open(dir.path()));
            assert!(
                msg.contains("not a regular file"),
                "expected non-regular file refusal for {filename}, got: {msg}"
            );
        }
    }

    #[test]
    fn bug119_write_snapshot_refuses_non_regular_dest_and_non_dir_store() {
        // 1. Directory occupying snapshot.bin must be refused before creating snapshot.bin.tmp.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(SNAPSHOT_FILE)).unwrap();
        let err = write_snapshot_file(dir.path(), 1, &SnapshotImage::default()).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "expected non-regular dest refusal, got: {err}"
        );
        assert!(
            !dir.path().join(SNAPSHOT_TMP_FILE).exists(),
            "write_snapshot_file must not leave snapshot.bin.tmp when snapshot.bin is non-regular"
        );

        // 2. Non-directory store path must be refused before staging.
        let parent = tempfile::tempdir().unwrap();
        let fake_dir = parent.path().join("not-a-dir");
        std::fs::write(&fake_dir, b"file").unwrap();
        let err = write_snapshot_file(&fake_dir, 1, &SnapshotImage::default()).unwrap_err();
        assert!(
            err.to_string().contains("not a directory"),
            "expected non-directory store refusal, got: {err}"
        );

        // 3. Snapshot file larger than the bounded read cap is refused from metadata before reading.
        let bounded_dir = tempfile::tempdir().unwrap();
        let snap = bounded_dir.path().join(SNAPSHOT_FILE);
        std::fs::write(&snap, vec![0u8; 128]).unwrap();
        let err = read_snapshot_bounded(&snap, 64)
            .err()
            .expect("oversized snapshot must be refused");
        assert!(
            err.to_string()
                .contains("exceeding the maximum snapshot size"),
            "expected bounded snapshot size error, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bug119_unix_open_refuses_symlink_and_fifo_store_files() {
        use std::sync::mpsc;

        // 1. Symlinks at lock, snapshot tmp, snapshot, or journal must be refused without touching targets.
        for filename in [LOCK_FILE, SNAPSHOT_TMP_FILE, SNAPSHOT_FILE, JOURNAL_FILE] {
            let dir = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let victim = outside.path().join("victim.bin");
            std::fs::write(&victim, b"keep-me").unwrap();
            std::os::unix::fs::symlink(&victim, dir.path().join(filename)).unwrap();

            let msg = expect_storage_err(TaskStore::open(dir.path()));
            assert!(
                msg.contains("symbolic link"),
                "expected symlink refusal for {filename}, got: {msg}"
            );
            assert_eq!(
                std::fs::read(&victim).unwrap(),
                b"keep-me",
                "TaskStore::open must not modify symlink target for {filename}"
            );
        }

        // 2. FIFOs at lock, snapshot, or journal must be refused promptly without blocking open().
        for filename in [LOCK_FILE, SNAPSHOT_FILE, JOURNAL_FILE] {
            let dir = tempfile::tempdir().unwrap();
            let fifo = dir.path().join(filename);
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("spawn mkfifo");
            assert!(status.success(), "mkfifo failed: {status:?}");

            let (tx, rx) = mpsc::channel();
            let store_dir = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let _ = tx.send(TaskStore::open(&store_dir).map(|_| ()));
            });
            let res = rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("TaskStore::open blocked on FIFO at {filename}"));
            let err = res.expect_err("TaskStore::open must refuse FIFO");
            assert!(
                err.to_string().contains("not a regular file"),
                "expected non-regular refusal for FIFO {filename}, got: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bug119_unix_write_snapshot_refuses_symlink_dest_and_tmp() {
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.bin");
        std::fs::write(&victim, b"untouched").unwrap();

        // Symlink at snapshot.bin
        let dir1 = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&victim, dir1.path().join(SNAPSHOT_FILE)).unwrap();
        let err = write_snapshot_file(dir1.path(), 1, &SnapshotImage::default()).unwrap_err();
        assert!(
            err.to_string().contains("symbolic link"),
            "expected symlink dest refusal, got: {err}"
        );
        assert!(!dir1.path().join(SNAPSHOT_TMP_FILE).exists());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");

        // Symlink at snapshot.bin.tmp
        let dir2 = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&victim, dir2.path().join(SNAPSHOT_TMP_FILE)).unwrap();
        let err = write_snapshot_file(dir2.path(), 1, &SnapshotImage::default()).unwrap_err();
        assert!(
            err.to_string().contains("symbolic link"),
            "expected symlink tmp refusal, got: {err}"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
    }

    #[cfg(windows)]
    #[test]
    fn bug119_windows_prepare_dir_refuses_existing_junction() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state-junction");

        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&state_dir)
            .arg(outside.path())
            .status()
            .expect("spawn cmd /C mklink /J");
        assert!(status.success(), "mklink /J failed: {status:?}");

        let msg = expect_storage_err(TaskStore::open(&state_dir));
        assert!(
            msg.contains("reparse point") || msg.contains("symbolic link"),
            "expected junction refusal, got: {msg}"
        );
    }

    #[test]
    fn test132_parse_snapshot_rejects_truncated_oversized_mismatched_and_invalid_json() {
        let path = Path::new("snapshot.bin");
        let valid_header = header_bytes(SNAPSHOT_MAGIC, 1).to_vec();

        // 1. Truncated frame header (< SNAPSHOT_FRAME_HEADER_LEN bytes after file header).
        let mut trunc = valid_header.clone();
        trunc.extend_from_slice(&[0u8; 4]);
        let err = match parse_snapshot(path, &trunc) {
            Err(e) => e,
            Ok(_) => panic!("expected truncated frame header error"),
        };
        assert!(
            err.to_string().contains("truncated frame header"),
            "got: {err}"
        );

        // 2. Declared frame length exceeds SNAPSHOT_MAX_BYTES.
        let mut too_big = valid_header.clone();
        too_big.extend_from_slice(&(SNAPSHOT_MAX_BYTES + 1).to_le_bytes());
        too_big.extend_from_slice(&[0u8; 32]);
        let err = match parse_snapshot(path, &too_big) {
            Err(e) => e,
            Ok(_) => panic!("expected oversized frame error"),
        };
        assert!(
            err.to_string().contains("frame length exceeds the maximum"),
            "got: {err}"
        );

        // 3. Declared frame length does not match actual trailing byte count.
        let mut mismatch = valid_header.clone();
        mismatch.extend_from_slice(&10u64.to_le_bytes());
        mismatch.extend_from_slice(&[0u8; 32]);
        mismatch.extend_from_slice(b"short");
        let err = match parse_snapshot(path, &mismatch) {
            Err(e) => e,
            Ok(_) => panic!("expected length mismatch error"),
        };
        assert!(
            err.to_string()
                .contains("frame length does not match the file size"),
            "got: {err}"
        );

        // 4. Valid BLAKE3 checksum over invalid JSON payload -> decode error.
        let bad_json = b"{not-valid-json";
        let mut bad = valid_header;
        bad.extend_from_slice(&(bad_json.len() as u64).to_le_bytes());
        bad.extend_from_slice(blake3::hash(bad_json).as_bytes());
        bad.extend_from_slice(bad_json);
        let err = match parse_snapshot(path, &bad) {
            Err(e) => e,
            Ok(_) => panic!("expected decode error"),
        };
        assert!(
            err.to_string().contains("cannot decode the snapshot"),
            "got: {err}"
        );
    }

    #[test]
    fn test132_parse_journal_rejects_short_bad_magic_and_recreates_all_zero_file() {
        let path = Path::new("journal.bin");

        // 1. Short file (< HEADER_LEN) with non-matching magic must be refused.
        let err = match parse_journal(path, b"NOPE", 0) {
            Err(e) => e,
            Ok(_) => panic!("expected bad magic error"),
        };
        assert!(err.to_string().contains("bad magic"), "got: {err}");

        // 2. All-zero file of length >= HEADER_LEN is classified as reset=true.
        let zeros = vec![0u8; HEADER_LEN + 16];
        let loaded = match parse_journal(path, &zeros, 0) {
            Ok(v) => v,
            Err(e) => panic!("all-zero journal should reset cleanly, got: {e}"),
        };
        assert!(loaded.reset);
        assert!(loaded.records.is_empty());
    }

    #[test]
    fn test132_prepare_dir_rejects_regular_file_and_tightens_loose_unix_dir_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("not_a_dir");
        std::fs::write(&file_path, b"occupied").unwrap();
        let err = match TaskStore::open(&file_path) {
            Err(e) => e,
            Ok(_) => panic!("expected not-a-directory error"),
        };
        assert!(
            err.to_string().contains("not a directory")
                || err
                    .to_string()
                    .contains("cannot create the state directory"),
            "expected not-a-directory error, got: {err}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let loose_dir = tmp.path().join("loose_state");
            std::fs::create_dir(&loose_dir).unwrap();
            std::fs::set_permissions(&loose_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let (_store, _) = TaskStore::open(&loose_dir).unwrap();
            let mode = std::fs::symlink_metadata(&loose_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o700,
                "loose state dir permissions must tighten to 0700"
            );
        }
    }

    #[test]
    fn test132_closed_store_refuses_append_and_compact_and_rolls_back_pending_count() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut store, _) = TaskStore::open(tmp.path()).unwrap();
        assert_eq!(store.dir(), tmp.path());
        assert!(format!("{store:?}").contains("TaskStore"));
        assert!(store.failure_reason().is_none());

        // Close writer channel & join thread to simulate a closed store handle.
        store.tx.take();
        if let Some(handle) = store.thread.take() {
            handle.join().unwrap();
        }

        let rec = JournalRecord::TaskSubmitterRecorded {
            task_id: TaskId::new(),
            member_id: "aaaa111122223333".into(),
        };
        let err_append = store.append_durable(&rec).unwrap_err();
        assert!(
            err_append.to_string().contains("closed"),
            "expected closed-store error on append_durable, got: {err_append}"
        );

        let err_compact = store.compact(SnapshotImage::default()).unwrap_err();
        assert!(
            err_compact.to_string().contains("closed"),
            "expected closed-store error on compact, got: {err_compact}"
        );
        assert_eq!(
            store.shared.pending_compactions.load(Ordering::Acquire),
            0,
            "failed compact send must roll back pending_compactions"
        );
    }

    #[test]
    fn test132_damaged_journal_tail_exceeding_scan_budget_is_refused_as_too_costly() {
        // Construct a journal whose corrupted tail contains repeated bogus frame headers whose
        // `len_check(len)` matches and points to ~256 KiB slices that fail BLAKE3, exhausting the
        // `4 * total + 1 MiB` hash budget in `valid_frame_follows_counted` -> `Scan::TooCostly`.
        let payload_len: usize = 256 * 1024;
        let fake_count: usize = 16;
        let mut bytes = header_bytes(JOURNAL_MAGIC, 0).to_vec();
        // Leading 1 byte of corruption so the parser enters damaged-tail scanning.
        bytes.push(0xFF);
        let len_u32 = payload_len as u32;
        let chk_u32 = len_check(len_u32);
        for _ in 0..fake_count {
            bytes.extend_from_slice(&len_u32.to_le_bytes());
            bytes.extend_from_slice(&chk_u32.to_le_bytes());
            bytes.extend_from_slice(&[0x5Au8; 32]); // bogus hash
        }
        // Pad enough trailing bytes so every synthetic header has `end <= total`.
        bytes.resize(bytes.len() + payload_len + 64, 0x11);

        let mut work = ScanWork::default();
        let scan = valid_frame_follows_counted(&bytes, HEADER_LEN, &mut work);
        assert!(
            matches!(scan, Scan::TooCostly),
            "expected Scan::TooCostly after exhausting scan budget (hashed={})",
            work.hashed_bytes
        );

        let err = match parse_journal(Path::new("journal.bin"), &bytes, 0) {
            Err(e) => e,
            Ok(_) => panic!("expected TooCostly error from parse_journal"),
        };
        assert!(
            err.to_string().contains("too large to classify"),
            "expected TooCostly error from parse_journal, got: {err}"
        );
    }

    #[test]
    fn ma3_parse_header_snapshot_and_journal_error_paths() {
        fn expect_err<T>(res: GridResult<T>) -> String {
            match res {
                Err(e) => e.to_string(),
                Ok(_) => panic!("expected storage parse error"),
            }
        }

        let p = Path::new("synthetic.bin");

        // 1. parse_header rejects empty, short, bad magic, and out-of-range store format versions.
        assert!(parse_header(p, SNAPSHOT_MAGIC, &[]).is_err());
        assert!(parse_header(p, SNAPSHOT_MAGIC, b"SHORT").is_err());
        let mut bad_magic = vec![0u8; HEADER_LEN];
        bad_magic[..8].copy_from_slice(b"NOTVALID");
        assert!(parse_header(p, SNAPSHOT_MAGIC, &bad_magic).is_err());

        for bad_fmt in [0u32, STORE_FORMAT_VERSION + 1, u32::MAX] {
            let mut hdr = vec![0u8; HEADER_LEN];
            hdr[..8].copy_from_slice(SNAPSHOT_MAGIC);
            hdr[8..12].copy_from_slice(&bad_fmt.to_le_bytes());
            let err = expect_err(parse_header(p, SNAPSHOT_MAGIC, &hdr));
            assert!(
                err.contains("store format version"),
                "unexpected err: {err}"
            );
        }

        // Helper for a valid header.
        let make_header = |magic: &[u8; 8], generation: u64| {
            let mut hdr = vec![0u8; HEADER_LEN];
            hdr[..8].copy_from_slice(magic);
            hdr[8..12].copy_from_slice(&STORE_FORMAT_VERSION.to_le_bytes());
            hdr[12..16].copy_from_slice(
                &rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT.to_le_bytes(),
            );
            hdr[16..24].copy_from_slice(&generation.to_le_bytes());
            hdr
        };

        // 2. parse_snapshot rejects truncated frame header, > SNAPSHOT_MAX_BYTES, size mismatch,
        //    checksum mismatch, and invalid JSON under valid BLAKE3.
        let mut snap_short = make_header(SNAPSHOT_MAGIC, 1);
        snap_short.extend_from_slice(&[0u8; 8]);
        assert!(expect_err(parse_snapshot(p, &snap_short)).contains("truncated frame header"));

        let mut snap_huge = make_header(SNAPSHOT_MAGIC, 1);
        snap_huge.extend_from_slice(&(SNAPSHOT_MAX_BYTES + 1).to_le_bytes());
        snap_huge.extend_from_slice(&[0u8; 32]);
        assert!(expect_err(parse_snapshot(p, &snap_huge)).contains("exceeds the maximum"));

        let mut snap_mismatch = make_header(SNAPSHOT_MAGIC, 1);
        snap_mismatch.extend_from_slice(&10u64.to_le_bytes());
        snap_mismatch.extend_from_slice(&[0u8; 32]);
        snap_mismatch.extend_from_slice(b"short");
        assert!(
            expect_err(parse_snapshot(p, &snap_mismatch)).contains("does not match the file size")
        );

        let mut snap_bad_hash = make_header(SNAPSHOT_MAGIC, 1);
        snap_bad_hash.extend_from_slice(&2u64.to_le_bytes());
        snap_bad_hash.extend_from_slice(&[0xffu8; 32]);
        snap_bad_hash.extend_from_slice(b"{}");
        assert!(expect_err(parse_snapshot(p, &snap_bad_hash)).contains("checksum mismatch"));

        let bad_json = b"{not-json";
        let mut snap_bad_json = make_header(SNAPSHOT_MAGIC, 1);
        snap_bad_json.extend_from_slice(&(bad_json.len() as u64).to_le_bytes());
        snap_bad_json.extend_from_slice(blake3::hash(bad_json).as_bytes());
        snap_bad_json.extend_from_slice(bad_json);
        assert!(
            expect_err(parse_snapshot(p, &snap_bad_json)).contains("cannot decode the snapshot")
        );

        // 3. parse_journal rejects non-magic short prefixes and discards stale generations.
        assert!(expect_err(parse_journal(p, b"NOPE", 0)).contains("bad magic"));

        let stale_hdr = make_header(JOURNAL_MAGIC, 2);
        let stale = parse_journal(p, &stale_hdr, 5).unwrap();
        assert!(stale.stale && stale.reset && stale.records.is_empty());
    }
}
