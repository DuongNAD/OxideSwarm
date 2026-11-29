use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{
        rejection::JsonRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
        Extension, Path, Query, State,
    },
    http::{header, HeaderName, HeaderValue, Method, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Json, Response,
    },
    routing::{delete, get, post},
    Router,
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Semaphore};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{debug, error, info, warn};

mod members;

use crate::auth::{
    rbac_auth_middleware, resolve_dashboard_auth, security_headers_middleware, AuthConfig,
    AuthIdentity, AuthScope,
};
use crate::dashboard::dto::{
    ClusterSnapshotDto, ClusterStatusDto, DashboardStreamMessage, TaskQueryParams,
    WorkerSummaryDto, DEFAULT_TASK_LIST_LIMIT, MAX_TASK_LIST_LIMIT, SNAPSHOT_MAX_TASKS,
};
use crate::fair_share::SubmitterId;
use crate::queue::{TaskInfo, TaskQueue};
use crate::quotas::{
    ParticipantQuota, PriorityBand, QuotaController, QuotasSnapshotDto, MEMBER_PARTICIPANT_PREFIX,
};
use crate::registry::{WorkerInfo, WorkerRegistry, WorkerStatus};
use rusty_grid_core::mode::{
    dispatch_mode_action, find_workspace_root, get_mode_descriptors, ModeDescriptor,
    ModeExecutionResult, WorkflowMode,
};
use rusty_grid_core::task::{Task, TaskId, TaskRequirements, TaskSpec};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModesRunState {
    pub current_mode: Option<String>,
    pub current_action: Option<String>,
    pub is_running: bool,
    pub status: String,
    pub logs: Vec<String>,
    pub last_result: Option<ModeExecutionResult>,
}

/// Open WebSocket + SSE streams a dashboard serves at once; further ones get 503.
pub const MAX_STREAM_CLIENTS: usize = 64;

/// A stream client that does not accept a message within this long is dropped (half-open phone).
const STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest WebSocket message/frame a dashboard client may send (it only ever sends tiny commands).
const WS_MAX_MESSAGE_BYTES: usize = 4 * 1024;

/// Minimum spacing of the full snapshots one stream client can cause, requested or resync.
const SNAPSHOT_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Entries of `tasks.active_list` in `/api/status` (the counts stay exact).
pub const STATUS_ACTIVE_LIST_LIMIT: usize = 100;

/// Largest task timeout `POST /api/tasks` accepts (7 days).
const MAX_SUBMIT_TIMEOUT_SECS: u64 = 7 * 24 * 3600;

/// Entries of `discovery_hosts` in `/api/status`.
const MAX_DISCOVERY_HOSTS: usize = 16;

/// Port of the standby portal every worker serves (see `WorkerConfig::redirection_portal_port`).
const WORKER_PORTAL_PORT: u16 = 8080;

#[derive(Clone)]
pub struct WebUiState {
    pub registry: WorkerRegistry,
    pub queue: TaskQueue,
    pub scheduler_notify: Arc<tokio::sync::Notify>,
    pub modes_state: Arc<tokio::sync::Mutex<ModesRunState>>,
    pub master_handle: Option<crate::server::MasterHandle>,
    pub quota_controller: Option<Arc<QuotaController>>,
    pub p2p_ticket: Option<String>,
    pub broadcast_tx: broadcast::Sender<DashboardStreamMessage>,
    pub server_addr: SocketAddr,
    pub dashboard_addr: Option<SocketAddr>,
    pub started_at: Instant,
    pub auth_config: Arc<AuthConfig>,
    /// Permits for open WebSocket/SSE streams ([`MAX_STREAM_CLIENTS`]).
    pub stream_slots: Arc<Semaphore>,
    pub cluster_secret: Option<rusty_grid_core::ClusterSecret>,
    pub rendezvous_registry:
        Arc<tokio::sync::RwLock<Option<rusty_grid_core::discovery::RendezvousLease>>>,
    pub members: Arc<crate::server::MemberStore>,
    pub(crate) auth_ctx: crate::server::MasterAuthContext,
    pub(crate) waiters: crate::server::WaiterMap,
}

impl WebUiState {
    /// Assembles a complete, ground-truth cluster snapshot.
    pub async fn build_snapshot(&self) -> ClusterSnapshotDto {
        let workers = self.registry.list_all_workers().await;
        // Newest first and bounded: `status.tasks` has the exact counts for everything else.
        let tasks = self
            .queue
            .recent_tasks(|_| true, 0, SNAPSHOT_MAX_TASKS)
            .await;
        let stats = self.queue.stats().await;

        let mut connected = 0;
        let mut busy = 0;
        let mut disconnected = 0;

        for w in &workers {
            match w.status {
                WorkerStatus::Connected => connected += 1,
                WorkerStatus::Busy => busy += 1,
                WorkerStatus::Disconnected => disconnected += 1,
            }
        }

        let store_error = stats.store_error.clone();
        let status_dto = ClusterStatusDto {
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            master_addr: self.server_addr.to_string(),
            dashboard_addr: self.dashboard_addr.map(|a| a.to_string()),
            workers: WorkerSummaryDto {
                total: workers.len(),
                connected,
                busy,
                disconnected,
            },
            tasks: stats,
            p2p_ticket: self.p2p_ticket.clone(),
            store_error,
        };

        ClusterSnapshotDto {
            timestamp_utc: chrono::Utc::now().timestamp() as u64,
            uptime_secs: self.started_at.elapsed().as_secs(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            status: status_dto,
            workers,
            tasks,
        }
    }
}

/// Creates a fresh `WebUiState` instance with initialized run state.
pub fn create_web_ui_state(
    registry: WorkerRegistry,
    queue: TaskQueue,
    scheduler_notify: Arc<tokio::sync::Notify>,
    master_handle: Option<crate::server::MasterHandle>,
    p2p_ticket: Option<String>,
) -> WebUiState {
    let (broadcast_tx, _) = broadcast::channel(256);
    let server_addr = master_handle
        .as_ref()
        .map(|h| h.server_addr())
        .unwrap_or_else(|| "127.0.0.1:8080".parse().unwrap());
    let dashboard_addr = master_handle.as_ref().and_then(|h| h.dashboard_addr());
    let modes_state = Arc::new(tokio::sync::Mutex::new(ModesRunState {
        current_mode: None,
        current_action: None,
        is_running: false,
        status: "idle".to_string(),
        logs: Vec::new(),
        last_result: None,
    }));
    let cluster_secret = master_handle
        .as_ref()
        .and_then(|h| h.cluster_secret().cloned());
    let quota_controller = master_handle
        .as_ref()
        .map(|h| Arc::clone(h.quota_controller()));
    let (auth_ctx, waiters) = match master_handle.as_ref() {
        Some(handle) => (handle.auth_ctx().clone(), handle.waiters().clone()),
        None => {
            let ctx = crate::server::MasterAuthContext {
                p2p_ticket: p2p_ticket.clone(),
                ..Default::default()
            };
            (ctx, crate::server::WaiterMap::default())
        }
    };
    let members = Arc::clone(&auth_ctx.members);
    WebUiState {
        registry,
        queue,
        scheduler_notify,
        modes_state,
        master_handle,
        quota_controller,
        p2p_ticket,
        broadcast_tx,
        server_addr,
        dashboard_addr,
        started_at: Instant::now(),
        auth_config: Arc::new(AuthConfig::default()),
        stream_slots: Arc::new(Semaphore::new(MAX_STREAM_CLIENTS)),
        cluster_secret,
        rendezvous_registry: Arc::new(tokio::sync::RwLock::new(None)),
        members,
        auth_ctx,
        waiters,
    }
}

/// Backward-compatible 5-argument helper creating the full Web UI router.
///
/// Authentication is [`AuthConfig::default`]: every API route needs a token. Use
/// [`create_web_ui_router_with_auth`] to supply tokens or opt in to dev mode.
pub fn create_web_ui_router(
    registry: WorkerRegistry,
    queue: TaskQueue,
    scheduler_notify: Arc<tokio::sync::Notify>,
    master_handle: Option<crate::server::MasterHandle>,
    p2p_ticket: Option<String>,
) -> Router {
    create_web_ui_router_with_auth(
        registry,
        queue,
        scheduler_notify,
        master_handle,
        p2p_ticket,
        AuthConfig::default(),
    )
}

/// [`create_web_ui_router`] with an explicit authentication configuration.
///
/// The dev-mode loopback bypass needs the peer address, so serve the router with
/// `into_make_service_with_connect_info::<SocketAddr>()`; without it the peer is unknown and the
/// bypass fails closed (tokens keep working).
pub fn create_web_ui_router_with_auth(
    registry: WorkerRegistry,
    queue: TaskQueue,
    scheduler_notify: Arc<tokio::sync::Notify>,
    master_handle: Option<crate::server::MasterHandle>,
    p2p_ticket: Option<String>,
    auth_config: AuthConfig,
) -> Router {
    let (tx, _) = broadcast::channel(256);
    let server_addr = master_handle
        .as_ref()
        .map(|h| h.server_addr())
        .unwrap_or_else(|| "127.0.0.1:8080".parse().unwrap());
    let dashboard_addr = master_handle.as_ref().and_then(|h| h.dashboard_addr());

    create_web_ui_router_full(
        registry,
        queue,
        scheduler_notify,
        master_handle,
        p2p_ticket,
        tx,
        server_addr,
        dashboard_addr,
        Instant::now(),
        Arc::new(auth_config),
    )
}

/// Full constructor for creating the unified Web UI router with streaming and auth.
///
/// Every route (REST, `/ws`, `/api/stream`, SSE, POST handlers and the fallback) is wrapped by the
/// RBAC middleware; only `GET /` (the static SPA shell), `GET /api/discovery/probe`,
/// `GET /api/rendezvous/master`, and `POST /api/rendezvous/register` are public. Cross-origin
/// browser access is denied unless the origin is listed in [`AuthConfig::allowed_origins`].
#[allow(clippy::too_many_arguments)]
pub fn create_web_ui_router_full(
    registry: WorkerRegistry,
    queue: TaskQueue,
    scheduler_notify: Arc<tokio::sync::Notify>,
    master_handle: Option<crate::server::MasterHandle>,
    p2p_ticket: Option<String>,
    broadcast_tx: broadcast::Sender<DashboardStreamMessage>,
    server_addr: SocketAddr,
    dashboard_addr: Option<SocketAddr>,
    started_at: Instant,
    auth_config: Arc<AuthConfig>,
) -> Router {
    let modes_state = Arc::new(tokio::sync::Mutex::new(ModesRunState {
        current_mode: None,
        current_action: None,
        is_running: false,
        status: "idle".to_string(),
        logs: Vec::new(),
        last_result: None,
    }));

    // Defence in depth: whatever the caller configured, the unauthenticated dev bypass never
    // applies to a dashboard bound to a non-loopback address.
    let auth_config = match dashboard_addr {
        Some(addr) if auth_config.dev_mode && !addr.ip().to_canonical().is_loopback() => {
            Arc::new(resolve_dashboard_auth((*auth_config).clone(), true, false, addr).0)
        }
        _ => auth_config,
    };

    let cluster_secret = master_handle
        .as_ref()
        .and_then(|h| h.cluster_secret().cloned());
    let quota_controller = master_handle
        .as_ref()
        .map(|h| Arc::clone(h.quota_controller()));
    let (auth_ctx, waiters) = match master_handle.as_ref() {
        Some(handle) => (handle.auth_ctx().clone(), handle.waiters().clone()),
        None => {
            let ctx = crate::server::MasterAuthContext {
                p2p_ticket: p2p_ticket.clone(),
                ..Default::default()
            };
            (ctx, crate::server::WaiterMap::default())
        }
    };
    let members = Arc::clone(&auth_ctx.members);
    let state = WebUiState {
        registry,
        queue,
        scheduler_notify,
        modes_state,
        master_handle,
        quota_controller,
        p2p_ticket,
        broadcast_tx,
        server_addr,
        dashboard_addr,
        started_at,
        auth_config: Arc::clone(&auth_config),
        stream_slots: Arc::new(Semaphore::new(MAX_STREAM_CLIENTS)),
        cluster_secret,
        rendezvous_registry: Arc::new(tokio::sync::RwLock::new(None)),
        members,
        auth_ctx,
        waiters,
    };

    Router::new()
        // HTML Cockpit Single Page Application
        .route("/", get(index_html))
        // Observability & Telemetry APIs
        .route("/metrics", get(api_metrics))
        .route("/api/status", get(api_status))
        .route("/api/workers", get(api_get_workers))
        .route("/api/tasks", get(api_get_tasks).post(api_submit_task))
        .route("/api/tasks/{task_id}", get(api_get_task_standardized))
        // Per-Participant Quota & Label APIs (`ECO-9`)
        .route("/api/quotas", get(api_get_quotas))
        .route("/api/quotas/default", post(api_set_default_quota))
        .route(
            "/api/quotas/participants/{participant}",
            post(api_set_participant_quota),
        )
        .route(
            "/api/members/{member_id}/participant",
            post(api_set_member_participant),
        )
        // Member & Invite Administration APIs (Admin scope enforced in auth.rs)
        .route("/api/members", get(members::api_get_members))
        .route(
            "/api/members/{name_or_id}/approve",
            post(members::api_approve_member),
        )
        .route(
            "/api/members/{name_or_id}/reject",
            post(members::api_reject_member),
        )
        .route(
            "/api/members/{name_or_id}/revoke",
            post(members::api_revoke_member),
        )
        .route(
            "/api/members/{name_or_id}/rename",
            post(members::api_rename_member),
        )
        .route(
            "/api/invites",
            get(members::api_list_invites).post(members::api_create_invite),
        )
        .route("/api/invites/{id}", delete(members::api_revoke_invite))
        // Discovery & Rendezvous Probe APIs
        .route("/api/discovery/probe", get(api_discovery_probe))
        .route("/api/rendezvous/register", post(api_rendezvous_register))
        .route("/api/rendezvous/master", get(api_rendezvous_master))
        // Real-Time Telemetry Streaming
        .route("/ws", get(ws_handler))
        .route("/api/stream", get(ws_handler))
        .route("/api/stream/sse", get(sse_handler))
        // Workflow Mode Endpoints
        .route("/api/modes", get(api_get_modes))
        .route("/api/modes/run", post(api_run_mode))
        .route("/api/modes/status", get(api_mode_status))
        // Middlewares. The last `.layer` is the outermost: security headers wrap everything
        // (including 401s), CORS answers preflights before authentication is demanded, and the
        // RBAC layer guards every route and the fallback.
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&auth_config),
            rbac_auth_middleware,
        ))
        .layer(build_cors_layer(&auth_config.allowed_origins))
        .layer(axum::middleware::from_fn(security_headers_middleware))
        .with_state(state)
}

