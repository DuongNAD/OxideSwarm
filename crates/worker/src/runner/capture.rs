//! Bounded stream capture, cancellation helpers, output artifact harvesting, and blob staging.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use rusty_grid_core::protocol::{OutputStream, WorkerMessage, MAX_LIVE_OUTPUT_CHUNK_BYTES};
use rusty_grid_core::task::{
    sha256_digest, Bytes, BytesMut, OutputArtifact, Task, TaskId, TaskResult,
    MAX_AGGREGATE_ARTIFACT_BYTES, MAX_OUTPUT_ARTIFACT_BYTES,
};

use crate::sandbox::{sanitize_relative_path, Sandbox, SandboxError};
use crate::staging::{collect_outputs_from_dir_pinned, materialize_inputs};

use super::{TaskRunner, EXIT_CODE_CANCELLED, EXIT_CODE_GENERAL_ERROR, EXIT_CODE_SUCCESS};

/// The notice inserted between the preserved head and tail when a capture exceeds its size limit.
pub(super) const TRUNCATION_NOTICE: &[u8] =
    b"\n[rusty_grid: output truncated after exceeding size limit]\n";

/// Maximum number of live output chunks queued per executing task (64 × 16 KiB = 1 MiB max).
pub(crate) const LIVE_QUEUE_CAPACITY: usize = 64;

/// Maximum time a partial line waits in the live-output staging buffer before flushing.
pub(crate) const LIVE_FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// Non-blocking per-task tee that emits [`WorkerMessage::TaskOutputChunk`] frames without ever
/// stalling child pipe draining or altering [`StreamCapture`] output (design 0109 D2).
#[derive(Clone)]
pub(crate) struct LiveOutputSink {
    worker_id: Uuid,
    task_id: TaskId,
    tx: mpsc::Sender<WorkerMessage>,
    next_seq: Arc<AtomicU64>,
}

impl LiveOutputSink {
    pub(crate) fn new(worker_id: Uuid, task_id: TaskId, tx: mpsc::Sender<WorkerMessage>) -> Self {
        Self {
            worker_id,
            task_id,
            tx,
            next_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    fn emit(&self, stream: OutputStream, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        for piece in data.chunks(MAX_LIVE_OUTPUT_CHUNK_BYTES) {
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let msg = WorkerMessage::TaskOutputChunk {
                worker_id: self.worker_id,
                task_id: self.task_id,
                stream,
                seq,
                bytes: Bytes::from(piece.to_vec()),
            };
            // Strictly non-blocking: drop excess live chunks rather than stalling pipe EOF.
            let _ = self.tx.try_send(msg);
        }
    }
}

/// Bytes captured from one output stream so far. Shared with the reader so that what has been
/// read is still there when the reader has to be abandoned (a timeout, or a background process
/// that never closes the pipe).
///
/// Keeps the first `max_bytes / 2` bytes in `head` and a rolling ring buffer of the last
/// `max_bytes - max_bytes / 2` bytes in `tail`, so both startup diagnostics and final test/build
/// summaries are preserved when a stream overflows `max_bytes`.
#[derive(Default)]
struct StreamCapture {
    head: BytesMut,
    tail: std::collections::VecDeque<u8>,
    truncated: bool,
}

impl StreamCapture {
    fn push(&mut self, chunk: &[u8], max_bytes: usize) {
        if chunk.is_empty() {
            return;
        }
        let head_cap = max_bytes / 2;
        let tail_cap = max_bytes - head_cap;

        let head_room = head_cap.saturating_sub(self.head.len());
        let to_head = chunk.len().min(head_room);
        if to_head > 0 {
            self.head.extend_from_slice(&chunk[..to_head]);
        }

        let rest = &chunk[to_head..];
        if rest.is_empty() {
            return;
        }
        if tail_cap == 0 {
            self.truncated = true;
            return;
        }
        if rest.len() >= tail_cap {
            if self.tail.len() + rest.len() > tail_cap {
                self.truncated = true;
            }
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - tail_cap..]);
        } else {
            let overflow = (self.tail.len() + rest.len()).saturating_sub(tail_cap);
            if overflow > 0 {
                self.truncated = true;
                self.tail.drain(..overflow);
            }
            self.tail.extend(rest);
        }
    }

    fn finish(mut self) -> (Bytes, bool) {
        if self.truncated {
            self.head.extend_from_slice(TRUNCATION_NOTICE);
        }
        let (s1, s2) = self.tail.as_slices();
        self.head.extend_from_slice(s1);
        self.head.extend_from_slice(s2);
        (self.head.freeze().into(), self.truncated)
    }
}

type SharedCapture = Arc<Mutex<StreamCapture>>;

