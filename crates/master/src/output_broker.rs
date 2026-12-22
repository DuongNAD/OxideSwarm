//! Bounded in-memory per-task live stdout/stderr output broker (`AX-3`, design 0109 D3).
//!
//! Stores live [`TaskBytes`] chunks zero-copy (`Bytes::clone` on subscriber fan-out) inside a
//! per-task ring buffer (`256 KiB` default) under a global additive broker budget (`32 MiB`
//! default, configured via `--max-live-output-mb` / `OXIDESWARM_MAX_LIVE_OUTPUT_MB`, `0` disables
//! live buffering). Eviction is coupled to [`crate::queue::TaskQueue`] so no live output buffer
//! outlives its queue entry, and `broker_seq` remains strictly monotonic across task retries and
//! worker failovers (`attempt: 1, 2, ...`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use rusty_grid_core::protocol::OutputStream;
use rusty_grid_core::task::{Bytes as TaskBytes, TaskId, TaskStatus};

/// Default per-task live output ring buffer cap (256 KiB).
pub const DEFAULT_TASK_LIVE_BUFFER_BYTES: usize = 256 * 1024;

/// Default global live output broker memory cap (32 MiB), additive on top of `TaskQueue` budgets.
pub const DEFAULT_GLOBAL_LIVE_BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// Default maximum concurrent live output subscribers per task.
pub const DEFAULT_MAX_SUBSCRIBERS_PER_TASK: usize = 16;

/// Default maximum concurrent live output subscribers across the entire master.
pub const DEFAULT_MAX_GLOBAL_LOG_SUBSCRIBERS: usize = 256;

/// Bounded per-subscriber outbound frame queue depth (`try_send` drops lagged subscribers).
pub const SUBSCRIBER_QUEUE_CAPACITY: usize = 64;

/// How long a task's live output buffer is kept after reaching a terminal state before reaping
/// (also removed immediately whenever `TaskQueue` evicts the terminal task).
pub const DEFAULT_POST_TERMINAL_GRACE: Duration = Duration::from_secs(30);

/// One buffered chunk retained in the per-task ring buffer.
#[derive(Debug, Clone)]
pub struct BufferedChunk {
    pub stream: OutputStream,
    /// Master-monotonic broker sequence across retries/failover (1, 2, ...).
    pub seq: u64,
    /// Execution attempt epoch starting at 1.
    pub attempt: u32,
    pub bytes: TaskBytes,
}

/// Live event pushed to active `SubscribeTaskOutput` streams.
#[derive(Debug, Clone)]
pub enum LiveOutputEvent {
    Chunk {
        stream: OutputStream,
        seq: u64,
        attempt: u32,
        dropped_bytes: u64,
        bytes: TaskBytes,
    },
    End {
        dropped_bytes: u64,
        terminal_status: Option<TaskStatus>,
    },
}

/// Snapshot of broker memory and subscriber occupancy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputBrokerStats {
    pub buffered_tasks: usize,
    pub total_bytes: usize,
    pub active_subscribers: usize,
}

struct TaskBuffer {
    chunks: VecDeque<BufferedChunk>,
    buffered_bytes: usize,
    dropped_bytes: u64,
    next_seq: u64,
    current_attempt: u32,
    last_worker_seq: u64,
    terminal_status: Option<TaskStatus>,
    terminal_at: Option<Instant>,
    last_updated: Instant,
    subscribers: Vec<(u64, mpsc::Sender<LiveOutputEvent>)>,
}

impl TaskBuffer {
    fn new(now: Instant) -> Self {
        Self {
            chunks: VecDeque::new(),
            buffered_bytes: 0,
            dropped_bytes: 0,
            next_seq: 1,
            current_attempt: 0,
            last_worker_seq: 0,
            terminal_status: None,
            terminal_at: None,
            last_updated: now,
            subscribers: Vec::new(),
        }
    }

    fn pop_front_chunk(&mut self, global_total: &mut usize) -> Option<usize> {
        let popped = self.chunks.pop_front()?;
        let len = popped.bytes.len();
        self.buffered_bytes = self.buffered_bytes.saturating_sub(len);
        *global_total = global_total.saturating_sub(len);
        self.dropped_bytes = self.dropped_bytes.saturating_add(len as u64);
        Some(len)
    }

