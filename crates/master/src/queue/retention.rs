//! Task queries, queue metrics, hot/cold terminal retention, and eviction.

use std::cmp::Reverse;
use std::sync::Arc;

use rusty_grid_core::task::{Task, TaskId, TaskResult};

use crate::cold_results::ColdResultSummary;

use super::{
    QueueStats, RawTaskListRow, RetryAttempt, TaskEntry, TaskInfo, TaskQueue, TaskResultOrStatus,
    TaskState, TaskStatusDetail,
};

fn entry_status_detail(entry: &TaskEntry) -> TaskStatusDetail {
    let (result_exit_code, result_error) = if let Some(ref res) = entry.result {
        (Some(res.exit_code), res.error.clone())
    } else if let Some(ref cold) = entry.cold_result {
        (Some(cold.exit_code), cold.error.clone())
    } else {
        (None, None)
    };
    TaskStatusDetail {
        info: entry.to_info(),
        result_exit_code,
        result_error,
    }
}

impl TaskQueue {
    // --- Queries ---

    /// Retrieves task metadata snapshot.
    pub async fn get_task(&self, task_id: &TaskId) -> Option<TaskInfo> {
        let inner = self.inner.read().await;
        inner.tasks.get(task_id).map(|e| e.to_info())
    }

    /// Returns the active session-resume adoption hold `(worker_id, hold_until)` for tests.
    #[cfg(test)]
    pub(crate) async fn task_adoptable_by(
        &self,
        task_id: &TaskId,
    ) -> Option<(uuid::Uuid, std::time::Instant)> {
        let inner = self.inner.read().await;
        inner.tasks.get(task_id).and_then(|e| e.adoptable_by)
    }

    /// Retrieves task metadata and terminal exit code/error purely from RAM without loading
    /// spilled cold result files from disk.
    pub async fn get_status_detail(&self, task_id: &TaskId) -> Option<TaskStatusDetail> {
        let inner = self.inner.read().await;
        inner.tasks.get(task_id).map(entry_status_detail)
    }

    /// Atomically snapshots either a finished task's [`TaskResult`] (reading spilled cold storage
    /// if needed) or its current [`TaskStatusDetail`] under a single queue read lock (`TEST-128`).
    ///
    /// Closing the two-lock gap between `get_task` and `get_status_detail` ensures a task that
    /// completes concurrently with a `GetTaskResult` poll never produces a terminal
    /// `TaskStatusInfo` without its `TaskResult`.
    pub async fn get_result_or_status(&self, task_id: &TaskId) -> Option<TaskResultOrStatus> {
        let (cold_lookup, fallback_detail) = {
            let inner = self.inner.read().await;
            let entry = inner.tasks.get(task_id)?;
            if entry.state.is_terminal() {
                if let Some(ref res) = entry.result {
                    return Some(TaskResultOrStatus::Completed(Box::new(res.clone())));
                }
                if entry.cold_result.is_some() {
                    (inner.cold_results.clone(), Some(entry_status_detail(entry)))
                } else {
                    return Some(TaskResultOrStatus::Status(entry_status_detail(entry)));
                }
            } else {
                return Some(TaskResultOrStatus::Status(entry_status_detail(entry)));
            }
        };
        if let Some(cold_lookup) = cold_lookup {
            let tid = *task_id;
            match tokio::task::spawn_blocking(move || cold_lookup.get(&tid)).await {
                Ok(Ok(Some(res))) => return Some(TaskResultOrStatus::Completed(Box::new(res))),
                Ok(Ok(None)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(task_id = %task_id.0, error = %err, "Failed to read cold task result");
                }
                Err(err) => {
                    tracing::warn!(task_id = %task_id.0, error = %err, "Cold result reader task panicked");
                }
            }
        }
        fallback_detail.map(TaskResultOrStatus::Status)
    }

    /// Retrieves full task specification.
    pub async fn get_task_spec(&self, task_id: &TaskId) -> Option<Task> {
        let inner = self.inner.read().await;
        inner.tasks.get(task_id).map(|e| e.task.clone())
    }

    /// Retrieves current lifecycle state.
    pub async fn get_state(&self, task_id: &TaskId) -> Option<TaskState> {
        let inner = self.inner.read().await;
        inner.tasks.get(task_id).map(|e| e.state)
    }

