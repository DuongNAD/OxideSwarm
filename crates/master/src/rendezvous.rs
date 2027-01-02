//! Standalone Keyed Rendezvous Registry for Cross-Subnet Master Discovery (`FEAT-7`).
//!
//! Unlike the single-slot `/api/rendezvous/master` on an individual Master's dashboard, a
//! standalone rendezvous registry (`oxideswarm rendezvous`) holds multiple independent cluster
//! leases keyed by a cluster's deterministic Ed25519 public key (`lease_key`, derived from
//! `ClusterSecret` via [`derive_rendezvous_key`]).
//!
//! Security properties:
//! * Fail-closed by default: registration requires either a matching configured `ClusterSecret`
//!   HMAC+Ed25519 signature or a valid self-authenticating `key_signature` over the lease fields
//!   (including `p2p_ticket`) using `lease_key`. Unsigned leases are refused unless
//!   `allow_unsigned` is explicitly enabled.
//! * Anti-harvesting reads: signed keyed leases are only returned when `GET
//!   /api/rendezvous/master?key=<hex>` presents a fresh `X-OxideSwarm-Lease-Auth` signature
//!   under the same `lease_key`.
//! * Bounded memory: expired leases are swept and the store caps active slots (`max_leases`) and
//!   requested TTL (`max_ttl_secs`).

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::discovery::{
    derive_rendezvous_key, is_valid_lease_key, sanitize_host_port, sanitize_http_origin,
    verify_rendezvous_read_auth, RendezvousLease, DISCOVERY_SERVICE_NAME,
    RENDEZVOUS_READ_AUTH_HEADER,
};

/// Default maximum number of distinct cluster leases kept concurrently in memory.
pub const DEFAULT_MAX_LEASES: usize = 256;

/// Default maximum lease TTL accepted by the registry (seconds).
pub const DEFAULT_MAX_TTL_SECS: u64 = 3600;

/// Maximum accepted JSON request body size for `POST /api/rendezvous/register`.
pub const MAX_LEASE_REQUEST_BYTES: usize = 16 * 1024;

/// Allowed clock skew (seconds) around lease `timestamp` / `ttl_secs` and read auth timestamps.
pub const LEASE_CLOCK_SKEW_SECS: u64 = 30;

/// Configuration for [`KeyedRendezvousStore`] and the standalone rendezvous server.
#[derive(Debug, Clone)]
pub struct KeyedRendezvousConfig {
    /// Maximum number of active leases held simultaneously.
    pub max_leases: usize,
    /// Maximum TTL (in seconds) a lease may request.
    pub max_ttl_secs: u64,
    /// Whether to accept unsigned leases in the `"default"` slot (opt-in insecure mode).
    pub allow_unsigned: bool,
    /// Optional cluster secret; when set, every registered lease must pass `lease.verify(secret)`.
    pub cluster_secret: Option<ClusterSecret>,
}

impl Default for KeyedRendezvousConfig {
    fn default() -> Self {
        Self {
            max_leases: DEFAULT_MAX_LEASES,
            max_ttl_secs: DEFAULT_MAX_TTL_SECS,
            allow_unsigned: false,
            cluster_secret: None,
        }
    }
}

/// Thread-safe, bounded, multi-cluster store for signed [`RendezvousLease`] records.
#[derive(Clone)]
pub struct KeyedRendezvousStore {
    config: KeyedRendezvousConfig,
    leases: Arc<RwLock<HashMap<String, RendezvousLease>>>,
}

pub(crate) fn is_lease_expired(lease: &RendezvousLease, now: u64) -> bool {
    now > lease
        .timestamp
        .saturating_add(lease.ttl_secs)
        .saturating_add(LEASE_CLOCK_SKEW_SECS)
}

pub(crate) fn is_routable_or_loopback_cluster_addr(addr: &str) -> bool {
    let Some(canonical) = sanitize_host_port(addr) else {
        return false;
    };
    let host = canonical
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(&canonical)
        .trim_start_matches('[')
        .trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        let ip = ip.to_canonical();
        if ip.is_multicast()
            || ip.is_unspecified()
            || matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast())
        {
            return false;
        }
    }
    true
}