    fn clear_chunks(&mut self, global_total: &mut usize) {
        if self.buffered_bytes > 0 {
            self.dropped_bytes = self
                .dropped_bytes
                .saturating_add(self.buffered_bytes as u64);
            *global_total = global_total.saturating_sub(self.buffered_bytes);
            self.buffered_bytes = 0;
        }
        self.chunks.clear();
    }
}

struct BrokerInner {
    tasks: HashMap<TaskId, TaskBuffer>,
    total_bytes: usize,
    max_task_bytes: usize,
    max_global_bytes: usize,
    max_subscribers_per_task: usize,
    max_global_subscribers: usize,
    post_terminal_grace: Duration,
    next_sub_id: u64,
    active_subscribers: usize,
}

impl BrokerInner {
    fn reap_expired(&mut self, now: Instant) {
        let grace = self.post_terminal_grace;
        let expired: Vec<TaskId> = self
            .tasks
            .iter()
            .filter_map(|(id, buf)| {
                let term_at = buf.terminal_at?;
                (now.saturating_duration_since(term_at) >= grace && buf.subscribers.is_empty())
                    .then_some(*id)
            })
            .collect();
        for id in expired {
            if let Some(buf) = self.tasks.remove(&id) {
                self.total_bytes = self.total_bytes.saturating_sub(buf.buffered_bytes);
            }
        }
    }

    fn evict_for_global_budget(&mut self, protected_task: TaskId) {
        while self.total_bytes > self.max_global_bytes {
            // 1. Prefer evicting oldest terminal buffers first (no active subscribers).
            let terminal_victim = self
                .tasks
                .iter()
                .filter(|(id, buf)| **id != protected_task && buf.terminal_at.is_some())
                .min_by_key(|(_, buf)| buf.terminal_at)
                .map(|(id, _)| *id);

            if let Some(victim_id) = terminal_victim {
                if let Some(buf) = self.tasks.remove(&victim_id) {
                    self.total_bytes = self.total_bytes.saturating_sub(buf.buffered_bytes);
                    self.active_subscribers = self
                        .active_subscribers
                        .saturating_sub(buf.subscribers.len());
                }
                continue;
            }

            // 2. Otherwise evict chunks from the least-recently-updated other active task.
            let active_victim = self
                .tasks
                .iter()
                .filter(|(id, buf)| **id != protected_task && buf.buffered_bytes > 0)
                .min_by_key(|(_, buf)| buf.last_updated)
                .map(|(id, _)| *id);

            if let Some(victim_id) = active_victim {
                let mut remove_entry = false;
                if let Some(buf) = self.tasks.get_mut(&victim_id) {
                    buf.clear_chunks(&mut self.total_bytes);
                    if buf.subscribers.is_empty() && buf.terminal_at.is_some() {
                        remove_entry = true;
                    }
                }
                if remove_entry {
                    self.tasks.remove(&victim_id);
                }
                continue;
            }

            // 3. Only `protected_task` holds bytes: trim its oldest chunks to stay within cap.
            if let Some(buf) = self.tasks.get_mut(&protected_task) {
                if buf.pop_front_chunk(&mut self.total_bytes).is_some() {
                    continue;
                }
            }
            break;
        }
    }
}

/// Active RAII subscription returned by [`TaskOutputBroker::subscribe`].
///
/// Dropping this handle removes its subscriber entry from the broker immediately so subscriber
/// caps are reclaimed on client disconnect, write timeout, shutdown, or OXS-AUTH v3 revocation.
pub struct OutputSubscription {
    broker: Arc<TaskOutputBroker>,
    task_id: TaskId,
    sub_id: u64,
    pub replay: Vec<BufferedChunk>,
    pub dropped_bytes: u64,
    pub terminal_status: Option<TaskStatus>,
    pub rx: Option<mpsc::Receiver<LiveOutputEvent>>,
}

impl Drop for OutputSubscription {
    fn drop(&mut self) {
        if self.sub_id != 0 {
            self.broker.unsubscribe(self.task_id, self.sub_id);
        }
    }
}

/// Master-side bounded broker for live task output streaming (`AX-3`).
pub struct TaskOutputBroker {
    inner: Mutex<BrokerInner>,
}

impl TaskOutputBroker {
    /// Creates a broker with the given global byte budget (0 disables live buffering) and default
    /// per-task cap, subscriber limits, and post-terminal grace period.
    pub fn new(max_global_bytes: usize) -> Arc<Self> {
        Self::with_config(
            DEFAULT_TASK_LIVE_BUFFER_BYTES,
            max_global_bytes,
            DEFAULT_MAX_SUBSCRIBERS_PER_TASK,
            DEFAULT_MAX_GLOBAL_LOG_SUBSCRIBERS,
            DEFAULT_POST_TERMINAL_GRACE,
        )
    }