/// Whether a failed metadata query means the declared output is simply not there.
fn output_is_missing(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// The error for a declared output whose metadata could not be read. Only a file that is not
/// there is "not produced"; any other error (access denied, a file being deleted, an invalid
/// name) says what the system answered, because the file may well exist.
fn output_stat_error_message(expected: &str, e: &std::io::Error) -> String {
    if output_is_missing(e) {
        format!("the task did not produce '{expected}'")
    } else {
        format!("could not examine '{expected}': {e}")
    }
}

fn lock_capture(capture: &SharedCapture) -> std::sync::MutexGuard<'_, StreamCapture> {
    capture
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Reads `reader` to EOF into `capture`, keeping at most `max_bytes` and draining the rest.
/// When `live` is `Some`, tees a non-blocking stream of `<= 16 KiB` chunks after updating
/// `capture` so Design 0022 head/tail output remains byte-for-byte invariant.
async fn read_into_capture<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
    capture: SharedCapture,
    live: Option<(OutputStream, LiveOutputSink)>,
) {
    use tokio::io::AsyncReadExt;

    let mut scratch = [0u8; 8192];
    let Some((stream, sink)) = live else {
        loop {
            match reader.read(&mut scratch).await {
                Ok(0) => break, // EOF reached
                Ok(n) => lock_capture(&capture).push(&scratch[..n], max_bytes),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    warn!(error = %e, "Task output stream read ended with error");
                    break;
                }
            }
        }
        return;
    };

    let mut staging: Vec<u8> = Vec::with_capacity(MAX_LIVE_OUTPUT_CHUNK_BYTES.min(8192));
    let mut flush_deadline: Option<tokio::time::Instant> = None;

    let flush_staging = |staging: &mut Vec<u8>, sink: &LiveOutputSink| {
        if !staging.is_empty() {
            sink.emit(stream, staging);
            staging.clear();
        }
    };

    loop {
        let read_res = match flush_deadline {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    res = reader.read(&mut scratch) => Some(res),
                    _ = tokio::time::sleep_until(deadline) => None,
                }
            }
            None => Some(reader.read(&mut scratch).await),
        };
        match read_res {
            None => {
                flush_staging(&mut staging, &sink);
                flush_deadline = None;
            }
            Some(Ok(0)) => {
                flush_staging(&mut staging, &sink);
                break; // EOF reached
            }
            Some(Ok(n)) => {
                let bytes = &scratch[..n];
                // 1. Update Design 0022 head/tail capture first.
                lock_capture(&capture).push(bytes, max_bytes);
                // 2. Stage and flush live chunks on `\n`, >= 16 KiB, or 100 ms idle.
                let has_newline = bytes.contains(&b'\n');
                staging.extend_from_slice(bytes);
                if has_newline || staging.len() >= MAX_LIVE_OUTPUT_CHUNK_BYTES {
                    flush_staging(&mut staging, &sink);
                    flush_deadline = None;
                } else if flush_deadline.is_none() && !staging.is_empty() {
                    flush_deadline = Some(tokio::time::Instant::now() + LIVE_FLUSH_INTERVAL);
                }
            }
            Some(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Some(Err(e)) => {
                flush_staging(&mut staging, &sink);
                warn!(error = %e, "Task output stream read ended with error");
                break;
            }
        }
    }
}

/// Reads an async stream into a bounded memory buffer without pipe deadlocks.
///
/// Continues draining the pipe to EOF even after the buffer is filled, ensuring
/// the child process does not block on write operations.
pub async fn read_bounded_stream<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    max_bytes: usize,
) -> (Bytes, bool) {
    let capture = SharedCapture::default();
    read_into_capture(reader, max_bytes, Arc::clone(&capture), None).await;
    let captured = std::mem::take(&mut *lock_capture(&capture));
    captured.finish()
}

/// The two output readers of a supervised process, with the buffers they fill.
pub(super) struct OutputReaders {
    stdout: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    stdout_capture: SharedCapture,
    stderr_capture: SharedCapture,
}

impl OutputReaders {
    #[allow(dead_code)]
    pub(super) fn spawn<Out, Err>(
        stdout: Option<Out>,
        stderr: Option<Err>,
        max_bytes: usize,
    ) -> Self
    where
        Out: tokio::io::AsyncRead + Unpin + Send + 'static,
        Err: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        Self::spawn_with_live(stdout, stderr, max_bytes, None)
    }

    pub(super) fn spawn_with_live<Out, Err>(
        stdout: Option<Out>,
        stderr: Option<Err>,
        max_bytes: usize,
        live_sink: Option<LiveOutputSink>,
    ) -> Self
    where
        Out: tokio::io::AsyncRead + Unpin + Send + 'static,
        Err: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        let stdout_capture = SharedCapture::default();
        let stderr_capture = SharedCapture::default();
        let stdout_live = live_sink.clone().map(|s| (OutputStream::Stdout, s));
        let stderr_live = live_sink.map(|s| (OutputStream::Stderr, s));
        Self {
            stdout: stdout.map(|pipe| {
                tokio::spawn(read_into_capture(
                    pipe,
                    max_bytes,
                    Arc::clone(&stdout_capture),
                    stdout_live,
                ))
            }),
            stderr: stderr.map(|pipe| {
                tokio::spawn(read_into_capture(
                    pipe,
                    max_bytes,
                    Arc::clone(&stderr_capture),
                    stderr_live,
                ))
            }),
            stdout_capture,
            stderr_capture,
        }
    }

    /// Waits until both pipes reached EOF, for at most `grace`. Returns whether they did.
    pub(super) async fn wait(&mut self, grace: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        for slot in [&mut self.stdout, &mut self.stderr] {
            if let Some(reader) = slot.as_mut() {
                if tokio::time::timeout_at(deadline, reader).await.is_err() {
                    return false;
                }
                *slot = None;
            }
        }
        true
    }

    /// Stops the readers (a reader that is still waiting for EOF is abandoned) and returns what
    /// they captured: `(stdout, stderr)`.
    pub(super) fn finish(mut self) -> (Bytes, Bytes) {
        self.abort();
        let take = |capture: &SharedCapture| std::mem::take(&mut *lock_capture(capture)).finish().0;
        (take(&self.stdout_capture), take(&self.stderr_capture))
    }

    pub(super) fn abort(&mut self) {
        for reader in [self.stdout.take(), self.stderr.take()]
            .into_iter()
            .flatten()
        {
            reader.abort();
        }
    }
}

