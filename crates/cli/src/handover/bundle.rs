//! D1 state/identity file collection, `local-host` renaming, `revoked_keys` checks, disk space
//! checks, temporary moving/moved & verify-only listeners, and `handover_seen.json` reading.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rusty_grid_core::blob::BlobId;
use rusty_grid_core::cluster_auth::{
    client_handshake, peek_hello_version, recv_auth_frame, send_reject,
    server_handshake_from_hello, ClusterSecret, AUTH_VERSION, AUTH_VERSION_V3, REJECT_AUTH_FAILED,
    REJECT_AUTH_REQUIRED, REJECT_MEMBERS_ONLY, REJECT_NO_SECRET,
};
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::handover::{
    format_moved_refusal, format_moving_refusal, parse_handover_notice, HandoverNotice,
    HandoverSeenWorkers, HANDOVER_SEEN_FILE as CORE_HANDOVER_SEEN_FILE,
};
use rusty_grid_core::noise_auth::{
    default_node_key_path, master_noise_key_path, v3_client_handshake,
    v3_server_confirm_first_record, v3_server_handshake_from_hello, HandshakePurpose, NodeKeypair,
    PublicKey,
};
use rusty_grid_core::protocol::{
    ClientMessage, ClientResponse, EndpointRole, InboundMessage, MasterMessage, MessageTransport,
    ProtocolCapabilities, WireCodec, PROTOCOL_VERSION_CURRENT,
};
use rusty_grid_core::task::TaskId;
use rusty_grid_master::action_cache::ACTION_CACHE_FILE;
use rusty_grid_master::cold_results::COLD_RESULTS_DIR;
use rusty_grid_master::server::members::{
    AuthMode, MemberStore, MembersFile, LOCAL_HOST_INVITE_TAG, MAX_MEMBER_NAME_CHARS,
    MEMBERS_FILE_NAME,
};
use rusty_grid_master::store::{
    blob_object_path, collect_referenced_blobs_and_cold_results, SnapshotImage,
};
use rusty_grid_master::TaskState;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use zeroize::Zeroize;

use crate::config::{ConfigFile, SecretSection};
use crate::secret_cmd::SecretOpts;

use super::protocol::{
    ColdResultFile, HandoverBundle, HandoverMasterSettings, MAX_COLD_RESULT_FILE_BYTES,
    MAX_METADATA_FILE_BYTES,
};

/// File written by HAND-3's signpost listing known worker IDs that asked for the new address (D7).
pub const HANDOVER_SEEN_FILE: &str = CORE_HANDOVER_SEEN_FILE;

/// Resolved paths for one master instance, reusing the exact resolvers of `oxideswarm master` (D1).
#[derive(Debug, Clone)]
pub(crate) struct ResolvedMasterPaths {
    pub state_dir: PathBuf,
    pub blob_dir: PathBuf,
    pub master_noise_key_path: PathBuf,
    pub members_path: PathBuf,
    pub p2p_key_path: Option<PathBuf>,
    pub secret_file_path: Option<PathBuf>,
    pub node_key_path: Option<PathBuf>,
}