/// CORS policy of the dashboard API: same-origin only unless `allowed_origins` lists exact origins.
///
/// With an empty list the layer is inert and no `Access-Control-*` header is ever emitted, so
/// browsers refuse to read cross-origin responses; `*` is deliberately ignored. Credentials are
/// bearer tokens in a header, so `Access-Control-Allow-Credentials` is never set. Note that the
/// layer answers every `OPTIONS` request itself (an empty 200), before authentication, because a
/// preflight cannot carry credentials; no data is reachable through it.
fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    let origins: Vec<HeaderValue> = allowed_origins
        .iter()
        .filter_map(|origin| {
            let origin = origin.trim().trim_end_matches('/');
            if origin == "*" {
                warn!("Ignoring wildcard '*' in dashboard allowed_origins; list exact origins instead");
                return None;
            }
            match HeaderValue::from_str(origin) {
                Ok(value) if !origin.is_empty() => Some(value),
                _ => {
                    warn!("Ignoring invalid dashboard allowed origin");
                    None
                }
            }
        })
        .collect();

    if origins.is_empty() {
        return CorsLayer::new();
    }
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::DELETE])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("x-api-key"),
        ])
        .max_age(Duration::from_secs(600))
}

pub async fn start_web_ui(
    addr: SocketAddr,
    registry: WorkerRegistry,
    queue: TaskQueue,
    scheduler_notify: Arc<tokio::sync::Notify>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    master_handle: Option<crate::server::MasterHandle>,
    p2p_ticket: Option<String>,
) {
    let app = create_web_ui_router(registry, queue, scheduler_notify, master_handle, p2p_ticket);

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            error!(error = %e, "Failed to bind Web UI listener");
            return;
        }
    };

    let local_addr = listener.local_addr().unwrap_or(addr);
    info!(addr = %local_addr, "Web UI Dashboard listening");

    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );

    let shutdown_signal = async move {
        while shutdown_rx.changed().await.is_ok() {
            if *shutdown_rx.borrow() {
                break;
            }
        }
    };

    if let Err(e) = server.with_graceful_shutdown(shutdown_signal).await {
        error!(error = %e, "Web UI server error");
    }
}

static DASHBOARD_HTML: std::sync::OnceLock<String> = std::sync::OnceLock::new();

