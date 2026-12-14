//! Backend abstraction decoupling [`crate::bridge::AgentGridBridge`] from a concrete
//! in-process [`MasterHandle`].
//!
//! Provides the object-safe async [`GridBackend`] trait and its in-process implementation
//! [`InProcessBackend`]. Remote master attachment is provided by
//! [`crate::remote_backend::RemoteMasterBackend`].

use std::time::Duration;

use futures::future::BoxFuture;
use uuid::Uuid;

use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::task::{CheckpointData, Task, TaskId, TaskResult, TaskStatus};
use rusty_grid_master::queue::{TaskResultOrStatus, TaskState, TaskStatusDetail};
use rusty_grid_master::registry::WorkerStatus;
use rusty_grid_master::server::MasterHandle;

/// Boxed `Send` future alias used by the object-safe [`GridBackend`] trait.
pub type BoxGridFuture<'a, T> = BoxFuture<'a, GridResult<T>>;

/// Normalized task status returned by [`GridBackend::get_task_status`] and pending
/// [`GridTaskResult`] responses.
#[derive(Debug, Clone)]
pub struct GridTaskStatus {
    pub task_id: TaskId,
    pub status: TaskStatus,
    pub state_name: String,
    pub assigned_worker: Option<Uuid>,
    pub error: Option<String>,
    /// Populated by [`InProcessBackend`] for backward-compatible `TaskInfo` JSON payloads.
    pub task_info: Option<serde_json::Value>,
    /// Populated by [`InProcessBackend`] when a task checkpoint is recorded.
    pub checkpoint: Option<CheckpointData>,
}

/// Outcome of a non-blocking [`GridBackend::get_task_result`] query.
#[derive(Debug, Clone)]
pub enum GridTaskResult {
    Completed(TaskResult),
    Pending(GridTaskStatus),
}

/// Unified cluster status snapshot across in-process and remote Master backends.
#[derive(Debug, Clone)]
pub struct GridClusterStatus {
    pub active_workers: usize,
    pub total_workers: usize,
    pub queued_tasks: usize,
    pub running_tasks: usize,
    pub completed_tasks: usize,
    pub failed_tasks: usize,
    pub cancelled_tasks: usize,
    pub queue_json: serde_json::Value,
    pub workers_json: serde_json::Value,
}

/// Object-safe async backend trait powering [`crate::bridge::AgentGridBridge`].
pub trait GridBackend: Send + Sync {
    /// Submits a task asynchronously (`wait = false`) and returns its assigned [`TaskId`].
    fn submit_task(&self, task: Task, priority: u32) -> BoxGridFuture<'_, TaskId>;

    /// Submits a task and waits up to `timeout` for completion (`wait = true`).
    fn submit_and_wait(
        &self,
        task: Task,
        priority: u32,
        timeout: Duration,
    ) -> BoxGridFuture<'_, TaskResult>;

    /// Queries the current status of a specific task by ID.
    fn get_task_status(&self, task_id: TaskId) -> BoxGridFuture<'_, GridTaskStatus>;

    /// Queries the retained result of a task if terminal, or its current status otherwise.
    fn get_task_result(&self, task_id: TaskId) -> BoxGridFuture<'_, GridTaskResult>;

    /// Waits up to `timeout` for an already-submitted task to finish and returns its result.
    fn wait_task(&self, task_id: TaskId, timeout: Duration) -> BoxGridFuture<'_, TaskResult>;

    /// Requests cancellation of a task.
    ///
    /// Returns `Ok(true)` if the task was newly cancelled, or `Ok(false)` if it was already
    /// terminal or unknown.
    fn cancel_task(&self, task_id: TaskId) -> BoxGridFuture<'_, bool>;

    /// Queries cluster-wide queue metrics and worker inventory.
    fn cluster_status(&self) -> BoxGridFuture<'_, GridClusterStatus>;

    /// Lists workers serialized as JSON array elements.
    fn list_workers(&self) -> BoxGridFuture<'_, serde_json::Value>;

    /// Performs a bounded liveness check against the Master.
    fn health_check(&self) -> BoxGridFuture<'_, ()>;

    /// Closes any persistent transport resources held by the backend.
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// [`GridBackend`] backed by an embedded in-process [`MasterHandle`] (`--grid-master`).
#[derive(Clone)]
pub struct InProcessBackend {
    master: MasterHandle,
}

impl InProcessBackend {
    /// Creates a new [`InProcessBackend`] wrapping `master`.
    pub fn new(master: MasterHandle) -> Self {
        Self { master }
    }