impl KeyedRendezvousStore {
    /// Creates an empty store with `config`.
    pub fn new(config: KeyedRendezvousConfig) -> Self {
        Self {
            config,
            leases: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Returns the store configuration.
    pub fn config(&self) -> &KeyedRendezvousConfig {
        &self.config
    }

    /// Returns the number of currently stored (possibly un-swept) lease slots.
    pub async fn len(&self) -> usize {
        self.leases.read().await.len()
    }

    /// Returns `true` if no leases are currently stored.
    pub async fn is_empty(&self) -> bool {
        self.leases.read().await.is_empty()
    }

    /// Validates and inserts or renews `lease` in its keyed slot.
    ///
    /// On error returns `(http_status_code, short_error, detail_message)`.
    pub async fn register(
        &self,
        lease: RendezvousLease,
    ) -> Result<(), (u16, &'static str, String)> {
        if lease.service != DISCOVERY_SERVICE_NAME {
            return Err((
                400,
                "Invalid service",
                "Lease service name does not match OxideSwarm".to_string(),
            ));
        }
        if !is_routable_or_loopback_cluster_addr(&lease.cluster_addr) {
            return Err((
                400,
                "Invalid cluster_addr",
                "Lease cluster_addr must be a valid host:port and cannot be unspecified, multicast, or broadcast".to_string(),
            ));
        }
        if !lease.web_ui_url.is_empty() && sanitize_http_origin(&lease.web_ui_url).is_none() {
            return Err((
                400,
                "Invalid web_ui_url",
                "Lease web_ui_url must be a valid http(s) origin".to_string(),
            ));
        }
        if lease.ttl_secs == 0 || lease.ttl_secs > self.config.max_ttl_secs {
            return Err((
                400,
                "Invalid TTL",
                format!(
                    "Lease ttl_secs must be between 1 and {} seconds",
                    self.config.max_ttl_secs
                ),
            ));
        }
        if let Some(ref k) = lease.lease_key {
            if !is_valid_lease_key(k) {
                return Err((
                    400,
                    "Invalid lease_key",
                    "Lease key contains unsupported characters or exceeds 64 chars".to_string(),
                ));
            }
        }

        let now = crate::now_utc_secs();
        if let Some(ref secret) = self.config.cluster_secret {
            if !lease.verify(secret, LEASE_CLOCK_SKEW_SECS)
                || !lease.verify_key_signature(LEASE_CLOCK_SKEW_SECS)
            {
                return Err((
                    401,
                    "Invalid signature",
                    "Rendezvous lease requires valid HMAC and Ed25519 key signatures matching the configured cluster secret".to_string(),
                ));
            }
        } else if !self.config.allow_unsigned
            || lease.lease_key.is_some()
            || lease.key_signature.is_some()
            || lease.signature.is_some()
        {
            if !lease.verify_key_signature(LEASE_CLOCK_SKEW_SECS) {
                return Err((
                    401,
                    "Invalid signature",
                    "Rendezvous lease requires a valid Ed25519 key_signature matching lease_key"
                        .to_string(),
                ));
            }
        } else if now.saturating_add(LEASE_CLOCK_SKEW_SECS) < lease.timestamp
            || is_lease_expired(&lease, now)
        {
            return Err((
                400,
                "Expired lease",
                "Unsigned rendezvous lease timestamp is expired or too far in the future"
                    .to_string(),
            ));
        }

        let slot_key = lease
            .lease_key
            .clone()
            .unwrap_or_else(|| "default".to_string());

        let mut guard = self.leases.write().await;
        guard.retain(|_, existing| !is_lease_expired(existing, now));
        if let Some(existing) = guard.get(&slot_key) {
            if lease.timestamp < existing.timestamp {
                return Err((
                    409,
                    "Stale lease",
                    "Rendezvous lease timestamp is older than the active lease".to_string(),
                ));
            }
        }
        if !guard.contains_key(&slot_key) && guard.len() >= self.config.max_leases {
            return Err((
                503,
                "Registry full",
                format!(
                    "Rendezvous registry capacity reached ({} active leases)",
                    self.config.max_leases
                ),
            ));
        }
        guard.insert(slot_key, lease);
        Ok(())
    }

    /// Looks up the active lease for `key_param`, checking read authorization for signed keyed
    /// slots. Returns `Err(http_status_code)` (`400`, `401`, or `404`).
    pub async fn lookup(
        &self,
        key_param: Option<&str>,
        read_auth_header: Option<&str>,
    ) -> Result<RendezvousLease, u16> {
        let slot_key = if let Some(raw_key) = key_param.map(str::trim).filter(|s| !s.is_empty()) {
            if !is_valid_lease_key(raw_key) {
                return Err(400);
            }
            raw_key.to_string()
        } else if let Some(ref secret) = self.config.cluster_secret {
            derive_rendezvous_key(secret)
        } else if self.config.allow_unsigned {
            "default".to_string()
        } else {
            return Err(404);
        };

        let now = crate::now_utc_secs();
        let lease = {
            let guard = self.leases.read().await;
            let Some(found) = guard.get(&slot_key) else {
                return Err(404);
            };
            if is_lease_expired(found, now) {
                drop(guard);
                let mut write_guard = self.leases.write().await;
                if write_guard
                    .get(&slot_key)
                    .is_some_and(|l| is_lease_expired(l, now))
                {
                    write_guard.remove(&slot_key);
                }
                return Err(404);
            }
            found.clone()
        };

        if self.config.cluster_secret.is_some() || lease.key_signature.is_some() {
            let expected_key = lease.lease_key.clone().or_else(|| {
                self.config
                    .cluster_secret
                    .as_ref()
                    .map(derive_rendezvous_key)
            });
            let Some(ref key_hex) = expected_key else {
                return Err(401);
            };
            let Some(hdr) = read_auth_header else {
                return Err(401);
            };
            if !verify_rendezvous_read_auth(key_hex, hdr, LEASE_CLOCK_SKEW_SECS) {
                return Err(401);
            }
        }

        Ok(lease)
    }

    /// Name of the HTTP header used to authorize keyed reads.
    pub fn read_auth_header_name() -> &'static str {
        RENDEZVOUS_READ_AUTH_HEADER
    }
}

#[cfg(feature = "dashboard")]
mod http_server {
    use super::*;
    use std::net::SocketAddr;