async fn index_html() -> Html<&'static str> {
    let html = DASHBOARD_HTML.get_or_init(|| {
        let raw = include_str!("dashboard.html");
        if !raw.contains("Cockpit") {
            raw.replacen("<title>OxideSwarm", "<title>OxideSwarm Cockpit -", 1)
        } else {
            raw.to_string()
        }
    });
    Html(html.as_str())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterUiInfo {
    pub host: String,
    pub role: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardStatus {
    pub master: MasterUiInfo,
    pub workers: Vec<WorkerUiInfo>,
    pub tasks: DashboardTasks,
    #[serde(default)]
    pub p2p_ticket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerUiInfo {
    pub id: String,
    pub name: String,
    pub status: String,
    pub role: String,
    pub role_description: String,
    pub active_tasks: usize,
    pub cpu_cores: usize,
    pub ram_mb: u64,
    pub cpu_usage_pct: f32,
    pub ram_available_mb: u64,
    pub has_gpu: bool,
    pub gpu_device_name: Option<String>,
    pub battery_pct: Option<u8>,
    pub is_charging: Option<bool>,
    pub thermal_throttled: bool,
    pub last_heartbeat_secs_ago: u64,
    pub interconnect_type: String,
    pub is_relayed: bool,
    pub rtt_ms: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_factor: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardTasks {
    pub total: usize,
    pub queued: usize,
    #[serde(default)]
    pub scheduled: usize,
    pub running: usize,
    #[serde(default)]
    pub retrying: usize,
    pub completed: usize,
    pub failed: usize,
    #[serde(default)]
    pub cancelled: usize,
    #[serde(default)]
    pub active_bytes: usize,
    #[serde(default)]
    pub max_active_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_error: Option<String>,
    /// The newest non-finished tasks, at most [`STATUS_ACTIVE_LIST_LIMIT`]. `state` is spelled
    /// like everywhere else in the API (`TaskState::as_str`, snake_case).
    #[serde(default)]
    pub active_list: Vec<TaskUiInfo>,
    /// Number of non-finished tasks in total; larger than `active_list.len()` when it was capped.
    #[serde(default)]
    pub active_total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskUiInfo {
    pub id: String,
    pub state: String,
    pub worker_id: Option<String>,
}

/// Worker hosts (`ip:port` of their standby portal) this master knows, for the dashboard's
/// failover and redirect trust list. Loopback and unroutable addresses are left out.
fn discovery_hosts(workers: &[WorkerInfo]) -> Vec<String> {
    let mut hosts: Vec<String> = workers
        .iter()
        .filter(|w| w.status != WorkerStatus::Disconnected)
        .filter_map(|w| w.remote_addr.parse::<SocketAddr>().ok())
        .map(|addr| addr.ip().to_canonical())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast())
        .map(|ip| match ip {
            std::net::IpAddr::V4(v4) => format!("{v4}:{WORKER_PORTAL_PORT}"),
            std::net::IpAddr::V6(v6) => format!("[{v6}]:{WORKER_PORTAL_PORT}"),
        })
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts.truncate(MAX_DISCOVERY_HOSTS);
    hosts
}

/// Prometheus text exposition endpoint guarded by `AuthScope::Observer`.
async fn api_metrics(State(state): State<WebUiState>) -> impl IntoResponse {
    let (queue_stats, store_metrics, workers_info) = tokio::join!(
        state.queue.stats(),
        state.queue.store_metrics_snapshot(),
        state.registry.list_all_workers(),
    );
    let queue_metrics = state.queue.metrics().snapshot();

    #[cfg(feature = "p2p")]
    let p2p_links: std::collections::HashMap<uuid::Uuid, crate::metrics::WorkerLinkKind> =
        if let Some(conns) = state.master_handle.as_ref().map(|h| h.p2p_connection_map()) {
            let guard = conns.read().await;
            guard
                .iter()
                .map(|(&wid, conn)| {
                    let kind = match rusty_grid_core::transport::inspect_connection_paths(conn) {
                        Some(info) if info.is_relay => crate::metrics::WorkerLinkKind::QuicRelay,
                        Some(_) | None => crate::metrics::WorkerLinkKind::QuicDirect,
                    };
                    (wid, kind)
                })
                .collect()
        } else {
            std::collections::HashMap::new()
        };

    let workers: Vec<crate::metrics::WorkerMetricSample> = workers_info
        .iter()
        .map(|w| {
            #[cfg(feature = "p2p")]
            let p2p_override = p2p_links.get(&w.worker_id).copied();
            #[cfg(not(feature = "p2p"))]
            let p2p_override = None;
            crate::metrics::WorkerMetricSample::from_worker_info(w, p2p_override)
        })
        .collect();

    let blob_stats = state
        .master_handle
        .as_ref()
        .and_then(|h| h.blob_store())
        .map(|b| b.stats());

    let body = crate::metrics::render_prometheus_metrics(
        &queue_stats,
        &queue_metrics,
        &workers,
        blob_stats.as_ref(),
        &store_metrics,
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            crate::metrics::PROMETHEUS_CONTENT_TYPE,
        )],
        body,
    )
}

async fn api_status(
    State(state): State<WebUiState>,
    identity: Option<Extension<AuthIdentity>>,
) -> impl IntoResponse {
    let workers_info = state.registry.list_all_workers().await;
    let now_epoch = chrono::Utc::now().timestamp() as u64;
    // Addresses of the other machines are for authenticated callers only.
    let discovery_hosts = identity.is_some().then(|| discovery_hosts(&workers_info));

    // Find the worker with the maximum memory/CPU to designate as Orchestrator if available
    let max_cores = workers_info
        .iter()
        .map(|w| w.capabilities.cpu_cores)
        .max()
        .unwrap_or(0);

    let mut orchestrator_assigned = false;
    let mut workers = Vec::with_capacity(workers_info.len());
    for w in workers_info {
        let has_gpu = w.capabilities.has_gpu || w.capabilities.is_simulated_gpu;
        let gpu_device_name = w.capabilities.gpu_device_name.clone();

        let is_orchestrator = !orchestrator_assigned
            && (w.capabilities.name.to_lowercase().contains("mac")
                || (w.capabilities.cpu_cores == max_cores && w.capabilities.ram_mb >= 16384));

        let (role, role_description) = if is_orchestrator {
            orchestrator_assigned = true;
            ("ORCH".to_string(), "Coordination & Build".to_string())
        } else if has_gpu {
            ("GPU".to_string(), "GPU Acceleration".to_string())
        } else {
            ("WORKER".to_string(), "Compute Node".to_string())
        };

        let (battery_pct, is_charging, thermal_throttled) = match &w.capabilities.mobile {
            Some(m) => (m.battery_pct, m.is_charging, m.thermal_throttled),
            None => (None, None, false),
        };

        let last_heartbeat_secs_ago = if w.last_heartbeat_timestamp > 0 {
            now_epoch.saturating_sub(w.last_heartbeat_timestamp)
        } else {
            0
        };

        let (interconnect_type, is_relayed, rtt_ms) = {
            #[cfg(feature = "p2p")]
            {
                if let Some(ref handle) = state.master_handle {
                    if let Some(p2p_info) = handle.get_worker_p2p_info(&w.worker_id).await {
                        let conn_type = if p2p_info.is_relay {
                            "Relay (DERP)".to_string()
                        } else {
                            "Direct P2P (QUIC)".to_string()
                        };
                        let rtt = if p2p_info.rtt_ms.is_finite() && p2p_info.rtt_ms >= 0.0 {
                            Some(p2p_info.rtt_ms as f32)
                        } else {
                            None
                        };
                        (conn_type, p2p_info.is_relay, rtt)
                    } else {
                        parse_link_from_tags(&w.capabilities.tags)
                    }
                } else {
                    parse_link_from_tags(&w.capabilities.tags)
                }
            }
            #[cfg(not(feature = "p2p"))]
            {
                parse_link_from_tags(&w.capabilities.tags)
            }
        };

        let speed_factor = rusty_grid_core::placement::tag_value(
            &w.capabilities.tags,
            rusty_grid_core::placement::SPEED_TAG_PREFIX,
        )
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);

        workers.push(WorkerUiInfo {
            id: w.worker_id.to_string(),
            name: w.capabilities.name,
            status: format!("{:?}", w.status),
            role,
            role_description,
            active_tasks: w.active_tasks,
            cpu_cores: w.capabilities.cpu_cores,
            ram_mb: w.capabilities.ram_mb,
            cpu_usage_pct: w.cpu_usage_pct,
            ram_available_mb: w.ram_available_mb,
            has_gpu,
            gpu_device_name,
            battery_pct,
            is_charging,
            thermal_throttled,
            last_heartbeat_secs_ago,
            interconnect_type,
            is_relayed,
            rtt_ms,
            speed_factor,
        });
    }

    let host_name = sysinfo::System::host_name().unwrap_or_else(|| "OxideSwarm Host".to_string());
    let master = MasterUiInfo {
        host: format!("OxideSwarm ({})", host_name),
        role: "MASTER".to_string(),
        description: "P2P Coordinator".to_string(),
    };

    let stats = state.queue.stats().await;
    // Only the newest handful: with a deep backlog the full list made every poll megabytes.
    let active_list: Vec<TaskUiInfo> = state
        .queue
        .recent_tasks(|e| !e.state.is_terminal(), 0, STATUS_ACTIVE_LIST_LIMIT)
        .await
        .into_iter()
        .map(|t| TaskUiInfo {
            id: t.task_id.to_string(),
            state: t.state.as_str().to_string(),
            worker_id: t.assigned_worker_id.map(|u| u.to_string()),
        })
        .collect();
    let (pending, running, _, _) = stats.cluster_buckets();

    let store_error = stats.store_error.clone();
    let tasks = DashboardTasks {
        total: stats.total,
        queued: stats.queued,
        scheduled: stats.scheduled,
        running: stats.running,
        retrying: stats.retrying,
        completed: stats.completed,
        failed: stats.failed,
        cancelled: stats.cancelled,
        active_bytes: stats.active_bytes,
        max_active_bytes: stats.max_active_bytes,
        store_error: store_error.clone(),
        active_list,
        active_total: pending + running,
    };

    let mut resp = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "master_addr": state.server_addr.to_string(),
        "dashboard_addr": state.dashboard_addr.map(|a| a.to_string()),
        "master": master,
        "workers": workers,
        "tasks": tasks,
        "p2p_ticket": state.p2p_ticket.clone(),
        "store_error": store_error,
    });
    if let (Some(hosts), Some(obj)) = (discovery_hosts, resp.as_object_mut()) {
        obj.insert("discovery_hosts".into(), serde_json::json!(hosts));
    }

    Json(resp)
}

async fn api_get_workers(State(state): State<WebUiState>) -> Json<Vec<WorkerInfo>> {
    Json(state.registry.list_all_workers().await)
}

async fn api_get_tasks(
    State(state): State<WebUiState>,
    Query(params): Query<TaskQueryParams>,
) -> Json<Vec<TaskInfo>> {
    // `state` matches the canonical snake_case spelling case-insensitively ("Completed" works too).
    let wanted = params
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let limit = params
        .limit
        .unwrap_or(DEFAULT_TASK_LIST_LIMIT)
        .min(MAX_TASK_LIST_LIMIT);
    let offset = params.offset.unwrap_or(0);

    // Newest submission first, so `limit=20` is "the 20 most recent", not 20 arbitrary tasks.
    let tasks = state
        .queue
        .recent_tasks(
            |e| match wanted.as_deref() {
                Some(state) => e.state.as_str() == state,
                None => true,
            },
            offset,
            limit,
        )
        .await;
    Json(tasks)
}

fn parse_link_from_tags(tags: &[String]) -> (String, bool, Option<f32>) {
    for tag in tags {
        if let Some(rest) = tag.strip_prefix("link:") {
            if let Some((kind, rtt_str)) = rest.split_once(':') {
                let rtt = rtt_str.trim_end_matches("ms").parse::<f32>().ok();
                let is_relayed = kind.contains("Relay") || kind.contains("DERP");
                return (kind.to_string(), is_relayed, rtt);
            } else {
                let is_relayed = rest.contains("Relay") || rest.contains("DERP");
                return (rest.to_string(), is_relayed, None);
            }
        }
    }
    ("TCP/LAN".to_string(), false, None)
}

/// Body of `POST /api/tasks`. Unknown fields are rejected, so a misspelt `cmd` or `gpu` fails
/// loudly instead of silently running something else.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitTaskPayload {
    /// Shell command line to run on a worker.
    command: String,
    /// Run only on a GPU-capable worker.
    #[serde(default)]
    gpu_required: bool,
    /// Kill the task after this many seconds (default 60, at most 7 days).
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// CPU cores the task needs (default 1).
    #[serde(default)]
    cores: Option<usize>,
    /// RAM the task needs in MB (default 0 = unconstrained).
    #[serde(default)]
    ram_mb: Option<u64>,
    /// Minimum GPU VRAM the task needs in MB (default none). Implies `gpu_required`.
    #[serde(default)]
    vram_mb: Option<u64>,
    /// Optional numeric priority (`ECO-9` priority band checked when configured).
    #[serde(default)]
    priority: Option<u32>,
}

