//! Wire messages, settings projection, and bounds for planned master handover (design 0127).
//!
//! Control frames traverse the SPAKE2-authenticated AEAD channel (`oxs-handover-*` labels); bulk
//! state, blobs, and cluster identity traverse a second TCP connection protected by `cluster_auth`
//! (`OXS-AUTH v2` + `0x04` ChaCha20-Poly1305 record layer) keyed by a fresh 32-byte random secret.

use std::time::Duration;

use rusty_grid_core::blob_transfer::{BlobReply, BlobRequest};
use rusty_grid_core::noise_auth::RedactedString;
use rusty_grid_core::task::TaskId;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::config::MasterFileConfig;

/// Handover control-protocol version.
pub const HANDOVER_PROTOCOL_VERSION: u8 = 1;

/// Private file inside `--state-dir` written by a live `oxideswarm master` holding its effective
/// runtime settings (resolved from CLI flags, env vars, and config) plus its concrete bound
/// `listen_addr` so `handover give` transfers non-path settings and knows the old master's real
/// listen address even when `give` is invoked without `--listen` (design 0127 D1/D4, BUG-184).
pub(crate) const HANDOVER_SETTINGS_FILE: &str = "handover.settings.json";

/// Local-only JSON schema written to `<state_dir>/handover.settings.json` by a running master.
/// `listen_addr` stays strictly on the old machine and is never copied into [`HandoverBundle`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct LocalHandoverSettingsFile {
    #[serde(flatten)]
    pub settings: HandoverMasterSettings,
    /// Concrete local bind address (`IP:port`, non-zero port) that the running master serves on.
    #[serde(default)]
    pub listen_addr: Option<String>,
}

/// UDP port for handover short-code discovery (distinct JSON `kind` from `oxs-pair`).
pub const HANDOVER_UDP_PORT: u16 = 8087;

/// Maximum bytes accepted per SPAKE2 control frame.
pub const MAX_HANDOVER_CONTROL_BYTES: usize = 16 * 1024;

/// Timeout per SPAKE2 control read/write step.
pub const HANDOVER_CONTROL_STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout waiting for UDP handover discovery reply.
pub const HANDOVER_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for one data-plane transfer/verification step.
pub const HANDOVER_DATA_STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// Extra free-disk headroom demanded on the taker above estimated transfer size (64 MiB).
pub const DISK_SAFETY_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum byte size accepted for an `action_cache.json` or `members.json` file in a bundle.
pub const MAX_METADATA_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum byte size accepted for a single cold-result file in a bundle.
pub const MAX_COLD_RESULT_FILE_BYTES: usize = 260 * 1024 * 1024;

/// Exact burn message for a failed SPAKE2 code guess (design 0052 D3 / design 0127 D2).
pub const HANDOVER_BURN_MESSAGE: &str =
    "the code was used by someone who did not know it; nothing was shared; make a new code";

/// Fault-injection hook used by the table-driven fault test (design 0127 Test Plan).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultSide {
    Giver,
    Taker,
    Connection,
}

/// Deterministic fault point injected at step `1..=7` on `side`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultInjection {
    pub step: u8,
    pub side: FaultSide,
}

impl FaultInjection {
    pub const fn matches(self, step: u8, side: FaultSide) -> bool {
        self.step == step && matches!(self.side, s if s as u8 == side as u8)
    }
}

