//! Local IPC client wrapper for the worker's same-user control endpoint (`TRAY-1`).

use rusty_grid_worker::control::{
    send_control_request, ControlEndpoint, ControlRequest, ControlResponse, ControlStatusSnapshot,
    WorkerLimitsConfig,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(3);

/// Resolves the active OxideSwarm home directory (`OXIDESWARM_HOME` or `<HOME>/.oxideswarm`).
pub fn resolve_oxideswarm_home() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("OXIDESWARM_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    home.filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".oxideswarm"))
}

/// Returns the default log directory used for worker logs and "Open logs".
pub fn default_log_dir() -> PathBuf {
    resolve_oxideswarm_home()
        .unwrap_or_else(std::env::temp_dir)
        .join("logs")
}

/// Thin async client over [`ControlEndpoint`] with bounded timeouts.
#[derive(Debug, Clone)]
pub struct ControlClient {
    endpoint: ControlEndpoint,
    timeout: Duration,
}

impl ControlClient {
    /// Resolves the control endpoint matching the optional `--control-socket` and `--name` flags.
    pub fn resolve(explicit_socket: Option<&Path>, worker_name: Option<&str>) -> Option<Self> {
        ControlEndpoint::resolve(explicit_socket, worker_name).map(Self::new)
    }

    /// Creates a client targeting an already-resolved [`ControlEndpoint`].
    pub fn new(endpoint: ControlEndpoint) -> Self {
        Self {
            endpoint,
            timeout: CONTROL_RPC_TIMEOUT,
        }
    }

    /// Human-readable control endpoint description.
    pub fn display_target(&self) -> String {
        self.endpoint.display_target()
    }

    async fn call(&self, req: ControlRequest) -> Result<ControlResponse, String> {
        let resp = tokio::time::timeout(self.timeout, send_control_request(&self.endpoint, &req))
            .await
            .map_err(|_| format!("control request timed out after {:?}", self.timeout))??;
        if let ControlResponse::Error { message } = resp {
            return Err(message);
        }
        Ok(resp)
    }

    /// Fetches the current [`ControlStatusSnapshot`].
    pub async fn poll_status(&self) -> Result<ControlStatusSnapshot, String> {
        match self.call(ControlRequest::Status).await? {
            ControlResponse::Status { snapshot } | ControlResponse::Ok { snapshot, .. } => {
                Ok(snapshot)
            }
            other => Err(format!("unexpected status response: {other:?}")),
        }
    }

    /// Requests immediate pause, returning the updated snapshot.
    pub async fn pause(
        &self,
        until_epoch_ms: Option<u64>,
        reason: Option<String>,
    ) -> Result<ControlStatusSnapshot, String> {
        match self
            .call(ControlRequest::Pause {
                until_epoch_ms,
                reason,
            })
            .await?
        {
            ControlResponse::Ok { snapshot, .. } | ControlResponse::Status { snapshot } => {
                Ok(snapshot)
            }
            other => Err(format!("unexpected pause response: {other:?}")),
        }
    }

    /// Requests resume, returning the updated snapshot.
    pub async fn resume(&self) -> Result<ControlStatusSnapshot, String> {
        match self.call(ControlRequest::Resume).await? {
            ControlResponse::Ok { snapshot, .. } | ControlResponse::Status { snapshot } => {
                Ok(snapshot)
            }
            other => Err(format!("unexpected resume response: {other:?}")),
        }
    }

    /// Fetches persisted worker limits.
    pub async fn limits_get(&self) -> Result<(WorkerLimitsConfig, Option<String>), String> {
        match self.call(ControlRequest::LimitsGet).await? {
            ControlResponse::Limits {
                limits,
                config_path,
            } => Ok((limits, config_path)),
            other => Err(format!("unexpected limits_get response: {other:?}")),
        }
    }

    /// Updates a single worker limit key via `limits_set`.
    pub async fn limits_set(
        &self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(WorkerLimitsConfig, Option<String>), String> {
        match self
            .call(ControlRequest::LimitsSet {
                key: key.into(),
                value: value.into(),
            })
            .await?
        {
            ControlResponse::Ok { snapshot, .. } => Ok((snapshot.limits, snapshot.config_path)),
            ControlResponse::Limits {
                limits,
                config_path,
            } => Ok((limits, config_path)),
            other => Err(format!("unexpected limits_set response: {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_worker::control::{serve_control_endpoint, ControlHandle};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tokio::sync::watch;
    use uuid::Uuid;

    #[tokio::test]
    async fn limits_set_accepts_worker_ok_response_and_updates_keep_awake() {
        let handle = Arc::new(ControlHandle::new(
            Uuid::new_v4(),
            "tray-limits-test",
            Arc::new(AtomicUsize::new(0)),
            WorkerLimitsConfig::default(),
            None,
            None,
        ));

        #[cfg(unix)]
        let (_tmp_guard, endpoint) = {
            struct CleanupDir(PathBuf);
            impl Drop for CleanupDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = std::env::temp_dir().join(format!("ox-tray-ctl-{}", Uuid::new_v4().simple()));
            let sock = rusty_grid_worker::control::unix_socket_path_for_dir(&dir, Some("traytest"));
            (CleanupDir(dir), ControlEndpoint::UnixSocket(sock))
        };

        #[cfg(windows)]
        let endpoint = ControlEndpoint::NamedPipe(format!(
            r"\\.\pipe\oxideswarm-tray-test-{}",
            Uuid::new_v4().simple()
        ));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let srv = tokio::spawn(serve_control_endpoint(
            endpoint.clone(),
            Arc::clone(&handle),
            shutdown_rx,
        ));

        let client = ControlClient::new(endpoint);
        let mut ready = false;
        for _ in 0..50 {
            if client.poll_status().await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "control server failed to accept status request");

        let (limits_off, _) = client
            .limits_set("keep_awake", "false")
            .await
            .expect("tray limits_set must accept worker ControlResponse::Ok");
        assert!(!limits_off.keep_awake);

        let (limits_on, _) = client
            .limits_set("keep_awake", "true")
            .await
            .expect("tray limits_set must accept ControlResponse::Ok when re-enabling");
        assert!(limits_on.keep_awake);

        let (limits_get, _) = client
            .limits_get()
            .await
            .expect("tray limits_get must still work");
        assert!(limits_get.keep_awake);

        let _ = shutdown_tx.send(true);
        srv.await
            .expect("server task joined")
            .expect("server clean exit");
    }

    fn unique_test_endpoint(tag: &str) -> (Option<PathBuf>, ControlEndpoint) {
        #[cfg(unix)]
        {
            let dir =
                std::env::temp_dir().join(format!("ox-tray-{tag}-{}", Uuid::new_v4().simple()));
            let sock = rusty_grid_worker::control::unix_socket_path_for_dir(&dir, Some(tag));
            (Some(dir), ControlEndpoint::UnixSocket(sock))
        }
        #[cfg(windows)]
        {
            (
                None,
                ControlEndpoint::NamedPipe(format!(
                    r"\\.\pipe\oxideswarm-tray-{tag}-{}",
                    Uuid::new_v4().simple()
                )),
            )
        }
    }

    #[tokio::test]
    async fn missing_endpoint_fails_cleanly_for_all_control_rpcs() {
        let (cleanup, endpoint) = unique_test_endpoint("missing");
        let client = ControlClient::new(endpoint.clone());
        assert_eq!(client.display_target(), endpoint.display_target());

        let status_err = client
            .poll_status()
            .await
            .expect_err("poll_status must fail on missing endpoint");
        assert!(!status_err.trim().is_empty());

        let pause_err = client
            .pause(None, Some("test".to_string()))
            .await
            .expect_err("pause must fail on missing endpoint");
        assert!(!pause_err.trim().is_empty());

        let resume_err = client
            .resume()
            .await
            .expect_err("resume must fail on missing endpoint");
        assert!(!resume_err.trim().is_empty());

        let get_err = client
            .limits_get()
            .await
            .expect_err("limits_get must fail on missing endpoint");
        assert!(!get_err.trim().is_empty());

        let set_err = client
            .limits_set("keep_awake", "false")
            .await
            .expect_err("limits_set must fail on missing endpoint");
        assert!(!set_err.trim().is_empty());

        if let Some(dir) = cleanup {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn limits_set_propagates_server_error_and_pause_resume_roundtrips() {
        use rusty_grid_worker::control::WorkerControlState;

        let handle = Arc::new(ControlHandle::new(
            Uuid::new_v4(),
            "tray-err-test",
            Arc::new(AtomicUsize::new(0)),
            WorkerLimitsConfig::default(),
            None,
            None,
        ));
        let (cleanup, endpoint) = unique_test_endpoint("errpath");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let srv = tokio::spawn(serve_control_endpoint(
            endpoint.clone(),
            Arc::clone(&handle),
            shutdown_rx,
        ));

        let client = ControlClient::new(endpoint);
        let mut ready = false;
        for _ in 0..50 {
            if client.poll_status().await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "control server failed to accept status request");

        let unknown_err = client
            .limits_set("no_such_limit_key", "true")
            .await
            .expect_err("unknown limit key must return server error");
        assert!(
            !unknown_err.trim().is_empty(),
            "expected non-empty error message for unknown key"
        );

        let bad_val_err = client
            .limits_set("keep_awake", "not_a_bool")
            .await
            .expect_err("invalid keep_awake value must return server error");
        assert!(
            !bad_val_err.trim().is_empty(),
            "expected non-empty error message for invalid value"
        );

        let paused = client
            .pause(None, Some("tray regression pause".to_string()))
            .await
            .expect("pause must succeed");
        assert_eq!(paused.state, WorkerControlState::Paused);
        assert_eq!(paused.reason.as_deref(), Some("tray regression pause"));

        let polled = client
            .poll_status()
            .await
            .expect("poll_status after pause must succeed");
        assert_eq!(polled.state, WorkerControlState::Paused);

        let resumed = client.resume().await.expect("resume must succeed");
        assert_eq!(resumed.state, WorkerControlState::Running);
        assert!(resumed.reason.is_none());

        let _ = shutdown_tx.send(true);
        srv.await
            .expect("server task joined")
            .expect("server clean exit");
        if let Some(dir) = cleanup {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn zero_timeout_client_fails_without_hanging() {
        let (cleanup, endpoint) = unique_test_endpoint("timeout");
        let client = ControlClient {
            endpoint,
            timeout: Duration::ZERO,
        };
        let err = client
            .poll_status()
            .await
            .expect_err("zero-timeout call must fail cleanly");
        assert!(!err.trim().is_empty());
        if let Some(dir) = cleanup {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn default_log_dir_ends_with_logs_component() {
        assert_eq!(
            default_log_dir().file_name().and_then(|n| n.to_str()),
            Some("logs")
        );
    }
}