impl Drop for OutputReaders {
    /// A run that is dropped mid-flight must not leave readers behind: a daemon that escaped the
    /// process tree could hold the pipes (and these tasks) open forever.
    fn drop(&mut self) {
        self.abort();
    }
}

/// Resolves with the reason once the task is cancelled (by the Master's `CancelTask` or by the
/// worker itself). It never resolves when there is no cancel channel, or when the sender was
/// dropped without sending: a sender that vanishes is not a cancellation, and treating it as one
/// used to kill healthy tasks and report them as cancelled.
pub(crate) async fn cancellation(slot: &mut Option<oneshot::Receiver<String>>) -> String {
    let Some(receiver) = slot.as_mut() else {
        return std::future::pending().await;
    };
    let outcome = receiver.await;
    // A completed receiver must not be polled again.
    *slot = None;
    match outcome {
        Ok(reason) => reason,
        Err(_) => std::future::pending().await,
    }
}

/// Checks whether `slot` has already received a cancellation signal without blocking.
/// As with [`cancellation`], a sender dropped without sending is ignored and clears `slot`.
pub(crate) fn check_cancelled_now(slot: &mut Option<oneshot::Receiver<String>>) -> Option<String> {
    let receiver = slot.as_mut()?;
    match receiver.try_recv() {
        Ok(reason) => {
            *slot = None;
            Some(reason)
        }
        Err(oneshot::error::TryRecvError::Closed) => {
            *slot = None;
            None
        }
        Err(oneshot::error::TryRecvError::Empty) => None,
    }
}

/// Aborts the wrapped task when dropped.
pub(super) struct AbortOnDrop(pub(super) JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `bytes` followed by `note`; a newline first when `bytes` is non-empty and does not end in one
/// and `note` does not start with one.
pub(crate) fn append_note(bytes: Bytes, note: &str) -> Bytes {
    let mut combined = BytesMut::from(bytes.as_bytes());
    if !combined.is_empty() && !combined.ends_with(b"\n") && !note.starts_with('\n') {
        combined.extend_from_slice(b"\n");
    }
    combined.extend_from_slice(note.as_bytes());
    combined.freeze().into()
}

/// Reads an output file produced by a task process.
///
/// Opens the path first without following symbolic links or blocking on FIFOs
/// (`O_NOFOLLOW | O_NONBLOCK` on Unix; `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS`
/// on Windows), inspects `file.metadata()` on the open handle to refuse symbolic links/reparse
/// points, non-regular files (such as FIFOs, character devices, or directories), and files whose
/// size exceeds `MAX_FRAME_SIZE` (64 MiB = 67,108,864 bytes) before reading, and bounds the read
/// with `AsyncReadExt::take(MAX_FRAME_SIZE as u64 + 1)` so a file that grows past the limit while
/// being read is also refused.
///
/// Returns `Ok(Some(Vec<u8>))` if the regular file exists, is within the frame limit,
/// and is read successfully.
/// Returns `Ok(None)` only if the file was not found (`ErrorKind::NotFound`).
/// Returns `Err(io::Error)` if reading failed for any other reason (e.g. symbolic link,
/// not a regular file, exceeds `MAX_FRAME_SIZE`, or permission denied).
#[cfg(any(feature = "3d", test))]
pub(crate) async fn read_output_file(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    }

    let file = match opts.open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "output path is a symbolic link (symbolic links are prohibited for security isolation): {}",
                    path.display()
                ),
            ));
        }
        Err(e) => return Err(e),
    };

    let meta = file.metadata().await?;

    #[cfg(windows)]
    let is_reparse = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    };
    #[cfg(not(windows))]
    let is_reparse = false;

    if meta.file_type().is_symlink() || is_reparse {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "output path is a symbolic link (symbolic links are prohibited for security isolation): {}",
                path.display()
            ),
        ));
    }

    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("output path is not a regular file: {}", path.display()),
        ));
    }

    let max_bytes = rusty_grid_core::protocol::MAX_FRAME_SIZE as u64;
    let size = meta.len();
    if size > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "output file '{}' is {} bytes, exceeding frame limit of {} bytes (64 MiB)",
                path.display(),
                size,
                max_bytes
            ),
        ));
    }

    let mut data = Vec::with_capacity(size as usize);
    use tokio::io::AsyncReadExt;
    file.take(max_bytes + 1).read_to_end(&mut data).await?;

    if (data.len() as u64) > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "output file '{}' is more than {} bytes, exceeding frame limit of {} bytes (64 MiB)",
                path.display(),
                max_bytes,
                max_bytes
            ),
        ));
    }

    Ok(Some(data))
}

