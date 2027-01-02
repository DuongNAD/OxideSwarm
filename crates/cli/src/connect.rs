//! Shared client plumbing for talking to a Master: re-exports the single connection and
//! authenticated handover-follow core from `rusty_grid_control::connect` (design 0130 CT2),
//! adding CLI-specific error formatting, file staging, and `rusty-grid.toml` handover persistence.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::protocol::MessageTransport;
use rusty_grid_core::task::{
    validate_relative_sandbox_path, OutputArtifact, StagedFile, MAX_AGGREGATE_STAGED_BYTES,
    MAX_STAGED_FILE_BYTES,
};
use rusty_grid_core::transport::GridStream;

pub use rusty_grid_control::connect::{
    active_client_local_v3_fallback, active_client_relay_url, active_client_v3_auth,
    cli_master_key_flag, client_p2p_minimal_requested, is_p2p_ticket, master_requires_secret,
    normalize_master_addr, resolve_and_validate_rendezvous_url, resolve_client_wire_codec,
    resolve_master_addr, resolve_master_target, set_cli_master_key_flag,
    set_client_p2p_minimal_preset_for_testing, set_default_client_local_v3_fallback,
    set_default_client_v3_auth, with_client_local_v3_fallback, with_client_prefer_local_v3,
    with_client_relay_url, with_client_v3_auth, AUTH_EXIT_CODE, AUTH_TIMEOUT, CONNECT_TIMEOUT,
    DEFAULT_DASHBOARD_PORT, DEFAULT_MASTER_ADDR, DEFAULT_MASTER_PORT, DISCOVERY_TIMEOUT,
    MASTER_KEY_ENV,
};

/// Opens an unauthenticated raw TCP or P2P `STREAM_CLIENT` stream to `addr`.
pub async fn open_raw_master_stream(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
) -> GridResult<(String, GridStream, bool)> {
    rusty_grid_control::connect::open_raw_master_stream_with_options(
        addr,
        secret,
        relay_url,
        cfg!(test),
    )
    .await
}

fn cli_persist_handover(ev: &rusty_grid_control::handover::ClientHandoverEvent) {
    let source = crate::handover_follow::active_client_master_addr_source();
    crate::handover_follow::persist_or_announce_moved_master(
        &source,
        &ev.old_master_addr,
        &ev.new_master_addr,
        ev.epoch,
    );
}

/// Like [`connect_master`], but with an explicit optional `relay_url` (`https://...`) for P2P
/// client connections. Follows authenticated master handover redirects per design 0127 D6 and
/// persists or announces the new address according to [`crate::handover_follow::MasterAddrSource`].
pub async fn connect_master_with_relay(
    addr: &str,
    secret: Option<&ClusterSecret>,
    relay_url: Option<&str>,
) -> GridResult<MessageTransport<GridStream>> {
    rusty_grid_control::connect::connect_master_with_options(
        addr,
        secret,
        rusty_grid_control::connect::ConnectOptions {
            relay_url,
            p2p_minimal_default: cfg!(test),
            on_handover: Some(&cli_persist_handover),
        },
    )
    .await
    .map(|(transport, _, _)| transport)
}

/// Connects to the Master at `addr` using active task-local/env relay URL and credentials.
pub async fn connect_master(
    addr: &str,
    secret: Option<&ClusterSecret>,
) -> GridResult<MessageTransport<GridStream>> {
    let relay_url = active_client_relay_url();
    connect_master_with_relay(addr, secret, relay_url.as_deref()).await
}

fn is_non_secret_auth_failure(detail: &str) -> bool {
    detail.contains("no longer a member")
        || detail.contains("no longer enrolled")
        || detail.contains("wrong pinned key")
        || detail.contains("admits enrolled machines only")
        || detail.contains("does not speak OXS-AUTH v3")
        || detail.contains("enrollment handshake")
        || detail.contains("member does not have")
}

/// One-line, actionable text for an authentication error from `master_addr`, or `None` for any
/// other error.
pub fn describe_auth_error(master_addr: &str, err: &GridError) -> Option<String> {
    match err {
        GridError::AuthRequired(detail) => Some(format!(
            "Authentication required: {detail} (Master: {master_addr}; you can also pass --secret-file PATH)"
        )),
        GridError::AuthFailed(detail) if is_non_secret_auth_failure(detail) => {
            Some(format!("Authentication failed: {detail} (Master: {master_addr})"))
        }
        GridError::AuthFailed(detail) => Some(format!(
            "Authentication failed: {detail} (Master: {master_addr}). Master and client must use the same cluster secret: --secret-file PATH, OXIDESWARM_SECRET, or ~/.oxideswarm/cluster.secret"
        )),
        _ => None,
    }
}