/// Resolves master file paths using the same helpers `oxideswarm master` uses (design 0127 D1).
pub(crate) fn resolve_master_paths(
    state_dir: PathBuf,
    blob_dir_override: Option<PathBuf>,
    p2p_key_override: Option<PathBuf>,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
) -> ResolvedMasterPaths {
    let master_cfg = config_file.and_then(|c| c.master.as_ref());
    let blob_dir = blob_dir_override
        .or_else(|| {
            std::env::var("RUSTY_GRID_BLOB_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            master_cfg
                .and_then(|m| m.blob_dir.as_ref())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| state_dir.join("blobs"));

    let master_noise_key_path = master_noise_key_path(Some(&state_dir))
        .unwrap_or_else(|| state_dir.join("master_noise.key"));
    let members_path = MemberStore::resolve_path(Some(&state_dir))
        .unwrap_or_else(|| state_dir.join(MEMBERS_FILE_NAME));
    let p2p_key_path = p2p_key_override
        .or_else(|| {
            std::env::var("RUSTY_GRID_P2P_KEY_FILE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            master_cfg
                .and_then(|m| m.p2p_key_file.as_ref())
                .map(PathBuf::from)
        })
        .or_else(rusty_grid_master::server::default_master_key_file);

    let secret_file_path = secret_opts
        .file
        .clone()
        .or_else(|| {
            std::env::var("OXIDESWARM_SECRET_FILE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            master_cfg
                .and_then(|m| m.secret_file.as_ref())
                .or_else(|| config_file.and_then(|c| c.secret_file.as_ref()))
                .map(PathBuf::from)
        })
        .or_else(ClusterSecret::default_path);

    let node_key_path = default_node_key_path();

    ResolvedMasterPaths {
        state_dir,
        blob_dir,
        master_noise_key_path,
        members_path,
        p2p_key_path,
        secret_file_path,
        node_key_path,
    }
}

/// Summary printed in the giver's confirmation question (design 0127 D2).
#[derive(Debug, Clone, Default)]
pub(crate) struct HandoverSummary {
    pub waiting: usize,
    pub running: usize,
    pub zero_retry_running: usize,
    pub estimated_bytes: u64,
    pub members_count: usize,
}

/// Computes task counts, total transfer byte estimate, and member count for the D2 prompt.
pub(crate) fn summarize_for_prompt(
    paths: &ResolvedMasterPaths,
    image: &SnapshotImage,
    default_max_retries: u32,
) -> HandoverSummary {
    let mut summary = HandoverSummary::default();
    for entry in &image.tasks {
        match entry.state {
            TaskState::Submitted | TaskState::Queued | TaskState::Retrying => {
                summary.waiting += 1;
            }
            TaskState::Scheduled | TaskState::Running => {
                summary.running += 1;
                let max_r = entry
                    .task
                    .requirements
                    .max_retries
                    .unwrap_or(default_max_retries);
                if max_r == 0 || entry.fail_if_not_adopted {
                    summary.zero_retry_running += 1;
                }
            }
            TaskState::Completed | TaskState::Failed | TaskState::Cancelled => {}
        }
    }

    let (blobs, cold_ids) =
        collect_referenced_blobs_and_cold_results(&paths.state_dir, Some(&paths.blob_dir), image);
    let mut bytes = serde_json::to_vec(image).map_or(0u64, |v| v.len() as u64);
    for id in &blobs {
        if let Ok(m) = fs::symlink_metadata(blob_object_path(&paths.blob_dir, id)) {
            if !is_link_or_reparse(&m) && m.is_file() {
                bytes = bytes.saturating_add(m.len());
            }
        }
    }
    for task_id in &cold_ids {
        let p = cold_result_path(&paths.state_dir, task_id);
        if let Ok(m) = fs::symlink_metadata(&p) {
            if !is_link_or_reparse(&m) && m.is_file() {
                bytes = bytes.saturating_add(m.len());
            }
        }
    }
    if let Ok(Some(raw)) = read_optional_regular(&paths.members_path, MAX_METADATA_FILE_BYTES) {
        bytes = bytes.saturating_add(raw.len() as u64);
        if let Ok(mf) = serde_json::from_slice::<MembersFile>(&raw) {
            summary.members_count = mf.members.len();
        }
    }
    summary.estimated_bytes = bytes;
    summary
}

pub(crate) fn format_human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn cold_result_path(state_dir: &Path, task_id: &TaskId) -> PathBuf {
    let prefix = format!("{:02x}", task_id.0.as_bytes()[0]);
    state_dir
        .join(COLD_RESULTS_DIR)
        .join(prefix)
        .join(format!("{}.bin", task_id.0))
}

/// Reads an optional regular file (refusing symlinks/reparse points and files over `max_bytes`).
pub(crate) fn read_optional_regular(path: &Path, max_bytes: usize) -> GridResult<Option<Vec<u8>>> {
    let pre = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(GridError::Io(e)),
    };
    if is_link_or_reparse(&pre) || !pre.is_file() {
        return Err(GridError::Storage(format!(
            "refusing non-regular or linked file {}",
            path.display()
        )));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(GridError::Io)?;
    let meta = file.metadata().map_err(GridError::Io)?;
    if is_link_or_reparse(&meta) || !meta.is_file() {
        return Err(GridError::Storage(format!(
            "refusing non-regular or linked file {}",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(GridError::Io)?;
    if buf.len() > max_bytes {
        return Err(GridError::Storage(format!(
            "{} exceeds maximum handover file size ({max_bytes} bytes)",
            path.display()
        )));
    }
    Ok(Some(buf))
}

/// Computes a BLAKE3 hex fingerprint of a `cluster.secret` file, normalizing valid hex secrets so
/// trailing newline or case differences across OSes compare equal for the same cluster.
pub(crate) fn secret_bytes_blake3_hex(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        if let Ok(secret) = ClusterSecret::from_hex(text.trim()) {
            let mut hex = secret.to_hex();
            let digest = BlobId::of(hex.as_bytes()).to_hex();
            hex.zeroize();
            return digest;
        }
    }
    BlobId::of(bytes).to_hex()
}

/// Computes a BLAKE3 hex fingerprint of raw key bytes (such as `master_key.bin`).
pub(crate) fn raw_bytes_blake3_hex(bytes: &[u8]) -> String {
    BlobId::of(bytes).to_hex()
}

/// Resolves the giver's `cluster.secret` file bytes (or configured secret) using the exact same
/// precedence as `build_handover_bundle`.
pub(crate) fn resolve_giver_secret_bytes(
    paths: &ResolvedMasterPaths,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
) -> GridResult<Option<Vec<u8>>> {
    let from_file = match paths.secret_file_path.as_deref() {
        Some(p) => read_optional_regular(p, 64 * 1024)?,
        None => None,
    };
    Ok(from_file.or_else(|| {
        secret_opts
            .resolve(config_file, SecretSection::Master)
            .ok()
            .flatten()
            .map(|s| format!("{}\n", s.to_hex()).into_bytes())
    }))
}

/// Builds the complete step-4 [`HandoverBundle`] from the compacted snapshot and master paths (D1).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_handover_bundle(
    paths: &ResolvedMasterPaths,
    epoch: u64,
    snapshot: SnapshotImage,
    cold_ids: &[TaskId],
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    step5_verify_pubkey_hex: Option<String>,
    effective_settings_override: Option<HandoverMasterSettings>,
) -> GridResult<HandoverBundle> {
    let mut cold_results = Vec::with_capacity(cold_ids.len());
    for task_id in cold_ids {
        let p = cold_result_path(&paths.state_dir, task_id);
        if let Some(bytes) = read_optional_regular(&p, MAX_COLD_RESULT_FILE_BYTES)? {
            cold_results.push(ColdResultFile {
                task_id: *task_id,
                bytes,
            });
        }
    }

    let action_cache_json = read_optional_regular(
        &paths.state_dir.join(ACTION_CACHE_FILE),
        MAX_METADATA_FILE_BYTES,
    )?;
    let members_json = read_optional_regular(&paths.members_path, MAX_METADATA_FILE_BYTES)?;
    let master_noise_key_bytes = read_optional_regular(&paths.master_noise_key_path, 64 * 1024)?;
    let p2p_key_bytes = match paths.p2p_key_path.as_deref() {
        Some(p) => read_optional_regular(p, 64 * 1024)?,
        None => None,
    };

    // Include `cluster.secret` when one is configured/present (D1).
    let cluster_secret_bytes = resolve_giver_secret_bytes(paths, config_file, secret_opts)?;

    let master_settings = effective_settings_override.or_else(|| {
        config_file
            .and_then(|c| c.master.as_ref())
            .map(HandoverMasterSettings::from_master_file_config)
    });

    let old_hostname = sysinfo::System::host_name().unwrap_or_else(|_| "old-master".to_string());
    let snapshot_json = serde_json::to_vec(&snapshot)?;

    Ok(HandoverBundle {
        epoch,
        old_hostname,
        snapshot_json,
        cold_results,
        action_cache_json,
        members_json,
        master_noise_key_bytes,
        p2p_key_bytes,
        cluster_secret_bytes,
        master_settings,
        step5_verify_pubkey_hex,
    })
}

/// Validates that `taker_node_pubkey` is not in `revoked_keys` (D5) and renames the old machine's
/// `local-host` admin entry to `<old_hostname>` (or `<old_hostname>-old-master` if taken, D1).
pub(crate) fn prepare_members_for_taker(
    members_raw: &[u8],
    old_hostname: &str,
    taker_node_pubkey: Option<&PublicKey>,
) -> GridResult<Vec<u8>> {
    let mut mf: MembersFile = serde_json::from_slice(members_raw)
        .map_err(|e| GridError::Config(format!("invalid members.json in handover bundle: {e}")))?;

    if let Some(taker_pk) = taker_node_pubkey {
        if mf.revoked_keys.contains(taker_pk) {
            return Err(GridError::AuthFailed(
                "this machine's node.key is in the cluster's revoked_keys list; refusing handover because it could not administer the cluster (design 0127 D5)"
                    .into(),
            ));
        }
    }

    let base_name = sanitize_member_name(old_hostname);
    let existing_names: HashSet<String> = mf
        .members
        .iter()
        .filter(|m| m.name != LOCAL_HOST_INVITE_TAG)
        .map(|m| m.name.to_ascii_lowercase())
        .collect();

    let mut used = existing_names;
    for member in &mut mf.members {
        let is_old_local_host = member.name == LOCAL_HOST_INVITE_TAG
            || member.via_invite.as_deref() == Some(LOCAL_HOST_INVITE_TAG);
        if is_old_local_host && Some(&member.public_key) != taker_node_pubkey {
            let new_name = pick_unique_old_master_name(&base_name, &used);
            used.insert(new_name.to_ascii_lowercase());
            member.name = new_name;
            member.via_invite = Some("handover-old-master".to_string());
        }
    }

    let mut out = serde_json::to_vec_pretty(&mf)?;
    out.push(b'\n');
    Ok(out)
}

fn sanitize_member_name(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{200b}')
        .take(MAX_MEMBER_NAME_CHARS)
        .collect();
    if clean.is_empty() || clean.eq_ignore_ascii_case(LOCAL_HOST_INVITE_TAG) {
        "old-master".to_string()
    } else {
        clean
    }
}

fn pick_unique_old_master_name(base: &str, used_lower: &HashSet<String>) -> String {
    if !used_lower.contains(&base.to_ascii_lowercase()) {
        return base.to_string();
    }
    let suffix = "-old-master";
    let max_base = MAX_MEMBER_NAME_CHARS.saturating_sub(suffix.len());
    let candidate = format!(
        "{}{suffix}",
        base.chars().take(max_base).collect::<String>()
    );
    if !used_lower.contains(&candidate.to_ascii_lowercase()) {
        return candidate;
    }
    for n in 2u32..1000 {
        let num_suffix = format!("-old-master-{n}");
        let max_b = MAX_MEMBER_NAME_CHARS.saturating_sub(num_suffix.len());
        let c = format!(
            "{}{num_suffix}",
            base.chars().take(max_b).collect::<String>()
        );
        if !used_lower.contains(&c.to_ascii_lowercase()) {
            return c;
        }
    }
    "old-master-prev".to_string()
}

/// Checks whether `taker_node_pubkey_hex` appears in `revoked_keys` of `members_path` (giver pre-check).
pub(crate) fn check_taker_not_revoked_on_giver(
    members_path: &Path,
    taker_pubkey_hex: Option<&str>,
) -> GridResult<()> {
    let Some(hex) = taker_pubkey_hex else {
        return Ok(());
    };
    let taker_pk = PublicKey::from_hex(hex).map_err(|e| {
        GridError::Config(format!("invalid taker node public key in handshake: {e}"))
    })?;
    let Some(raw) = read_optional_regular(members_path, MAX_METADATA_FILE_BYTES)? else {
        return Ok(());
    };
    let mf: MembersFile = serde_json::from_slice(&raw)?;
    if mf.revoked_keys.contains(&taker_pk) {
        return Err(GridError::AuthFailed(
            "the target machine's node.key is revoked in members.json; refusing handover (design 0127 D5)"
                .into(),
        ));
    }
    Ok(())
}

/// Returns available disk space in bytes on the filesystem containing `path` (best-effort `u64::MAX`
/// only if `sysinfo::Disks` cannot enumerate mounts).
pub(crate) fn available_disk_bytes(path: &Path) -> u64 {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        let Some(p) = probe.parent() else { break };
        if p.as_os_str().is_empty() {
            break;
        }
        probe = p.to_path_buf();
    }
    let canon = fs::canonicalize(&probe).unwrap_or(probe);
    let canon_str = canon.to_string_lossy();
    // Strip Windows verbatim prefix `\\?\` so drive-letter prefix matching matches `C:\`.
    let norm = canon_str.strip_prefix(r"\\?\").unwrap_or(&canon_str);

    let Ok(disks) = sysinfo::Disks::new_with_refreshed_list() else {
        return u64::MAX;
    };
    let mut best: Option<(usize, u64)> = None;
    for disk in &disks {
        let mp = disk.mount_point().to_string_lossy();
        let matches = if cfg!(windows) {
            norm.to_ascii_lowercase()
                .starts_with(&mp.to_ascii_lowercase())
        } else {
            norm.starts_with(mp.as_ref())
        };
        if matches {
            let len = mp.len();
            if best.is_none_or(|(best_len, _)| len > best_len) {
                best = Some((len, disk.available_space()));
            }
        }
    }
    best.map_or(u64::MAX, |(_, space)| space)
}

/// Writes `bytes` durably with private permissions (`0600` on Unix, protected DACL +
/// `MOVEFILE_WRITE_THROUGH` on Windows).
pub(crate) fn write_private_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        super::channel::create_private_dir(parent)?;
    }
    #[cfg(windows)]
    {
        rusty_grid_core::private_file::write_private_replace_durable(path, bytes)
    }
    #[cfg(not(windows))]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_else(|| "file".into());
        let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let mut file = opts.open(&tmp)?;
        let res = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(parent)?;
        dir.sync_all()
    }
}

/// Operating mode of the temporary handover listener bound on the old or new master's port during
/// steps 4–7 (design 0127 D3, D6).
#[derive(Debug, Clone)]
pub(crate) enum TempListenerMode {
    /// Giver steps 4–5: answers every authenticated peer with `[oxs-moving v1]`.
    Moving,
    /// Giver step 6+: answers every authenticated peer with `[oxs-moved v1 epoch=<N> to=<ADDRS>]`.
    Moved { epoch: u64, moved_to: Vec<String> },
    /// Taker step 5: answers authenticated identity check ONLY from the giver's ephemeral step-5
    /// public key (when v3 is active), accepting nobody else yet (design 0127 D3 step 5).
    VerifyOnly { allowed_v3_peer: Option<PublicKey> },
}

impl TempListenerMode {
    fn refusal_text(&self) -> String {
        match self {
            Self::Moving => format_moving_refusal().to_string(),
            Self::Moved { epoch, moved_to } => format_moved_refusal(*epoch, moved_to)
                .unwrap_or_else(|_| format_moving_refusal().to_string()),
            Self::VerifyOnly { .. } => format_moving_refusal().to_string(),
        }
    }
}

/// Lightweight authenticated TCP listener shared by giver (steps 4–7 `"moving"` -> `"moved"`) and
/// taker (step 5 verify-only listener). Never starts P2P, discovery, or a `TaskStore` (D5).
pub(crate) struct TempAuthListener {
    addr: SocketAddr,
    mode: Arc<RwLock<TempListenerMode>>,
    shutdown_tx: watch::Sender<bool>,
    verified_rx: watch::Receiver<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl TempAuthListener {
    pub(crate) async fn bind(
        bind_addr: SocketAddr,
        mode: TempListenerMode,
        master_noise_key: Option<NodeKeypair>,
        members: Arc<MemberStore>,
        cluster_secret: Option<ClusterSecret>,
        auth_mode: AuthMode,
    ) -> GridResult<Self> {
        let listener = TcpListener::bind(bind_addr).await.map_err(GridError::Io)?;
        let addr = listener.local_addr().map_err(GridError::Io)?;
        let mode_arc = Arc::new(RwLock::new(mode));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (verified_tx, verified_rx) = watch::channel(false);
        let verified_tx = Arc::new(verified_tx);
        let m_clone = Arc::clone(&mode_arc);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept = listener.accept() => {
                        let Ok((stream, _)) = accept else { break };
                        let mode_ref = Arc::clone(&m_clone);
                        let mk = master_noise_key.clone();
                        let mem = Arc::clone(&members);
                        let sec = cluster_secret.clone();
                        let vtx = Arc::clone(&verified_tx);
                        tokio::spawn(async move {
                            let _ = handle_temp_auth_conn(stream, mode_ref, mk, mem, sec, auth_mode, vtx).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            mode: mode_arc,
            shutdown_tx,
            verified_rx,
            task: Some(task),
        })
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn set_mode(&self, mode: TempListenerMode) {
        if let Ok(mut g) = self.mode.write() {
            *g = mode;
        }
    }

    /// Waits until at least one authenticated step-5 verification probe has been answered.
    pub(crate) async fn wait_for_verified(&mut self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.verified_rx.wait_for(|v| *v))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    pub(crate) async fn stop(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
    }
}

impl Drop for TempAuthListener {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn handle_temp_auth_conn(
    stream: TcpStream,
    mode: Arc<RwLock<TempListenerMode>>,
    master_noise_key: Option<NodeKeypair>,
    members: Arc<MemberStore>,
    cluster_secret: Option<ClusterSecret>,
    auth_mode: AuthMode,
    verified_tx: Arc<watch::Sender<bool>>,
) -> GridResult<()> {
    let _ = rusty_grid_core::transport::configure_tcp_stream(&stream);
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let to = Duration::from_secs(5);
    let hello = match tokio::time::timeout(to, recv_auth_frame(&mut transport)).await {
        Ok(Ok(Some(f))) => f,
        _ => return Ok(()),
    };
    let first: InboundMessage = match peek_hello_version(&hello) {
        Some(AUTH_VERSION_V3) => {
            if !auth_mode.allows_members() {
                let _ = send_reject(&mut transport, REJECT_AUTH_FAILED).await;
                return Ok(());
            }
            let Some(ref mk) = master_noise_key else {
                let _ = send_reject(&mut transport, REJECT_AUTH_FAILED).await;
                return Ok(());
            };
            let mem = Arc::clone(&members);
            let verify_only_peer = mode.read().ok().and_then(|g| match &*g {
                TempListenerMode::VerifyOnly { allowed_v3_peer } => Some(*allowed_v3_peer),
                _ => None,
            });
            let pending = tokio::time::timeout(
                to,
                v3_server_handshake_from_hello(&mut transport, &hello, mk, move |pk| {
                    match verify_only_peer {
                        // Step 5 VerifyOnly: admit ONLY the giver's ephemeral probe key!
                        Some(Some(expected)) => *pk == expected,
                        Some(None) => false,
                        // Moving/Moved signpost: admit any enrolled member (including taker's key
                        // added to the temporary store for step-7 fallback polling).
                        None => mem.contains(pk),
                    }
                }),
            )
            .await
            .map_err(|_| GridError::ConnectionClosed)??;
            let (_, msg, _) = tokio::time::timeout(
                to,
                v3_server_confirm_first_record::<_, InboundMessage>(&mut transport, pending),
            )
            .await
            .map_err(|_| GridError::ConnectionClosed)??;
            msg
        }
        Some(AUTH_VERSION) => {
            if !auth_mode.allows_secret() {
                let _ = send_reject(&mut transport, REJECT_MEMBERS_ONLY).await;
                return Ok(());
            }
            let Some(ref sec) = cluster_secret else {
                let _ = send_reject(&mut transport, REJECT_NO_SECRET).await;
                return Ok(());
            };
            let key =
                tokio::time::timeout(to, server_handshake_from_hello(&mut transport, &hello, sec))
                    .await
                    .map_err(|_| GridError::ConnectionClosed)??;
            transport.enable_encryption(&key, EndpointRole::Server);
            match tokio::time::timeout(to, transport.recv_msg::<InboundMessage>()).await {
                Ok(Ok(Some(m))) => m,
                _ => return Ok(()),
            }
        }
        _ => {
            let _ = send_reject(&mut transport, REJECT_AUTH_REQUIRED).await;
            return Ok(());
        }
    };

    let text = mode
        .read()
        .map(|g| g.refusal_text())
        .unwrap_or_else(|_| format_moving_refusal().to_string());

    match first {
        InboundMessage::Worker(_) => {
            let _ = transport
                .send_msg(&MasterMessage::RegisterAck {
                    accepted: false,
                    worker_id: uuid::Uuid::nil(),
                    heartbeat_interval_secs: 3,
                    protocol_version: PROTOCOL_VERSION_CURRENT,
                    features: ProtocolCapabilities::empty(),
                    message: Some(text),
                })
                .await;
        }
        InboundMessage::Client(_) => {
            let _ = transport
                .send_msg(&ClientResponse::Error { message: text })
                .await;
        }
    }
    let _ = verified_tx.send(true);
    Ok(())
}

/// Dials `addr` and proves cluster identity via OXS-AUTH v3 (when `master_noise_pub` + `node_key`
/// are available) or OXS-AUTH v2 (`cluster_secret`), falling back from v3 to v2 when the peer is
/// reachable but rejects v3 (for example `--auth secret`, or a brand-new taker whose `node.key` is
/// not yet in the old master's `members.json`). Returns any parsed [`HandoverNotice`] from the
/// server's reply (used by giver step 5, taker step 7 polling, and `take --finish`).
pub(crate) async fn probe_cluster_endpoint(
    addr: &str,
    master_noise_pub: Option<&PublicKey>,
    node_key: Option<&NodeKeypair>,
    cluster_secret: Option<&ClusterSecret>,
    timeout: Duration,
) -> GridResult<Option<HandoverNotice>> {
    match (master_noise_pub, node_key, cluster_secret) {
        (Some(mpk), Some(nkp), Some(sec)) => {
            match probe_cluster_endpoint_v3(addr, mpk, nkp, timeout).await {
                Ok(notice) => Ok(notice),
                Err(ProbeFailure::Connect(e)) => Err(e),
                Err(ProbeFailure::AuthOrProtocol(_)) => {
                    probe_cluster_endpoint_v2(addr, sec, timeout).await
                }
            }
        }
        (Some(mpk), Some(nkp), None) => probe_cluster_endpoint_v3(addr, mpk, nkp, timeout)
            .await
            .map_err(ProbeFailure::into_error),
        (_, _, Some(sec)) => probe_cluster_endpoint_v2(addr, sec, timeout).await,
        _ => Err(GridError::AuthRequired(
            "cluster has neither master_noise.key nor cluster.secret for handover verification"
                .into(),
        )),
    }
}

enum ProbeFailure {
    Connect(GridError),
    AuthOrProtocol(GridError),
}

impl ProbeFailure {
    fn into_error(self) -> GridError {
        match self {
            Self::Connect(e) | Self::AuthOrProtocol(e) => e,
        }
    }
}

async fn connect_probe_transport(
    addr: &str,
    timeout: Duration,
) -> GridResult<MessageTransport<TcpStream>> {
    let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| GridError::Timeout {
            operation: format!("dial {addr} for handover verification"),
            duration_secs: timeout.as_secs(),
        })?
        .map_err(GridError::Io)?;
    let _ = rusty_grid_core::transport::configure_tcp_stream(&stream);
    Ok(MessageTransport::with_codec(stream, WireCodec::Bincode))
}

async fn exchange_cluster_status_notice(
    transport: &mut MessageTransport<TcpStream>,
    addr: &str,
    timeout: Duration,
) -> GridResult<Option<HandoverNotice>> {
    tokio::time::timeout(timeout, transport.send_msg(&ClientMessage::ClusterStatus))
        .await
        .map_err(|_| GridError::Timeout {
            operation: "send handover verify probe".into(),
            duration_secs: timeout.as_secs(),
        })??;

    let resp = tokio::time::timeout(timeout, transport.recv_msg::<ClientResponse>())
        .await
        .map_err(|_| GridError::Timeout {
            operation: "receive handover verify reply".into(),
            duration_secs: timeout.as_secs(),
        })??;

    match resp {
        Some(ClientResponse::Error { message }) => Ok(parse_handover_notice(&message)),
        Some(ClientResponse::ClusterStatus { .. }) => Ok(None),
        Some(other) => Err(GridError::HandshakeFailed(format!(
            "unexpected probe response from {addr}: {other:?}"
        ))),
        None => Err(GridError::ConnectionClosed),
    }
}

async fn probe_cluster_endpoint_v3(
    addr: &str,
    master_noise_pub: &PublicKey,
    node_key: &NodeKeypair,
    timeout: Duration,
) -> Result<Option<HandoverNotice>, ProbeFailure> {
    let mut transport = connect_probe_transport(addr, timeout)
        .await
        .map_err(ProbeFailure::Connect)?;
    let key = tokio::time::timeout(
        timeout,
        v3_client_handshake(
            &mut transport,
            node_key,
            master_noise_pub,
            HandshakePurpose::Member,
        ),
    )
    .await
    .map_err(|_| {
        ProbeFailure::AuthOrProtocol(GridError::Timeout {
            operation: format!("v3 identity check on {addr}"),
            duration_secs: timeout.as_secs(),
        })
    })?
    .map_err(ProbeFailure::AuthOrProtocol)?;
    transport.enable_encryption(&key, EndpointRole::Client);
    exchange_cluster_status_notice(&mut transport, addr, timeout)
        .await
        .map_err(ProbeFailure::AuthOrProtocol)
}

async fn probe_cluster_endpoint_v2(
    addr: &str,
    cluster_secret: &ClusterSecret,
    timeout: Duration,
) -> GridResult<Option<HandoverNotice>> {
    let mut transport = connect_probe_transport(addr, timeout).await?;
    let key = tokio::time::timeout(timeout, client_handshake(&mut transport, cluster_secret))
        .await
        .map_err(|_| GridError::Timeout {
            operation: format!("v2 identity check on {addr}"),
            duration_secs: timeout.as_secs(),
        })??;
    transport.enable_encryption(&key, EndpointRole::Client);
    exchange_cluster_status_notice(&mut transport, addr, timeout).await
}

/// One seen worker record parsed from `<state_dir>/handover_seen.json` (design 0127 D7).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SeenWorkerRecord {
    pub worker_id: String,
    pub last_seen: Option<u64>,
}

/// Reads `<state_dir>/handover_seen.json` via HAND-3's [`HandoverSeenWorkers`] loader (design
/// 0127 D7).
pub(crate) fn read_handover_seen_workers(state_dir: &Path) -> Vec<SeenWorkerRecord> {
    let Ok(table) = HandoverSeenWorkers::load(state_dir) else {
        return Vec::new();
    };
    table
        .seen_workers
        .into_iter()
        .map(|(worker_id, ts)| SeenWorkerRecord {
            worker_id: worker_id.to_string(),
            last_seen: Some(ts),
        })
        .collect()
}

/// Helper to build a minimal `MemberStore` from raw `members.json` bytes for temporary listeners.
pub(crate) fn member_store_from_bytes(
    raw: Option<&[u8]>,
    fallback_admin: Option<PublicKey>,
) -> Arc<MemberStore> {
    let store = match raw.and_then(|b| serde_json::from_slice::<MembersFile>(b).ok()) {
        Some(mf) => MemberStore::from_entries(mf.members),
        None => MemberStore::new(),
    };
    if let Some(pk) = fallback_admin {
        if !store.contains(&pk) {
            let _ = store.ensure_local_host_admin(pk, LOCAL_HOST_INVITE_TAG, false);
        }
    }
    Arc::new(store)
}

/// Writes `[master]` settings transferred by handover plus this machine's own absolute
/// `state_dir` and actual `listen` address into `config_path` (e.g.
/// `~/.oxideswarm/rusty-grid.toml`) using `toml_edit`, preserving comments and other sections
/// without ever copying path fields from the old machine (design 0127 D1, BUG-184).
pub(crate) fn apply_master_settings_to_config(
    config_path: &Path,
    settings: Option<&HandoverMasterSettings>,
    state_dir: &Path,
    listen_addr: SocketAddr,
    replace: bool,
) -> GridResult<()> {
    check_taker_config_state_dir(Some(config_path), state_dir, replace)?;
    let abs_state_dir = resolve_absolute_path_utf8(state_dir)?;
    let mut doc = read_config_toml_doc(config_path)?;
    if !doc.contains_key("master") {
        doc["master"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let table = doc["master"].as_table_mut().ok_or_else(|| {
        GridError::Config(format!(
            "config file '{}' has a non-table `master` entry",
            config_path.display()
        ))
    })?;

    if let Some(settings) = settings {
        set_opt_i64(
            table,
            "heartbeat_timeout_secs",
            settings.heartbeat_timeout_secs,
        );
        set_opt_i64(table, "reaper_interval_secs", settings.reaper_interval_secs);
        set_opt_i64(
            table,
            "heartbeat_interval_secs",
            settings.heartbeat_interval_secs,
        );
        set_opt_i64(
            table,
            "max_queue_size",
            settings.max_queue_size.map(|v| v as u64),
        );
        set_opt_i64(
            table,
            "default_retry_max",
            settings.default_retry_max.map(u64::from),
        );
        set_opt_str(
            table,
            "scheduler_policy",
            settings.scheduler_policy.as_deref(),
        );
        if let Some(v) = settings.max_host_cpu_pct {
            table["max_host_cpu_pct"] = toml_edit::value(f64::from(v));
        }
        set_opt_bool(table, "preserve_gpu", settings.preserve_gpu);
        set_opt_bool(
            table,
            "fail_unfulfillable_tasks",
            settings.fail_unfulfillable_tasks,
        );
        if let Some(v) = settings.speed_hold_factor {
            table["speed_hold_factor"] = toml_edit::value(v);
        }
        set_opt_bool(table, "p2p", settings.p2p);
        set_opt_str(table, "relay_url", settings.relay_url.as_deref());
        set_opt_str(table, "wire_codec", settings.wire_codec.as_deref());
        set_opt_i64(
            table,
            "dashboard_port",
            settings.dashboard_port.map(u64::from),
        );
        set_opt_i64(
            table,
            "discovery_port",
            settings.discovery_port.map(u64::from),
        );
        set_opt_i64(
            table,
            "max_retained_tasks",
            settings.max_retained_tasks.map(|v| v as u64),
        );
        set_opt_i64(table, "max_retained_mb", settings.max_retained_mb);
        set_opt_i64(table, "max_active_mb", settings.max_active_mb);
        set_opt_i64(table, "max_live_output_mb", settings.max_live_output_mb);
        set_opt_i64(
            table,
            "mapreduce_parallelism",
            settings.mapreduce_parallelism.map(|v| v as u64),
        );
        set_opt_i64(
            table,
            "max_connections",
            settings.max_connections.map(|v| v as u64),
        );
        set_opt_i64(
            table,
            "max_pending_handshakes",
            settings.max_pending_handshakes.map(|v| v as u64),
        );
        set_opt_i64(table, "blob_store_mb", settings.blob_store_mb);
        set_opt_i64(table, "action_cache_mb", settings.action_cache_mb);
        set_opt_i64(
            table,
            "session_resume_hold_secs",
            settings.session_resume_hold_secs,
        );
        set_opt_bool(table, "insecure", settings.insecure);
        set_opt_str(table, "auth", settings.auth.as_deref());
        set_opt_i64(
            table,
            "max_batch_size",
            settings.max_batch_size.map(|v| v as u64),
        );
    }

    // Always record the new machine's own absolute `state_dir` and the concrete `listen` address
    // it proved and serves on, so a plain `oxideswarm master` after a reboot opens this queue
    // rather than starting an empty in-memory master (BUG-184).
    table["state_dir"] = toml_edit::value(abs_state_dir);
    table["listen"] = toml_edit::value(listen_addr.to_string());

    write_private_durable(config_path, doc.to_string().as_bytes()).map_err(GridError::Io)
}

/// Result of recording the old master's `state_dir` in its config file after `handover give`
/// commits (BUG-184).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GiverConfigPersistOutcome {
    /// Wrote `[master].state_dir` (and optional `listen`/`auth`) into `path`.
    Written { path: PathBuf },
    /// `path` already had `[master].state_dir` pointing to this same directory.
    AlreadyConfigured { path: PathBuf },
    /// `path` already has `[master].state_dir` pointing to another directory; left untouched.
    KeptOtherStateDir { path: PathBuf, existing: String },
    /// Writing `path` failed after commit; caller prints a warning and explicit start flags.
    WriteFailed { path: PathBuf, error: String },
    /// No config path was available (for example `HOME` unset).
    NoConfigPath,
}

/// Records the old machine's absolute `state_dir` (when absent) and its resolved `listen` /
/// `auth` (when absent) in `[master]` of `config_path`, so a plain `oxideswarm master` after a
/// reboot runs as the handover signpost on the right address instead of a second empty master or
/// loopback-only listener (BUG-184). Never modifies a config file whose `[master].state_dir`
/// already points to another directory.
pub(crate) fn record_giver_state_dir_in_config(
    config_path: Option<&Path>,
    state_dir: &Path,
    resolved_listen: Option<SocketAddr>,
    effective_auth: Option<&str>,
) -> GridResult<GiverConfigPersistOutcome> {
    let Some(cfg_path) = config_path else {
        return Ok(GiverConfigPersistOutcome::NoConfigPath);
    };
    let abs_state_dir = resolve_absolute_path_utf8(state_dir)?;
    let mut doc = read_config_toml_doc(cfg_path)?;

    let mut had_matching_state_dir = false;
    if let Some(existing) = existing_master_state_dir(&doc) {
        if paths_refer_to_same_dir(Path::new(existing), state_dir)? {
            had_matching_state_dir = true;
        } else {
            return Ok(GiverConfigPersistOutcome::KeptOtherStateDir {
                path: cfg_path.to_path_buf(),
                existing: existing.to_string(),
            });
        }
    }

    if !doc.contains_key("master") {
        doc["master"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let table = doc["master"].as_table_mut().ok_or_else(|| {
        GridError::Config(format!(
            "config file '{}' has a non-table `master` entry",
            cfg_path.display()
        ))
    })?;

    let mut changed = false;
    if !had_matching_state_dir {
        table["state_dir"] = toml_edit::value(abs_state_dir);
        changed = true;
    }

    let has_listen = table
        .get("listen")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_listen {
        if let Some(sa) = resolved_listen.filter(|sa| sa.port() != 0) {
            table["listen"] = toml_edit::value(sa.to_string());
            changed = true;
        }
    }
    let has_auth = table
        .get("auth")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_auth {
        if let Some(auth) = effective_auth.map(str::trim).filter(|s| !s.is_empty()) {
            table["auth"] = toml_edit::value(auth);
            changed = true;
        }
    }

    if !changed {
        return Ok(GiverConfigPersistOutcome::AlreadyConfigured {
            path: cfg_path.to_path_buf(),
        });
    }

    write_private_durable(cfg_path, doc.to_string().as_bytes()).map_err(GridError::Io)?;
    Ok(GiverConfigPersistOutcome::Written {
        path: cfg_path.to_path_buf(),
    })
}

/// Refuses before commit when `config_path` already configures `[master].state_dir` for another
/// directory and `--replace` was not given (BUG-184). Also validates that `target_state_dir` can
/// be written as UTF-8 and that any existing config file is valid TOML.
pub(crate) fn check_taker_config_state_dir(
    config_path: Option<&Path>,
    target_state_dir: &Path,
    replace: bool,
) -> GridResult<()> {
    let _ = resolve_absolute_path_utf8(target_state_dir)?;
    let Some(cfg_path) = config_path else {
        return Ok(());
    };
    let doc = read_config_toml_doc(cfg_path)?;
    if let Some(existing) = existing_master_state_dir(&doc) {
        if !paths_refer_to_same_dir(Path::new(existing), target_state_dir)? && !replace {
            return Err(GridError::Config(format!(
                "config file '{}' already sets [master].state_dir = '{}' (pointing to another directory than '{}'); pass --replace to replace it",
                cfg_path.display(),
                existing,
                target_state_dir.display()
            )));
        }
    }
    Ok(())
}

/// Resolves `path` to a clean absolute path (without the Windows `\\?\` verbatim prefix) by
/// canonicalizing its deepest existing ancestor and re-appending any non-existent trailing path
/// segments.
pub(crate) fn resolve_absolute_path(path: &Path) -> GridResult<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(GridError::Io)?.join(path)
    };
    let normalized = lexical_normalize(&joined);
    let mut existing = normalized.as_path();
    let mut missing_tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        missing_tail.push(name.to_os_string());
        match existing.parent() {
            Some(p) if !p.as_os_str().is_empty() => existing = p,
            _ => break,
        }
    }
    if existing.exists() {
        let mut base = fs::canonicalize(existing)
            .map(strip_windows_verbatim_prefix)
            .unwrap_or_else(|_| existing.to_path_buf());
        for seg in missing_tail.into_iter().rev() {
            base.push(seg);
        }
        Ok(base)
    } else {
        Ok(normalized)
    }
}

pub(crate) fn resolve_absolute_path_utf8(path: &Path) -> GridResult<String> {
    let abs = resolve_absolute_path(path)?;
    abs.to_str().map(str::to_string).ok_or_else(|| {
        GridError::Config(format!(
            "state directory path '{}' is not valid UTF-8 and cannot be written to TOML config",
            abs.display()
        ))
    })
}

pub(crate) fn paths_refer_to_same_dir(a: &Path, b: &Path) -> GridResult<bool> {
    let abs_a = resolve_absolute_path(a)?;
    let abs_b = resolve_absolute_path(b)?;
    if abs_a == abs_b {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        if abs_a
            .to_string_lossy()
            .eq_ignore_ascii_case(&abs_b.to_string_lossy())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn read_config_toml_doc(config_path: &Path) -> GridResult<toml_edit::DocumentMut> {
    let existing = match read_optional_regular(config_path, MAX_METADATA_FILE_BYTES)? {
        Some(bytes) => String::from_utf8(bytes).map_err(|e| {
            GridError::Config(format!(
                "config file '{}' is not valid UTF-8: {e}",
                config_path.display()
            ))
        })?,
        None => String::new(),
    };
    let doc: toml_edit::DocumentMut = existing.parse().map_err(|e| {
        GridError::Config(format!(
            "config file '{}' is not valid TOML: {e}",
            config_path.display()
        ))
    })?;
    if doc.contains_key("master") && !doc["master"].is_table() {
        return Err(GridError::Config(format!(
            "config file '{}' has a non-table `master` entry",
            config_path.display()
        )));
    }
    Ok(doc)
}

/// Returns `true` when a step-5 probe error indicates the new machine's port did not answer
/// (timeout, connection refused, reset, or unreachable — commonly a firewall block) rather than
/// an authentication mismatch.
pub(crate) fn is_step5_unreachable_error(err: Option<&GridError>) -> bool {
    matches!(
        err,
        None | Some(
            GridError::Timeout { .. }
                | GridError::Io(_)
                | GridError::ConnectionFailed(_)
                | GridError::ConnectionClosed
        )
    )
}

/// Formats the operator-facing step-5 reachability refusal shared by both machines (BUG-184).
/// Names Windows Defender Firewall when `taker_is_windows` is `true`.
pub(crate) fn format_step5_unreachable_message(
    verify_addrs: &[String],
    taker_is_windows: bool,
) -> String {
    let mut ports = Vec::new();
    for addr in verify_addrs {
        let port = addr
            .parse::<SocketAddr>()
            .ok()
            .map(|sa| sa.port().to_string())
            .or_else(|| {
                addr.rsplit_once(':')
                    .map(|(_, p)| p.trim())
                    .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                    .map(str::to_string)
            });
        if let Some(p) = port {
            if !ports.contains(&p) {
                ports.push(p);
            }
        }
    }
    let port_desc = if ports.is_empty() {
        verify_addrs.join(", ")
    } else {
        ports.join("/")
    };
    let firewall = if taker_is_windows {
        "Windows Defender Firewall"
    } else {
        "its firewall"
    };
    format!(
        "The new machine does not answer on port {port_desc}, so nothing was moved. \
         Allow oxideswarm for private networks in {firewall}, then run both commands again."
    )
}

fn existing_master_state_dir(doc: &toml_edit::DocumentMut) -> Option<&str> {
    doc.get("master")
        .and_then(|m| m.as_table())
        .and_then(|t| t.get("state_dir"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn set_opt_i64(table: &mut toml_edit::Table, key: &str, val: Option<u64>) {
    if let Some(v) = val.and_then(|n| i64::try_from(n).ok()) {
        table[key] = toml_edit::value(v);
    }
}

fn set_opt_bool(table: &mut toml_edit::Table, key: &str, val: Option<bool>) {
    if let Some(v) = val {
        table[key] = toml_edit::value(v);
    }
}

fn set_opt_str(table: &mut toml_edit::Table, key: &str, val: Option<&str>) {
    if let Some(v) = val {
        table[key] = toml_edit::value(v);
    }
}
