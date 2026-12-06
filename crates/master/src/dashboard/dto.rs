//! Data Transfer Objects (DTO) for OxideSwarm Web Observability Dashboard.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::queue::{QueueStats, TaskInfo};
use crate::registry::WorkerInfo;

/// Aggregated cluster health and operational metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterStatusDto {
    /// Framework / master version string.
    pub version: String,
    /// Master server uptime in seconds.
    pub uptime_secs: u64,
    /// Master TCP socket address string (e.g. "127.0.0.1:8080").
    pub master_addr: String,
    /// Embedded dashboard HTTP socket address string (e.g. "127.0.0.1:3000"), if enabled.
    pub dashboard_addr: Option<String>,
    /// Summary counts of worker nodes by operational state.
    pub workers: WorkerSummaryDto,
    /// Summary counts of tasks by lifecycle state.
    pub tasks: QueueStats,
    /// Master's active P2P ticket for 1-click worker pairing.
    #[serde(default)]
    pub p2p_ticket: Option<String>,
    /// Error message when the attached `TaskStore` writer has failed since startup (`None` when
    /// durability is healthy or no `--state-dir` is configured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_error: Option<String>,
}

/// Summary counts of connected and active worker nodes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct WorkerSummaryDto {
    /// Total registered workers across all states.
    pub total: usize,
    /// Workers in `Connected` (idle/ready) state.
    pub connected: usize,
    /// Workers currently executing one or more tasks (`Busy`).
    pub busy: usize,
    /// Workers currently disconnected or reaped.
    pub disconnected: usize,
}

impl<'de> Deserialize<'de> for WorkerSummaryDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct WorkerSummaryVisitor;

        impl<'de> serde::de::Visitor<'de> for WorkerSummaryVisitor {
            type Value = WorkerSummaryDto;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a worker summary object or a list of worker items")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut total = 0;
                let mut connected = 0;
                let mut busy = 0;
                let mut disconnected = 0;

                while let Some(val) = seq.next_element::<serde_json::Value>()? {
                    total += 1;
                    if let Some(status_str) = val.get("status").and_then(|s| s.as_str()) {
                        let lower = status_str.to_lowercase();
                        if lower.contains("busy") {
                            busy += 1;
                        } else if lower.contains("disconnect") || lower.contains("reap") {
                            disconnected += 1;
                        } else {
                            connected += 1;
                        }
                    } else {
                        connected += 1;
                    }
                }

                Ok(WorkerSummaryDto {
                    total,
                    connected,
                    busy,
                    disconnected,
                })
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut total = None;
                let mut connected = None;
                let mut busy = None;
                let mut disconnected = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "total" => total = Some(map.next_value()?),
                        "connected" => connected = Some(map.next_value()?),
                        "busy" => busy = Some(map.next_value()?),
                        "disconnected" => disconnected = Some(map.next_value()?),
                        _ => {
                            let _ = map.next_value::<serde_json::Value>()?;
                        }
                    }
                }

                Ok(WorkerSummaryDto {
                    total: total.unwrap_or(0),
                    connected: connected.unwrap_or(0),
                    busy: busy.unwrap_or(0),
                    disconnected: disconnected.unwrap_or(0),
                })
            }
        }

        deserializer.deserialize_any(WorkerSummaryVisitor)
    }
}

/// Full point-in-time state snapshot of the cluster, delivered upon WebSocket handshake.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterSnapshotDto {
    /// Epoch timestamp in seconds when this snapshot was captured.
    pub timestamp_utc: u64,
    /// Master node uptime in seconds.
    pub uptime_secs: u64,
    /// Framework version string.
    pub version: String,
    /// High-level cluster status summary.
    pub status: ClusterStatusDto,
    /// Snapshot of all registered worker nodes and their telemetry.
    pub workers: Vec<WorkerInfo>,
    /// Snapshot of the newest tasks in the master queue, newest first (at most
    /// [`SNAPSHOT_MAX_TASKS`]; `status.tasks` carries the true counts).
    pub tasks: Vec<TaskInfo>,
}

/// Real-time event messages streamed to WebSocket and SSE clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum DashboardStreamMessage {
    /// Initial full snapshot sent immediately upon WebSocket connection establishment.
    Snapshot(ClusterSnapshotDto),
    /// Incremental worker heartbeat telemetry event.
    WorkerHeartbeat {
        worker_id: Uuid,
        cpu_usage_pct: f32,
        ram_available_mb: u64,
        active_tasks: usize,
        timestamp: u64,
    },
    /// Notification that a new worker registered or an existing worker reconnected.
    WorkerRegistered(WorkerInfo),
    /// Notification that a worker disconnected or was reaped.
    WorkerDisconnected { worker_id: Uuid, reason: String },
    /// Notification that a task changed state, was assigned, or finished.
    TaskUpdated(TaskInfo),
    /// Periodic or event-driven update of queue statistics.
    StatsUpdated(QueueStats),
}

impl DashboardStreamMessage {
    /// Returns the SSE event type identifier string.
    pub fn event_name(&self) -> &'static str {
        match self {
            DashboardStreamMessage::Snapshot(_) => "snapshot",
            DashboardStreamMessage::WorkerRegistered(_) => "worker_registered",
            DashboardStreamMessage::WorkerHeartbeat { .. } => "worker_heartbeat",
            DashboardStreamMessage::WorkerDisconnected { .. } => "worker_disconnected",
            DashboardStreamMessage::TaskUpdated(_) => "task_updated",
            DashboardStreamMessage::StatsUpdated(_) => "stats_updated",
        }
    }
}