impl TaskRunner {
    /// Extracts declared expected output artifacts from the sandbox before destruction.
    pub async fn harvest_output_artifacts(
        &self,
        sandbox: &Sandbox,
        expected_outputs: &[String],
        task_id: TaskId,
        process_failed: bool,
    ) -> Result<Vec<OutputArtifact>, String> {
        self.harvest_output_artifacts_from_dir(
            sandbox.path(),
            expected_outputs,
            task_id,
            process_failed,
        )
        .await
    }

    /// Extracts declared expected output artifacts from `root_dir` (either a task sandbox or a
    /// workspace tree directory).
    pub(super) async fn harvest_output_artifacts_from_dir(
        &self,
        root_dir: &Path,
        expected_outputs: &[String],
        task_id: TaskId,
        process_failed: bool,
    ) -> Result<Vec<OutputArtifact>, String> {
        if expected_outputs.is_empty() {
            return Ok(Vec::new());
        }
        let canonical_sandbox = tokio::fs::canonicalize(root_dir).await.map_err(|e| {
            format!(
                "failed to canonicalize sandbox root '{}': {e}",
                root_dir.display()
            )
        })?;

        let mut collected = Vec::new();
        let mut total_bytes: usize = 0;

        'outputs: for expected in expected_outputs {
            if let Ok(norm) = crate::sandbox::normalize_relative_path_str(expected) {
                if super::is_reserved_checkpoint_rel(&norm) {
                    warn!(task_id = %task_id, path = %expected, "Ignoring illegal expected output path targeting checkpoint directory");
                    return Err(format!(
                        "output artifact '{expected}' targets the reserved checkpoint directory"
                    ));
                }
            }
            let target = match sanitize_relative_path(root_dir, Path::new(expected)) {
                Ok(p) => p,
                Err(err) => {
                    warn!(task_id = %task_id, path = %expected, error = %err, "Ignoring illegal expected output path");
                    return Err(format!(
                        "output artifact '{expected}' resolves outside sandbox root"
                    ));
                }
            };

            // Verify every path component inside the sandbox (both intermediate directories and
            // the leaf) is neither a symbolic link nor a Windows reparse point (BUG-72).
            let rel_components: Vec<_> = target
                .strip_prefix(root_dir)
                .map_err(|_| format!("output artifact '{expected}' resolves outside sandbox root"))?
                .components()
                .collect();
            let mut cur = root_dir.to_path_buf();
            for (idx, comp) in rel_components.iter().enumerate() {
                cur.push(comp);
                let is_leaf = idx + 1 == rel_components.len();
                let meta = match tokio::fs::symlink_metadata(&cur).await {
                    Ok(m) => m,
                    Err(e) => {
                        if !output_is_missing(&e) {
                            warn!(task_id = %task_id, path = %expected, error = %e, "Could not examine a declared output artifact");
                        }
                        if !process_failed {
                            return Err(output_stat_error_message(expected, &e));
                        }
                        debug!(task_id = %task_id, path = %expected, error = %e, "Declared output artifact was not produced by failed task");
                        continue 'outputs;
                    }
                };
                if rusty_grid_core::fs_safety::is_link_or_reparse(&meta) {
                    warn!(task_id = %task_id, path = %expected, "Skipping output artifact: symlinks/reparse points are prohibited for security isolation");
                    return Err(if is_leaf {
                        format!(
                            "output artifact '{expected}' is a symbolic link (symbolic links are prohibited for security isolation)"
                        )
                    } else {
                        format!(
                            "output artifact '{expected}' traverses a symbolic link or reparse point (symbolic links are prohibited for security isolation)"
                        )
                    });
                }
                if !is_leaf && !meta.is_dir() {
                    if !process_failed {
                        return Err(format!(
                            "output artifact '{expected}' has a non-directory parent"
                        ));
                    }
                    continue 'outputs;
                }
            }

            // Fail-closed canonical containment check and canonical checkpoint guard.
            let canonical_target = match tokio::fs::canonicalize(&target).await {
                Ok(p) => p,
                Err(e) if output_is_missing(&e) && process_failed => continue,
                Err(e) => {
                    warn!(task_id = %task_id, path = %expected, error = %e, "Failed to canonicalize declared output artifact");
                    return Err(output_stat_error_message(expected, &e));
                }
            };
            if !canonical_target.starts_with(&canonical_sandbox) {
                warn!(task_id = %task_id, path = %expected, "Skipping output artifact: path resolves outside sandbox root");
                return Err(format!(
                    "output artifact '{expected}' resolves outside sandbox root"
                ));
            }
            if let Ok(canon_rel) = canonical_target.strip_prefix(&canonical_sandbox) {
                let canon_rel_str = canon_rel.to_string_lossy();
                if super::is_reserved_checkpoint_rel(&canon_rel_str) {
                    warn!(task_id = %task_id, path = %expected, "Skipping output artifact: canonical path targets checkpoint directory");
                    return Err(format!(
                        "output artifact '{expected}' targets the reserved checkpoint directory"
                    ));
                }
            }

            // Open via the shared no-follow regular-file helper (`O_NOFOLLOW | O_NONBLOCK` on
            // Unix; `FILE_FLAG_OPEN_REPARSE_POINT` + handle validation on Windows), then bound
            // the read against the open handle (BUG-72).
            let target_for_open = target.clone();
            let (file, meta) = match tokio::task::spawn_blocking(move || {
                rusty_grid_core::blob::open_regular_file_nofollow(&target_for_open)
            })
            .await
            {
                Ok(Ok((std_file, meta))) => (tokio::fs::File::from_std(std_file), meta),
                Ok(Err(e)) if output_is_missing(&e) && process_failed => continue,
                Ok(Err(e))
                    if e.kind() == std::io::ErrorKind::InvalidInput
                        && e.to_string().contains("symbolic link") =>
                {
                    warn!(task_id = %task_id, path = %expected, "Skipping output artifact: symlinks/reparse points are prohibited for security isolation");
                    return Err(format!(
                        "output artifact '{expected}' is a symbolic link (symbolic links are prohibited for security isolation)"
                    ));
                }
                Ok(Err(e))
                    if e.kind() == std::io::ErrorKind::InvalidInput
                        && e.to_string().contains("not a regular file") =>
                {
                    warn!(task_id = %task_id, path = %expected, "Skipping output artifact: path is not a regular file");
                    return Err(format!(
                        "output artifact '{expected}' is not a regular file"
                    ));
                }
                Ok(Err(e)) => {
                    warn!(task_id = %task_id, path = %expected, error = %e, "Failed to open output artifact file");
                    return Err(output_stat_error_message(expected, &e));
                }
                Err(join_err) => {
                    warn!(task_id = %task_id, path = %expected, error = %join_err, "Failed to open output artifact file");
                    return Err(format!(
                        "failed to read output artifact '{expected}': {join_err}"
                    ));
                }
            };

            let file_len = meta.len();
            if file_len > MAX_OUTPUT_ARTIFACT_BYTES as u64 {
                warn!(task_id = %task_id, path = %expected, size = file_len, "Skipping output artifact: exceeds single file limit");
                return Err(format!(
                    "output artifact '{expected}' is {file_len} bytes; exceeds single file limit of 10 MiB"
                ));
            }
            let size = file_len as usize;
            if total_bytes.saturating_add(size) > MAX_AGGREGATE_ARTIFACT_BYTES {
                warn!(task_id = %task_id, path = %expected, size = size, "Halting artifact collection: aggregate size exceeds 32 MiB limit");
                return Err(format!(
                    "output artifact '{expected}' causes aggregate size to exceed limit of 32 MiB"
                ));
            }

            let remaining_agg = MAX_AGGREGATE_ARTIFACT_BYTES.saturating_sub(total_bytes);
            let read_cap = MAX_OUTPUT_ARTIFACT_BYTES.min(remaining_agg);
            let mut data = Vec::with_capacity(size.min(read_cap));
            use tokio::io::AsyncReadExt;
            match file
                .take((read_cap as u64).saturating_add(1))
                .read_to_end(&mut data)
                .await
            {
                Ok(_) => {
                    if data.len() > MAX_OUTPUT_ARTIFACT_BYTES {
                        return Err(format!(
                            "output artifact '{expected}' is {} bytes; exceeds single file limit of 10 MiB",
                            data.len()
                        ));
                    }
                    if total_bytes.saturating_add(data.len()) > MAX_AGGREGATE_ARTIFACT_BYTES {
                        return Err(format!(
                            "output artifact '{expected}' causes aggregate size to exceed limit of 32 MiB"
                        ));
                    }
                    let sha256 = sha256_digest(&data);
                    let actual_len = data.len();
                    total_bytes += actual_len;
                    collected.push(OutputArtifact {
                        path: expected.clone(),
                        size: actual_len as u64,
                        sha256,
                        data: Bytes::from(data),
                    });
                }
                Err(err) => {
                    warn!(task_id = %task_id, path = %expected, error = %err, "Failed to read output artifact file");
                    return Err(format!(
                        "failed to read output artifact '{expected}': {err}"
                    ));
                }
            }
        }