    /// Creates a broker with explicit caps (primarily for unit tests).
    pub fn with_config(
        max_task_bytes: usize,
        max_global_bytes: usize,
        max_subscribers_per_task: usize,
        max_global_subscribers: usize,
        post_terminal_grace: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(BrokerInner {
                tasks: HashMap::new(),
                total_bytes: 0,
                max_task_bytes,
                max_global_bytes,
                max_subscribers_per_task,
                max_global_subscribers,
                post_terminal_grace,
                next_sub_id: 1,
                active_subscribers: 0,
            }),
        })
    }

    /// Returns `true` when live output buffering is enabled (`max_global_bytes > 0`).
    pub fn is_enabled(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.max_global_bytes > 0
    }

    /// Returns current memory and subscriber occupancy.
    pub fn stats(&self) -> OutputBrokerStats {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        OutputBrokerStats {
            buffered_tasks: inner.tasks.len(),
            total_bytes: inner.total_bytes,
            active_subscribers: inner.active_subscribers,
        }
    }

    /// Records the start of a new execution attempt (`1, 2, ...`) for `task_id` without resetting
    /// the master-monotonic `broker_seq`.
    pub fn begin_attempt(&self, task_id: TaskId) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.max_global_bytes == 0 {
            return;
        }
        inner.reap_expired(now);
        let buf = inner
            .tasks
            .entry(task_id)
            .or_insert_with(|| TaskBuffer::new(now));
        buf.current_attempt = buf.current_attempt.saturating_add(1);
        buf.last_worker_seq = 0;
        buf.terminal_status = None;
        buf.terminal_at = None;
        buf.last_updated = now;
    }

    /// Ingests one authorized worker live-output chunk in O(1) without awaiting slow subscribers.
    /// Returns the assigned master-monotonic `broker_seq` if accepted, or `None` if disabled,
    /// empty, or the task is already terminal.
    pub fn ingest(
        &self,
        task_id: TaskId,
        stream: OutputStream,
        worker_seq: u64,
        bytes: TaskBytes,
    ) -> Option<u64> {
        if bytes.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.max_global_bytes == 0 {
            return None;
        }
        inner.reap_expired(now);

        let max_task_bytes = inner.max_task_bytes;
        let max_global_bytes = inner.max_global_bytes;
        let mut total_bytes = inner.total_bytes;

        let (seq, attempt, dropped_bytes, should_evict_global) = {
            let buf = inner
                .tasks
                .entry(task_id)
                .or_insert_with(|| TaskBuffer::new(now));
            if buf.terminal_status.is_some() {
                return None;
            }
            if buf.current_attempt == 0 {
                buf.current_attempt = 1;
            }
            if worker_seq > buf.last_worker_seq {
                buf.last_worker_seq = worker_seq;
            }
            let seq = buf.next_seq;
            buf.next_seq = buf.next_seq.saturating_add(1);
            let attempt = buf.current_attempt;
            let chunk_len = bytes.len();

            if chunk_len <= max_task_bytes && chunk_len <= max_global_bytes {
                while buf.buffered_bytes.saturating_add(chunk_len) > max_task_bytes {
                    if buf.pop_front_chunk(&mut total_bytes).is_none() {
                        break;
                    }
                }
                buf.chunks.push_back(BufferedChunk {
                    stream,
                    seq,
                    attempt,
                    bytes: bytes.clone(),
                });
                buf.buffered_bytes = buf.buffered_bytes.saturating_add(chunk_len);
                total_bytes = total_bytes.saturating_add(chunk_len);
            } else {
                buf.clear_chunks(&mut total_bytes);
                buf.dropped_bytes = buf.dropped_bytes.saturating_add(chunk_len as u64);
            }
            buf.last_updated = now;
            (
                seq,
                attempt,
                buf.dropped_bytes,
                total_bytes > max_global_bytes,
            )
        };

        inner.total_bytes = total_bytes;
        if should_evict_global {
            inner.evict_for_global_budget(task_id);
        }

        // Fan out zero-copy `Bytes::clone` to subscribers; drop lagged/closed subscribers immediately.
        let mut dropped_subs = 0usize;
        if let Some(buf) = inner.tasks.get_mut(&task_id) {
            let effective_dropped = buf.dropped_bytes.max(dropped_bytes);
            buf.subscribers.retain(|(_, tx)| {
                let event = LiveOutputEvent::Chunk {
                    stream,
                    seq,
                    attempt,
                    dropped_bytes: effective_dropped,
                    bytes: bytes.clone(),
                };
                match tx.try_send(event) {
                    Ok(()) => true,
                    Err(_) => {
                        dropped_subs += 1;
                        false
                    }
                }
            });
        }
        inner.active_subscribers = inner.active_subscribers.saturating_sub(dropped_subs);
        Some(seq)
    }

    /// Marks `task_id` terminal, broadcasting [`LiveOutputEvent::End`] to every active subscriber
    /// and starting the post-terminal grace window.
    pub fn mark_terminal(&self, task_id: TaskId, status: TaskStatus) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reap_expired(now);
        let Some(buf) = inner.tasks.get_mut(&task_id) else {
            return;
        };
        if buf.terminal_status.is_some() {
            return;
        }
        buf.terminal_status = Some(status);
        buf.terminal_at = Some(now);
        let dropped_bytes = buf.dropped_bytes;
        let subs = std::mem::take(&mut buf.subscribers);
        let sub_count = subs.len();
        inner.active_subscribers = inner.active_subscribers.saturating_sub(sub_count);
        for (_, tx) in subs {
            let _ = tx.try_send(LiveOutputEvent::End {
                dropped_bytes,
                terminal_status: Some(status),
            });
        }
    }

    /// Immediately removes `task_id`'s live output buffer and closes any remaining subscribers.
    /// Called by [`crate::queue::TaskQueue`] whenever a terminal task is evicted so a live buffer
    /// never outlives its queue entry.
    pub fn remove(&self, task_id: &TaskId) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = inner.tasks.remove(task_id) {
            inner.total_bytes = inner.total_bytes.saturating_sub(buf.buffered_bytes);
            inner.active_subscribers = inner
                .active_subscribers
                .saturating_sub(buf.subscribers.len());
            for (_, tx) in buf.subscribers {
                let _ = tx.try_send(LiveOutputEvent::End {
                    dropped_bytes: buf.dropped_bytes,
                    terminal_status: buf.terminal_status,
                });
            }
        }
    }

    /// Subscribes to buffered and optional live output for `task_id`, returning chunks with
    /// `seq > after_seq.unwrap_or(0)`.
    pub fn subscribe(
        self: &Arc<Self>,
        task_id: TaskId,
        after_seq: Option<u64>,
        follow: bool,
        known_terminal: Option<TaskStatus>,
    ) -> Result<OutputSubscription, String> {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reap_expired(now);
        if inner.max_global_bytes == 0 {
            return Err(
                "live output streaming is disabled on this master (--max-live-output-mb 0)"
                    .to_string(),
            );
        }

        let after = after_seq.unwrap_or(0);
        let existing_terminal = inner
            .tasks
            .get(&task_id)
            .and_then(|b| b.terminal_status)
            .or(known_terminal);

        if follow && existing_terminal.is_none() {
            let task_subs = inner.tasks.get(&task_id).map_or(0, |b| b.subscribers.len());
            if task_subs >= inner.max_subscribers_per_task {
                return Err(format!(
                    "too many live output subscribers for task {task_id} (limit: {})",
                    inner.max_subscribers_per_task
                ));
            }
            if inner.active_subscribers >= inner.max_global_subscribers {
                return Err(format!(
                    "master live output subscriber limit reached ({})",
                    inner.max_global_subscribers
                ));
            }

            let sub_id = inner.next_sub_id;
            inner.next_sub_id = inner.next_sub_id.saturating_add(1);
            let (tx, rx) = mpsc::channel(SUBSCRIBER_QUEUE_CAPACITY);
            let (replay, dropped_bytes) = {
                let buf = inner
                    .tasks
                    .entry(task_id)
                    .or_insert_with(|| TaskBuffer::new(now));
                let replay: Vec<BufferedChunk> = buf
                    .chunks
                    .iter()
                    .filter(|c| c.seq > after)
                    .cloned()
                    .collect();
                buf.subscribers.push((sub_id, tx));
                (replay, buf.dropped_bytes)
            };
            inner.active_subscribers = inner.active_subscribers.saturating_add(1);
            return Ok(OutputSubscription {
                broker: Arc::clone(self),
                task_id,
                sub_id,
                replay,
                dropped_bytes,
                terminal_status: None,
                rx: Some(rx),
            });
        }

        let (replay, dropped_bytes, terminal_status) = match inner.tasks.get(&task_id) {
            Some(buf) => {
                let replay = buf
                    .chunks
                    .iter()
                    .filter(|c| c.seq > after)
                    .cloned()
                    .collect();
                (
                    replay,
                    buf.dropped_bytes,
                    buf.terminal_status.or(known_terminal),
                )
            }
            None => (Vec::new(), 0, known_terminal),
        };
        Ok(OutputSubscription {
            broker: Arc::clone(self),
            task_id,
            sub_id: 0,
            replay,
            dropped_bytes,
            terminal_status,
            rx: None,
        })
    }

    /// Returns up to the last `max_bytes` currently buffered for `task_id` plus `dropped_bytes`.
    pub fn snapshot_tail_bytes(
        &self,
        task_id: &TaskId,
        max_bytes: usize,
    ) -> Option<(Vec<u8>, u64)> {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reap_expired(now);
        let buf = inner.tasks.get(task_id)?;
        if max_bytes == 0 {
            return Some((Vec::new(), buf.dropped_bytes));
        }
        let mut collected = Vec::new();
        let mut total = 0usize;
        for chunk in buf.chunks.iter().rev() {
            let b = chunk.bytes.as_bytes();
            if total + b.len() >= max_bytes {
                let need = max_bytes - total;
                collected.push(&b[b.len() - need..]);
                break;
            }
            collected.push(b);
            total += b.len();
        }
        let mut out = Vec::with_capacity(max_bytes.min(buf.buffered_bytes));
        for slice in collected.into_iter().rev() {
            out.extend_from_slice(slice);
        }
        Some((out, buf.dropped_bytes))
    }

    fn unsubscribe(&self, task_id: TaskId, sub_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed = false;
        let mut prune_empty = false;
        if let Some(buf) = inner.tasks.get_mut(&task_id) {
            let before = buf.subscribers.len();
            buf.subscribers.retain(|(id, _)| *id != sub_id);
            removed = buf.subscribers.len() < before;
            prune_empty = buf.subscribers.is_empty()
                && buf.chunks.is_empty()
                && buf.terminal_at.is_none()
                && buf.current_attempt == 0;
        }
        if removed {
            inner.active_subscribers = inner.active_subscribers.saturating_sub(1);
        }
        if prune_empty {
            inner.tasks.remove(&task_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_task_ring_evicts_oldest_and_tracks_dropped_bytes() {
        let broker = TaskOutputBroker::with_config(64, 1024, 16, 256, Duration::from_secs(30));
        let tid = TaskId::new();
        broker.begin_attempt(tid);

        for i in 1..=5u64 {
            let payload = vec![b'a' + (i as u8 - 1); 20];
            let seq = broker
                .ingest(tid, OutputStream::Stdout, i, TaskBytes::from(payload))
                .expect("ingest accepted");
            assert_eq!(seq, i);
        }

        // 5 * 20 = 100 bytes pushed into a 64-byte per-task ring: oldest 2 chunks (40 bytes) evicted.
        let sub = broker.subscribe(tid, None, false, None).unwrap();
        assert_eq!(sub.dropped_bytes, 40);
        assert_eq!(sub.replay.len(), 3);
        let seqs: Vec<u64> = sub.replay.iter().map(|c| c.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);
        assert_eq!(broker.stats().total_bytes, 60);
    }

    #[test]
    fn global_budget_evicts_terminal_before_active_then_lru_active() {
        let broker = TaskOutputBroker::with_config(100, 100, 16, 256, Duration::from_secs(30));
        let t_term = TaskId::new();
        let t_old = TaskId::new();
        let t_new = TaskId::new();

        broker.begin_attempt(t_term);
        broker.ingest(
            t_term,
            OutputStream::Stdout,
            1,
            TaskBytes::from(vec![b'T'; 50]),
        );
        broker.mark_terminal(t_term, TaskStatus::Completed);

        broker.begin_attempt(t_old);
        broker.ingest(
            t_old,
            OutputStream::Stdout,
            1,
            TaskBytes::from(vec![b'O'; 50]),
        );
        assert_eq!(broker.stats().total_bytes, 100);

        // Ingesting 50 bytes into `t_new` must evict `t_term` (terminal) first, keeping `t_old`.
        broker.begin_attempt(t_new);
        broker.ingest(
            t_new,
            OutputStream::Stdout,
            1,
            TaskBytes::from(vec![b'N'; 50]),
        );
        assert_eq!(broker.stats().total_bytes, 100);
        assert!(broker
            .subscribe(t_term, None, false, Some(TaskStatus::Completed))
            .unwrap()
            .replay
            .is_empty());
        assert_eq!(
            broker
                .subscribe(t_old, None, false, None)
                .unwrap()
                .replay
                .len(),
            1
        );

        // Ingesting another 50 bytes into `t_new` must now evict LRU active `t_old`.
        broker.ingest(
            t_new,
            OutputStream::Stdout,
            2,
            TaskBytes::from(vec![b'N'; 50]),
        );
        assert_eq!(broker.stats().total_bytes, 100);
        let old_sub = broker.subscribe(t_old, None, false, None).unwrap();
        assert!(old_sub.replay.is_empty());
        assert_eq!(old_sub.dropped_bytes, 50);
    }

    #[test]
    fn retries_keep_master_monotonic_broker_seq_and_increment_attempt() {
        let broker = TaskOutputBroker::new(DEFAULT_GLOBAL_LIVE_BUFFER_BYTES);
        let tid = TaskId::new();

        broker.begin_attempt(tid);
        let s1 = broker
            .ingest(
                tid,
                OutputStream::Stdout,
                1,
                TaskBytes::from_static(b"a1-1\n"),
            )
            .unwrap();
        let s2 = broker
            .ingest(
                tid,
                OutputStream::Stderr,
                2,
                TaskBytes::from_static(b"a1-2\n"),
            )
            .unwrap();
        assert_eq!((s1, s2), (1, 2));

        // Failover / retry starts worker_seq at 1 again, but broker_seq continues 3, 4 with attempt=2.
        broker.begin_attempt(tid);
        let s3 = broker
            .ingest(
                tid,
                OutputStream::Stdout,
                1,
                TaskBytes::from_static(b"a2-1\n"),
            )
            .unwrap();
        assert_eq!(s3, 3);

        let sub = broker.subscribe(tid, Some(2), false, None).unwrap();
        assert_eq!(sub.replay.len(), 1);
        assert_eq!(sub.replay[0].seq, 3);
        assert_eq!(sub.replay[0].attempt, 2);
        assert_eq!(sub.replay[0].bytes.as_bytes(), b"a2-1\n");
    }

    #[test]
    fn subscriber_caps_lagged_drop_and_remove_coupling() {
        let broker = TaskOutputBroker::with_config(1024, 4096, 2, 3, Duration::from_secs(30));
        let t1 = TaskId::new();
        let t2 = TaskId::new();
        broker.begin_attempt(t1);
        broker.begin_attempt(t2);

        let sub1 = broker.subscribe(t1, None, true, None).unwrap();
        let sub2 = broker.subscribe(t1, None, true, None).unwrap();
        // Per-task cap (2) enforced.
        assert!(broker.subscribe(t1, None, true, None).is_err());

        let sub3 = broker.subscribe(t2, None, true, None).unwrap();
        // Global cap (3) enforced.
        assert!(broker.subscribe(t2, None, true, None).is_err());
        assert_eq!(broker.stats().active_subscribers, 3);

        // Dropping sub1 frees its slot immediately.
        drop(sub1);
        assert_eq!(broker.stats().active_subscribers, 2);

        // Flooding > SUBSCRIBER_QUEUE_CAPACITY chunks without reading sub2 drops lagged sub2 cleanly.
        for i in 1..=(SUBSCRIBER_QUEUE_CAPACITY as u64 + 5) {
            broker.ingest(t1, OutputStream::Stdout, i, TaskBytes::from_static(b"x"));
        }
        assert_eq!(broker.stats().active_subscribers, 1);
        drop(sub2);

        // `remove` immediately clears buffers and closes remaining subscriber on t2.
        broker.ingest(t2, OutputStream::Stdout, 1, TaskBytes::from_static(b"y"));
        broker.remove(&t2);
        assert_eq!(broker.stats().active_subscribers, 0);
        drop(sub3);
    }

    #[test]
    fn zero_budget_disables_live_buffering() {
        let broker = TaskOutputBroker::new(0);
        let tid = TaskId::new();
        assert!(!broker.is_enabled());
        broker.begin_attempt(tid);
        assert!(broker
            .ingest(tid, OutputStream::Stdout, 1, TaskBytes::from_static(b"hi"))
            .is_none());
        assert!(broker.subscribe(tid, None, true, None).is_err());
    }
}