impl SubmitTaskPayload {
    /// Validates the payload and builds the task it describes.
    fn into_task(self) -> Result<Task, String> {
        let command = self.command.trim();
        if command.is_empty() {
            return Err("\"command\" must not be empty".into());
        }
        let timeout_secs = self.timeout_secs.unwrap_or(60);
        if timeout_secs == 0 || timeout_secs > MAX_SUBMIT_TIMEOUT_SECS {
            return Err(format!(
                "\"timeout_secs\" must be between 1 and {MAX_SUBMIT_TIMEOUT_SECS}"
            ));
        }
        let cores = self.cores.unwrap_or(1);
        if cores == 0 || cores > 4096 {
            return Err("\"cores\" must be between 1 and 4096".into());
        }
        let vram_mb = self.vram_mb.filter(|&v| v > 0);
        let reqs = TaskRequirements {
            cpu_cores: cores,
            ram_mb: self.ram_mb.unwrap_or(0),
            gpu_required: self.gpu_required || vram_mb.is_some(),
            timeout_secs,
            max_retries: None,
            vram_mb,
            extensions: Vec::new(),
        };
        Ok(Task::new(TaskSpec::new_shell_script(command), reqs))
    }
}

#[derive(Serialize)]
struct SubmitTaskResponse {
    task_id: String,
    message: String,
}

pub(super) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": status.canonical_reason().unwrap_or("Error"),
            "message": message.into(),
        })),
    )
        .into_response()
}

fn extract_json<T>(payload: Result<Json<T>, JsonRejection>) -> Result<T, Box<Response>> {
    match payload {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => {
            let status = match rejection.status() {
                StatusCode::UNPROCESSABLE_ENTITY | StatusCode::UNSUPPORTED_MEDIA_TYPE => {
                    StatusCode::BAD_REQUEST
                }
                other => other,
            };
            Err(Box::new(json_error(status, rejection.body_text())))
        }
    }
}

async fn api_submit_task(
    State(state): State<WebUiState>,
    payload: Result<Json<SubmitTaskPayload>, JsonRejection>,
) -> Response {
    // A body that does not parse is the caller's mistake and is answered with 400 and the reason;
    // it used to run a default `echo` and report success.
    let payload = match extract_json(payload) {
        Ok(payload) => payload,
        Err(resp) => return *resp,
    };
    let req_priority = payload.priority;
    let task = match payload.into_task() {
        Ok(task) => task,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };

    let submit_res = if let Some(ref qc) = state.quota_controller {
        let participant = qc.participant_for_member(None);
        let effective = qc.effective_quota(&participant);
        match qc.resolve_submission_priority(&participant, req_priority) {
            Ok(priority) => {
                let submitter = if !qc.members().is_empty() {
                    SubmitterId::Participant(participant.clone())
                } else {
                    SubmitterId::Default
                };
                state
                    .queue
                    .submit_attributed(
                        task,
                        priority,
                        submitter,
                        Some(participant),
                        None,
                        effective.max_queued_tasks,
                        effective.max_slots,
                        false,
                    )
                    .await
            }
            Err(e) => Err(e),
        }
    } else if let Some(priority) = req_priority {
        state.queue.submit_with_priority(task, priority).await
    } else {
        state.queue.submit(task).await
    };

    match submit_res {
        Ok(id) => {
            state.scheduler_notify.notify_one();
            (
                StatusCode::OK,
                Json(SubmitTaskResponse {
                    task_id: id.to_string(),
                    message: format!("Task {} submitted successfully", id),
                }),
            )
                .into_response()
        }
        Err(rusty_grid_core::GridError::Config(message)) => {
            json_error(StatusCode::BAD_REQUEST, message)
        }
        Err(e @ rusty_grid_core::GridError::QuotaExceeded { .. }) => {
            let status = if e.is_transient() {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::BAD_REQUEST
            };
            json_error(status, e.to_string())
        }
        Err(e @ rusty_grid_core::GridError::QueueFull { .. }) => {
            json_error(StatusCode::SERVICE_UNAVAILABLE, e.to_string())
        }
        Err(e @ rusty_grid_core::GridError::QueueByteLimitExceeded { .. }) => {
            let status = if e.is_transient() {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::PAYLOAD_TOO_LARGE
            };
            json_error(status, e.to_string())
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetQuotaPayload {
    #[serde(default)]
    max_running_tasks: Option<usize>,
    #[serde(default)]
    max_slots: Option<usize>,
    #[serde(default)]
    max_queued_tasks: Option<usize>,
    #[serde(default)]
    priority_band: Option<PriorityBand>,
    #[serde(default)]
    fair_share_weight: Option<u32>,
}

impl SetQuotaPayload {
    fn into_option(self) -> Option<ParticipantQuota> {
        let q = ParticipantQuota {
            max_running_tasks: self.max_running_tasks,
            max_slots: self.max_slots,
            max_queued_tasks: self.max_queued_tasks,
            priority_band: self.priority_band,
            fair_share_weight: self.fair_share_weight,
        };
        if q.is_empty() {
            None
        } else {
            Some(q)
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetMemberParticipantPayload {
    participant: Option<String>,
}

async fn api_get_quotas(
    State(state): State<WebUiState>,
    identity: Option<Extension<AuthIdentity>>,
) -> Response {
    let is_admin = !state.auth_config.enabled
        || identity.is_some_and(|Extension(id)| id.has_scope(AuthScope::Admin));
    let usage = state.queue.participant_usage().await;
    let dto = match state.quota_controller.as_ref() {
        Some(qc) => qc.snapshot_dto(&usage, is_admin),
        None => QuotasSnapshotDto {
            trust_note: "Quotas share the grid cooperatively between people who trust each other and are not a security boundary against a hostile participant (design 0050 D6).".to_string(),
            default_quota: ParticipantQuota::default(),
            participants: Vec::new(),
            members: Vec::new(),
        },
    };
    Json(dto).into_response()
}

fn map_quota_mutation_err(err: rusty_grid_core::GridError) -> Response {
    match err {
        rusty_grid_core::GridError::Config(msg) => json_error(StatusCode::BAD_REQUEST, msg),
        other => json_error(StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
    }
}

async fn api_set_default_quota(
    State(state): State<WebUiState>,
    payload: Result<Json<SetQuotaPayload>, JsonRejection>,
) -> Response {
    let payload = match extract_json(payload) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let Some(ref qc) = state.quota_controller else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "quota controller is not active on this router",
        );
    };
    let quota_opt = payload.into_option();
    let members = Arc::clone(qc.members());
    let stored =
        match tokio::task::spawn_blocking(move || members.set_default_participant_quota(quota_opt))
            .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return map_quota_mutation_err(e),
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("blocking task failed: {e}"),
                );
            }
        };
    state.scheduler_notify.notify_one();
    Json(serde_json::json!({
        "default_quota": qc.effective_default_quota(),
        "persisted_override": stored,
    }))
    .into_response()
}

async fn api_set_participant_quota(
    State(state): State<WebUiState>,
    Path(participant): Path<String>,
    payload: Result<Json<SetQuotaPayload>, JsonRejection>,
) -> Response {
    let payload = match extract_json(payload) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let Some(ref qc) = state.quota_controller else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "quota controller is not active on this router",
        );
    };
    let quota_opt = payload.into_option();
    let members = Arc::clone(qc.members());
    let (canonical, stored) = match tokio::task::spawn_blocking(move || {
        members.set_participant_quota(&participant, quota_opt)
    })
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return map_quota_mutation_err(e),
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("blocking task failed: {e}"),
            );
        }
    };
    state.scheduler_notify.notify_one();
    Json(serde_json::json!({
        "participant": canonical,
        "effective_quota": qc.effective_quota(&canonical),
        "persisted_override": stored,
    }))
    .into_response()
}

async fn api_set_member_participant(
    State(state): State<WebUiState>,
    Path(member_id): Path<String>,
    payload: Result<Json<SetMemberParticipantPayload>, JsonRejection>,
) -> Response {
    let payload = match extract_json(payload) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let Some(ref qc) = state.quota_controller else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "quota controller is not active on this router",
        );
    };
    let members = Arc::clone(qc.members());
    let (resolved_id, stored_label) = match tokio::task::spawn_blocking(move || {
        members.set_member_participant(&member_id, payload.participant.as_deref())
    })
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return map_quota_mutation_err(e),
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("blocking task failed: {e}"),
            );
        }
    };
    let effective_bucket = stored_label
        .clone()
        .unwrap_or_else(|| format!("{MEMBER_PARTICIPANT_PREFIX}{resolved_id}"));
    state
        .queue
        .rekey_member_participant(&resolved_id, effective_bucket.clone())
        .await;
    state.scheduler_notify.notify_one();
    Json(serde_json::json!({
        "member_id": resolved_id,
        "participant": stored_label,
        "effective_bucket": effective_bucket,
    }))
    .into_response()
}

async fn api_get_task_standardized(
    State(state): State<WebUiState>,
    Path(task_id_str): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let Ok(uuid) = uuid::Uuid::parse_str(&task_id_str) else {
        return Err(StatusCode::NOT_FOUND);
    };
    let task_id = TaskId(uuid);

    let Some(task_info) = state.queue.get_task(&task_id).await else {
        return Err(StatusCode::NOT_FOUND);
    };

    let result = state.queue.get_result(&task_id).await;

    let response = serde_json::json!({
        "task_id": task_info.task_id,
        "id": task_id_str,
        "state": task_info.state,
        "priority": task_info.priority,
        "gpu_required": task_info.gpu_required,
        "assigned_worker_id": task_info.assigned_worker_id,
        "worker_id": task_info.assigned_worker_id.map(|w| w.to_string()),
        "retry_count": task_info.retry_count,
        "submitted_at_utc": task_info.submitted_at_utc,
        "execution_time_ms": task_info.execution_time_ms,
        "exit_code": result.as_ref().map(|r| r.exit_code).or(task_info.exit_code),
        "stdout": result.as_ref().map(|r| r.stdout_str().to_string()).unwrap_or_default(),
        "stderr": result.as_ref().map(|r| r.stderr_str().to_string()).unwrap_or_default(),
        "error": task_info.error_message.clone(),
        "error_message": task_info.error_message,
    });

    Ok(Json(response))
}