/// First authenticated message sent by the taker over the SPAKE2-AEAD channel (D3 step 1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakerHello {
    pub version: u8,
    pub protocol_version: u32,
    pub store_format_version: u32,
    pub min_store_format_version: u32,
    pub free_disk_bytes: u64,
    pub hostname: String,
    /// Hex-encoded X25519 public key of the taker's `node.key` (used to verify against
    /// `revoked_keys` before transfer/commit, D5).
    pub node_public_key_hex: Option<String>,
    /// Reachable `host:port` target addresses the taker plans to serve the cluster on.
    pub advertised_addrs: Vec<String>,
    /// BLAKE3 fingerprint of an existing `cluster.secret` on the taker (if any), so the giver can
    /// refuse replacing a different cluster's secret in step 2 unless `--replace` was passed.
    #[serde(default)]
    pub existing_secret_blake3: Option<String>,
    /// BLAKE3 fingerprint of an existing `master_key.bin` on the taker (if any), so the giver can
    /// refuse replacing a different cluster's P2P key in step 2 unless `--replace` was passed.
    #[serde(default)]
    pub existing_p2p_key_blake3: Option<String>,
    /// Whether the taker explicitly passed `--replace` to rename aside conflicting cluster files.
    #[serde(default)]
    pub replace: bool,
    /// Target machine operating system (`std::env::consts::OS`), used to name Windows Defender
    /// Firewall in step-5 reachability guidance when the new machine's port is blocked (BUG-184).
    #[serde(default)]
    pub os: Option<String>,
}

/// Giver's single reply over the SPAKE2-AEAD channel after step 2 checks and user `[y/N]` (D2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GiverControlReply {
    Accepted {
        /// Random 32-byte handover secret (hex), used exclusively for the data connection.
        handover_secret_hex: RedactedString,
        /// TCP port on the giver listening for the `cluster_auth` encrypted data connection.
        data_port: u16,
        /// Target handover epoch (`old_epoch + 1`).
        next_epoch: u64,
        /// Old master grid `host:port` that the taker may poll in step 7 if `"committed"` drops.
        old_master_probe_addr: Option<String>,
    },
    Refused {
        reason: String,
    },
}

/// Non-path `[master]` configuration settings transferred across machines (design 0127 D1).
///
/// Paths (`state_dir`, `blob_dir`, `port_file`, `p2p_key_file`, `p2p_ticket_file`, `secret_file`,
/// `dashboard_port_file`) are deliberately excluded so the new machine uses its own defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HandoverMasterSettings {
    pub listen_port: Option<u16>,
    pub heartbeat_timeout_secs: Option<u64>,
    pub reaper_interval_secs: Option<u64>,
    pub heartbeat_interval_secs: Option<u64>,
    pub max_queue_size: Option<usize>,
    pub default_retry_max: Option<u32>,
    pub scheduler_policy: Option<String>,
    pub max_host_cpu_pct: Option<f32>,
    pub preserve_gpu: Option<bool>,
    pub fail_unfulfillable_tasks: Option<bool>,
    pub speed_hold_factor: Option<f64>,
    pub p2p: Option<bool>,
    pub relay_url: Option<String>,
    pub wire_codec: Option<String>,
    pub dashboard_port: Option<u16>,
    pub discovery_port: Option<u16>,
    pub max_retained_tasks: Option<usize>,
    pub max_retained_mb: Option<u64>,
    pub max_active_mb: Option<u64>,
    pub max_live_output_mb: Option<u64>,
    pub mapreduce_parallelism: Option<usize>,
    pub max_connections: Option<usize>,
    pub max_pending_handshakes: Option<usize>,
    pub blob_store_mb: Option<u64>,
    pub action_cache_mb: Option<u64>,
    pub session_resume_hold_secs: Option<u64>,
    pub insecure: Option<bool>,
    pub auth: Option<String>,
    pub max_batch_size: Option<usize>,
}