/// Tasks returned by `GET /api/tasks` when no `limit` is given.
pub const DEFAULT_TASK_LIST_LIMIT: usize = 100;

/// Largest `limit` honoured by `GET /api/tasks`; a bigger one is clamped to this.
pub const MAX_TASK_LIST_LIMIT: usize = 1000;

/// Tasks (newest first) carried by a dashboard snapshot. A master that retains tens of thousands
/// of finished tasks must not serialise all of them into every WebSocket/SSE (re)sync.
pub const SNAPSHOT_MAX_TASKS: usize = 1000;

/// URL query parameters for filtering `GET /api/tasks`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct TaskQueryParams {
    /// Optional filter by task state (e.g. "queued", "running", "completed", "failed").
    pub state: Option<String>,
    /// Optional maximum number of tasks to return (default [`DEFAULT_TASK_LIST_LIMIT`], at most
    /// [`MAX_TASK_LIST_LIMIT`]). Tasks are listed newest submission first.
    pub limit: Option<usize>,
    /// Optional number of (newest) matching tasks to skip, for paging.
    pub offset: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::TaskState;
    use crate::registry::WorkerStatus;

    #[test]
    fn worker_summary_dto_deserializes_from_both_map_and_worker_array() {
        // Object form with missing keys defaults omitted fields to 0 and ignores unknown fields.
        let from_map: WorkerSummaryDto =
            serde_json::from_str(r#"{"total": 5, "busy": 2, "extra": "ignored"}"#).unwrap();
        assert_eq!(
            from_map,
            WorkerSummaryDto {
                total: 5,
                connected: 0,
                busy: 2,
                disconnected: 0,
            }
        );

        // Sequence form (from `/api/status`) aggregates counts case-insensitively by status.
        let from_seq: WorkerSummaryDto = serde_json::from_str(
            r#"[
                {"status": "Connected"},
                {"status": "BUSY"},
                {"status": "Disconnected"},
                {"status": "reaped"},
                {"name": "missing-status-defaults-connected"}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            from_seq,
            WorkerSummaryDto {
                total: 5,
                connected: 2,
                busy: 1,
                disconnected: 2,
            }
        );

        // Invalid scalar type triggers visitor expecting message.
        let err = serde_json::from_str::<WorkerSummaryDto>("42").unwrap_err();
        assert!(err.to_string().contains("worker summary"));
    }

    #[test]
    fn dashboard_stream_message_event_names_and_cluster_status_serialization() {
        let status = ClusterStatusDto {
            version: "0.4.8".into(),
            uptime_secs: 120,
            master_addr: "127.0.0.1:8088".into(),
            dashboard_addr: Some("127.0.0.1:8080".into()),
            workers: WorkerSummaryDto {
                total: 1,
                connected: 1,
                busy: 0,
                disconnected: 0,
            },
            tasks: QueueStats::default(),
            p2p_ticket: None,
            store_error: None,
        };
        let status_json = serde_json::to_string(&status).unwrap();
        assert!(
            !status_json.contains("store_error"),
            "None store_error must be omitted from serialized JSON"
        );
        let roundtrip: ClusterStatusDto = serde_json::from_str(&status_json).unwrap();
        assert_eq!(roundtrip, status);

        let wid = Uuid::new_v4();
        let worker_info = WorkerInfo {
            worker_id: wid,
            session_id: 1,
            capabilities: rusty_grid_core::WorkerCapabilities::new(
                "w1", 4, 8192, false, false, None,
            ),
            status: WorkerStatus::Connected,
            active_tasks: 0,
            last_heartbeat_timestamp: 100,
            registered_timestamp: 90,
            remote_addr: "127.0.0.1:5000".parse().unwrap(),
            cpu_usage_pct: 12.5,
            ram_available_mb: 4096,
            features: rusty_grid_core::protocol::ProtocolCapabilities::empty(),
            mobile_status: None,
            paused: false,
            gpu_paused: false,
        };
        let task_info = TaskInfo {
            task_id: rusty_grid_core::task::TaskId::new(),
            state: TaskState::Queued,
            priority: 0,
            gpu_required: false,
            assigned_worker_id: None,
            retry_count: 0,
            failover_count: 0,
            evacuation_count: 0,
            submitted_at_utc: 100,
            execution_time_ms: None,
            exit_code: None,
            error_message: None,
        };
        let snapshot = ClusterSnapshotDto {
            timestamp_utc: 100,
            uptime_secs: 120,
            version: "0.4.8".into(),
            status,
            workers: vec![worker_info.clone()],
            tasks: vec![task_info.clone()],
        };

        assert_eq!(
            DashboardStreamMessage::Snapshot(snapshot).event_name(),
            "snapshot"
        );
        assert_eq!(
            DashboardStreamMessage::WorkerRegistered(worker_info).event_name(),
            "worker_registered"
        );
        assert_eq!(
            DashboardStreamMessage::WorkerHeartbeat {
                worker_id: wid,
                cpu_usage_pct: 5.0,
                ram_available_mb: 4096,
                active_tasks: 1,
                timestamp: 101,
            }
            .event_name(),
            "worker_heartbeat"
        );
        assert_eq!(
            DashboardStreamMessage::WorkerDisconnected {
                worker_id: wid,
                reason: "eof".into(),
            }
            .event_name(),
            "worker_disconnected"
        );
        assert_eq!(
            DashboardStreamMessage::TaskUpdated(task_info).event_name(),
            "task_updated"
        );
        assert_eq!(
            DashboardStreamMessage::StatsUpdated(QueueStats::default()).event_name(),
            "stats_updated"
        );
    }
}