// --- WebSocket Handlers ---

/// Reserves a stream slot, or `None` when [`MAX_STREAM_CLIENTS`] are already open.
fn try_acquire_stream_slot(state: &WebUiState) -> Option<tokio::sync::OwnedSemaphorePermit> {
    Arc::clone(&state.stream_slots).try_acquire_owned().ok()
}

/// The answer to a stream client that finds every slot taken.
fn too_many_streams() -> Response {
    json_error(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("too many open dashboard streams (limit {MAX_STREAM_CLIENTS})"),
    )
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<WebUiState>) -> Response {
    let Some(permit) = try_acquire_stream_slot(&state) else {
        return too_many_streams();
    };
    // Clients only ever send tiny commands; a huge frame is not one of them.
    ws.max_message_size(WS_MAX_MESSAGE_BYTES)
        .max_frame_size(WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_ws_client(socket, state, permit))
}

/// Sends one frame, giving up on a client that does not take it within [`STREAM_SEND_TIMEOUT`].
async fn send_ws<S>(sender: &mut S, message: Message) -> bool
where
    S: futures::Sink<Message> + Unpin,
{
    matches!(
        tokio::time::timeout(STREAM_SEND_TIMEOUT, sender.send(message)).await,
        Ok(Ok(()))
    )
}

/// Waits until `SNAPSHOT_MIN_INTERVAL` has passed since the previous snapshot of this client.
async fn space_out_snapshot(last: &mut Option<Instant>) {
    if let Some(previous) = *last {
        let wait = SNAPSHOT_MIN_INTERVAL.saturating_sub(previous.elapsed());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
    *last = Some(Instant::now());
}

async fn handle_ws_client(
    socket: WebSocket,
    state: WebUiState,
    _stream_permit: tokio::sync::OwnedSemaphorePermit,
) {
    let (mut sender, mut receiver) = socket.split();
    // Subscribe first: an event published while the snapshot is being built is then delivered
    // after it instead of falling into the gap between the two.
    let mut broadcast_rx = state.broadcast_tx.subscribe();
    // When this client last had a resync/requested snapshot built (the initial one is free).
    let mut last_snapshot: Option<Instant> = None;

    // 1. Immediately send full point-in-time cluster snapshot as initial frame
    let snapshot = state.build_snapshot().await;
    let initial_msg = DashboardStreamMessage::Snapshot(snapshot);
    if let Ok(json) = serde_json::to_string(&initial_msg) {
        if !send_ws(&mut sender, Message::Text(json.into())).await {
            return;
        }
    }

    // 2. Periodic keepalive ping timer (20s)
    let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // 3. Stream incremental updates until disconnect
    loop {
        tokio::select! {
            broadcast_msg = broadcast_rx.recv() => {
                match broadcast_msg {
                    Ok(event) => {
                        match serde_json::to_string(&event) {
                            Ok(json) => {
                                if !send_ws(&mut sender, Message::Text(json.into())).await {
                                    break;
                                }
                            }
                            Err(e) => {
                                error!(error = %e, "Failed to serialize telemetry event");
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "Dashboard WebSocket client lagged; sending resync snapshot");
                        space_out_snapshot(&mut last_snapshot).await;
                        let fresh_snapshot = state.build_snapshot().await;
                        let msg = DashboardStreamMessage::Snapshot(fresh_snapshot);
                        if let Ok(json) = serde_json::to_string(&msg) {
                            if !send_ws(&mut sender, Message::Text(json.into())).await {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        info!("Broadcast channel closed; terminating client WebSocket loop");
                        break;
                    }
                }
            }
            client_msg = receiver.next() => {
                #[allow(clippy::collapsible_match)]
                match client_msg {
                    Some(Ok(Message::Ping(payload))) => {
                        if !send_ws(&mut sender, Message::Pong(payload)).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Text(text))) => {
                        let wants_snapshot = serde_json::from_str::<serde_json::Value>(&text)
                            .ok()
                            .and_then(|val| val.get("action").and_then(|a| a.as_str()).map(|a| a == "snapshot"))
                            .unwrap_or(false);
                        if wants_snapshot {
                            // A snapshot costs O(workers + tasks): served, but at most one per
                            // interval per client, however fast the requests come in.
                            space_out_snapshot(&mut last_snapshot).await;
                            let fresh_snapshot = state.build_snapshot().await;
                            let msg = DashboardStreamMessage::Snapshot(fresh_snapshot);
                            if let Ok(json) = serde_json::to_string(&msg) {
                                if !send_ws(&mut sender, Message::Text(json.into())).await {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
            _ = ping_interval.tick() => {
                if !send_ws(&mut sender, Message::Ping(Vec::new().into())).await {
                    debug!("Keepalive ping failed; client disconnected");
                    break;
                }
            }
        }
    }

    let _ = tokio::time::timeout(STREAM_SEND_TIMEOUT, sender.close()).await;
}

// --- Server-Sent Events (SSE) Handlers ---

async fn sse_handler(State(state): State<WebUiState>) -> Response {
    let Some(permit) = try_acquire_stream_slot(&state) else {
        return too_many_streams();
    };
    // Subscribe before the snapshot is built (the WebSocket handler does the same): an event
    // published in between would otherwise be lost and nothing heals it until the next change.
    let mut broadcast_rx = state.broadcast_tx.subscribe();
    let (mut tx, rx) = futures::channel::mpsc::channel::<Result<Event, Infallible>>(64);
    let state_clone = state.clone();

    tokio::spawn(async move {
        let _stream_permit = permit;
        let mut last_snapshot: Option<Instant> = None;

        // A slow reader is dropped instead of blocking this task for ever.
        async fn push(
            tx: &mut futures::channel::mpsc::Sender<Result<Event, Infallible>>,
            event: Event,
        ) -> bool {
            matches!(
                tokio::time::timeout(STREAM_SEND_TIMEOUT, tx.send(Ok(event))).await,
                Ok(Ok(()))
            )
        }

        // 1. Initial Snapshot Event
        let snapshot = state_clone.build_snapshot().await;
        let snapshot_msg = DashboardStreamMessage::Snapshot(snapshot);
        if let Ok(json) = serde_json::to_string(&snapshot_msg) {
            if !push(&mut tx, Event::default().event("snapshot").data(json)).await {
                return;
            }
        }

        // 2. Incremental Event Stream. The tick notices a client that left while the cluster is
        //    idle, which would otherwise leave this task parked on `recv` until the next event.
        let mut liveness = tokio::time::interval(Duration::from_secs(15));
        liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                received = broadcast_rx.recv() => match received {
                    Ok(msg) => {
                        let event_type = msg.event_name();
                        if let Ok(json) = serde_json::to_string(&msg) {
                            if !push(&mut tx, Event::default().event(event_type).data(json)).await {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "SSE client lagged; sending fresh snapshot");
                        space_out_snapshot(&mut last_snapshot).await;
                        let fresh_snapshot = state_clone.build_snapshot().await;
                        let msg = DashboardStreamMessage::Snapshot(fresh_snapshot);
                        if let Ok(json) = serde_json::to_string(&msg) {
                            if !push(&mut tx, Event::default().event("snapshot").data(json)).await {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = liveness.tick() => {
                    if tx.is_closed() {
                        break;
                    }
                }
            }
        }
    });

    Sse::new(rx)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

#[derive(Serialize)]
pub struct ModesListResponse {
    pub modes: Vec<ModeDescriptor>,
    pub current_state: ModesRunState,
}

#[derive(Deserialize)]
pub struct RunModePayload {
    pub mode: String,
    pub action: Option<String>,
}

#[derive(Serialize)]
pub struct RunModeResponse {
    pub status: String,
    pub message: String,
    pub result: Option<ModeExecutionResult>,
}

async fn api_get_modes(State(state): State<WebUiState>) -> impl IntoResponse {
    let descriptors = get_mode_descriptors();
    let current_state = state.modes_state.lock().await.clone();
    Json(ModesListResponse {
        modes: descriptors,
        current_state,
    })
}

async fn api_mode_status(State(state): State<WebUiState>) -> impl IntoResponse {
    let current_state = state.modes_state.lock().await.clone();
    Json(current_state)
}

async fn api_run_mode(
    State(state): State<WebUiState>,
    Json(payload): Json<RunModePayload>,
) -> impl IntoResponse {
    let mode_parsed = match WorkflowMode::from_str_loose(&payload.mode) {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(RunModeResponse {
                    status: "error".to_string(),
                    message: format!("Unknown mode: {}", payload.mode),
                    result: None,
                }),
            )
                .into_response();
        }
    };

    let action_str = payload.action.unwrap_or_else(|| match mode_parsed {
        WorkflowMode::Test => "quick".to_string(),
        WorkflowMode::Dev => "fast".to_string(),
        WorkflowMode::Doc => "verify".to_string(),
        WorkflowMode::Research => "profile".to_string(),
    });

    let mut lock = state.modes_state.lock().await;
    if lock.is_running {
        return (
            StatusCode::CONFLICT,
            Json(RunModeResponse {
                status: "busy".to_string(),
                message: "Another mode action is currently executing. Please wait.".to_string(),
                result: None,
            }),
        )
            .into_response();
    }

    lock.is_running = true;
    lock.current_mode = Some(mode_parsed.as_str().to_string());
    lock.current_action = Some(action_str.clone());
    lock.status = "running".to_string();
    lock.logs.clear();
    lock.logs.push(format!(
        "[{}] Dispatched action '{}' under mode '{}'",
        chrono::Utc::now().format("%H:%M:%S"),
        action_str,
        mode_parsed.as_str()
    ));
    drop(lock);

    // Spawn async task so the HTTP response is instantaneous
    let modes_state_clone = state.modes_state.clone();
    let action_clone = action_str.clone();
    tokio::spawn(async move {
        let workspace_root = find_workspace_root();
        let res = tokio::task::spawn_blocking(move || {
            dispatch_mode_action(mode_parsed, &action_clone, &workspace_root)
        })
        .await
        .unwrap_or_else(|e| {
            let mut r = ModeExecutionResult::new(mode_parsed, "task_join_error");
            r.stderr = e.to_string();
            r
        });

        let mut l = modes_state_clone.lock().await;
        l.is_running = false;
        l.status = if res.success {
            "success".to_string()
        } else {
            "failed".to_string()
        };
        if !res.stdout.is_empty() {
            l.logs.push(res.stdout.clone());
        }
        if !res.stderr.is_empty() {
            l.logs.push(format!("Error: {}", res.stderr));
        }
        l.last_result = Some(res);
    });

    (
        StatusCode::OK,
        Json(RunModeResponse {
            status: "started".to_string(),
            message: format!(
                "Started action '{}' for mode '{}'",
                action_str,
                mode_parsed.as_str()
            ),
            result: None,
        }),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct DiscoveryProbeQuery {
    pub nonce: Option<String>,
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

pub async fn api_discovery_probe(
    State(state): State<WebUiState>,
    Query(params): Query<DiscoveryProbeQuery>,
) -> Result<Json<rusty_grid_core::discovery::MasterBeacon>, (StatusCode, Json<serde_json::Value>)> {
    let Some(nonce_str) = params.nonce else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Missing nonce parameter",
                "message": "Probe query requires a 32-hex-character nonce: ?nonce=<hex>"
            })),
        ));
    };

    if nonce_str.len() != rusty_grid_core::discovery::DISCOVERY_PROBE_NONCE_LEN * 2 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid nonce length",
                "message": "Nonce must be exactly 32 hex characters (16 bytes)"
            })),
        ));
    }

    let Some(nonce_bytes) = hex_decode(&nonce_str) else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid hex encoding",
                "message": "Nonce contains non-hexadecimal characters"
            })),
        ));
    };

    if nonce_bytes.len() != rusty_grid_core::discovery::DISCOVERY_PROBE_NONCE_LEN {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid nonce byte count",
                "message": "Decoded nonce must be exactly 16 bytes"
            })),
        ));
    }

    let local_ip = if state.server_addr.ip().is_loopback() {
        state.server_addr.ip()
    } else if state.server_addr.ip().is_unspecified() {
        rusty_grid_core::discovery::get_local_ip_or_loopback()
    } else {
        state.server_addr.ip()
    };
    let cluster_addr = format!("{}:{}", local_ip, state.server_addr.port());

    let web_ui_url = state
        .dashboard_addr
        .map(|addr| {
            let host = if addr.ip().is_unspecified() {
                rusty_grid_core::discovery::get_local_ip_or_loopback()
            } else {
                addr.ip()
            };
            format!("http://{}:{}", host, addr.port())
        })
        .unwrap_or_default();

    let hostname = sysinfo::System::host_name().unwrap_or_else(|| "OxideMaster".to_string());
    let worker_count = state.registry.list_workers().await.len();

    let mut beacon = rusty_grid_core::discovery::MasterBeacon::new(
        cluster_addr,
        web_ui_url,
        hostname,
        worker_count,
    );

    if let Some(ref secret) = state.cluster_secret {
        beacon.sign(secret, &nonce_bytes);
    }

    Ok(Json(beacon))
}