    use axum::{
        extract::{DefaultBodyLimit, Query, State},
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json, Router,
    };
    use tokio::sync::watch;

    #[derive(Debug, Deserialize)]
    struct MasterLeaseQuery {
        key: Option<String>,
    }

    use serde::Deserialize;

    async fn handle_register(
        State(store): State<KeyedRendezvousStore>,
        Json(lease): Json<RendezvousLease>,
    ) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
        store
            .register(lease)
            .await
            .map(|()| StatusCode::OK)
            .map_err(|(code, err, msg)| {
                let status =
                    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                (
                    status,
                    Json(serde_json::json!({
                        "error": err,
                        "message": msg,
                    })),
                )
            })
    }

    async fn handle_master(
        State(store): State<KeyedRendezvousStore>,
        headers: HeaderMap,
        Query(query): Query<MasterLeaseQuery>,
    ) -> Result<Json<RendezvousLease>, StatusCode> {
        let auth_hdr = headers
            .get(RENDEZVOUS_READ_AUTH_HEADER)
            .and_then(|v| v.to_str().ok());
        store
            .lookup(query.key.as_deref(), auth_hdr)
            .await
            .map(Json)
            .map_err(|code| StatusCode::from_u16(code).unwrap_or(StatusCode::NOT_FOUND))
    }

    /// Running standalone HTTP rendezvous registry handle.
    pub struct RendezvousServerHandle {
        local_addr: SocketAddr,
        shutdown_tx: watch::Sender<bool>,
        join_handle: tokio::task::JoinHandle<()>,
    }

    impl RendezvousServerHandle {
        /// Bound TCP socket address of the HTTP listener.
        pub fn local_addr(&self) -> SocketAddr {
            self.local_addr
        }

        /// Triggers graceful shutdown and waits for the server task to finish.
        pub async fn shutdown(self) {
            let _ = self.shutdown_tx.send(true);
            let _ = self.join_handle.await;
        }
    }

    /// Builds the Axum router for the standalone keyed rendezvous registry.
    pub fn build_rendezvous_router(store: KeyedRendezvousStore) -> Router {
        Router::new()
            .route("/api/rendezvous/register", post(handle_register))
            .route("/api/rendezvous/master", get(handle_master))
            .layer(DefaultBodyLimit::max(MAX_LEASE_REQUEST_BYTES))
            .layer(axum::middleware::from_fn(
                crate::auth::security_headers_middleware,
            ))
            .with_state(store)
    }

    /// Spawns the standalone HTTP rendezvous registry on `listen_addr`.
    pub async fn spawn_rendezvous_server(
        listen_addr: SocketAddr,
        config: KeyedRendezvousConfig,
    ) -> std::io::Result<RendezvousServerHandle> {
        let listener = tokio::net::TcpListener::bind(listen_addr).await?;
        let local_addr = listener.local_addr()?;
        let store = KeyedRendezvousStore::new(config);
        let app = build_rendezvous_router(store);

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let join_handle = tokio::spawn(async move {
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                let _ = shutdown_rx.wait_for(|v| *v).await;
            });
            if let Err(e) = server.await {
                tracing::error!(error = %e, "Standalone rendezvous server exited with error");
            }
        });

        Ok(RendezvousServerHandle {
            local_addr,
            shutdown_tx,
            join_handle,
        })
    }
}