/// Prints `err` for the user and returns the process exit code: [`AUTH_EXIT_CODE`] for
/// authentication errors (with the actionable text of [`describe_auth_error`]), 1 otherwise.
///
/// `what` is the prefix for errors that carry no message of their own ("Failed to send task to
/// Master"). When the client had no secret and the connection simply dies, the Master may well be
/// rejecting an unauthenticated peer, so a hint is added.
pub fn report_master_failure(
    master_addr: &str,
    had_secret: bool,
    what: &str,
    err: &GridError,
) -> ExitCode {
    if let Some(text) = describe_auth_error(master_addr, err) {
        eprintln!("{text}");
        return ExitCode::from(AUTH_EXIT_CODE);
    }
    match err {
        GridError::ConnectionFailed(message) => eprintln!("{message}"),
        GridError::ConnectionClosed | GridError::Io(_) if !had_secret => {
            eprintln!(
                "{what}: {err}\nHint: if the Master at {master_addr} requires a cluster secret, pass --secret-file PATH or set OXIDESWARM_SECRET (or copy ~/.oxideswarm/cluster.secret from the Master machine); if the Master is running an older or newer build, upgrade both Master and CLI to protocol version {}",
                rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
            );
        }
        GridError::ConnectionClosed | GridError::Io(_) => {
            eprintln!(
                "{what}: {err}\nHint: if the Master at {master_addr} is running an older or newer build, upgrade both Master and CLI to protocol version {}",
                rusty_grid_core::protocol::PROTOCOL_VERSION_CURRENT
            );
        }
        other => eprintln!("{what}: {other}"),
    }
    ExitCode::FAILURE
}

/// Parses a `--file <LOCAL[:SANDBOX]>` specification, handling Windows drive letters (e.g., `C:\...`).
pub fn parse_file_spec(spec: &str) -> Result<(PathBuf, String), String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("Staged file specification cannot be empty".to_string());
    }

    // Determine split point, respecting Windows drive letter at index 1 (e.g. "C:\...")
    let split_pos = if let Some(first_colon) = spec.find(':') {
        let is_drive = first_colon == 1 && spec.as_bytes()[0].is_ascii_alphabetic();
        if is_drive {
            // Search for separator colon after drive prefix
            spec[2..].find(':').map(|idx| idx + 2)
        } else {
            Some(first_colon)
        }
    } else {
        None
    };

    let (local_str, sandbox_str) = match split_pos {
        Some(pos) => {
            let local = spec[..pos].trim();
            let sandbox = spec[pos + 1..].trim();
            if local.is_empty() {
                return Err(format!("--file '{spec}': local path cannot be empty"));
            }
            if sandbox.is_empty() {
                return Err(format!(
                    "--file '{spec}': sandbox destination path cannot be empty"
                ));
            }
            (local, Some(sandbox))
        }
        None => (spec, None),
    };

    let local_path = PathBuf::from(local_str);
    let sandbox_path = match sandbox_str {
        Some(s) => validate_relative_sandbox_path(s)?,
        None => {
            // Default sandbox path: if local path is already a safe relative path, preserve it;
            // otherwise (absolute path or starts with ..), default to filename.
            let path_str = local_path
                .to_str()
                .ok_or_else(|| format!("--file '{spec}': path contains non-UTF8 characters"))?;
            match validate_relative_sandbox_path(path_str) {
                Ok(norm) => norm,
                Err(_) => {
                    let file_name =
                        local_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .ok_or_else(|| {
                                format!(
                                    "--file '{spec}': cannot determine file name for sandbox path"
                                )
                            })?;
                    validate_relative_sandbox_path(file_name)?
                }
            }
        }
    };

    Ok((local_path, sandbox_path))
}