pub async fn api_rendezvous_register(
    State(state): State<WebUiState>,
    Json(lease): Json<rusty_grid_core::discovery::RendezvousLease>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    if lease.service != rusty_grid_core::discovery::DISCOVERY_SERVICE_NAME {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid service",
                "message": "Lease service name does not match OxideSwarm"
            })),
        ));
    }
    if !crate::rendezvous::is_routable_or_loopback_cluster_addr(&lease.cluster_addr) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid cluster_addr",
                "message": "Lease cluster_addr must be a valid host:port and cannot be unspecified, multicast, or broadcast"
            })),
        ));
    }
    if !lease.web_ui_url.is_empty()
        && (!(lease.web_ui_url.starts_with("http://") || lease.web_ui_url.starts_with("https://"))
            || lease
                .web_ui_url
                .chars()
                .any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid web_ui_url",
                "message": "Lease web_ui_url must be a valid http(s) URL without whitespace or control characters"
            })),
        ));
    }
    if lease.ttl_secs == 0 || lease.ttl_secs > crate::rendezvous::DEFAULT_MAX_TTL_SECS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid TTL",
                "message": format!(
                    "Lease ttl_secs must be between 1 and {} seconds",
                    crate::rendezvous::DEFAULT_MAX_TTL_SECS
                )
            })),
        ));
    }

    if let Some(ref secret) = state.cluster_secret {
        if !lease.verify(secret, crate::rendezvous::LEASE_CLOCK_SKEW_SECS) {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({
                    "error": "Invalid signature",
                    "message": "Rendezvous lease signature verification failed"
                })),
            ));
        }
    } else {
        let now = chrono::Utc::now().timestamp() as u64;
        if now + crate::rendezvous::LEASE_CLOCK_SKEW_SECS < lease.timestamp
            || crate::rendezvous::is_lease_expired(&lease, now)
        {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "Expired lease",
                    "message": "Rendezvous lease timestamp is expired or too far in the future"
                })),
            ));
        }
    }

    let mut guard = state.rendezvous_registry.write().await;
    *guard = Some(lease);
    Ok(StatusCode::OK)
}

