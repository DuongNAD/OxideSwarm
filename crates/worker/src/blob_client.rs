//! The worker's side of blob transfer (`rusty_grid_core::blob_transfer`): fetching the input
//! blobs of a task that its cache lacks before the run, and uploading the output blobs the Master
//! lacks after it. Design record: `docs/design/0006-content-addressed-data-plane.md`.
//!
//! A [`BlobClient`] belongs to one session: it exists only while the worker is connected to a
//! Master that announced `master_features::BLOBS`, its requests go out on the session's data
//! queue (the data stream of a QUIC connection, so transfers never delay heartbeats on the
//! control stream), and the session loop hands it every `MasterMessage::BlobReply`. When the
//! session ends, waiting requests fail at once.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, Semaphore};
use tracing::debug;

use rusty_grid_core::blob::{
    open_regular_file_nofollow, BlobId, InputSource, TreeManifest, MAX_MANIFEST_BYTES,
};
use rusty_grid_core::blob_transfer::{
    download_blob, for_each_concurrently, missing_blobs, upload_blob, BlobChannel, BlobError,
    BlobReply, BlobRequest, MAX_IN_FLIGHT_REQUESTS,
};
use rusty_grid_core::protocol::WorkerMessage;
use rusty_grid_core::task::{Task, TaskResult, WorkspaceSource};

use crate::blob_cache::{BlobCache, CachePin};
use crate::runner::{append_note, EXIT_CODE_GENERAL_ERROR};

/// How long one blob request may wait for its reply before the transfer is given up.
pub const BLOB_REPLY_TIMEOUT: Duration = Duration::from_secs(120);

/// Sends blob requests to the Master over one session and matches the replies.
pub struct BlobClient {
    outbound: mpsc::Sender<WorkerMessage>,
    in_flight: Semaphore,
    pending: Mutex<HashMap<u64, oneshot::Sender<BlobReply>>>,
    next_id: AtomicU64,
    closed: AtomicBool,
}

impl BlobClient {
    /// A client that sends its requests into `outbound` (the session's data queue).
    pub fn new(outbound: mpsc::Sender<WorkerMessage>) -> Arc<Self> {
        Arc::new(Self {
            outbound,
            in_flight: Semaphore::new(MAX_IN_FLIGHT_REQUESTS),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        })
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<BlobReply>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands the reply to request `request_id` to whoever waits for it. False when nobody does
    /// (it timed out, or the id is unknown).
    pub fn deliver(&self, request_id: u64, reply: BlobReply) -> bool {
        match self.pending().remove(&request_id) {
            Some(waiter) => waiter.send(reply).is_ok(),
            None => false,
        }
    }

    /// Fails every request still waiting, and every later one (the session ended).
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.in_flight.close();
        self.pending().clear();
    }

    /// True once [`BlobClient::close`] was called or the underlying outbound channel closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.outbound.is_closed()
    }

    async fn call_with_timeout(
        &self,
        request: BlobRequest,
        timeout: Duration,
    ) -> Result<BlobReply, BlobError> {
        let _permit =
            self.in_flight.acquire().await.map_err(|_| {
                BlobError::Transport("the connection to the master ended".to_string())
            })?;
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        // Check `closed` while holding `pending` so `close()` cannot clear the map between the
        // check and `insert`, which would otherwise orphan the waiter until timeout.
        {
            let mut pending = self.pending();
            if self.closed.load(Ordering::Acquire) {
                return Err(BlobError::Transport(
                    "the connection to the master ended".to_string(),
                ));
            }
            pending.insert(request_id, tx);
        }
        let mut guard = PendingGuard {
            client: self,
            request_id,
            active: true,
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let message = WorkerMessage::BlobRequest {
            request_id,
            request,
        };
        match tokio::time::timeout_at(deadline, self.outbound.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(BlobError::Transport(
                    "the connection to the master ended".to_string(),
                ));
            }
            Err(_) => {
                return Err(BlobError::Transport(format!(
                    "sending a blob request to the master timed out after {}s",
                    timeout.as_secs()
                )));
            }
        }
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(reply)) => {
                guard.active = false;
                Ok(reply)
            }
            Ok(Err(_)) => Err(BlobError::Transport(
                "the connection to the master ended".to_string(),
            )),
            Err(_) => Err(BlobError::Transport(format!(
                "the master did not answer a blob request within {}s",
                timeout.as_secs()
            ))),
        }
    }
}