/// Pre-flight validation and reading of staged files on the client side before submission.
pub fn prepare_staged_files(specs: &[String]) -> Result<Vec<StagedFile>, String> {
    let mut staged_files = Vec::with_capacity(specs.len());
    let mut seen_paths = std::collections::HashSet::new();
    let mut total_bytes: u64 = 0;

    for spec in specs {
        let (local_path, sandbox_rel_path) = parse_file_spec(spec)?;
        if !seen_paths.insert(sandbox_rel_path.clone()) {
            return Err(format!(
                "Duplicate sandbox path detected: '{sandbox_rel_path}' is mapped multiple times"
            ));
        }

        let meta = std::fs::metadata(&local_path)
            .map_err(|e| format!("--file {}: cannot read metadata: {e}", local_path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "--file {}: target is not a regular file",
                local_path.display()
            ));
        }
        let size = meta.len();
        if size > MAX_STAGED_FILE_BYTES as u64 {
            return Err(format!(
                "--file {}: file size ({size} bytes) exceeds maximum limit of {} MiB",
                local_path.display(),
                MAX_STAGED_FILE_BYTES / (1024 * 1024)
            ));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_AGGREGATE_STAGED_BYTES as u64 {
            return Err(format!(
                "Aggregate staged files size ({total_bytes} bytes) exceeds maximum limit of {} MiB",
                MAX_AGGREGATE_STAGED_BYTES / (1024 * 1024)
            ));
        }

        let content = std::fs::read(&local_path)
            .map_err(|e| format!("--file {}: failed to read file: {e}", local_path.display()))?;

        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;

        let staged = StagedFile::new(sandbox_rel_path, content, executable);
        staged_files.push(staged);
    }

    Ok(staged_files)
}

/// Validates declared expected output paths against path traversal and DOS device attacks.
pub fn validate_output_paths(paths: &[String]) -> Result<Vec<String>, String> {
    let mut validated = Vec::with_capacity(paths.len());
    for p in paths {
        let clean = validate_relative_sandbox_path(p)
            .map_err(|e| format!("--output '{p}': illegal output path: {e}"))?;
        validated.push(clean);
    }
    Ok(validated)
}