    /// Retrieves recorded task execution result, if finished, transparently reading from cold
    /// out-of-band storage when the result was spilled out of RAM.
    pub async fn get_result(&self, task_id: &TaskId) -> Option<TaskResult> {
        let cold_lookup = {
            let inner = self.inner.read().await;
            let entry = inner.tasks.get(task_id)?;
            if let Some(ref res) = entry.result {
                return Some(res.clone());
            }
            if !entry.state.is_terminal() || entry.cold_result.is_none() {
                return None;
            }
            inner.cold_results.clone()
        }?;
        let tid = *task_id;
        match tokio::task::spawn_blocking(move || cold_lookup.get(&tid)).await {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                tracing::warn!(task_id = %task_id.0, error = %err, "Failed to read cold task result");
                None
            }
            Err(err) => {
                tracing::warn!(task_id = %task_id.0, error = %err, "Cold result reader task panicked");
                None
            }
        }
    }

    /// Retrieves the recorded retry and evacuation history for a task.
    pub async fn get_retry_history(&self, task_id: &TaskId) -> Option<Vec<RetryAttempt>> {
        let inner = self.inner.read().await;
        inner.tasks.get(task_id).map(|e| e.retry_history.clone())
    }

    /// Returns a snapshot of all managed tasks.
    pub async fn list_tasks(&self) -> Vec<TaskInfo> {
        let inner = self.inner.read().await;
        inner.tasks.values().map(|e| e.to_info()).collect()
    }

    /// Builds one newest-first page of task metadata for `ClientMessage::ListTasks` under a
    /// single short read lock without ever touching `cold_results` (P13-B, design 0131 D2).
    pub async fn list_tasks_page(
        &self,
        filter: rusty_grid_core::protocol::TaskListFilter,
        before: Option<rusty_grid_core::protocol::TaskListCursor>,
        limit: u32,
    ) -> (
        Vec<RawTaskListRow>,
        Option<rusty_grid_core::protocol::TaskListCursor>,
    ) {
        use rusty_grid_core::protocol::{
            task_spec_kind_and_program, TaskListCursor, TaskListFilter, MAX_TASK_LIST_LIMIT,
        };

        let eff_limit = if limit == 0 {
            MAX_TASK_LIST_LIMIT
        } else {
            limit.min(MAX_TASK_LIST_LIMIT)
        } as usize;

        let inner = self.inner.read().await;
        let mut matching: Vec<&TaskEntry> = inner
            .tasks
            .values()
            .filter(|e| match filter {
                TaskListFilter::Active => !e.state.is_terminal(),
                TaskListFilter::Finished => e.state.is_terminal(),
            })
            .filter(|e| match before {
                Some(cursor) => {
                    (e.submitted_at_utc, e.task.id.0) < (cursor.submitted_at_utc, cursor.task_id.0)
                }
                None => true,
            })
            .collect();

        matching.sort_unstable_by_key(|e| (Reverse(e.submitted_at_utc), Reverse(e.task.id.0)));
        let has_more = matching.len() > eff_limit;
        let rows: Vec<RawTaskListRow> = matching
            .into_iter()
            .take(eff_limit)
            .map(|e| {
                let (kind, program) = task_spec_kind_and_program(&e.task.spec);
                let attempted = e.state.is_active()
                    || (e.state.is_terminal()
                        && (e.assigned_worker_id.is_some() || e.started_at_utc.is_some()));
                let tries = if attempted {
                    e.retry_count.saturating_add(1)
                } else {
                    e.retry_count
                };
                RawTaskListRow {
                    task_id: e.task.id,
                    state: e.state.into(),
                    kind: kind.to_string(),
                    program,
                    assigned_worker_id: e.assigned_worker_id,
                    submitter_member_id: e.submitter_member_id.clone(),
                    submitted_at_utc: e.submitted_at_utc,
                    started_at_utc: e.started_at_utc,
                    tries,
                    gpu: e.task.requirements.gpu_required || e.task.spec.requires_gpu(),
                }
            })
            .collect();
        let next = if has_more {
            rows.last().map(|r| TaskListCursor {
                submitted_at_utc: r.submitted_at_utc,
                task_id: r.task_id,
            })
        } else {
            None
        };
        (rows, next)
    }

    /// A page of the tasks `filter` accepts, newest submission first (`offset` entries skipped,
    /// at most `limit` returned). Unlike [`list_tasks`](Self::list_tasks) the order is defined, so
    /// "the last 20 tasks" means exactly that, and only the page is converted to `TaskInfo`.
    pub async fn recent_tasks<F: Fn(&TaskEntry) -> bool>(
        &self,
        filter: F,
        offset: usize,
        limit: usize,
    ) -> Vec<TaskInfo> {
        let inner = self.inner.read().await;
        let mut matching: Vec<&TaskEntry> = inner.tasks.values().filter(|e| filter(e)).collect();
        let wanted = offset.saturating_add(limit);
        if matching.len() > wanted && wanted > 0 {
            // Partial selection: only the `wanted` newest need ordering, not the whole table.
            matching.select_nth_unstable_by_key(wanted - 1, |e| Reverse(e.sequence));
            matching.truncate(wanted);
        }
        matching.sort_unstable_by_key(|e| Reverse(e.sequence));
        matching
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|e| e.to_info())
            .collect()
    }

    /// Returns aggregated queue statistics.
    pub async fn stats(&self) -> QueueStats {
        let inner = self.inner.read().await;
        let mut stats = QueueStats {
            total: inner.tasks.len(),
            active_bytes: inner.active_bytes,
            max_active_bytes: inner.max_active_bytes,
            store_error: inner.store.as_ref().and_then(|s| s.failure_reason()),
            ..Default::default()
        };

        for entry in inner.tasks.values() {
            match entry.state {
                TaskState::Submitted => {}
                TaskState::Queued => stats.queued += 1,
                TaskState::Scheduled => stats.scheduled += 1,
                TaskState::Running => stats.running += 1,
                TaskState::Retrying => stats.retrying += 1,
                TaskState::Completed => stats.completed += 1,
                TaskState::Failed => stats.failed += 1,
                TaskState::Cancelled => stats.cancelled += 1,
            }
        }

        stats
    }

    /// Returns the error reason if the attached `TaskStore` writer has failed since startup, or
    /// `None` when durability is healthy (or no `--state-dir` is configured).
    pub async fn store_error(&self) -> Option<String> {
        let inner = self.inner.read().await;
        inner.store.as_ref().and_then(|s| s.failure_reason())
    }

    /// Returns the lock-free queue counters and scheduling latency histogram handle.
    pub fn metrics(&self) -> &Arc<crate::metrics::QueueMetrics> {
        &self.metrics
    }

    /// Captures durable store health, journal counters, and fsync duration histogram for `/metrics`.
    pub async fn store_metrics_snapshot(&self) -> crate::metrics::StoreMetricsSnapshot {
        let inner = self.inner.read().await;
        match inner.store.as_ref() {
            Some(store) => crate::metrics::StoreMetricsSnapshot {
                configured: true,
                healthy: store.failure_reason().is_none(),
                journal_bytes: store.journal_bytes(),
                journal_records: store.journal_records(),
                fsync_duration: store.fsync_histogram().snapshot(),
            },
            None => crate::metrics::StoreMetricsSnapshot::default(),
        }
    }

    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub async fn fail_store_for_test(&self, reason: impl Into<String>) {
        let inner = self.inner.read().await;
        if let Some(ref store) = inner.store {
            store.record_failure_for_test(reason);
        }
    }

    /// Dynamically adjusts the retention limit for terminal tasks and evicts oldest tasks exceeding this limit.
    pub async fn set_max_terminal_tasks(&self, limit: usize) {
        {
            let mut inner = self.inner.write().await;
            inner.max_terminal_tasks = limit;
            inner.enforce_terminal_limits();
            inner.maybe_trigger_compaction();
        }
        self.flush_cold_maintenance().await;
    }

    /// Dynamically adjusts the byte budget of retained terminal tasks and evicts oldest tasks
    /// until it holds (see [`DEFAULT_MAX_TERMINAL_BYTES`](super::DEFAULT_MAX_TERMINAL_BYTES)).
    pub async fn set_max_terminal_bytes(&self, limit: usize) {
        {
            let mut inner = self.inner.write().await;
            inner.max_terminal_bytes = limit;
            inner.enforce_terminal_limits();
            inner.maybe_trigger_compaction();
        }
        self.flush_cold_maintenance().await;
    }

    /// Configures the hot in-RAM terminal result limits and spills excess results if a durable
    /// store is attached.
    pub async fn set_hot_terminal_limits(&self, max_tasks: usize, max_bytes: usize) {
        {
            let mut inner = self.inner.write().await;
            inner.max_hot_terminal_tasks = max_tasks;
            inner.max_hot_terminal_bytes = max_bytes;
        }
        self.flush_cold_maintenance().await;
    }

    /// Returns `(hot_terminal_tasks, hot_terminal_bytes)` currently held in RAM.
    pub async fn hot_terminal_stats(&self) -> (usize, usize) {
        let inner = self.inner.read().await;
        (inner.hot_terminal_sizes.len(), inner.hot_terminal_bytes)
    }

    async fn needs_cold_maintenance(&self) -> bool {
        let inner = self.inner.read().await;
        if inner.cold_results.is_none() {
            return false;
        }
        let need_spill = inner.hot_terminal_sizes.len() > inner.max_hot_terminal_tasks
            || inner.hot_terminal_bytes > inner.max_hot_terminal_bytes;
        !inner.pending_cold_deletes.is_empty() || need_spill
    }

    async fn flush_cold_maintenance_step(&self) -> bool {
        let (store, candidates, deletes) = {
            let mut inner = self.inner.write().await;
            let deletes = std::mem::take(&mut inner.pending_cold_deletes);
            let Some(ref store) = inner.cold_results else {
                return false;
            };
            let store = Arc::clone(store);
            let spill_ids = inner.collect_cold_spill_ids();
            let mut candidates: Vec<(TaskId, TaskResult, ColdResultSummary)> =
                Vec::with_capacity(spill_ids.len());
            for tid in spill_ids {
                if let (Some(&hsize), Some(res)) = (
                    inner.hot_terminal_sizes.get(&tid),
                    inner.tasks.get(&tid).and_then(|e| e.result.as_ref()),
                ) {
                    let summary = ColdResultSummary::from_result(res, hsize);
                    candidates.push((tid, res.clone(), summary));
                }
            }
            (store, candidates, deletes)
        };

        let had_deletes = !deletes.is_empty();
        if candidates.is_empty() && !had_deletes {
            return false;
        }

        let store_bg = Arc::clone(&store);
        let written = tokio::task::spawn_blocking(move || {
            for tid in &deletes {
                store_bg.remove(tid);
            }
            store_bg.put_batch(candidates)
        })
        .await
        .unwrap_or_default();

        if written.is_empty() {
            return had_deletes;
        }

        let mut orphan_deletes = Vec::new();
        {
            let mut inner = self.inner.write().await;
            let same_store = inner
                .cold_results
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(s, &store));
            if !same_store {
                return false;
            }
            for (tid, summary) in &written {
                let committed = match inner.tasks.get_mut(tid) {
                    Some(entry) if entry.state.is_terminal() && entry.result.is_some() => {
                        entry.result = None;
                        entry.cold_result = Some(summary.clone());
                        true
                    }
                    Some(entry) if entry.state.is_terminal() && entry.cold_result.is_some() => true,
                    _ => false,
                };
                if committed {
                    if let Some(hsize) = inner.hot_terminal_sizes.remove(tid) {
                        inner.hot_terminal_bytes = inner.hot_terminal_bytes.saturating_sub(hsize);
                    }
                } else {
                    orphan_deletes.push(*tid);
                }
            }
            let inner_ref = &mut *inner;
            inner_ref
                .hot_terminal_order
                .retain(|id| inner_ref.hot_terminal_sizes.contains_key(id));
        }

        if !orphan_deletes.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for tid in &orphan_deletes {
                    store.remove(tid);
                }
            })
            .await;
        }
        true
    }

    async fn run_cold_maintenance_locked(&self, mut guard: tokio::sync::OwnedMutexGuard<()>) {
        loop {
            loop {
                self.cold_maintenance_requested
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                if !self.needs_cold_maintenance().await {
                    break;
                }
                if !self.flush_cold_maintenance_step().await {
                    break;
                }
                if !self
                    .cold_maintenance_requested
                    .load(std::sync::atomic::Ordering::SeqCst)
                    && !self.needs_cold_maintenance().await
                {
                    break;
                }
            }
            drop(guard);
            if self
                .cold_maintenance_requested
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                if let Ok(next_guard) = Arc::clone(&self.cold_flush_lock).try_lock_owned() {
                    guard = next_guard;
                    continue;
                }
            }
            break;
        }
    }

    /// Flushes pending cold-result spills and unlinks cold files of evicted tasks outside the
    /// queue lock. No-ops quickly when no `ColdResultStore` is attached or limits hold.
    pub(crate) async fn flush_cold_maintenance(&self) {
        if !self.needs_cold_maintenance().await {
            return;
        }
        self.cold_maintenance_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let guard = Arc::clone(&self.cold_flush_lock).lock_owned().await;
        self.run_cold_maintenance_locked(guard).await;
    }

    /// Triggers single-flight asynchronous cold-result maintenance without stalling task result
    /// delivery or spawning overlapping workers under burst load.
    pub(crate) async fn spawn_cold_maintenance(&self) {
        if !self.needs_cold_maintenance().await {
            return;
        }
        self.cold_maintenance_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(guard) = Arc::clone(&self.cold_flush_lock).try_lock_owned() {
            let queue = self.clone();
            tokio::spawn(async move {
                queue.run_cold_maintenance_locked(guard).await;
            });
        }
    }

    /// Bytes currently charged for retained terminal tasks.
    pub async fn terminal_retained_bytes(&self) -> usize {
        self.inner.read().await.terminal_bytes
    }

    /// Bytes currently charged for active (non-terminal) tasks.
    pub async fn active_retained_bytes(&self) -> usize {
        self.inner.read().await.active_bytes
    }

    /// Evicts oldest terminal tasks until at most `max_retained` terminal tasks remain.
    ///
    /// Returns the number of evicted tasks.
    pub async fn evict_terminal_tasks(&self, max_retained: usize) -> usize {
        let evicted = {
            let mut inner = self.inner.write().await;
            let evicted = inner.evict_terminal_tasks(max_retained);
            if evicted > 0 {
                inner.maybe_trigger_compaction();
            }
            evicted
        };
        if evicted > 0 {
            self.flush_cold_maintenance().await;
        }
        evicted
    }

    #[cfg(test)]
    pub(crate) async fn inject_store_sync_failure(&self, mode: u8) {
        let inner = self.inner.read().await;
        if let Some(ref store) = inner.store {
            store.set_inject(mode);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rusty_grid_core::task::{TaskRequirements, TaskSpec};
    use uuid::Uuid;

    use super::*;
    use crate::queue::RetryPolicy;
    use crate::store::TaskStore;

    fn make_task(label: &str) -> Task {
        Task::new(
            TaskSpec::command("echo", vec![label.to_string()]),
            TaskRequirements::generic(1, 10),
        )
    }

    async fn finish_ok(
        queue: &TaskQueue,
        worker_id: Uuid,
        label: &str,
        payload: Vec<u8>,
    ) -> TaskId {
        let tid = queue.submit(make_task(label)).await.unwrap();
        queue
            .schedule_tasks_batch_in_sessions(&[(tid, worker_id, 1)])
            .await;
        queue
            .record_result_from(
                worker_id,
                Some(1),
                TaskResult::success(worker_id, tid, payload, 15, false),
            )
            .await
            .unwrap();
        tid
    }

    #[tokio::test]
    async fn cold_spill_status_detail_transparent_read_and_corrupt_file_resilience() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let (store, recovered) = TaskStore::open(&state_dir).unwrap();
        let queue = TaskQueue::with_config(RetryPolicy::default(), None);
        queue
            .attach_store_and_replay(store, recovered, Duration::ZERO)
            .await
            .unwrap();

        // Non-existent task returns None from status detail and result queries.
        let missing = TaskId::new();
        assert!(queue.get_status_detail(&missing).await.is_none());
        assert!(queue.get_result(&missing).await.is_none());

        // Non-terminal task has no exit code or result yet.
        let queued_id = queue.submit(make_task("still-queued")).await.unwrap();
        let queued_detail = queue.get_status_detail(&queued_id).await.unwrap();
        assert_eq!(queued_detail.result_exit_code, None);
        assert_eq!(queued_detail.result_error, None);
        assert!(queue.get_result(&queued_id).await.is_none());

        let worker_id = Uuid::new_v4();
        let mut ids = Vec::new();
        for i in 0..4 {
            let tid = finish_ok(&queue, worker_id, &format!("t{i}"), vec![b'x'; 256]).await;
            ids.push(tid);
        }

        // Spill older 3 terminal results out of hot RAM, keeping only the newest 1 hot.
        queue.set_hot_terminal_limits(1, usize::MAX).await;
        let (hot_tasks, _hot_bytes) = queue.hot_terminal_stats().await;
        assert_eq!(hot_tasks, 1);

        // get_status_detail reads exit_code from ColdResultSummary without loading cold file.
        let detail = queue.get_status_detail(&ids[0]).await.unwrap();
        assert_eq!(detail.result_exit_code, Some(0));
        assert_eq!(detail.result_error, None);
        assert_eq!(queue.hot_terminal_stats().await.0, 1);

        // get_result transparently reads the spilled result from cold_results/.
        let restored = queue.get_result(&ids[0]).await.unwrap();
        assert_eq!(restored.stdout.0, vec![b'x'; 256]);

        // Corrupt the cold file on disk -> get_result returns None cleanly while get_status_detail
        // still serves the in-RAM summary.
        let cold_path = state_dir
            .join(crate::cold_results::COLD_RESULTS_DIR)
            .join(format!("{:02x}", ids[0].0.as_bytes()[0]))
            .join(format!("{}.bin", ids[0].0));
        std::fs::write(&cold_path, b"corrupted").unwrap();
        assert!(queue.get_result(&ids[0]).await.is_none());
        assert_eq!(
            queue
                .get_status_detail(&ids[0])
                .await
                .unwrap()
                .result_exit_code,
            Some(0)
        );
    }

    #[tokio::test]
    async fn eviction_and_byte_limits_unlink_cold_files_and_update_retained_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let (store, recovered) = TaskStore::open(&state_dir).unwrap();
        let queue = TaskQueue::with_config(RetryPolicy::default(), None);
        queue
            .attach_store_and_replay(store, recovered, Duration::ZERO)
            .await
            .unwrap();

        let worker_id = Uuid::new_v4();
        let mut ids = Vec::new();
        for i in 0..5 {
            let tid = finish_ok(&queue, worker_id, &format!("evict-{i}"), vec![b'y'; 512]).await;
            ids.push(tid);
        }
        queue.set_hot_terminal_limits(1, usize::MAX).await;

        let evicted = queue.evict_terminal_tasks(3).await;
        assert_eq!(evicted, 2);
        assert!(queue.get_task(&ids[0]).await.is_none());
        assert!(queue.get_task(&ids[1]).await.is_none());
        assert!(queue.get_task(&ids[2]).await.is_some());

        // Evicted cold file was unlinked during flush_cold_maintenance.
        let evicted_cold = state_dir
            .join(crate::cold_results::COLD_RESULTS_DIR)
            .join(format!("{:02x}", ids[0].0.as_bytes()[0]))
            .join(format!("{}.bin", ids[0].0));
        assert!(!evicted_cold.exists());

        // Dynamic max_terminal_tasks and max_terminal_bytes shrink retention further.
        let before_bytes = queue.terminal_retained_bytes().await;
        assert!(before_bytes > 0);
        queue.set_max_terminal_tasks(2).await;
        assert!(queue.get_task(&ids[2]).await.is_none());
        queue.set_max_terminal_bytes(1).await;
        assert!(queue.terminal_retained_bytes().await < before_bytes);
    }

    #[tokio::test]
    async fn recent_tasks_partial_selection_ordering_and_store_metrics_snapshot() {
        let mem_queue = TaskQueue::new();
        let mem_store_snap = mem_queue.store_metrics_snapshot().await;
        assert!(!mem_store_snap.configured);
        assert!(mem_store_snap.healthy);
        assert!(mem_queue.store_error().await.is_none());

        let mut ids = Vec::new();
        for i in 0..10 {
            let tid = mem_queue
                .submit(make_task(&format!("p-{i}")))
                .await
                .unwrap();
            ids.push(tid);
        }
        assert!(mem_queue.active_retained_bytes().await > 0);
        assert!(mem_queue.get_task_spec(&ids[0]).await.is_some());
        assert_eq!(mem_queue.get_retry_history(&ids[0]).await.unwrap().len(), 0);
        assert_eq!(mem_queue.list_tasks().await.len(), 10);

        // Partial selection path: matching.len() (10) > wanted (2 + 3 = 5) && wanted > 0.
        let page = mem_queue.recent_tasks(|_| true, 2, 3).await;
        let page_ids: Vec<TaskId> = page.into_iter().map(|t| t.task_id).collect();
        assert_eq!(page_ids, vec![ids[7], ids[6], ids[5]]);
        assert!(mem_queue.recent_tasks(|_| true, 0, 0).await.is_empty());

        // Store-backed queue reports configured=true and journal_records > 0.
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let (store, recovered) = TaskStore::open(&state_dir).unwrap();
        let durable = TaskQueue::with_config(RetryPolicy::default(), None);
        durable
            .attach_store_and_replay(store, recovered, Duration::ZERO)
            .await
            .unwrap();
        let _ = durable.submit(make_task("durable-1")).await.unwrap();
        let snap = durable.store_metrics_snapshot().await;
        assert!(snap.configured);
        assert!(snap.healthy);
        assert!(snap.journal_records > 0);
        assert!(durable.metrics().snapshot().submitted_total >= 1);
    }
}