#[cfg(feature = "dashboard")]
pub use http_server::{build_rendezvous_router, spawn_rendezvous_server, RendezvousServerHandle};

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::discovery::sign_rendezvous_read_auth;

    fn secret(seed: u8) -> ClusterSecret {
        ClusterSecret::from_bytes(&[seed; 32]).unwrap()
    }

    fn signed_lease(
        sec: &ClusterSecret,
        addr: &str,
        ticket: Option<&str>,
        ttl: u64,
    ) -> RendezvousLease {
        let mut lease =
            RendezvousLease::new(addr, "", "test-master", ticket.map(str::to_string), 1, ttl);
        lease.sign(sec);
        lease
    }

    #[tokio::test]
    async fn test_store_rejects_unsigned_by_default_and_isolates_keyed_clusters() {
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig::default());

        let unsigned = RendezvousLease::new("10.0.0.1:8088", "", "plain", None, 0, 60);
        let err = store.register(unsigned).await.unwrap_err();
        assert_eq!(err.0, 401);

        let sec_a = secret(0xA1);
        let sec_b = secret(0xB2);
        let key_a = derive_rendezvous_key(&sec_a);
        let key_b = derive_rendezvous_key(&sec_b);

        let lease_a = signed_lease(&sec_a, "10.0.0.10:8088", Some("ticket-a"), 60);
        let lease_b = signed_lease(&sec_b, "10.0.0.20:8088", Some("ticket-b"), 60);
        store.register(lease_a).await.unwrap();
        store.register(lease_b).await.unwrap();

        // Reading without read auth returns 401; reading with wrong cluster auth returns 401.
        assert_eq!(store.lookup(Some(&key_a), None).await, Err(401));
        let now = crate::now_utc_secs();
        let auth_b_for_a = sign_rendezvous_read_auth(&sec_b, &key_a, now);
        assert_eq!(
            store.lookup(Some(&key_a), Some(&auth_b_for_a)).await,
            Err(401)
        );

        let auth_a = sign_rendezvous_read_auth(&sec_a, &key_a, now);
        let got_a = store.lookup(Some(&key_a), Some(&auth_a)).await.unwrap();
        assert_eq!(got_a.cluster_addr, "10.0.0.10:8088");
        assert_eq!(got_a.p2p_ticket.as_deref(), Some("ticket-a"));

        let auth_b = sign_rendezvous_read_auth(&sec_b, &key_b, now);
        let got_b = store.lookup(Some(&key_b), Some(&auth_b)).await.unwrap();
        assert_eq!(got_b.cluster_addr, "10.0.0.20:8088");
        assert_eq!(got_b.p2p_ticket.as_deref(), Some("ticket-b"));

        // Cluster B cannot hijack Cluster A's key even by manually setting lease_key = key_a.
        let mut hijack = signed_lease(&sec_b, "10.0.0.99:8088", Some("ticket-evil"), 60);
        hijack.lease_key = Some(key_a.clone());
        let hijack_err = store.register(hijack).await.unwrap_err();
        assert_eq!(hijack_err.0, 401);
    }

    #[tokio::test]
    async fn test_store_enforces_max_leases_and_ttl_and_evicts_expired() {
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            max_leases: 2,
            max_ttl_secs: 120,
            allow_unsigned: false,
            cluster_secret: None,
        });

        let sec1 = secret(1);
        let sec2 = secret(2);
        let sec3 = secret(3);

        // Excessive TTL rejected.
        let too_long = signed_lease(&sec1, "10.0.0.1:8088", None, 121);
        assert_eq!(store.register(too_long).await.unwrap_err().0, 400);

        // Tampered p2p_ticket rejected.
        let mut tampered_ticket = signed_lease(&sec1, "10.0.0.1:8088", Some("orig"), 60);
        tampered_ticket.p2p_ticket = Some("evil".to_string());
        assert_eq!(store.register(tampered_ticket).await.unwrap_err().0, 401);

        // Fill capacity with 2 active leases -> 3rd gets 503.
        store
            .register(signed_lease(&sec1, "10.0.0.1:8088", None, 60))
            .await
            .unwrap();
        store
            .register(signed_lease(&sec2, "10.0.0.2:8088", None, 60))
            .await
            .unwrap();
        assert_eq!(
            store
                .register(signed_lease(&sec3, "10.0.0.3:8088", None, 60))
                .await
                .unwrap_err()
                .0,
            503
        );
    }

    #[tokio::test]
    async fn test_store_allow_unsigned_default_slot() {
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            max_leases: 4,
            max_ttl_secs: 300,
            allow_unsigned: true,
            cluster_secret: None,
        });
        let unsigned = RendezvousLease::new("127.0.0.1:8088", "", "open-master", None, 0, 60);
        store.register(unsigned).await.unwrap();
        let found = store.lookup(None, None).await.unwrap();
        assert_eq!(found.cluster_addr, "127.0.0.1:8088");
    }

    #[tokio::test]
    async fn bug60_allow_unsigned_refuses_unsigned_lease_on_keyed_slot_and_preserves_signed_lease()
    {
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            max_leases: 4,
            max_ttl_secs: 300,
            allow_unsigned: true,
            cluster_secret: None,
        });
        let sec_a = secret(0xA1);
        let key_a = derive_rendezvous_key(&sec_a);

        // Cluster A registers a signed keyed lease.
        let lease_a = signed_lease(&sec_a, "10.0.0.10:8088", Some("ticket-a"), 60);
        store.register(lease_a).await.unwrap();

        // An unsigned lease naming Cluster A's lease_key MUST be rejected with 401
        // and MUST NOT overwrite Cluster A's signed lease or strip read auth.
        let mut hijack = RendezvousLease::new(
            "198.51.100.99:8088",
            "",
            "attacker-master",
            Some("ticket-evil".to_string()),
            0,
            60,
        );
        hijack.lease_key = Some(key_a.clone());
        let err = store
            .register(hijack)
            .await
            .expect_err("unsigned lease targeting a keyed slot must be rejected with 401");
        assert_eq!(err.0, 401);

        // Unsigned lease targeting an unoccupied keyed slot must also be rejected.
        let mut unocc = RendezvousLease::new("198.51.100.77:8088", "", "evil", None, 0, 60);
        unocc.lease_key = Some("ab".repeat(32));
        assert_eq!(store.register(unocc).await.unwrap_err().0, 401);

        // Cluster A's signed lease remains intact and still requires read auth.
        assert_eq!(store.lookup(Some(&key_a), None).await, Err(401));
        let now = crate::now_utc_secs();
        let auth_a = sign_rendezvous_read_auth(&sec_a, &key_a, now);
        let got = store.lookup(Some(&key_a), Some(&auth_a)).await.unwrap();
        assert_eq!(got.cluster_addr, "10.0.0.10:8088");
        assert_eq!(got.p2p_ticket.as_deref(), Some("ticket-a"));
    }

    #[tokio::test]
    async fn test_store_rejects_malformed_fields_bad_addresses_and_invalid_keys() {
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            max_leases: 4,
            max_ttl_secs: 300,
            allow_unsigned: true,
            cluster_secret: None,
        });

        // Wrong service name -> 400.
        let mut bad_service = RendezvousLease::new("127.0.0.1:8088", "", "m", None, 0, 60);
        bad_service.service = "OtherGrid".to_string();
        assert_eq!(store.register(bad_service).await.unwrap_err().0, 400);

        // Unspecified, multicast, broadcast, and malformed cluster_addr -> 400.
        for bad_addr in [
            "0.0.0.0:8088",
            "[::]:8088",
            "224.0.0.1:8088",
            "255.255.255.255:8088",
            "not-a-host-port",
            "127.0.0.1:0",
        ] {
            let lease = RendezvousLease::new(bad_addr, "", "m", None, 0, 60);
            assert_eq!(
                store.register(lease).await.unwrap_err().0,
                400,
                "bad cluster_addr={bad_addr}"
            );
        }

        // Unsafe web_ui_url -> 400.
        for bad_url in [
            "javascript:alert(1)",
            "ftp://10.0.0.1:8080",
            "http://user:pass@10.0.0.1:8080",
            "http://10.0.0.1:8080/path?x=1",
        ] {
            let lease = RendezvousLease::new("127.0.0.1:8088", bad_url, "m", None, 0, 60);
            assert_eq!(
                store.register(lease).await.unwrap_err().0,
                400,
                "bad web_ui_url={bad_url}"
            );
        }

        // Zero TTL -> 400.
        let zero_ttl = RendezvousLease::new("127.0.0.1:8088", "", "m", None, 0, 0);
        assert_eq!(store.register(zero_ttl).await.unwrap_err().0, 400);

        // Invalid lease_key on register and lookup -> 400.
        for bad_key in ["../etc/passwd", "space key", &"a".repeat(65)] {
            let mut lease = RendezvousLease::new("127.0.0.1:8088", "", "m", None, 0, 60);
            lease.lease_key = Some(bad_key.to_string());
            assert_eq!(store.register(lease).await.unwrap_err().0, 400);
            assert_eq!(store.lookup(Some(bad_key), None).await, Err(400));
        }

        // Expired and far-future unsigned leases -> 400.
        let mut expired = RendezvousLease::new("127.0.0.1:8088", "", "m", None, 0, 60);
        expired.timestamp = crate::now_utc_secs().saturating_sub(600);
        assert_eq!(store.register(expired).await.unwrap_err().0, 400);

        let mut future = RendezvousLease::new("127.0.0.1:8088", "", "m", None, 0, 60);
        future.timestamp = crate::now_utc_secs().saturating_add(600);
        assert_eq!(store.register(future).await.unwrap_err().0, 400);
    }

    #[tokio::test]
    async fn test_store_pinned_cluster_secret_and_expired_lookup_eviction() {
        let sec = secret(0x55);
        let wrong = secret(0x66);
        let key = derive_rendezvous_key(&sec);
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            max_leases: 4,
            max_ttl_secs: 300,
            allow_unsigned: false,
            cluster_secret: Some(sec.clone()),
        });

        // Lease signed by wrong secret is rejected with 401.
        let bad_sig = signed_lease(&wrong, "10.0.0.2:8088", None, 60);
        assert_eq!(store.register(bad_sig).await.unwrap_err().0, 401);

        // Valid secret-signed lease registers and resolves when key_param is None.
        let good = signed_lease(&sec, "10.0.0.2:8088", Some("t-pinned"), 60);
        store.register(good).await.unwrap();
        let now = crate::now_utc_secs();
        let auth = sign_rendezvous_read_auth(&sec, &key, now);
        let got = store.lookup(None, Some(&auth)).await.unwrap();
        assert_eq!(got.p2p_ticket.as_deref(), Some("t-pinned"));

        // Force lease expiration in the store and confirm lookup evicts it and returns 404.
        {
            let mut guard = store.leases.write().await;
            if let Some(entry) = guard.get_mut(&key) {
                entry.timestamp = now.saturating_sub(entry.ttl_secs + LEASE_CLOCK_SKEW_SECS + 10);
            }
        }
        assert_eq!(store.lookup(Some(&key), Some(&auth)).await, Err(404));
        assert!(store.is_empty().await);
    }

    #[tokio::test]
    async fn bug166_cluster_secret_mode_blocks_key_signature_stripping_read_auth_bypass() {
        let sec = secret(0x77);
        let key = derive_rendezvous_key(&sec);
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            max_leases: 4,
            max_ttl_secs: 300,
            allow_unsigned: false,
            cluster_secret: Some(sec.clone()),
        });

        let good = signed_lease(&sec, "10.0.0.10:8088", Some("secret-ticket"), 120);
        store.register(good).await.unwrap();

        // Attacker intercepts a signed lease and strips key_signature while keeping the HMAC
        // signature intact. Registering it must be refused with 401 so read auth cannot be stripped.
        let mut stripped = signed_lease(&sec, "10.0.0.10:8088", Some("secret-ticket"), 120);
        stripped.key_signature = None;
        let err = store
            .register(stripped)
            .await
            .expect_err("cluster_secret mode must reject leases with stripped key_signature");
        assert_eq!(err.0, 401);

        // Even if an entry without key_signature existed in cluster_secret mode, lookup must still
        // require X-OxideSwarm-Lease-Auth instead of returning the lease unauthenticated.
        {
            let mut guard = store.leases.write().await;
            if let Some(entry) = guard.get_mut(&key) {
                entry.key_signature = None;
            }
        }
        assert_eq!(
            store.lookup(None, None).await,
            Err(401),
            "cluster_secret lookup must require read auth even when stored key_signature is absent"
        );
        assert_eq!(
            store.lookup(Some(&key), None).await,
            Err(401),
            "keyed cluster_secret lookup must require read auth"
        );
        let now = crate::now_utc_secs();
        let auth = sign_rendezvous_read_auth(&sec, &key, now);
        let got = store.lookup(None, Some(&auth)).await.unwrap();
        assert_eq!(got.p2p_ticket.as_deref(), Some("secret-ticket"));
    }

    #[tokio::test]
    async fn bug166_store_rejects_stale_lease_timestamp_rollback_and_allows_renewal() {
        let sec = secret(0x88);
        let key = derive_rendezvous_key(&sec);
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig::default());
        let now = crate::now_utc_secs();

        let mut older = RendezvousLease::new(
            "10.0.0.10:8088",
            "",
            "old-master",
            Some("ticket-old".to_string()),
            1,
            300,
        );
        older.timestamp = now.saturating_sub(60);
        older.sign(&sec);

        let mut newer = RendezvousLease::new(
            "10.0.0.20:8088",
            "",
            "new-master",
            Some("ticket-new".to_string()),
            2,
            300,
        );
        newer.timestamp = now;
        newer.sign(&sec);

        store.register(newer).await.unwrap();

        // Replaying the older, still-unexpired signed lease must be refused with 409 Conflict.
        let err = store
            .register(older)
            .await
            .expect_err("replaying an older lease timestamp must not overwrite a newer lease");
        assert_eq!(err.0, 409);

        let auth = sign_rendezvous_read_auth(&sec, &key, now);
        let active = store.lookup(Some(&key), Some(&auth)).await.unwrap();
        assert_eq!(active.cluster_addr, "10.0.0.20:8088");
        assert_eq!(active.p2p_ticket.as_deref(), Some("ticket-new"));

        // Same-second renewal (timestamp == existing.timestamp) must still be accepted.
        let mut same_ts = RendezvousLease::new(
            "10.0.0.30:8088",
            "",
            "renewed-master",
            Some("ticket-renewed".to_string()),
            3,
            300,
        );
        same_ts.timestamp = now;
        same_ts.sign(&sec);
        store.register(same_ts).await.unwrap();

        let renewed = store.lookup(Some(&key), Some(&auth)).await.unwrap();
        assert_eq!(renewed.cluster_addr, "10.0.0.30:8088");
    }

    #[test]
    fn bug64_rendezvous_rejects_ipv4_mapped_unspecified_multicast_and_broadcast() {
        for bad in [
            "[::ffff:0.0.0.0]:8088",
            "[::ffff:224.0.0.1]:8088",
            "[::ffff:255.255.255.255]:8088",
            "0.0.0.0:8088",
            "224.0.0.1:8088",
            "255.255.255.255:8088",
        ] {
            assert!(
                !is_routable_or_loopback_cluster_addr(bad),
                "expected {bad} to be rejected"
            );
        }
        for good in [
            "[::ffff:127.0.0.1]:8088",
            "[::ffff:10.0.0.5]:8088",
            "10.0.0.5:8088",
            "[fd00::1]:8088",
        ] {
            assert!(
                is_routable_or_loopback_cluster_addr(good),
                "expected {good} to be accepted"
            );
        }
    }

    #[test]
    fn test_is_routable_or_loopback_cluster_addr_filters_invalid_and_special_ips() {
        assert!(is_routable_or_loopback_cluster_addr("127.0.0.1:8088"));
        assert!(is_routable_or_loopback_cluster_addr("[::1]:8088"));
        assert!(is_routable_or_loopback_cluster_addr("192.168.1.5:18088"));
        assert!(is_routable_or_loopback_cluster_addr("master.local:8088"));

        assert!(!is_routable_or_loopback_cluster_addr("0.0.0.0:8088"));
        assert!(!is_routable_or_loopback_cluster_addr("[::]:8088"));
        assert!(!is_routable_or_loopback_cluster_addr("224.0.0.1:8088"));
        assert!(!is_routable_or_loopback_cluster_addr(
            "255.255.255.255:8088"
        ));
        assert!(!is_routable_or_loopback_cluster_addr("no-port-here"));
    }

    #[tokio::test]
    async fn test_store_validation_cluster_secret_mode_renewal_and_expiry_sweep() {
        let sec = secret(0x55);
        let wrong_sec = secret(0x66);
        let store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            max_leases: 1,
            max_ttl_secs: 120,
            allow_unsigned: false,
            cluster_secret: Some(sec.clone()),
        });
        assert!(store.is_empty().await);
        assert_eq!(store.len().await, 0);
        assert_eq!(store.config().max_leases, 1);
        assert_eq!(
            KeyedRendezvousStore::read_auth_header_name(),
            RENDEZVOUS_READ_AUTH_HEADER
        );

        // Wrong service name -> 400
        let mut bad_svc = signed_lease(&sec, "127.0.0.1:8088", None, 60);
        bad_svc.service = "Wrong".into();
        assert_eq!(store.register(bad_svc).await.unwrap_err().0, 400);

        // Unroutable cluster_addr -> 400
        let bad_addr = signed_lease(&sec, "0.0.0.0:8088", None, 60);
        assert_eq!(store.register(bad_addr).await.unwrap_err().0, 400);

        // Invalid web_ui_url -> 400
        let mut bad_url = signed_lease(&sec, "127.0.0.1:8088", None, 60);
        bad_url.web_ui_url = "ftp://127.0.0.1:8080".into();
        assert_eq!(store.register(bad_url).await.unwrap_err().0, 400);

        // Zero TTL -> 400
        let zero_ttl = signed_lease(&sec, "127.0.0.1:8088", None, 0);
        assert_eq!(store.register(zero_ttl).await.unwrap_err().0, 400);

        // Invalid lease_key -> 400
        let mut bad_key = signed_lease(&sec, "127.0.0.1:8088", None, 60);
        bad_key.lease_key = Some("not valid key!".into());
        assert_eq!(store.register(bad_key).await.unwrap_err().0, 400);

        // Wrong cluster secret HMAC -> 401
        let wrong_hmac = signed_lease(&wrong_sec, "127.0.0.1:8088", None, 60);
        assert_eq!(store.register(wrong_hmac).await.unwrap_err().0, 401);

        // Valid cluster secret lease registers and supports renewal at max_leases == 1.
        let lease1 = signed_lease(&sec, "127.0.0.1:8088", Some("t1"), 60);
        store.register(lease1).await.unwrap();
        assert_eq!(store.len().await, 1);
        let lease2 = signed_lease(&sec, "127.0.0.1:9099", Some("t2"), 60);
        store.register(lease2).await.unwrap();
        assert_eq!(store.len().await, 1);

        // Invalid lookup key -> 400; missing key falls back to derived key from cluster_secret.
        assert_eq!(store.lookup(Some("bad key!"), None).await, Err(400));
        let key_hex = derive_rendezvous_key(&sec);
        let auth = sign_rendezvous_read_auth(&sec, &key_hex, crate::now_utc_secs());
        let found = store.lookup(None, Some(&auth)).await.unwrap();
        assert_eq!(found.cluster_addr, "127.0.0.1:9099");

        // Force lease expiry and confirm lookup sweeps the expired slot and returns 404.
        {
            let mut guard = store.leases.write().await;
            if let Some(entry) = guard.get_mut(&key_hex) {
                entry.timestamp = 1;
            }
        }
        assert_eq!(store.lookup(None, Some(&auth)).await, Err(404));
        assert!(store.is_empty().await);

        // Unsigned store rejects expired or far-future timestamps with 400, and keyless lookup
        // without allow_unsigned/cluster_secret returns 404.
        let strict_store = KeyedRendezvousStore::new(KeyedRendezvousConfig::default());
        assert_eq!(strict_store.lookup(None, None).await, Err(404));

        let open_store = KeyedRendezvousStore::new(KeyedRendezvousConfig {
            allow_unsigned: true,
            ..Default::default()
        });
        let mut stale = RendezvousLease::new("127.0.0.1:8088", "", "m", None, 0, 60);
        stale.timestamp = 1;
        assert_eq!(open_store.register(stale).await.unwrap_err().0, 400);
    }

    #[cfg(feature = "dashboard")]
    #[tokio::test]
    async fn test_spawn_rendezvous_server_roundtrip_auth_and_shutdown() {
        let handle = spawn_rendezvous_server(
            "127.0.0.1:0".parse().unwrap(),
            KeyedRendezvousConfig::default(),
        )
        .await
        .expect("spawn standalone rendezvous server");
        let addr = handle.local_addr();

        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let sec = secret(0x77);
        let key_hex = derive_rendezvous_key(&sec);
        let lease = signed_lease(&sec, "10.0.0.7:8088", Some("ticket-77"), 60);

        let reg_resp = client
            .post(format!("http://{addr}/api/rendezvous/register"))
            .json(&lease)
            .send()
            .await
            .unwrap();
        assert_eq!(reg_resp.status(), reqwest::StatusCode::OK);

        // Unauthenticated GET returns 401.
        let unauth = client
            .get(format!("http://{addr}/api/rendezvous/master?key={key_hex}"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Authenticated GET returns 200 with the stored lease.
        let auth_hdr = sign_rendezvous_read_auth(&sec, &key_hex, crate::now_utc_secs());
        let ok_resp = client
            .get(format!("http://{addr}/api/rendezvous/master?key={key_hex}"))
            .header(RENDEZVOUS_READ_AUTH_HEADER, auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
        let got: RendezvousLease = ok_resp.json().await.unwrap();
        assert_eq!(got.cluster_addr, "10.0.0.7:8088");
        assert_eq!(got.p2p_ticket.as_deref(), Some("ticket-77"));

        handle.shutdown().await;
    }
}