    /// Returns a reference to the underlying [`MasterHandle`].
    pub fn master(&self) -> &MasterHandle {
        &self.master
    }
}

fn detail_to_grid_status(
    task_id: TaskId,
    detail: TaskStatusDetail,
    checkpoint: Option<CheckpointData>,
) -> GridTaskStatus {
    let TaskStatusDetail {
        info,
        result_exit_code,
        result_error,
    } = detail;
    let (status, error) = match result_exit_code {
        Some(0) => (TaskStatus::Completed, result_error),
        Some(130) => (TaskStatus::Cancelled, result_error),
        Some(_) => (TaskStatus::Failed, result_error),
        None => (info.state.into(), info.error_message.clone()),
    };
    let task_info = serde_json::to_value(&info).ok();
    GridTaskStatus {
        task_id,
        status,
        state_name: format!("{:?}", info.state),
        assigned_worker: info.assigned_worker_id,
        error,
        task_info,
        checkpoint,
    }
}

impl GridBackend for InProcessBackend {
    fn submit_task(&self, task: Task, priority: u32) -> BoxGridFuture<'_, TaskId> {
        Box::pin(async move { self.master.submit_task_with_priority(task, priority).await })
    }

    fn submit_and_wait(
        &self,
        task: Task,
        priority: u32,
        timeout: Duration,
    ) -> BoxGridFuture<'_, TaskResult> {
        Box::pin(async move {
            let task_id = self
                .master
                .submit_task_with_priority(task, priority)
                .await?;
            self.master.wait_task(task_id, Some(timeout)).await
        })
    }

    fn get_task_status(&self, task_id: TaskId) -> BoxGridFuture<'_, GridTaskStatus> {
        Box::pin(async move {
            let detail = self
                .master
                .queue()
                .get_status_detail(&task_id)
                .await
                .ok_or(GridError::TaskNotFound(task_id.0))?;
            let checkpoint = self.master.get_checkpoint(&task_id).await;
            Ok(detail_to_grid_status(task_id, detail, checkpoint))
        })
    }

    fn get_task_result(&self, task_id: TaskId) -> BoxGridFuture<'_, GridTaskResult> {
        Box::pin(async move {
            match self
                .master
                .queue()
                .get_result_or_status(&task_id)
                .await
                .ok_or(GridError::TaskNotFound(task_id.0))?
            {
                TaskResultOrStatus::Completed(res) => Ok(GridTaskResult::Completed(*res)),
                TaskResultOrStatus::Status(detail) => {
                    let checkpoint = self.master.get_checkpoint(&task_id).await;
                    Ok(GridTaskResult::Pending(detail_to_grid_status(
                        task_id, detail, checkpoint,
                    )))
                }
            }
        })
    }

    fn wait_task(&self, task_id: TaskId, timeout: Duration) -> BoxGridFuture<'_, TaskResult> {
        Box::pin(async move { self.master.wait_task(task_id, Some(timeout)).await })
    }

    fn cancel_task(&self, task_id: TaskId) -> BoxGridFuture<'_, bool> {
        Box::pin(async move {
            let was_terminal = match self.master.get_task_info(task_id).await {
                Ok(info) => info.state.is_terminal(),
                Err(GridError::TaskNotFound(_)) => return Ok(false),
                Err(e) => return Err(e),
            };
            if was_terminal {
                return Ok(false);
            }
            match self.master.cancel_task(task_id).await {
                Ok(()) => match self.master.get_task_info(task_id).await {
                    Ok(info) => Ok(info.state == TaskState::Cancelled),
                    Err(GridError::TaskNotFound(_)) => Ok(false),
                    Err(e) => Err(e),
                },
                Err(GridError::TaskNotFound(_)) => Ok(false),
                Err(e) => Err(e),
            }
        })
    }

    fn cluster_status(&self) -> BoxGridFuture<'_, GridClusterStatus> {
        Box::pin(async move {
            let stats = self.master.queue_stats().await?;
            let workers = self.master.list_workers().await?;
            let active_workers = workers
                .iter()
                .filter(|w| w.status == WorkerStatus::Connected)
                .count();
            let (queued_tasks, running_tasks, completed_tasks, failed_tasks, cancelled_tasks) =
                stats.cluster_buckets();
            let queue_json = serde_json::to_value(&stats)?;
            let workers_json = serde_json::to_value(&workers)?;
            Ok(GridClusterStatus {
                active_workers,
                total_workers: workers.len(),
                queued_tasks,
                running_tasks,
                completed_tasks,
                failed_tasks,
                cancelled_tasks,
                queue_json,
                workers_json,
            })
        })
    }

    fn list_workers(&self) -> BoxGridFuture<'_, serde_json::Value> {
        Box::pin(async move {
            let workers = self.master.list_workers().await?;
            Ok(serde_json::to_value(&workers)?)
        })
    }

    fn health_check(&self) -> BoxGridFuture<'_, ()> {
        Box::pin(async move { self.master.queue_stats().await.map(|_| ()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::task::{TaskRequirements, TaskSpec};
    use rusty_grid_master::server::{MasterServer, ServerConfig};

    fn dummy_task() -> Task {
        Task::new(
            TaskSpec::new_command("echo", vec!["ok".to_string()]),
            TaskRequirements::default(),
        )
    }

    #[tokio::test]
    async fn in_process_backend_unknown_task_returns_not_found() {
        let master = MasterServer::spawn(ServerConfig::new("127.0.0.1:0".parse().unwrap()))
            .await
            .expect("spawn master");
        let backend = InProcessBackend::new(master);
        let missing = TaskId::new();

        assert!(matches!(
            backend.get_task_status(missing).await,
            Err(GridError::TaskNotFound(id)) if id == missing.0
        ));
        assert!(matches!(
            backend.get_task_result(missing).await,
            Err(GridError::TaskNotFound(id)) if id == missing.0
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn in_process_backend_result_and_status_snapshots_are_atomic_under_completion() {
        let master = MasterServer::spawn(ServerConfig::new("127.0.0.1:0".parse().unwrap()))
            .await
            .expect("spawn master");
        let backend = InProcessBackend::new(master.clone());
        let worker_id = Uuid::new_v4();

        // Stress concurrent completion against `get_task_result` and `get_task_status` so any
        // two-lock split between `get_task_info` and `get_status_detail`/`get_result` is caught.
        for _ in 0..200 {
            let task_id = backend
                .submit_task(dummy_task(), 0)
                .await
                .expect("submit task");
            master
                .queue()
                .schedule_task(&task_id, worker_id)
                .await
                .expect("schedule task");
            master
                .queue()
                .mark_running(&task_id, worker_id)
                .await
                .expect("mark running");

            let completer_q = master.queue().clone();
            let completer = tokio::spawn(async move {
                tokio::task::yield_now().await;
                let res = TaskResult::success(worker_id, task_id, "done", 1, false);
                completer_q.record_result(res).await.expect("record result");
            });

            loop {
                match backend
                    .get_task_result(task_id)
                    .await
                    .expect("get_task_result")
                {
                    GridTaskResult::Completed(res) => {
                        assert_eq!(res.task_id, task_id);
                        assert_eq!(res.exit_code, 0);
                        assert_eq!(res.stdout, "done");
                        break;
                    }
                    GridTaskResult::Pending(st) => {
                        assert!(
                            !matches!(
                                st.status,
                                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
                            ),
                            "get_task_result returned Pending with terminal status {:?} (state_name={})",
                            st.status,
                            st.state_name
                        );
                        assert_ne!(
                            st.state_name, "Completed",
                            "Pending result must never carry terminal state_name"
                        );
                    }
                }
                let st = backend
                    .get_task_status(task_id)
                    .await
                    .expect("get_task_status");
                if matches!(st.status, TaskStatus::Completed) {
                    assert_eq!(
                        st.state_name, "Completed",
                        "get_task_status returned torn snapshot: status={:?} state_name={}",
                        st.status, st.state_name
                    );
                }
                tokio::task::yield_now().await;
            }
            completer.await.expect("completer join");

            // After completion, status must agree across status/state_name/task_info.
            let final_st = backend
                .get_task_status(task_id)
                .await
                .expect("final get_task_status");
            assert_eq!(final_st.status, TaskStatus::Completed);
            assert_eq!(final_st.state_name, "Completed");
            assert_eq!(
                final_st
                    .task_info
                    .as_ref()
                    .and_then(|v| v.get("state"))
                    .and_then(|v| v.as_str()),
                Some("completed")
            );
        }
    }

    #[tokio::test]
    async fn in_process_backend_derives_failed_and_cancelled_status_atomically() {
        let master = MasterServer::spawn(ServerConfig::new("127.0.0.1:0".parse().unwrap()))
            .await
            .expect("spawn master");
        let backend = InProcessBackend::new(master.clone());
        let worker_id = Uuid::new_v4();

        for (exit_code, expected_status, err_msg) in [
            (7, TaskStatus::Failed, "nonzero exit"),
            (130, TaskStatus::Cancelled, "interrupted"),
        ] {
            let task_id = backend
                .submit_task(dummy_task(), 0)
                .await
                .expect("submit task");
            master
                .queue()
                .schedule_task(&task_id, worker_id)
                .await
                .expect("schedule task");
            master
                .queue()
                .mark_running(&task_id, worker_id)
                .await
                .expect("mark running");
            let fail_res = TaskResult::failure(
                worker_id,
                task_id,
                exit_code,
                "",
                "",
                1,
                Some(err_msg.to_string()),
            );
            master
                .queue()
                .record_result(fail_res)
                .await
                .expect("record result");

            let st = backend
                .get_task_status(task_id)
                .await
                .expect("get_task_status");
            assert_eq!(st.status, expected_status);
            assert_eq!(st.error.as_deref(), Some(err_msg));

            match backend
                .get_task_result(task_id)
                .await
                .expect("get_task_result")
            {
                GridTaskResult::Completed(res) => assert_eq!(res.exit_code, exit_code),
                GridTaskResult::Pending(other) => {
                    panic!("expected Completed result for exit_code={exit_code}, got {other:?}")
                }
            }
        }
    }
}