        Ok(collected)
    }

    /// Harvests declared expected output artifacts from the sandbox and updates `TaskResult`.
    ///
    /// If harvesting fails (e.g. missing artifact, oversize, symlink, traversal), marks `result`
    /// as failed with `EXIT_CODE_GENERAL_ERROR`, appends diagnostic notes to stderr and error.
    pub(super) async fn harvest_and_apply_artifacts(
        &self,
        sandbox: &Sandbox,
        task: &Task,
        result: TaskResult,
        process_failed: bool,
    ) -> TaskResult {
        self.harvest_and_apply_artifacts_from_dir(sandbox.path(), task, result, process_failed)
            .await
    }

    pub(super) async fn harvest_and_apply_artifacts_from_dir(
        &self,
        root_dir: &Path,
        task: &Task,
        mut result: TaskResult,
        process_failed: bool,
    ) -> TaskResult {
        if task.expected_outputs.is_empty() {
            return result;
        }

        match self
            .harvest_output_artifacts_from_dir(
                root_dir,
                &task.expected_outputs,
                task.id,
                process_failed,
            )
            .await
        {
            Ok(artifacts) => {
                result.artifacts = artifacts;
            }
            Err(e) => {
                let message = format!("Output files: {e}");
                warn!(task_id = %task.id, error = %e, "Harvesting output artifacts failed");
                if result.exit_code == EXIT_CODE_SUCCESS {
                    result.exit_code = EXIT_CODE_GENERAL_ERROR;
                }
                result.stderr = append_note(result.stderr, &format!("[rusty_grid: {message}]\n"));
                result.error = Some(match result.error.take() {
                    Some(error) => format!("{error}; {message}"),
                    None => message,
                });
            }
        }
        result
    }

    /// Helper to stage files into sandbox before task execution.
    pub async fn prepare_staged_files(
        &self,
        sandbox: &Sandbox,
        task: &Task,
    ) -> Result<(), SandboxError> {
        if task.staged_files.is_empty() {
            return Ok(());
        }
        sandbox.stage_files(&task.staged_files).await
    }

    /// Places the task's blob inputs (`Task::inputs`) into the sandbox from the blob cache. The
    /// worker fetched them before the run; a blob that is not cached fails the task.
    pub async fn prepare_blob_inputs(&self, sandbox: &Sandbox, task: &Task) -> Result<(), String> {
        if task.inputs.is_empty() {
            return Ok(());
        }
        let cache = self.ensure_blob_cache().await?;
        let root = sandbox.path().to_path_buf();
        let inputs = task.inputs.clone();
        let placed =
            tokio::task::spawn_blocking(move || materialize_inputs(&root, &inputs, &cache))
                .await
                .map_err(|e| e.to_string())??;
        debug!(task_id = %task.id, files = placed, "Placed input files into the sandbox");
        Ok(())
    }

    /// Collects the files `Task::output_globs` and `extra_patterns` select into the blob cache
    /// and lists them in `result.outputs`. A cancelled run brings nothing back; a failure to
    /// collect fails the task, with the reason in its error and stderr.
    pub async fn collect_blob_outputs(
        &self,
        sandbox: &Sandbox,
        task: &Task,
        result: TaskResult,
        extra_patterns: &[String],
    ) -> TaskResult {
        self.collect_blob_outputs_from_dir(sandbox.path(), task, result, extra_patterns, true)
            .await
    }

    pub(super) async fn collect_blob_outputs_from_dir(
        &self,
        root_dir: &Path,
        task: &Task,
        mut result: TaskResult,
        extra_patterns: &[String],
        allow_move: bool,
    ) -> TaskResult {
        let patterns: Vec<String> = task
            .output_globs
            .iter()
            .chain(extra_patterns)
            .cloned()
            .collect();
        if patterns.is_empty() || result.exit_code == EXIT_CODE_CANCELLED {
            return result;
        }
        let collected = match self.ensure_blob_cache().await {
            Ok(cache) => {
                let root = root_dir.to_path_buf();
                let limits = self.config.output_limits;
                let process_failed = !result.is_success();
                let task_id = task.id;
                tokio::task::spawn_blocking(move || {
                    let (outputs, pin) = collect_outputs_from_dir_pinned(
                        &root,
                        &patterns,
                        &cache,
                        limits,
                        process_failed,
                        allow_move,
                    )?;
                    cache.keep_task_outputs(task_id, pin);
                    Ok(outputs)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
            }
            Err(e) => Err(e),
        };
        match collected {
            Ok(outputs) => result.outputs = outputs,
            Err(e) => {
                let message = format!("Output files: {e}");
                warn!(task_id = %task.id, error = %e, "Collecting output files failed");
                if result.exit_code == EXIT_CODE_SUCCESS {
                    result.exit_code = EXIT_CODE_GENERAL_ERROR;
                }
                result.stderr = append_note(result.stderr, &format!("[rusty_grid: {message}]\n"));
                result.error = Some(match result.error.take() {
                    Some(error) => format!("{error}; {message}"),
                    None => message,
                });
            }
        }
        result
    }
}

#[cfg(test)]
mod output_stat_error_tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn a_file_that_is_not_there_is_not_produced() {
        for kind in [ErrorKind::NotFound, ErrorKind::NotADirectory] {
            let e = Error::from(kind);
            assert!(output_is_missing(&e), "{kind:?}");
            assert_eq!(
                output_stat_error_message("out.txt", &e),
                "the task did not produce 'out.txt'"
            );
        }
    }

    #[test]
    fn any_other_error_names_what_the_system_answered() {
        for kind in [ErrorKind::PermissionDenied, ErrorKind::InvalidInput] {
            let e = Error::new(kind, "the system said no");
            assert!(!output_is_missing(&e), "{kind:?}");
            let message = output_stat_error_message("out.txt", &e);
            assert_eq!(message, "could not examine 'out.txt': the system said no");
            assert!(
                !message.contains("did not produce"),
                "the file may exist: {message}"
            );
        }
    }

    #[tokio::test]
    async fn a_declared_output_that_is_missing_still_fails_a_successful_task_only() {
        use crate::runner::RunnerConfig;
        use crate::sandbox::SandboxConfig;
        use rusty_grid_core::capabilities::WorkerCapabilities;
        use rusty_grid_core::task::TaskId;

        let dir = tempfile::tempdir().unwrap();
        let runner = TaskRunner::new(
            uuid::Uuid::new_v4(),
            WorkerCapabilities::default(),
            RunnerConfig::new(SandboxConfig::new(dir.path().join("base"))),
        );
        let id = TaskId::from_uuid(uuid::Uuid::new_v4());
        let wanted = vec!["out.txt".to_string()];

        let err = runner
            .harvest_output_artifacts_from_dir(dir.path(), &wanted, id, false)
            .await
            .unwrap_err();
        assert_eq!(err, "the task did not produce 'out.txt'");
        let none = runner
            .harvest_output_artifacts_from_dir(dir.path(), &wanted, id, true)
            .await
            .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn expected_outputs_reject_case_variant_and_dot_slash_checkpoint_paths() {
        use crate::runner::{RunnerConfig, PROCESS_CHECKPOINT_DIR_NAME};
        use crate::sandbox::SandboxConfig;
        use rusty_grid_core::capabilities::WorkerCapabilities;
        use rusty_grid_core::task::TaskId;

        let dir = tempfile::tempdir().unwrap();
        let cp_dir = dir.path().join(PROCESS_CHECKPOINT_DIR_NAME);
        std::fs::create_dir_all(&cp_dir).unwrap();
        std::fs::write(cp_dir.join("secret.txt"), b"top-secret").unwrap();

        let runner = TaskRunner::new(
            uuid::Uuid::new_v4(),
            WorkerCapabilities::default(),
            RunnerConfig::new(SandboxConfig::new(dir.path().join("base"))),
        );
        let id = TaskId::from_uuid(uuid::Uuid::new_v4());

        for bad_expected in [
            ".oxideswarm_checkpoint/secret.txt",
            ".OXIDESWARM_CHECKPOINT/secret.txt",
            "./.Oxideswarm_Checkpoint/secret.txt",
            ".\\.Oxideswarm_Checkpoint\\secret.txt",
            ".oxideswarm_chec\u{212a}point/secret.txt",
            "./.oxideswarm_chec\u{212a}point/secret.txt",
            ".oxide\u{017f}warm_checkpoint/secret.txt",
            ".\\.oxide\u{017f}warm_checkpoint\\secret.txt",
        ] {
            let err = runner
                .harvest_output_artifacts_from_dir(
                    dir.path(),
                    &[bad_expected.to_string()],
                    id,
                    false,
                )
                .await
                .unwrap_err();
            assert!(
                err.contains("reserved checkpoint directory"),
                "expected '{bad_expected}' to be rejected, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn live_output_tee_preserves_design_0022_head_tail_and_never_blocks_on_full_channel() {
        use tokio::io::AsyncWriteExt;

        // Build > 64 KiB payload with distinct bytes so head/tail truncation is exact.
        let mut payload = Vec::with_capacity(96 * 1024);
        for i in 0..3072u32 {
            payload.extend_from_slice(format!("line-{i:04}-payload-abcdef0123456789\n").as_bytes());
        }
        let max_bytes = 8 * 1024;

        // Reference Design 0022 capture without live sink.
        let (baseline_bytes, baseline_trunc) =
            read_bounded_stream(std::io::Cursor::new(payload.clone()), max_bytes).await;
        assert!(baseline_trunc);

        // Live sink with tiny capacity = 2 and NO reader draining it: must drop cleanly without
        // stalling EOF, and final capture must equal `baseline_bytes` byte-for-byte.
        let (tx, mut rx) = mpsc::channel(2);
        let sink = LiveOutputSink::new(Uuid::new_v4(), TaskId::new(), tx);
        let (mut writer, reader) = tokio::io::duplex(4096);
        let payload_write = payload.clone();
        let writer_task = tokio::spawn(async move {
            writer.write_all(&payload_write).await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let capture = SharedCapture::default();
        tokio::time::timeout(
            Duration::from_secs(5),
            read_into_capture(
                reader,
                max_bytes,
                Arc::clone(&capture),
                Some((OutputStream::Stdout, sink)),
            ),
        )
        .await
        .expect("full live output channel must never stall pipe draining");
        writer_task.await.unwrap();

        let (live_bytes, live_trunc) = std::mem::take(&mut *lock_capture(&capture)).finish();
        assert_eq!(live_trunc, baseline_trunc);
        assert_eq!(
            live_bytes.as_bytes(),
            baseline_bytes.as_bytes(),
            "Design 0022 head/tail output must remain byte-for-byte identical with live tee"
        );

        let mut received = 0usize;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerMessage::TaskOutputChunk {
                    stream, bytes, seq, ..
                } => {
                    assert_eq!(stream, OutputStream::Stdout);
                    assert!(seq >= 1);
                    assert!(bytes.len() <= MAX_LIVE_OUTPUT_CHUNK_BYTES);
                    received += 1;
                }
                other => panic!("unexpected msg: {other:?}"),
            }
        }
        assert_eq!(received, 2, "only channel capacity chunks were buffered");
    }

    #[tokio::test]
    async fn live_output_tee_flushes_newline_immediately_and_partial_line_after_interval() {
        use tokio::io::AsyncWriteExt;

        let (tx, mut rx) = mpsc::channel(16);
        let sink = LiveOutputSink::new(Uuid::new_v4(), TaskId::new(), tx);
        let (mut writer, reader) = tokio::io::duplex(4096);
        let capture = SharedCapture::default();
        let reader_task = tokio::spawn(read_into_capture(
            reader,
            64 * 1024,
            Arc::clone(&capture),
            Some((OutputStream::Stdout, sink)),
        ));

        // Newline flushes immediately without waiting for EOF.
        writer.write_all(b"first line\n").await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("newline chunk must flush before EOF")
            .expect("chunk");
        match first {
            WorkerMessage::TaskOutputChunk {
                stream, seq, bytes, ..
            } => {
                assert_eq!(stream, OutputStream::Stdout);
                assert_eq!(seq, 1);
                assert_eq!(bytes.as_bytes(), b"first line\n");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Partial line without newline flushes after LIVE_FLUSH_INTERVAL (~100 ms).
        writer.write_all(b"progress 50%\r").await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("partial line must flush via LIVE_FLUSH_INTERVAL")
            .expect("chunk");
        match second {
            WorkerMessage::TaskOutputChunk {
                stream, seq, bytes, ..
            } => {
                assert_eq!(stream, OutputStream::Stdout);
                assert_eq!(seq, 2);
                assert_eq!(bytes.as_bytes(), b"progress 50%\r");
            }
            other => panic!("unexpected {other:?}"),
        }

        drop(writer);
        reader_task.await.unwrap();
    }

    fn try_create_dir_link_or_junction(target: &std::path::Path, link: &std::path::Path) -> bool {
        #[cfg(unix)]
        {
            crate::sandbox::try_create_test_symlink_dir(target, link)
        }
        #[cfg(windows)]
        {
            // Prefer an unprivileged NTFS junction so this test exercises reparse-point
            // rejection on standard Windows accounts without SeCreateSymbolicLinkPrivilege.
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status();
            if matches!(status, Ok(s) if s.success()) {
                return true;
            }
            crate::sandbox::try_create_test_symlink_dir(target, link)
        }
    }

    #[tokio::test]
    async fn bug72_harvest_rejects_linked_ancestors_and_files() {
        use crate::runner::{RunnerConfig, PROCESS_CHECKPOINT_DIR_NAME};
        use crate::sandbox::SandboxConfig;
        use rusty_grid_core::capabilities::WorkerCapabilities;
        use rusty_grid_core::task::TaskId;

        let dir = tempfile::tempdir().unwrap();
        let cp_dir = dir.path().join(PROCESS_CHECKPOINT_DIR_NAME);
        std::fs::create_dir_all(&cp_dir).unwrap();
        std::fs::write(cp_dir.join("state.bin"), b"checkpoint-data").unwrap();

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("external.txt"), b"external-data").unwrap();

        let runner = TaskRunner::new(
            uuid::Uuid::new_v4(),
            WorkerCapabilities::default(),
            RunnerConfig::new(SandboxConfig::new(dir.path().join("base"))),
        );
        let id = TaskId::from_uuid(uuid::Uuid::new_v4());

        // 1. Linked intermediate directory pointing to `.oxideswarm_checkpoint` must be refused.
        let alias_cp = dir.path().join("out_cp_alias");
        if try_create_dir_link_or_junction(&cp_dir, &alias_cp) {
            let err = runner
                .harvest_output_artifacts_from_dir(
                    dir.path(),
                    &["out_cp_alias/state.bin".to_string()],
                    id,
                    false,
                )
                .await
                .unwrap_err();
            assert!(
                err.contains("symbolic link") || err.contains("reserved checkpoint"),
                "linked ancestor into checkpoint dir must be refused, got: {err}"
            );
        }

        // 2. Linked intermediate directory pointing outside the sandbox must be refused.
        let alias_out = dir.path().join("out_external");
        if try_create_dir_link_or_junction(outside.path(), &alias_out) {
            let err = runner
                .harvest_output_artifacts_from_dir(
                    dir.path(),
                    &["out_external/external.txt".to_string()],
                    id,
                    false,
                )
                .await
                .unwrap_err();
            assert!(
                err.contains("symbolic link") || err.contains("outside sandbox"),
                "linked ancestor outside sandbox must be refused, got: {err}"
            );
        }

        // 3. Direct file symlink must be refused.
        let direct_link = dir.path().join("direct_link.txt");
        if crate::sandbox::try_create_test_symlink_file(
            &outside.path().join("external.txt"),
            &direct_link,
        ) {
            let err = runner
                .harvest_output_artifacts_from_dir(
                    dir.path(),
                    &["direct_link.txt".to_string()],
                    id,
                    false,
                )
                .await
                .unwrap_err();
            assert!(
                err.contains("symbolic link"),
                "direct file symlink must be refused, got: {err}"
            );
        }

        // 4. Legitimate nested regular file still harvests cleanly.
        let real_sub = dir.path().join("real_sub");
        std::fs::create_dir_all(&real_sub).unwrap();
        std::fs::write(real_sub.join("result.txt"), b"clean-artifact").unwrap();
        let ok = runner
            .harvest_output_artifacts_from_dir(
                dir.path(),
                &["real_sub/result.txt".to_string()],
                id,
                false,
            )
            .await
            .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].data.as_slice(), b"clean-artifact");
        assert_eq!(ok[0].size, 14);
    }
}