/// Removes an in-flight request id from `BlobClient::pending` on drop (cancellation, timeout, or
/// send failure) so cancelled callers never leak entries in the session map.
struct PendingGuard<'a> {
    client: &'a BlobClient,
    request_id: u64,
    active: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.client.pending().remove(&self.request_id);
        }
    }
}

impl BlobChannel for BlobClient {
    async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
        self.call_with_timeout(request, BLOB_REPLY_TIMEOUT).await
    }
}

/// Makes sure every blob `task`'s inputs (and workspace source tree, if any) need is in `cache`,
/// fetching the missing ones through `client`, and pins them all for the run (the returned guard).
/// Tree manifests are fetched first, then the files they list.
pub async fn fetch_task_inputs(
    task: &Task,
    client: Option<&BlobClient>,
    cache: &Arc<BlobCache>,
) -> Result<CachePin, String> {
    let mut pin = cache.pin([]);
    let mut top: Vec<(BlobId, u64)> = Vec::with_capacity(task.inputs.len() + 1);
    for input in &task.inputs {
        match input.source {
            InputSource::File { id, size, .. } => top.push((id, size)),
            InputSource::Tree {
                manifest,
                manifest_size,
            } => {
                if manifest_size > MAX_MANIFEST_BYTES {
                    return Err(format!(
                        "input '{}': directory manifest size ({manifest_size} bytes) exceeds limit ({MAX_MANIFEST_BYTES} bytes)",
                        input.path
                    ));
                }
                top.push((manifest, manifest_size));
            }
        }
    }
    if let Some(ws) = &task.workspace {
        if let Some(WorkspaceSource::Tree {
            manifest,
            manifest_size,
        }) = &ws.source
        {
            if *manifest_size > MAX_MANIFEST_BYTES {
                return Err(format!(
                    "workspace '{}': directory manifest size ({manifest_size} bytes) exceeds limit ({MAX_MANIFEST_BYTES} bytes)",
                    ws.name
                ));
            }
            top.push((*manifest, *manifest_size));
        }
    }
    pin.extend(top.iter().map(|(id, _)| *id));
    fetch_missing(top, client, cache).await?;

    for input in &task.inputs {
        let InputSource::Tree { manifest, .. } = input.source else {
            continue;
        };
        let reader = Arc::clone(cache);
        let bytes = tokio::task::spawn_blocking(move || {
            reader.read_verified(&manifest, MAX_MANIFEST_BYTES)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("input '{}': directory manifest: {e}", input.path))?;
        let tree =
            TreeManifest::decode(&bytes).map_err(|e| format!("input '{}': {e}", input.path))?;
        let files: Vec<(BlobId, u64)> = tree.files().iter().map(|f| (f.id, f.size)).collect();
        pin.extend(files.iter().map(|(id, _)| *id));
        fetch_missing(files, client, cache)
            .await
            .map_err(|e| format!("input '{}': {e}", input.path))?;
    }

    if let Some(ws) = &task.workspace {
        if let Some(WorkspaceSource::Tree { manifest, .. }) = &ws.source {
            let manifest = *manifest;
            let reader = Arc::clone(cache);
            let bytes = tokio::task::spawn_blocking(move || {
                reader.read_verified(&manifest, MAX_MANIFEST_BYTES)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("workspace '{}': directory manifest: {e}", ws.name))?;
            let tree = TreeManifest::decode(&bytes)
                .map_err(|e| format!("workspace '{}': {e}", ws.name))?;
            let files: Vec<(BlobId, u64)> = tree.files().iter().map(|f| (f.id, f.size)).collect();
            pin.extend(files.iter().map(|(id, _)| *id));
            fetch_missing(files, client, cache)
                .await
                .map_err(|e| format!("workspace '{}': {e}", ws.name))?;
        }
    }
    Ok(pin)
}

async fn fetch_missing(
    blobs: Vec<(BlobId, u64)>,
    client: Option<&BlobClient>,
    cache: &Arc<BlobCache>,
) -> Result<(), String> {
    let mut seen = HashSet::new();
    let missing: Vec<(BlobId, u64)> = blobs
        .into_iter()
        .filter(|(id, _)| seen.insert(*id) && !cache.contains(id))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let Some(client) = client else {
        return Err(format!(
            "{} input blobs are not in this worker's cache, and it is not connected to a master with a blob store to fetch them from",
            missing.len()
        ));
    };
    let count = missing.len();
    let bytes = for_each_concurrently(missing, |(id, size)| fetch_one(client, cache, id, size))
        .await
        .map_err(|e| format!("fetching inputs from the master failed: {e}"))?;
    debug!(blobs = count, bytes, "Fetched input blobs from the master");
    Ok(())
}

struct TempPartFile {
    path: std::path::PathBuf,
    adopted: bool,
}

impl Drop for TempPartFile {
    fn drop(&mut self) {
        if !self.adopted {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

async fn fetch_one(
    client: &BlobClient,
    cache: &Arc<BlobCache>,
    id: BlobId,
    size: u64,
) -> Result<u64, BlobError> {
    let path = cache.temp_path();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let std_file = opts.open(&path)?;
    let mut tmp = TempPartFile {
        path,
        adopted: false,
    };
    let mut file = tokio::fs::File::from_std(std_file);
    let bytes = download_blob(client, id, Some(size), &mut file).await?;
    file.sync_all().await?;
    drop(file);
    cache.adopt(&tmp.path, id, size)?;
    tmp.adopted = true;
    Ok(bytes)
}

/// Uploads the output blobs of `result` that the Master lacks, from `cache`. Without a client
/// (the Master has no blob store) outputs the task asked for fail it, and outputs it did not ask
/// for (a `RustCompilation`'s artifacts) are dropped with a note in stderr. A failed upload fails
/// the task: its outputs could not be handed to the client.
pub async fn upload_task_outputs(
    task: &Task,
    result: &mut TaskResult,
    client: Option<&BlobClient>,
    cache: &Arc<BlobCache>,
) {
    let _task_pin = cache.take_task_outputs(task.id);
    if result.outputs.is_empty() {
        return;
    }
    let Some(client) = client else {
        let count = result.outputs.len();
        result.outputs.clear();
        let note = format!(
            "{count} output files were not returned: the master has no blob store (start it with `oxideswarm master`, which keeps one)"
        );
        if task.output_globs.is_empty() {
            result.stderr = append_note(std::mem::take(&mut result.stderr), &note);
        } else {
            fail(result, note);
        }
        return;
    };

    let mut seen = HashSet::new();
    let blobs: Vec<(BlobId, u64)> = result
        .outputs
        .iter()
        .filter(|f| seen.insert(f.id))
        .map(|f| (f.id, f.size))
        .collect();
    let _pin = cache.pin(blobs.iter().map(|(id, _)| *id));
    let ids: Vec<BlobId> = blobs.iter().map(|(id, _)| *id).collect();
    let uploaded = async {
        let missing: HashSet<BlobId> = missing_blobs(client, &ids).await?.into_iter().collect();
        let todo: Vec<(BlobId, u64)> = blobs
            .into_iter()
            .filter(|(id, _)| missing.contains(id))
            .collect();
        for_each_concurrently(todo, |(id, size)| upload_one(client, cache, id, size)).await
    }
    .await;
    match uploaded {
        Ok(bytes) => debug!(task_id = %task.id, bytes, "Uploaded output blobs to the master"),
        Err(e) => {
            result.outputs.clear();
            fail(
                result,
                format!("uploading output files to the master failed: {e}"),
            );
        }
    }
}

async fn upload_one(
    client: &BlobClient,
    cache: &BlobCache,
    id: BlobId,
    size: u64,
) -> Result<u64, BlobError> {
    let path = cache.object_path(&id);
    let std_file = tokio::task::spawn_blocking(move || open_regular_file_nofollow(&path))
        .await
        .map_err(|e| BlobError::Transport(format!("opening output blob {id} failed: {e}")))?
        .map_err(|e| {
            BlobError::Transport(format!(
                "output blob {id} is no longer in the worker's cache ({e}); raise `worker --blob-cache-mb`"
            ))
        })?
        .0;
    let file = tokio::fs::File::from_std(std_file);
    upload_blob(client, id, size, file).await
}

fn fail(result: &mut TaskResult, message: String) {
    if result.exit_code == 0 {
        result.exit_code = EXIT_CODE_GENERAL_ERROR;
    }
    result.stderr = append_note(std::mem::take(&mut result.stderr), &message);
    result.error = Some(match result.error.take() {
        Some(error) => format!("{error}; {message}"),
        None => message,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::blob::{BlobFile, TaskInput};
    use rusty_grid_core::task::{TaskRequirements, TaskSpec};
    use uuid::Uuid;

    /// Serves the client's requests from an in-memory map, the way the Master's store would.
    fn spawn_master(
        mut requests: mpsc::Receiver<WorkerMessage>,
        client: Arc<BlobClient>,
        blobs: Arc<Mutex<HashMap<BlobId, Vec<u8>>>>,
        reads: Arc<AtomicU64>,
    ) {
        tokio::spawn(async move {
            let mut uploads: HashMap<BlobId, Vec<u8>> = HashMap::new();
            while let Some(WorkerMessage::BlobRequest {
                request_id,
                request,
            }) = requests.recv().await
            {
                let reply = match request {
                    BlobRequest::Missing { ids } => {
                        let blobs = blobs.lock().unwrap();
                        BlobReply::Missing {
                            ids: ids
                                .into_iter()
                                .filter(|id| !blobs.contains_key(id))
                                .collect(),
                        }
                    }
                    BlobRequest::Read {
                        id,
                        offset,
                        max_len,
                    } => {
                        reads.fetch_add(1, Ordering::Relaxed);
                        match blobs.lock().unwrap().get(&id) {
                            Some(data) => {
                                let end = (offset as usize + max_len as usize).min(data.len());
                                BlobReply::Chunk {
                                    id,
                                    offset,
                                    total_size: data.len() as u64,
                                    data: data[offset as usize..end].to_vec().into(),
                                }
                            }
                            None => BlobReply::NotFound { id },
                        }
                    }
                    BlobRequest::Write {
                        id,
                        total_size,
                        data,
                        ..
                    } => {
                        let buf = uploads.entry(id).or_default();
                        buf.extend_from_slice(data.as_bytes());
                        let received = buf.len() as u64;
                        if received == total_size {
                            blobs
                                .lock()
                                .unwrap()
                                .insert(id, uploads.remove(&id).unwrap());
                        }
                        BlobReply::Written {
                            id,
                            received,
                            complete: received == total_size,
                        }
                    }
                };
                client.deliver(request_id, reply);
            }
        });
    }

    fn task_with(inputs: Vec<TaskInput>) -> Task {
        Task::new(
            TaskSpec::command("true", vec![]),
            TaskRequirements::generic(1, 10),
        )
        .with_inputs(inputs)
    }

    #[tokio::test]
    async fn inputs_are_fetched_once_then_served_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = BlobCache::open(dir.path(), 1 << 30).unwrap();
        let blobs = Arc::new(Mutex::new(HashMap::new()));
        let reads = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel(16);
        let client = BlobClient::new(tx);
        spawn_master(
            rx,
            Arc::clone(&client),
            Arc::clone(&blobs),
            Arc::clone(&reads),
        );

        let main = b"fn main() {}".to_vec();
        let tree = TreeManifest::new(vec![BlobFile {
            path: "src/main.rs".into(),
            id: BlobId::of(&main),
            size: main.len() as u64,
            executable: false,
        }])
        .unwrap();
        let encoded = tree.encode();
        let manifest = BlobId::of(&encoded);
        blobs
            .lock()
            .unwrap()
            .insert(BlobId::of(&main), main.clone());
        blobs.lock().unwrap().insert(manifest, encoded.clone());
        let task = task_with(vec![TaskInput::tree(
            "proj",
            manifest,
            encoded.len() as u64,
        )]);

        let pin = fetch_task_inputs(&task, Some(&client), &cache)
            .await
            .unwrap();
        assert!(cache.contains(&manifest) && cache.contains(&BlobId::of(&main)));
        let first_reads = reads.load(Ordering::Relaxed);
        assert_eq!(first_reads, 2);
        drop(pin);

        // Same inputs again: nothing crosses the wire.
        fetch_task_inputs(&task, Some(&client), &cache)
            .await
            .unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), first_reads);

        // A cached input needs no master at all; a missing one does.
        fetch_task_inputs(&task, None, &cache).await.unwrap();
        let other = task_with(vec![TaskInput::file("x", BlobId::of(b"x"), 1, false)]);
        assert!(fetch_task_inputs(&other, None, &cache)
            .await
            .unwrap_err()
            .contains("not connected"));
    }

    #[tokio::test]
    async fn outputs_the_master_lacks_are_uploaded_and_requested_outputs_need_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let cache = BlobCache::open(dir.path(), 1 << 30).unwrap();
        let blobs = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel(16);
        let client = BlobClient::new(tx);
        spawn_master(
            rx,
            Arc::clone(&client),
            Arc::clone(&blobs),
            Arc::new(AtomicU64::new(0)),
        );

        let produced = dir.path().join("artifact.bin");
        std::fs::write(&produced, b"compiled artifact").unwrap();
        let (id, size) = cache.insert_file(&produced, true).unwrap();
        let task = task_with(vec![]).with_output_glob("artifact.bin");
        let output = BlobFile {
            path: "artifact.bin".into(),
            id,
            size,
            executable: false,
        };

        let mut result = TaskResult::success(Uuid::new_v4(), task.id, "", 1, false)
            .with_outputs(vec![output.clone()]);
        upload_task_outputs(&task, &mut result, Some(&client), &cache).await;
        assert!(result.is_success(), "{:?}", result.error);
        assert_eq!(
            blobs.lock().unwrap().get(&id).unwrap(),
            b"compiled artifact"
        );

        let mut no_store = TaskResult::success(Uuid::new_v4(), task.id, "", 1, false)
            .with_outputs(vec![output.clone()]);
        upload_task_outputs(&task, &mut no_store, None, &cache).await;
        assert!(
            !no_store.is_success(),
            "requested outputs that cannot be returned fail the task"
        );
        assert!(no_store.outputs.is_empty());

        let implicit = task_with(vec![]);
        let mut compiled = TaskResult::success(Uuid::new_v4(), implicit.id, "", 1, false)
            .with_outputs(vec![output]);
        upload_task_outputs(&implicit, &mut compiled, None, &cache).await;
        assert!(
            compiled.is_success(),
            "unrequested artifacts are only noted"
        );
        assert!(compiled.stderr_str().contains("not returned"));
    }

    #[tokio::test]
    async fn a_closed_session_fails_waiting_requests_at_once() {
        let (tx, mut rx) = mpsc::channel(4);
        let client = BlobClient::new(tx);
        let waiter = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.call(BlobRequest::Missing { ids: vec![] }).await })
        };
        assert!(rx.recv().await.is_some());
        client.close();
        let outcome = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("no wait for the reply timeout")
            .unwrap();
        assert!(outcome.is_err());
        let later = tokio::time::timeout(
            Duration::from_secs(5),
            client.call(BlobRequest::Missing { ids: vec![] }),
        )
        .await
        .expect("a closed client answers at once");
        assert!(later.is_err());
    }

    #[tokio::test]
    async fn output_files_remain_pinned_between_collection_and_upload() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel(32);
        let client = BlobClient::new(tx);
        spawn_master(
            rx,
            Arc::clone(&client),
            Arc::clone(&blobs),
            Arc::new(AtomicU64::new(0)),
        );

        let mut runner_cfg = crate::runner::RunnerConfig::default();
        runner_cfg.sandbox_config.base_dir = dir.path().to_path_buf();
        // Bound the worker cache at 1 KiB while the task produces 4 files of 512 B (2 KiB total).
        runner_cfg.blob_cache_bytes = 1024;
        let runner = crate::runner::TaskRunner::new(
            Uuid::new_v4(),
            rusty_grid_core::capabilities::WorkerCapabilities::new(
                "test", 1, 1024, false, false, None,
            ),
            runner_cfg.clone(),
        );
        let cache = runner.blob_cache().unwrap();

        let task = task_with(vec![]).with_output_glob("out/*");
        let mut sandbox = crate::sandbox::Sandbox::create(&runner_cfg.sandbox_config, task.id)
            .await
            .unwrap();
        std::fs::create_dir_all(sandbox.path().join("out")).unwrap();
        for i in 0..4u8 {
            std::fs::write(
                sandbox.path().join("out").join(format!("f{i}.bin")),
                vec![i + 1; 512],
            )
            .unwrap();
        }

        let initial = TaskResult::success(runner.worker_id(), task.id, "", 1, false);
        let mut result = runner
            .collect_blob_outputs(&sandbox, &task, initial, &[])
            .await;
        let _ = sandbox.destroy().await;
        assert_eq!(result.outputs.len(), 4);

        // Another task finishing on the worker calls `evict_to_fit` before `upload_task_outputs`.
        assert_eq!(
            cache.evict_to_fit(),
            0,
            "collected output files must stay pinned until their upload finishes"
        );

        upload_task_outputs(&task, &mut result, Some(&client), &cache).await;
        assert!(result.is_success(), "{:?}", result.error);
        assert_eq!(blobs.lock().unwrap().len(), 4);

        // Once the upload is complete, the output pin is released and `evict_to_fit` can reclaim space.
        assert!(
            cache.evict_to_fit() >= 2,
            "output pin must be released after upload finishes"
        );

        // A failed upload (closed session) also releases the output pin on return.
        let failed_task = task_with(vec![]).with_output_glob("out/*");
        let mut sandbox =
            crate::sandbox::Sandbox::create(&runner_cfg.sandbox_config, failed_task.id)
                .await
                .unwrap();
        std::fs::create_dir_all(sandbox.path().join("out")).unwrap();
        for i in 0..4u8 {
            std::fs::write(
                sandbox.path().join("out").join(format!("g{i}.bin")),
                vec![i + 10; 512],
            )
            .unwrap();
        }
        let initial = TaskResult::success(runner.worker_id(), failed_task.id, "", 1, false);
        let mut failed_res = runner
            .collect_blob_outputs(&sandbox, &failed_task, initial, &[])
            .await;
        let _ = sandbox.destroy().await;
        cache.evict_to_fit();
        for out in &failed_res.outputs {
            assert!(
                cache.contains(&out.id),
                "pinned output of failed_task must survive evict_to_fit"
            );
        }
        client.close();
        upload_task_outputs(&failed_task, &mut failed_res, Some(&client), &cache).await;
        assert!(!failed_res.is_success());
        assert!(
            cache.evict_to_fit() >= 2,
            "output pin must be released even when upload fails"
        );

        // A suppressed result (where upload is skipped) releases the pin via `release_task_outputs`.
        let suppressed_task = task_with(vec![]).with_output_glob("out/*");
        let mut sandbox =
            crate::sandbox::Sandbox::create(&runner_cfg.sandbox_config, suppressed_task.id)
                .await
                .unwrap();
        std::fs::create_dir_all(sandbox.path().join("out")).unwrap();
        for i in 0..4u8 {
            std::fs::write(
                sandbox.path().join("out").join(format!("h{i}.bin")),
                vec![i + 20; 512],
            )
            .unwrap();
        }
        let initial = TaskResult::success(runner.worker_id(), suppressed_task.id, "", 1, false);
        let suppressed_res = runner
            .collect_blob_outputs(&sandbox, &suppressed_task, initial, &[])
            .await;
        let _ = sandbox.destroy().await;
        cache.evict_to_fit();
        for out in &suppressed_res.outputs {
            assert!(
                cache.contains(&out.id),
                "pinned output of suppressed_task must survive evict_to_fit"
            );
        }
        runner.release_task_outputs(suppressed_task.id);
        assert!(
            cache.evict_to_fit() >= 2,
            "output pin must be released when result is suppressed"
        );
    }

    #[tokio::test]
    async fn session_limits_concurrent_requests_in_flight() {
        use std::sync::atomic::AtomicUsize;

        let (tx, mut rx) = mpsc::channel(128);
        let client = BlobClient::new(tx);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));

        let responder_client = Arc::clone(&client);
        let responder_in_flight = Arc::clone(&in_flight);
        let responder_peak = Arc::clone(&peak_in_flight);
        tokio::spawn(async move {
            while let Some(WorkerMessage::BlobRequest { request_id, .. }) = rx.recv().await {
                let current = responder_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                responder_peak.fetch_max(current, Ordering::SeqCst);
                let client = Arc::clone(&responder_client);
                let in_flight = Arc::clone(&responder_in_flight);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    client.deliver(request_id, BlobReply::Missing { ids: vec![] });
                });
            }
        });

        let mut handles = Vec::with_capacity(100);
        for _ in 0..100 {
            let client = Arc::clone(&client);
            handles.push(tokio::spawn(async move {
                client.call(BlobRequest::Missing { ids: vec![] }).await
            }));
        }
        for handle in handles {
            let reply = handle.await.unwrap().expect("request finishes");
            assert_eq!(reply, BlobReply::Missing { ids: vec![] });
        }

        let peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(
            peak <= MAX_IN_FLIGHT_REQUESTS,
            "saw {peak} concurrent requests in flight, limit is {MAX_IN_FLIGHT_REQUESTS}"
        );
    }

    #[tokio::test]
    async fn cancelling_fetch_task_inputs_removes_partial_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = BlobCache::open(dir.path(), 1 << 30).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let client = BlobClient::new(tx);

        let data = vec![0x5au8; rusty_grid_core::blob_transfer::BLOB_CHUNK_BYTES + 1024];
        let id = BlobId::of(&data);
        let (first_chunk_written_tx, first_chunk_written_rx) = oneshot::channel::<()>();

        let responder_client = Arc::clone(&client);
        let responder_data = data.clone();
        tokio::spawn(async move {
            let mut held_second_request = None;
            let mut notify = Some(first_chunk_written_tx);
            while let Some(WorkerMessage::BlobRequest {
                request_id,
                request,
            }) = rx.recv().await
            {
                if let BlobRequest::Read {
                    id,
                    offset,
                    max_len,
                } = request
                {
                    if offset == 0 {
                        let end = (max_len as usize).min(responder_data.len());
                        responder_client.deliver(
                            request_id,
                            BlobReply::Chunk {
                                id,
                                offset: 0,
                                total_size: responder_data.len() as u64,
                                data: responder_data[..end].to_vec().into(),
                            },
                        );
                    } else {
                        // Chunk 0 has been written to `.part`; hold chunk 1 so cancellation drops `fetch_one`.
                        held_second_request = Some(request_id);
                        if let Some(tx) = notify.take() {
                            let _ = tx.send(());
                        }
                    }
                }
            }
            let _ = held_second_request;
        });

        let task = task_with(vec![TaskInput::file(
            "large.bin",
            id,
            data.len() as u64,
            false,
        )]);

        // 1. Polling `fetch_task_inputs` once and dropping it immediately (before any reply)
        //    must not leak empty `.part` files in `tmp/` (F5).
        let (noop_tx, mut noop_rx) = mpsc::channel(256);
        let noop_client = BlobClient::new(noop_tx);
        for _ in 0..100 {
            let mut fut = Box::pin(fetch_task_inputs(&task, Some(&noop_client), &cache));
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            let _ = std::future::Future::poll(fut.as_mut(), &mut cx);
            drop(fut);
            while noop_rx.try_recv().is_ok() {}
        }
        tokio::task::yield_now().await;
        assert_eq!(
            std::fs::read_dir(dir.path().join("tmp")).unwrap().count(),
            0,
            "dropping fetch_task_inputs after one poll must not leak .part files in tmp/"
        );

        // 2. Cancelling after chunk 0 is written to `.part` while chunk 1 is in flight must
        //    also remove the partial `.part` file from `tmp/`.
        let fetch = fetch_task_inputs(&task, Some(&client), &cache);
        tokio::select! {
            res = fetch => panic!("fetch should not complete before cancellation: {res:?}"),
            _ = first_chunk_written_rx => {}
        }

        let remaining_tmp = std::fs::read_dir(dir.path().join("tmp")).unwrap().count();
        assert_eq!(
            remaining_tmp, 0,
            "cancelling a fetch must remove its partial .part file from tmp/"
        );
    }

    #[tokio::test]
    async fn cancelling_call_removes_entry_from_pending_map() {
        let (tx, mut rx) = mpsc::channel(4);
        let client = BlobClient::new(tx);

        {
            let mut fut = Box::pin(client.call(BlobRequest::Missing { ids: vec![] }));
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            let _ = std::future::Future::poll(fut.as_mut(), &mut cx);
            assert!(
                rx.try_recv().is_ok(),
                "request should have been sent onto outbound channel"
            );
            // Dropping `fut` cancels the call before any reply arrives.
        }

        assert!(
            client.pending().is_empty(),
            "dropping an in-flight BlobClient::call must remove its pending waiter"
        );
    }

    #[tokio::test]
    async fn oversized_input_tree_manifest_rejected_before_downloading() {
        let dir = tempfile::tempdir().unwrap();
        let cache = BlobCache::open(dir.path(), 1 << 30).unwrap();
        let blobs = Arc::new(Mutex::new(HashMap::new()));
        let reads = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel(16);
        let client = BlobClient::new(tx);
        spawn_master(
            rx,
            Arc::clone(&client),
            Arc::clone(&blobs),
            Arc::clone(&reads),
        );

        let fake_id = BlobId::of(b"oversized-manifest");
        let task = task_with(vec![TaskInput::tree(
            "huge_dir",
            fake_id,
            MAX_MANIFEST_BYTES + 1,
        )]);
        let err = fetch_task_inputs(&task, Some(&client), &cache)
            .await
            .unwrap_err();
        assert!(
            err.contains("exceeds limit"),
            "expected manifest size limit error, got: {err}"
        );
        assert_eq!(
            reads.load(Ordering::Relaxed),
            0,
            "worker must reject oversized input tree manifest before fetching from master"
        );
    }

    #[tokio::test]
    async fn outbound_send_backpressure_respects_timeout_and_cleans_pending() {
        let (tx, _rx) = mpsc::channel(1);
        // Fill the outbound queue so the next send blocks until timeout.
        tx.try_send(WorkerMessage::BlobRequest {
            request_id: 0,
            request: BlobRequest::Missing { ids: vec![] },
        })
        .unwrap();
        let client = BlobClient::new(tx);
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            client.call_with_timeout(
                BlobRequest::Missing { ids: vec![] },
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("call_with_timeout must not hang past its timeout under send backpressure");
        assert!(outcome.is_err());
        assert!(
            client.pending().is_empty(),
            "timed-out outbound send must clean up its pending waiter"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bug92_upload_one_refuses_symlinked_cache_object() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let cache = BlobCache::open(&dir.path().join("blobs"), 4096).unwrap();
        let secret = dir.path().join("secret.txt");
        let secret_bytes = b"worker-upload-secret";
        std::fs::write(&secret, secret_bytes).unwrap();
        let id = BlobId::of(secret_bytes);

        let obj = cache.object_path(&id);
        std::fs::create_dir_all(obj.parent().unwrap()).unwrap();
        symlink(&secret, &obj).unwrap();

        let (tx, rx) = mpsc::channel(8);
        let client = Arc::new(BlobClient::new(tx));
        let blobs = Arc::new(Mutex::new(HashMap::new()));
        spawn_master(
            rx,
            Arc::clone(&client),
            Arc::clone(&blobs),
            Arc::new(AtomicU64::new(0)),
        );

        let res = upload_one(&client, &cache, id, secret_bytes.len() as u64).await;
        assert!(
            res.is_err(),
            "upload_one must refuse symlinked cache object instead of uploading symlink target"
        );
        assert!(blobs.lock().unwrap().is_empty());
    }
}