impl HandoverMasterSettings {
    /// Extracts the non-path `[master]` fields from `cfg` (D1).
    pub fn from_master_file_config(cfg: &MasterFileConfig) -> Self {
        let listen_port = cfg
            .listen
            .as_deref()
            .and_then(|s| s.rsplit_once(':'))
            .and_then(|(_, p)| p.parse::<u16>().ok())
            .filter(|&p| p != 0);
        Self {
            listen_port,
            heartbeat_timeout_secs: cfg.heartbeat_timeout_secs,
            reaper_interval_secs: cfg.reaper_interval_secs,
            heartbeat_interval_secs: cfg.heartbeat_interval_secs,
            max_queue_size: cfg.max_queue_size,
            default_retry_max: cfg.default_retry_max,
            scheduler_policy: cfg.scheduler_policy.clone(),
            max_host_cpu_pct: cfg.max_host_cpu_pct,
            preserve_gpu: cfg.preserve_gpu,
            fail_unfulfillable_tasks: cfg.fail_unfulfillable_tasks,
            speed_hold_factor: cfg.speed_hold_factor,
            p2p: cfg.p2p,
            relay_url: cfg.relay_url.clone(),
            wire_codec: cfg.wire_codec.clone(),
            dashboard_port: cfg.dashboard_port,
            discovery_port: cfg.discovery_port,
            max_retained_tasks: cfg.max_retained_tasks,
            max_retained_mb: cfg.max_retained_mb,
            max_active_mb: cfg.max_active_mb,
            max_live_output_mb: cfg.max_live_output_mb,
            mapreduce_parallelism: cfg.mapreduce_parallelism,
            max_connections: cfg.max_connections,
            max_pending_handshakes: cfg.max_pending_handshakes,
            blob_store_mb: cfg.blob_store_mb,
            action_cache_mb: cfg.action_cache_mb,
            session_resume_hold_secs: cfg.session_resume_hold_secs,
            insecure: cfg.insecure,
            auth: cfg.auth.clone(),
            max_batch_size: cfg.max_batch_size,
        }
    }
}

/// One spilled terminal-result file transferred verbatim from `<state_dir>/cold_results/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColdResultFile {
    pub task_id: TaskId,
    pub bytes: Vec<u8>,
}

/// Final compacted state and cluster identity transferred in step 4 over the `0x04` AEAD channel.
///
/// Key material buffers are zeroized on drop and never printed or logged.
#[derive(Clone, Serialize, Deserialize)]
pub struct HandoverBundle {
    pub epoch: u64,
    pub old_hostname: String,
    /// JSON-encoded [`rusty_grid_master::store::SnapshotImage`] (kept as opaque JSON bytes because
    /// `PersistedTaskEntry` uses `skip_serializing_if`, which positional bincode cannot deserialize).
    pub snapshot_json: Vec<u8>,
    pub cold_results: Vec<ColdResultFile>,
    pub action_cache_json: Option<Vec<u8>>,
    pub members_json: Option<Vec<u8>>,
    pub master_noise_key_bytes: Option<Vec<u8>>,
    pub p2p_key_bytes: Option<Vec<u8>>,
    pub cluster_secret_bytes: Option<Vec<u8>>,
    pub master_settings: Option<HandoverMasterSettings>,
    /// Ephemeral X25519 public key generated by `give` exclusively for the step-5 identity probe
    /// against the taker's `VerifyOnly` listener, so handover never depends on the old machine's
    /// `local-host` `node.key` still being an enrolled member (CT0 finding) and step 5 rejects
    /// every other peer until commit (D3 step 5).
    pub step5_verify_pubkey_hex: Option<String>,
}

impl Drop for HandoverBundle {
    fn drop(&mut self) {
        if let Some(ref mut v) = self.master_noise_key_bytes {
            v.zeroize();
        }
        if let Some(ref mut v) = self.p2p_key_bytes {
            v.zeroize();
        }
        if let Some(ref mut v) = self.cluster_secret_bytes {
            v.zeroize();
        }
    }
}

/// Messages exchanged over the `cluster_auth`-authenticated (`0x04` AEAD) data connection.
#[derive(Serialize, Deserialize)]
pub enum DataMessage {
    BlobReq(BlobRequest),
    BlobResp(BlobReply),
    PreCopyDone,
    InstallBundle(Box<HandoverBundle>),
    ReadyToVerify {
        verify_addrs: Vec<String>,
    },
    Committed {
        epoch: u64,
    },
    AckCommitted,
    Abort {
        reason: String,
    },
    /// Taker compatibility and identity envelope exchanged over the already-authenticated data
    /// channel in owner-initiated remote handovers (`--pre-shared-secret-stdin`, design 0131 D6).
    RemoteTakerHello(Box<TakerHello>),
}