/// Writes harvested output artifacts to the specified client-side destination directory,
/// verifying SHA-256 checksums and preventing directory traversal escapes. Every path and every
/// checksum of the batch is checked before the first write.
pub fn save_output_artifacts(
    artifacts: &[OutputArtifact],
    output_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut clean_rels = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let clean_rel = validate_relative_sandbox_path(&artifact.path)
            .map_err(|e| format!("Invalid artifact path '{}': {e}", artifact.path))?;
        if !artifact.verify_checksum() {
            return Err(format!(
                "Artifact checksum verification failed for '{}'",
                artifact.path
            ));
        }
        clean_rels.push(clean_rel);
    }

    if let Ok(meta) = std::fs::metadata(output_dir) {
        if !meta.is_dir() {
            return Err(format!(
                "Failed to create output directory {}: exists and is not a directory",
                output_dir.display()
            ));
        }
    }
    std::fs::create_dir_all(output_dir).map_err(|e| {
        format!(
            "Failed to create output directory {}: {e}",
            output_dir.display()
        )
    })?;

    let mut written_paths = Vec::with_capacity(artifacts.len());

    for (artifact, clean_rel) in artifacts.iter().zip(&clean_rels) {
        let target_path = crate::blobs::prepare_destination(output_dir, clean_rel)?;

        let name = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact");
        let tmp = target_path.with_file_name(format!(".{name}.{}.part", uuid::Uuid::new_v4()));
        if let Err(e) = std::fs::write(&tmp, artifact.data.as_bytes()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "Failed to write artifact {}: {e}",
                target_path.display()
            ));
        }
        if let Err(e) = std::fs::rename(&tmp, &target_path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "Failed to finalize artifact {}: {e}",
                target_path.display()
            ));
        }

        written_paths.push(target_path);
    }

    Ok(written_paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::cluster_auth::server_handshake;
    use rusty_grid_core::protocol::{ClientMessage, ClientResponse, EndpointRole};
    use tokio::net::TcpListener;

    fn secret(seed: u8) -> ClusterSecret {
        ClusterSecret::from_bytes(&[seed; 32]).unwrap()
    }

    #[test]
    fn test_defaults_use_the_grid_port_not_the_dashboard_port() {
        assert_eq!(DEFAULT_MASTER_ADDR, "127.0.0.1:8088");
        assert_eq!(DEFAULT_MASTER_PORT, 8088);
        assert_ne!(DEFAULT_MASTER_PORT, DEFAULT_DASHBOARD_PORT);
        assert!(DEFAULT_MASTER_ADDR.ends_with(&DEFAULT_MASTER_PORT.to_string()));
    }

    #[test]
    fn test_normalize_master_addr_appends_the_default_port_to_bare_hosts() {
        for (input, expected) in [
            ("192.168.1.5", "192.168.1.5:8088"),
            ("  192.168.1.5  ", "192.168.1.5:8088"),
            ("mac-studio.local", "mac-studio.local:8088"),
            ("localhost", "localhost:8088"),
            ("::1", "[::1]:8088"),
            ("[::1]", "[::1]:8088"),
            // Already complete: untouched.
            ("192.168.1.5:9000", "192.168.1.5:9000"),
            ("mac-studio.local:9000", "mac-studio.local:9000"),
            ("[::1]:9000", "[::1]:9000"),
            // Discovery keywords and empty stay as they are.
            ("auto", "auto"),
            ("AUTO", "AUTO"),
            ("auto:8090", "auto:8090"),
            ("", ""),
        ] {
            assert_eq!(normalize_master_addr(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn test_only_a_master_on_this_machine_may_be_reached_without_a_secret() {
        // This machine: loopback IPs and localhost names, with or without a port.
        for local in [
            "127.0.0.1",
            "127.0.0.1:8088",
            "127.5.5.5:9000",
            "[::1]:8088",
            "::1",
            "localhost",
            "LOCALHOST:8088",
            "localhost.:8088",
            "dev.localhost:8088",
        ] {
            assert!(!master_requires_secret(local, false), "{local:?}");
        }
        // Everything else needs one: LAN/WAN hosts, names, discovery, unspecified, empty.
        for remote in [
            "192.168.1.5",
            "192.168.1.5:8088",
            "10.0.0.7:1",
            "[fd00::5]:8088",
            "mac-studio.local:8088",
            "example.com",
            "localhost.example.com:8088", // not a localhost name
            "notlocalhost:8088",
            "0.0.0.0:8088", // not a loopback address
            "auto",
            "AUTO",
            "auto:8090",
            "",
            "  ",
        ] {
            assert!(master_requires_secret(remote, false), "{remote:?}");
        }
        // A P2P ticket always needs one, even next to a loopback --master.
        assert!(master_requires_secret("127.0.0.1:8088", true));
        assert!(master_requires_secret(DEFAULT_MASTER_ADDR, true));
    }

    #[tokio::test]
    async fn test_resolve_master_addr_passes_plain_addresses_through_without_discovery() {
        assert_eq!(
            resolve_master_addr("10.0.0.7", None).await.unwrap(),
            "10.0.0.7:8088"
        );
        assert_eq!(
            resolve_master_addr("10.0.0.7:1234", Some(&secret(1)))
                .await
                .unwrap(),
            "10.0.0.7:1234"
        );
    }

    #[test]
    fn test_describe_auth_error_is_actionable_and_only_for_auth_errors() {
        let required =
            GridError::AuthRequired(rusty_grid_core::cluster_auth::AUTH_REQUIRED_HINT.to_string());
        let text = describe_auth_error("10.0.0.7:8088", &required).unwrap();
        assert!(text.starts_with("Authentication required"), "{text}");
        assert!(text.contains("OXIDESWARM_SECRET"), "{text}");
        assert!(text.contains("--secret-file"), "{text}");
        assert!(text.contains("10.0.0.7:8088"), "{text}");

        let failed = GridError::AuthFailed("the master rejected the cluster secret".into());
        let text = describe_auth_error("10.0.0.7:8088", &failed).unwrap();
        assert!(text.starts_with("Authentication failed"), "{text}");
        assert!(text.contains("same cluster secret"), "{text}");

        // BUG-181: revoked v3 member and `--auth members` refusals must not blame cluster.secret.
        let revoked = GridError::AuthFailed(
            "this device is no longer a member of this cluster (its key was revoked or is not enrolled); ask an admin for a fresh invite and run `oxideswarm join`".into(),
        );
        let revoked_text = describe_auth_error("10.0.0.7:8088", &revoked).unwrap();
        assert!(
            revoked_text.contains("no longer a member"),
            "{revoked_text}"
        );
        assert!(
            !revoked_text.to_ascii_lowercase().contains("cluster secret"),
            "{revoked_text}"
        );
        let members_only = GridError::AuthFailed(
            "the master rejected authentication: this master admits enrolled machines only; join with an invite".into(),
        );
        let members_text = describe_auth_error("10.0.0.7:8088", &members_only).unwrap();
        assert!(
            members_text.contains("admits enrolled machines only"),
            "{members_text}"
        );
        assert!(
            !members_text.to_ascii_lowercase().contains("cluster secret"),
            "{members_text}"
        );

        assert!(describe_auth_error("x", &GridError::ConnectionClosed).is_none());
    }

    #[tokio::test]
    async fn bug181_connect_master_revoked_v3_under_auth_members_reports_membership_not_secret() {
        use rusty_grid_core::noise_auth::NodeKeypair;
        use rusty_grid_master::server::{AuthMode, MasterServer, MemberStore, ServerConfig};

        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let master_kp = NodeKeypair::generate().unwrap();
        let revoked_kp = NodeKeypair::generate().unwrap();
        let master_pub = *master_kp.public_key();

        let mut cfg = ServerConfig::default()
            .with_auth_mode(AuthMode::Members)
            .with_ephemeral_key(true)
            .with_master_noise_key(master_kp)
            .with_members(MemberStore::new());
        cfg.bind_addr = "127.0.0.1:0".parse().unwrap();
        cfg.enable_p2p = false;
        cfg.enable_discovery = false;
        cfg.enable_web_ui = false;
        let master = MasterServer::spawn(cfg).await.unwrap();
        let addr = master.server_addr().to_string();

        let err = with_client_v3_auth(Some((revoked_kp, master_pub)), async {
            connect_master(&addr, None).await
        })
        .await
        .err()
        .expect("revoked v3 member must be refused under --auth members");

        let rendered = describe_auth_error(&addr, &err).expect("must format as auth error");
        assert!(
            rendered.contains("no longer a member"),
            "expected revoked-member text, got: {rendered}"
        );
        assert!(
            !rendered.to_ascii_lowercase().contains("cluster secret"),
            "must not blame cluster secret under --auth members, got: {rendered}"
        );
        let _ = master.shutdown();
    }

    #[tokio::test]
    async fn test_connect_master_reports_unreachable_master() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        // Port 1 is never listening.
        let err = connect_master("127.0.0.1:1", None)
            .await
            .err()
            .expect("nothing listens on port 1");
        match err {
            GridError::ConnectionFailed(msg) => {
                assert!(
                    msg.starts_with("Failed to connect to Master at 127.0.0.1:1"),
                    "{msg}"
                );
            }
            other => panic!("expected ConnectionFailed, got {other:?}"),
        }
    }

    /// A master that authenticates with `secret`, then answers `Hello` and `ClusterStatus` requests.
    async fn serve_one_client(secret: ClusterSecret) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let secret = secret.clone();
                tokio::spawn(async move {
                    let mut t = MessageTransport::new(stream);
                    let session_key = match server_handshake(&mut t, &secret).await {
                        Ok(k) => k,
                        Err(_) => return,
                    };
                    t.enable_encryption(&session_key, EndpointRole::Server);
                    while let Ok(Some(msg)) = t.recv_msg::<ClientMessage>().await {
                        let reply = match msg {
                            ClientMessage::Hello => ClientResponse::Hello {
                                min_compatible_version:
                                    rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE,
                            },
                            ClientMessage::ClusterStatus => ClientResponse::ClusterStatus {
                                total_tasks: 0,
                                pending_tasks: 0,
                                running_tasks: 0,
                                completed_tasks: 0,
                                failed_tasks: 0,
                                cancelled_tasks: 0,
                                active_bytes: 0,
                                max_active_bytes: 0,
                                store_error: None,
                                workers: vec![],
                            },
                            _ => break,
                        };
                        let _ = t.send_msg(&reply).await;
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn test_connect_master_authenticates_with_the_shared_secret() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let addr = serve_one_client(secret(2)).await;
        let mut transport = connect_master(&addr.to_string(), Some(&secret(2)))
            .await
            .expect("matching secret must connect");
        transport
            .send_msg(&ClientMessage::ClusterStatus)
            .await
            .unwrap();
        let reply = transport.recv_msg::<ClientResponse>().await.unwrap();
        assert!(matches!(reply, Some(ClientResponse::ClusterStatus { .. })));
    }

    #[tokio::test]
    async fn test_connect_master_rejects_a_master_with_another_secret() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let addr = serve_one_client(secret(3)).await;
        let err = connect_master(&addr.to_string(), Some(&secret(4)))
            .await
            .err()
            .expect("a master holding another secret must be refused");
        assert!(matches!(err, GridError::AuthFailed(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn test_connect_master_without_secret_learns_about_auth_on_first_reply() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let addr = serve_one_client(secret(5)).await;
        let err = connect_master(&addr.to_string(), None)
            .await
            .err()
            .expect("an unauthenticated probe must be rejected by a secret-requiring master");
        assert!(matches!(err, GridError::AuthRequired(_)), "got {err:?}");
    }

    #[test]
    fn test_is_p2p_ticket_and_config_target_master() {
        let json_ticket = r#"{"id":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","addrs":[{"Ip":"127.0.0.1:11223"}]}"#;
        let bech32_ticket = "node1qpzry9x8gf2tvdw0s3jn54khce6mua7lqpzry9x8gf2tvdw0s3jn54khce6mua7l";
        assert!(is_p2p_ticket(json_ticket));
        assert!(is_p2p_ticket(bech32_ticket));
        assert!(!is_p2p_ticket("127.0.0.1:8088"));
        assert!(!is_p2p_ticket("node1:8088"));
        assert!(!is_p2p_ticket("node1.local"));
        assert!(!is_p2p_ticket("auto"));

        // Even when a P2P ticket lists only 127.0.0.1, `master_requires_secret` must treat it as a
        // ticket (`via_p2p_ticket`) and require a cluster secret.
        assert!(master_requires_secret(json_ticket, false));
        assert!(master_requires_secret(bech32_ticket, false));
        assert_eq!(normalize_master_addr(json_ticket), json_ticket);
        assert_eq!(normalize_master_addr(bech32_ticket), bech32_ticket);

        let submit_with_ticket = crate::config::SubmitFileConfig {
            master: None,
            p2p_ticket: Some(json_ticket.to_string()),
            relay_url: None,
            timeout_secs: None,
            secret_file: None,
            secret: None,
            master_key: None,
            insecure: None,
        };
        assert_eq!(
            submit_with_ticket.target_master().as_deref(),
            Some(json_ticket)
        );
        let submit_with_both = crate::config::SubmitFileConfig {
            master: Some("10.0.0.1:8088".to_string()),
            ..submit_with_ticket.clone()
        };
        assert_eq!(
            submit_with_both.target_master().as_deref(),
            Some(json_ticket)
        );
        let submit_with_master_only = crate::config::SubmitFileConfig {
            master: Some("10.0.0.1:8088".to_string()),
            p2p_ticket: None,
            ..submit_with_ticket
        };
        assert_eq!(
            submit_with_master_only.target_master().as_deref(),
            Some("10.0.0.1:8088")
        );
    }

    #[tokio::test]
    async fn test_connect_master_refuses_invalid_relay_url_and_minimal_conflict_before_network() {
        let _env_guard = crate::test_env_lock::lock_async().await;
        for bad_url in [
            "http://relay.example.com",
            "https://alice:secret@relay.example.com",
            "not-a-valid-url",
        ] {
            let err = connect_master_with_relay("127.0.0.1:1", None, Some(bad_url))
                .await
                .err()
                .expect("invalid relay URL must fail")
                .to_string();
            assert!(
                err.contains("Invalid relay URL"),
                "expected invalid relay URL error for '{bad_url}', got: {err}"
            );
            assert!(!err.contains("secret"), "must not echo password: {err}");
        }

        // Scoped task-local relay URL is also validated before any network activity.
        let scoped_err = with_client_relay_url(
            Some("http://relay.example.com".to_string()),
            connect_master("127.0.0.1:1", None),
        )
        .await
        .err()
        .expect("scoped http relay URL must fail")
        .to_string();
        assert!(scoped_err.contains("https"), "got: {scoped_err}");

        // Combining minimal preset with a custom relay URL is refused before network activity.
        set_client_p2p_minimal_preset_for_testing(true);
        let conflict_res =
            connect_master_with_relay("127.0.0.1:1", None, Some("https://relay.example.com")).await;
        set_client_p2p_minimal_preset_for_testing(false);
        let conflict_err = conflict_res
            .err()
            .expect("minimal + custom relay URL must fail")
            .to_string();
        assert!(
            conflict_err.contains("minimal") && conflict_err.contains("relay"),
            "got: {conflict_err}"
        );
    }

    #[test]
    fn a_bad_later_artifact_leaves_nothing_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let good = OutputArtifact::new("good.txt", b"valid".to_vec());
        let mut tampered = OutputArtifact::new("bad.txt", b"tampered".to_vec());
        tampered.sha256[0] ^= 0xff;
        let escaping = OutputArtifact::new("../escape.txt", b"x".to_vec());

        let err = save_output_artifacts(&[good.clone(), tampered], &out).unwrap_err();
        assert!(err.contains("checksum"), "{err}");
        assert!(!out.exists());

        let err = save_output_artifacts(&[good, escaping], &out).unwrap_err();
        assert!(err.contains("Invalid artifact path"), "{err}");
        assert!(!out.exists());
    }
}