pub async fn api_rendezvous_master(
    State(state): State<WebUiState>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> Result<Json<rusty_grid_core::discovery::RendezvousLease>, StatusCode> {
    let guard = state.rendezvous_registry.read().await;
    if let Some(ref lease) = *guard {
        let now = chrono::Utc::now().timestamp() as u64;
        if !crate::rendezvous::is_lease_expired(lease, now) {
            let mut lease = lease.clone();
            let has_bearer_observer = crate::auth::extract_credential(&headers, uri.query())
                .and_then(|token| crate::auth::find_token(&state.auth_config, &token))
                .is_some_and(|registered| {
                    registered
                        .scopes
                        .iter()
                        .any(|s| s.allows(crate::auth::AuthScope::Observer))
                });
            let expected_key = lease.lease_key.clone().or_else(|| {
                state
                    .cluster_secret
                    .as_ref()
                    .map(rusty_grid_core::discovery::derive_rendezvous_key)
            });
            let has_lease_read_auth = expected_key.as_deref().is_some_and(|key_hex| {
                headers
                    .get(rusty_grid_core::discovery::RENDEZVOUS_READ_AUTH_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|hdr| {
                        rusty_grid_core::discovery::verify_rendezvous_read_auth(
                            key_hex,
                            hdr,
                            crate::rendezvous::LEASE_CLOCK_SKEW_SECS,
                        )
                    })
            });
            if !(has_bearer_observer || has_lease_read_auth)
                && lease.p2p_ticket.take().is_some()
                && lease.signature.is_some()
            {
                if let Some(ref secret) = state.cluster_secret {
                    lease.sign(secret);
                }
            }
            return Ok(Json(lease));
        }
    }
    Err(StatusCode::NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_worker_ui_info_telemetry_fields_and_serialization() {
        let info = WorkerUiInfo {
            id: "test-uuid-123".to_string(),
            name: "android-s24-phone".to_string(),
            status: "Connected".to_string(),
            role: "WORKER".to_string(),
            role_description: "Compute Node".to_string(),
            active_tasks: 2,
            cpu_cores: 8,
            ram_mb: 12288,
            cpu_usage_pct: 24.5,
            ram_available_mb: 8192,
            has_gpu: true,
            gpu_device_name: Some("Adreno 750".to_string()),
            battery_pct: Some(85),
            is_charging: Some(true),
            thermal_throttled: false,
            last_heartbeat_secs_ago: 3,
            interconnect_type: "Direct P2P (QUIC)".to_string(),
            is_relayed: false,
            rtt_ms: Some(18.5),
            speed_factor: Some(1.25),
        };

        let json = serde_json::to_string(&info).expect("WorkerUiInfo should serialize to json");
        assert!(json.contains("\"cpu_usage_pct\":24.5"));
        assert!(json.contains("\"ram_available_mb\":8192"));
        assert!(json.contains("\"has_gpu\":true"));
        assert!(json.contains("\"gpu_device_name\":\"Adreno 750\""));
        assert!(json.contains("\"battery_pct\":85"));
        assert!(json.contains("\"is_charging\":true"));
        assert!(json.contains("\"thermal_throttled\":false"));
        assert!(json.contains("\"last_heartbeat_secs_ago\":3"));
        assert!(json.contains("\"interconnect_type\":\"Direct P2P (QUIC)\""));
        assert!(json.contains("\"is_relayed\":false"));
        assert!(json.contains("\"rtt_ms\":18.5"));
        assert!(json.contains("\"speed_factor\":1.25"));
    }

    #[test]
    fn test_dashboard_html_remediation_integrity() {
        let html = include_str!("dashboard.html");

        // 1. Facade check removed and dynamic lookup in place
        assert!(
            !html.contains("detail.worker_id.includes('mac')"),
            "Facade check detail.worker_id.includes('mac') must be eliminated"
        );
        assert!(
            html.contains("(workers || []).find(w => w.id === detail.worker_id)"),
            "Dynamic executor lookup by worker_id must be present"
        );

        // 2. MASTER device card rendered in syncData
        assert!(
            html.contains("data.master"),
            "syncData must check data.master"
        );
        assert!(
            html.contains("tag-master"),
            "tag-master class must be present for MASTER card"
        );
        assert!(
            html.contains("(Coordinator)"),
            "Coordinator designation must be rendered"
        );

        // 3. HTTP error propagation in syncData
        assert!(
            html.contains("if (!res.ok) throw new Error('HTTP ' + res.status);"),
            "syncData must propagate HTTP errors"
        );
        assert!(
            html.contains("● Disconnected"),
            "syncData catch block must update clusterSummary to Disconnected"
        );

        // 4. Cancelled task state handled in sendCmd
        assert!(
            html.contains("detail.state === 'Cancelled'"),
            "sendCmd must handle Cancelled state"
        );

        // 5. Quote escaping in escapeHtml
        assert!(
            html.contains("&quot;"),
            "escapeHtml must escape double quotes"
        );
        assert!(
            html.contains("&#039;"),
            "escapeHtml must escape single quotes"
        );

        // 6. tabDevicesBadge initialized to 0
        assert!(
            html.contains("<span id=\"tabDevicesBadge\">0</span>"),
            "tabDevicesBadge must be initialized to 0"
        );
        // 7. Workflow Modes UI presence
        assert!(
            html.contains("runWorkflowMode('dev', 'watch')"),
            "Dashboard must provide Live-Reload button in Dev mode"
        );
        assert!(
            html.contains("runWorkflowMode('doc', 'export')"),
            "Dashboard must provide Update/Export Spec button in Doc mode"
        );

        // 8. Members & Enrollment tab UI + XSS-safe delegated event handling (ENROLL-1d)
        assert!(
            html.contains("id=\"btnTabMembers\""),
            "Members tab button must be present"
        );
        assert!(
            html.contains("id=\"tabMembers\""),
            "Members tab pane must be present"
        );
        assert!(
            html.contains("<span id=\"tabMembersBadge\">0</span>"),
            "tabMembersBadge must be initialized to 0"
        );
        assert!(
            html.contains("/api/members") && html.contains("/api/invites"),
            "Members tab must call /api/members and /api/invites"
        );
        assert!(
            html.contains("data-action=") && html.contains("data-id="),
            "Members tab actions must use delegated data-action/data-id attributes"
        );
        assert!(
            html.contains("setHtml(") && html.contains("wireMembersView"),
            "Members tab must render via setHtml() and wire delegated listeners"
        );
        assert!(
            html.contains("isInputFocusedInside") && html.contains("syncMembers(true)"),
            "Members background polling must preserve active inline inputs and focus"
        );
        assert!(
            html.contains(".node-title-group {"),
            "node-title-group CSS rule must be defined"
        );
        assert!(
            html.contains(".badge-speed {")
                && html.contains("id=\"mSpeed\"")
                && html.contains("speed_factor"),
            "Worker speed badge and modal detail row must be present (SCHED-4d)"
        );
        assert!(
            html.matches(".innerHTML").count() == 1,
            "setHtml() must remain the single innerHTML assignment in dashboard.html"
        );
    }

    #[tokio::test]
    async fn test_web_ui_modes_api_flow() {
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let modes_state = Arc::new(tokio::sync::Mutex::new(ModesRunState {
            current_mode: None,
            current_action: None,
            is_running: false,
            status: "idle".to_string(),
            logs: Vec::new(),
            last_result: None,
        }));
        let mut state = create_web_ui_state(registry, queue, scheduler_notify, None, None);
        state.modes_state = modes_state;

        // 1. Test get modes list
        let resp = api_get_modes(State(state.clone())).await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        // 2. Test status endpoint
        let resp = api_mode_status(State(state.clone())).await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        // 3. Test invalid mode rejection
        let invalid_payload = RunModePayload {
            mode: "invalid_mode_xyz".to_string(),
            action: None,
        };
        let resp = api_run_mode(State(state.clone()), Json(invalid_payload))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 4. Test trigger doc verify mode
        let valid_payload = RunModePayload {
            mode: "doc".to_string(),
            action: Some("verify".to_string()),
        };
        let resp = api_run_mode(State(state.clone()), Json(valid_payload))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_web_ui_modes_concurrent_conflict() {
        let registry = WorkerRegistry::new();
        let queue = TaskQueue::new();
        let scheduler_notify = Arc::new(tokio::sync::Notify::new());
        let modes_state = Arc::new(tokio::sync::Mutex::new(ModesRunState {
            current_mode: Some("dev".to_string()),
            current_action: Some("fast".to_string()),
            is_running: true,
            status: "running".to_string(),
            logs: vec!["running active task".to_string()],
            last_result: None,
        }));
        let mut state = create_web_ui_state(registry, queue, scheduler_notify, None, None);
        state.modes_state = modes_state;

        let payload = RunModePayload {
            mode: "test".to_string(),
            action: Some("quick".to_string()),
        };

        let resp = api_run_mode(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    // --- Step B: dashboard API hardening ---

    fn test_state() -> WebUiState {
        create_web_ui_state(
            WorkerRegistry::new(),
            TaskQueue::new(),
            Arc::new(tokio::sync::Notify::new()),
            None,
            None,
        )
    }

    fn payload(command: &str) -> SubmitTaskPayload {
        SubmitTaskPayload {
            command: command.to_string(),
            gpu_required: false,
            timeout_secs: None,
            cores: None,
            ram_mb: None,
            vram_mb: None,
            priority: None,
        }
    }

    #[test]
    fn test_submit_payload_builds_a_task_with_the_requested_requirements() {
        let task = payload("  echo hi  ").into_task().unwrap();
        assert!(matches!(&task.spec, TaskSpec::ShellScript { script, .. } if script == "echo hi"));
        assert_eq!(task.requirements.timeout_secs, 60);
        assert_eq!(task.requirements.cpu_cores, 1);
        assert_eq!(task.requirements.ram_mb, 0);
        assert_eq!(task.requirements.vram_mb, None);
        assert!(!task.requirements.gpu_required);

        let task = SubmitTaskPayload {
            gpu_required: true,
            timeout_secs: Some(3600),
            cores: Some(4),
            ram_mb: Some(2048),
            vram_mb: None,
            ..payload("train.sh")
        }
        .into_task()
        .unwrap();
        assert!(task.requirements.gpu_required);
        assert_eq!(task.requirements.timeout_secs, 3600);
        assert_eq!(task.requirements.cpu_cores, 4);
        assert_eq!(task.requirements.ram_mb, 2048);
        assert_eq!(task.requirements.vram_mb, None);
        task.validate().expect("a GPU shell task is a valid task");

        let vram_task = SubmitTaskPayload {
            vram_mb: Some(6144),
            ..payload("infer.sh")
        }
        .into_task()
        .unwrap();
        assert!(vram_task.requirements.gpu_required);
        assert_eq!(vram_task.requirements.vram_mb, Some(6144));
        vram_task.validate().expect("vram_mb implies gpu_required");

        let zero_vram_task = SubmitTaskPayload {
            vram_mb: Some(0),
            ..payload("cpu.sh")
        }
        .into_task()
        .unwrap();
        assert!(!zero_vram_task.requirements.gpu_required);
        assert_eq!(zero_vram_task.requirements.vram_mb, None);
    }

    #[test]
    fn test_submit_payload_rejects_what_cannot_run() {
        assert!(payload("").into_task().is_err());
        assert!(payload("   \n ").into_task().is_err());
        for timeout in [0, MAX_SUBMIT_TIMEOUT_SECS + 1] {
            let p = SubmitTaskPayload {
                timeout_secs: Some(timeout),
                ..payload("x")
            };
            assert!(p.into_task().is_err(), "timeout {timeout}");
        }
        for cores in [0, 5000] {
            let p = SubmitTaskPayload {
                cores: Some(cores),
                ..payload("x")
            };
            assert!(p.into_task().is_err(), "cores {cores}");
        }
    }

    #[test]
    fn test_submit_payload_refuses_unknown_and_missing_fields() {
        // A misspelt field must fail instead of being ignored and replaced by a default.
        assert!(serde_json::from_str::<SubmitTaskPayload>(r#"{"cmd":"nvidia-smi"}"#).is_err());
        assert!(
            serde_json::from_str::<SubmitTaskPayload>(r#"{"command":"x","gpu":true}"#).is_err()
        );
        assert!(serde_json::from_str::<SubmitTaskPayload>(r#"{}"#).is_err());
        assert!(serde_json::from_str::<SubmitTaskPayload>(r#"{"command":42}"#).is_err());
        assert!(serde_json::from_str::<SubmitTaskPayload>(
            r#"{"command":"x","gpu_required":true,"timeout_secs":5,"cores":2,"ram_mb":64}"#
        )
        .is_ok());
    }

    #[test]
    fn test_discovery_hosts_lists_reachable_workers_only() {
        let caps = rusty_grid_core::capabilities::WorkerCapabilities::new(
            "w", 2, 1024, false, false, None,
        );
        let info = |addr: &str, status: WorkerStatus| {
            let mut w = WorkerInfo::new(
                uuid::Uuid::new_v4(),
                1,
                caps.clone(),
                status,
                0,
                0,
                0,
                addr.to_string(),
            );
            w.status = status;
            w
        };
        let workers = vec![
            info("192.168.1.20:50001", WorkerStatus::Connected),
            info("192.168.1.20:50002", WorkerStatus::Busy), // same host twice
            info("10.0.0.7:4000", WorkerStatus::Connected),
            info("[fd00::5]:4000", WorkerStatus::Connected),
            info("127.0.0.1:4001", WorkerStatus::Connected), // loopback: not a useful address
            info("0.0.0.0:0", WorkerStatus::Connected),
            info("192.168.1.30:4000", WorkerStatus::Disconnected), // gone
            info("not an address", WorkerStatus::Connected),
        ];
        assert_eq!(
            discovery_hosts(&workers),
            vec!["10.0.0.7:8080", "192.168.1.20:8080", "[fd00::5]:8080"]
        );
        assert!(discovery_hosts(&[]).is_empty());
    }

    #[tokio::test]
    async fn test_sse_subscribes_before_building_the_snapshot_and_caps_open_streams() {
        let mut state = test_state();
        state.stream_slots = Arc::new(Semaphore::new(1));

        assert_eq!(state.broadcast_tx.receiver_count(), 0);
        let first = sse_handler(State(state.clone())).await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(
            state.broadcast_tx.receiver_count(),
            1,
            "the subscription must exist before the handler returns, so no event can fall between snapshot and subscribe"
        );

        // The one slot is taken by the open stream.
        let second = sse_handler(State(state.clone())).await;
        assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            state.broadcast_tx.receiver_count(),
            1,
            "a refused client must not subscribe"
        );
        drop(first);
    }

    #[tokio::test]
    async fn test_snapshots_carry_the_newest_tasks_only() {
        let state = test_state();
        let total = SNAPSHOT_MAX_TASKS + 50;
        let mut last = None;
        for i in 0..total {
            let task = Task::new(
                TaskSpec::command("echo", vec![format!("t{i}")]),
                TaskRequirements::generic(1, 10),
            );
            last = Some(state.queue.submit(task).await.unwrap());
        }
        let snapshot = state.build_snapshot().await;
        assert_eq!(snapshot.tasks.len(), SNAPSHOT_MAX_TASKS);
        assert_eq!(snapshot.tasks[0].task_id, last.unwrap(), "newest first");
        assert_eq!(snapshot.status.tasks.total, total, "the counts stay exact");
    }

    /// Serves a router built with `dashboard_addr` as the address it claims to listen on, on a real
    /// loopback socket, and returns whether an anonymous but perfectly local request got in.
    async fn anonymous_local_request_is_admitted(claimed_listener: SocketAddr) -> bool {
        let router = create_web_ui_router_full(
            WorkerRegistry::new(),
            TaskQueue::new(),
            Arc::new(tokio::sync::Notify::new()),
            None,
            None,
            broadcast::channel(16).0,
            "127.0.0.1:8088".parse().unwrap(),
            Some(claimed_listener),
            Instant::now(),
            Arc::new(AuthConfig::dev()),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let status = reqwest::Client::new()
            .get(format!("http://{addr}/api/status"))
            .send()
            .await
            .unwrap()
            .status();
        server.abort();
        status == StatusCode::OK
    }

    #[tokio::test]
    async fn test_the_router_itself_refuses_the_dev_bypass_for_a_non_loopback_dashboard() {
        // Same dev-mode config, same local request: only the address the listener claims differs.
        assert!(anonymous_local_request_is_admitted("127.0.0.1:8080".parse().unwrap()).await);
        assert!(!anonymous_local_request_is_admitted("192.168.1.20:8080".parse().unwrap()).await);
        assert!(!anonymous_local_request_is_admitted("0.0.0.0:8080".parse().unwrap()).await);
    }

    #[tokio::test]
    async fn test_anonymous_rendezvous_lease_read_redacts_p2p_ticket() {
        let mut state = test_state();
        state.auth_config = Arc::new(AuthConfig::new().with_token(
            "obs-token",
            "observer",
            &[crate::auth::AuthScope::Observer],
        ));
        let stored_lease = rusty_grid_core::discovery::RendezvousLease::new(
            "127.0.0.1:8088",
            "http://127.0.0.1:8080",
            "test-master",
            Some("secret-iroh-ticket-value".to_string()),
            2,
            120,
        );
        *state.rendezvous_registry.write().await = Some(stored_lease);

        let anon_resp = api_rendezvous_master(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            "/api/rendezvous/master".parse().unwrap(),
        )
        .await
        .expect("anonymous lease read must succeed");
        assert_eq!(
            anon_resp.0.p2p_ticket, None,
            "anonymous lease response must not include p2p_ticket"
        );
        let anon_json = serde_json::to_string(&anon_resp.0).unwrap();
        assert!(
            !anon_json.contains("p2p_ticket") && !anon_json.contains("secret-iroh-ticket-value"),
            "serialized anonymous lease must omit p2p_ticket: {anon_json}"
        );

        let mut auth_headers = axum::http::HeaderMap::new();
        auth_headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer obs-token".parse().unwrap(),
        );
        let auth_resp = api_rendezvous_master(
            State(state),
            auth_headers,
            "/api/rendezvous/master".parse().unwrap(),
        )
        .await
        .expect("authenticated lease read must succeed");
        assert_eq!(
            auth_resp.0.p2p_ticket.as_deref(),
            Some("secret-iroh-ticket-value")
        );
    }

    #[tokio::test]
    async fn test_api_submit_task_reports_active_byte_limit_in_bytes_with_flag_hint() {
        let mut state = test_state();
        state.queue = TaskQueue::with_retention_limits(
            crate::queue::RetryPolicy::default(),
            None,
            crate::queue::DEFAULT_MAX_TERMINAL_TASKS,
            crate::queue::DEFAULT_MAX_TERMINAL_BYTES,
            1_500,
        );

        let first = api_submit_task(State(state.clone()), Ok(Json(payload("echo first"))))
            .await
            .into_response();
        assert_eq!(first.status(), StatusCode::OK);

        let second = api_submit_task(State(state.clone()), Ok(Json(payload("echo second"))))
            .await
            .into_response();
        assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(second.into_body(), 16 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("task requires "), "unexpected body: {text}");
        assert!(text.contains("bytes in use"), "unexpected body: {text}");
        assert!(text.contains("limit 1500 bytes"), "unexpected body: {text}");
        assert!(text.contains("--max-active-mb"), "unexpected body: {text}");
        assert!(
            !text.contains("active tasks"),
            "byte limit must not report a task count: {text}"
        );

        let too_large = api_submit_task(
            State(state),
            Ok(Json(payload(&format!("echo {}", "x".repeat(2_000))))),
        )
        .await
        .into_response();
        assert_eq!(
            too_large.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "a task larger than max_active_bytes can never fit and must return 413"
        );
    }

    #[tokio::test]
    async fn test_quotas_http_rbac_redaction_and_enforcement() {
        use crate::quotas::{ParticipantQuota, PriorityBand, QuotaPolicyConfig};
        use crate::server::{MasterServer, MemberStore, ServerConfig};
        use rusty_grid_core::noise_auth::{MemberEntry, MemberRole, NodeKeypair};

        let alice = NodeKeypair::generate().unwrap();
        let bob = NodeKeypair::generate().unwrap();
        let members = MemberStore::from_entries(vec![
            MemberEntry::new(
                "alice-secret-host",
                *alice.public_key(),
                vec![MemberRole::Client],
            ),
            MemberEntry::new(
                "bob-secret-host",
                *bob.public_key(),
                vec![MemberRole::Client],
            ),
        ]);
        members
            .set_member_participant(&alice.member_id(), Some("lab-alpha"))
            .unwrap();

        let auth_cfg = AuthConfig::new()
            .with_token("obs-tok", "observer", &[AuthScope::Observer])
            .with_token("sub-tok", "submitter", &[AuthScope::Submitter])
            .with_token("adm-tok", "admin", &[AuthScope::Admin]);

        let policy = QuotaPolicyConfig {
            default_quota: ParticipantQuota {
                max_queued_tasks: Some(1),
                priority_band: Some(PriorityBand::Normal),
                ..Default::default()
            },
            ..Default::default()
        };

        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap())
            .with_dashboard_port(0)
            .with_auth_config(auth_cfg)
            .with_members(members)
            .with_quota_policy(policy);
        let master = MasterServer::spawn(cfg).await.unwrap();
        let dash = format!("http://{}", master.dashboard_addr().unwrap());
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::new();

        // Observer sees anonymized participant labels & zero raw member IDs or hostnames.
        let obs_resp = http
            .get(format!("{dash}/api/quotas"))
            .bearer_auth("obs-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(obs_resp.status(), reqwest::StatusCode::OK);
        let obs_text = obs_resp.text().await.unwrap();
        assert!(!obs_text.contains(&alice.member_id()), "{obs_text}");
        assert!(!obs_text.contains(&bob.member_id()), "{obs_text}");
        assert!(!obs_text.contains("alice-secret-host"), "{obs_text}");
        assert!(obs_text.contains("lab-alpha"), "{obs_text}");
        assert!(obs_text.contains("participant-1"), "{obs_text}");

        // Observer receives 403 on all mutating quota/label routes.
        for (path, body) in [
            (
                "/api/quotas/default",
                serde_json::json!({"max_running_tasks": 2}),
            ),
            (
                "/api/quotas/participants/lab-alpha",
                serde_json::json!({"max_running_tasks": 3}),
            ),
            (
                &format!("/api/members/{}/participant", bob.member_id()),
                serde_json::json!({"participant": "team-bob"}),
            ),
        ] {
            let r = http
                .post(format!("{dash}{path}"))
                .bearer_auth("obs-tok")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN, "{path}");
        }

        // Admin receives full member list, can assign labels & quotas, and invalid inputs fail 400.
        let adm_resp = http
            .get(format!("{dash}/api/quotas"))
            .bearer_auth("adm-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(adm_resp.status(), reqwest::StatusCode::OK);
        let adm_json: serde_json::Value = adm_resp.json().await.unwrap();
        assert_eq!(adm_json["members"].as_array().unwrap().len(), 2);

        let bad_prefix = http
            .post(format!(
                "{dash}/api/members/{}/participant",
                bob.member_id()
            ))
            .bearer_auth("adm-tok")
            .json(&serde_json::json!({"participant": "member:spoof"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_prefix.status(), reqwest::StatusCode::BAD_REQUEST);

        let bad_zero = http
            .post(format!("{dash}/api/quotas/participants/lab-alpha"))
            .bearer_auth("adm-tok")
            .json(&serde_json::json!({"max_running_tasks": 0}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_zero.status(), reqwest::StatusCode::BAD_REQUEST);

        let set_bob = http
            .post(format!(
                "{dash}/api/members/{}/participant",
                bob.member_id()
            ))
            .bearer_auth("adm-tok")
            .json(&serde_json::json!({"participant": "team-bob"}))
            .send()
            .await
            .unwrap();
        assert_eq!(set_bob.status(), reqwest::StatusCode::OK);

        // Priority > Normal band (66) fails 400; 1st queued task succeeds, 2nd returns 429.
        let too_high_prio = http
            .post(format!("{dash}/api/tasks"))
            .bearer_auth("sub-tok")
            .json(&serde_json::json!({"command": "echo hi", "priority": 90}))
            .send()
            .await
            .unwrap();
        assert_eq!(too_high_prio.status(), reqwest::StatusCode::BAD_REQUEST);

        let first_ok = http
            .post(format!("{dash}/api/tasks"))
            .bearer_auth("sub-tok")
            .json(&serde_json::json!({"command": "echo first"}))
            .send()
            .await
            .unwrap();
        assert_eq!(first_ok.status(), reqwest::StatusCode::OK);

        let second_limited = http
            .post(format!("{dash}/api/tasks"))
            .bearer_auth("sub-tok")
            .json(&serde_json::json!({"command": "echo second"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            second_limited.status(),
            reqwest::StatusCode::TOO_MANY_REQUESTS
        );

        let _ = master.shutdown();
    }
}
