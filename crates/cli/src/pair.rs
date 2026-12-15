//! LAN short-code pairing (`JOIN-2`, design record `docs/design/0052-short-code-pairing.md`).
//!
//! Runs a password-authenticated key exchange (SPAKE2 over Ed25519) between a one-shot
//! `oxideswarm invite --code` process on an already-enrolled admin machine and
//! `oxideswarm join --code` on the joining machine. Once both sides prove knowledge of the same
//! two words, the inviter sends an encrypted single-use approval-required [`InviteToken`] and
//! monitors `ListPendingEnrollments` to approve the enrollment interactively.

use std::collections::HashSet;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::time::Duration;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::hmac;
use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::discovery::get_subnet_broadcast_ip;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::noise_auth::{PendingEnrollmentInfo, PublicKey, RedactedString};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse};
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::Instant;
use zeroize::{Zeroize, Zeroizing};

use crate::config::{ConfigFile, SecretSection};
use crate::connect::{
    active_client_v3_auth, connect_master, normalize_master_addr, report_master_failure,
    DEFAULT_MASTER_PORT,
};
use crate::join::{parse_yes_no_confirmation, run_join_invite_with_pair, JoinArgs};
use crate::members_cmd::{
    cfg_client_insecure, finalize_invite_targets, format_roles, parse_duration_secs,
    parse_roles_csv, resolve_admin_connect_addr, resolve_local_invite_targets,
    sanitize_terminal_text, InviteArgs, InviteToken,
};
use crate::secret_cmd::{client_secret, peer_insecure, SecretOpts};
use crate::wordlist::PairCode;

/// Dedicated UDP port on which `invite --code` answers short-code discovery queries (`design 0052` D2).
pub const PAIR_UDP_PORT: u16 = 8087;
/// Current short-code pairing wire protocol version (`v` field).
pub const PAIR_PROTOCOL_VERSION: u8 = 1;
/// Hard limit per framed TCP message during short-code pairing (`design 0052` D4).
pub const MAX_PAIR_MESSAGE_BYTES: usize = 4096;
/// Maximum time allowed for each network read/write step (`design 0052` D3).
pub const PAIR_STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum time `join --code` waits for a matching UDP reply (`design 0052` D2).
pub const PAIR_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum lifetime of one `invite --code` session (`design 0052` D4).
pub const PAIR_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

/// Exact burn message required by `docs/design/0052-short-code-pairing.md` D3.
pub const PAIR_BURN_MESSAGE: &str =
    "the code was used by someone who did not know it; nothing was shared; make a new code";

/// Internal test override: bind host for pairing TCP/UDP listeners (e.g. `127.0.0.1` in tests).
const ENV_PAIR_BIND_HOST: &str = "RUSTY_GRID_PAIR_BIND_HOST";
/// Internal test override: UDP port for short-code discovery (`0` = ephemeral on inviter).
const ENV_PAIR_UDP_PORT: &str = "RUSTY_GRID_PAIR_UDP_PORT";

const SPAKE2_IDENTITY_JOINER: &[u8] = b"oxs-pair-joiner";
const SPAKE2_IDENTITY_INVITER: &[u8] = b"oxs-pair-inviter";
const CONFIRM_LABEL_JOINER: &[u8] = b"oxs-pair-confirm-joiner";
const CONFIRM_LABEL_INVITER: &[u8] = b"oxs-pair-confirm-inviter";
const HKDF_SALT: &[u8] = b"oxs-pair-v1-aead-salt";
const HKDF_INFO_I2J: &[u8] = b"oxs-pair-v1-key-i2j";
const HKDF_INFO_J2I: &[u8] = b"oxs-pair-v1-key-j2i";
const AAD_INVITE_V1: &[u8] = b"oxs-pair-v1-invite";
const AAD_PENDING_V1: &[u8] = b"oxs-pair-v1-pending";

const DISCOVERY_KIND_QUERY: &str = "oxs-pair-query";
const DISCOVERY_KIND_REPLY: &str = "oxs-pair";
const DISCOVERY_QUERY_INTERVAL: Duration = Duration::from_secs(1);
const PENDING_NOTICE_TIMEOUT: Duration = Duration::from_secs(30);
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(100);
const PENDING_POLL_TIMEOUT: Duration = Duration::from_secs(3);

/// Pending enrollment details sent back over the SPAKE2-authenticated channel from joiner to inviter
/// (`docs/design/0052-short-code-pairing.md` D3 step 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairPendingNotice {
    pub pending_id: String,
    pub pairing_code: String,
    pub master_fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PairDiscoveryQuery {
    kind: String,
    v: u8,
    nameplate: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PairDiscoveryReply {
    kind: String,
    v: u8,
    nameplate: u16,
    port: u16,
}

struct KeyLen32;

impl KeyType for KeyLen32 {
    fn len(&self) -> usize {
        32
    }
}

struct PairSessionKeys {
    hmac_key: hmac::Key,
    k_i2j: [u8; 32],
    k_j2i: [u8; 32],
}

impl Drop for PairSessionKeys {
    fn drop(&mut self) {
        self.k_i2j.zeroize();
        self.k_j2i.zeroize();
    }
}

#[derive(Debug)]
enum FrameIoError {
    Closed,
    Timeout,
    Oversized(usize),
    Malformed(&'static str),
    Io(std::io::Error),
}

impl std::fmt::Display for FrameIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("peer closed pairing connection"),
            Self::Timeout => f.write_str("pairing step timed out"),
            Self::Oversized(len) => write!(
                f,
                "pairing frame size {len} exceeds maximum {MAX_PAIR_MESSAGE_BYTES} bytes"
            ),
            Self::Malformed(why) => write!(f, "malformed pairing frame: {why}"),
            Self::Io(e) => write!(f, "pairing I/O error: {e}"),
        }
    }
}

#[derive(Debug)]
enum InviterExchangeOutcome {
    /// Pre-`msg_i` peer stalled, closed early, or sent invalid SPAKE2 data; session did NOT burn.
    StallOrMalformed(String),
    /// Peer triggered `msg_i` and failed to confirm; invite MUST be revoked/burned immediately.
    Burned,
    /// Mutual confirmation succeeded; invite delivered and `PairPendingNotice` received.
    Paired(PairPendingNotice),
}

/// Normalizes IPv4-mapped IPv6 addresses (`::ffff:192.168.1.5`) back to `IpAddr::V4`.
fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

fn pair_bind_ip() -> Result<IpAddr, String> {
    match std::env::var(ENV_PAIR_BIND_HOST) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
            } else {
                trimmed
                    .parse::<IpAddr>()
                    .map_err(|e| format!("{ENV_PAIR_BIND_HOST} '{trimmed}' is invalid: {e}"))
            }
        }
        Err(_) => Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
    }
}

fn pair_udp_port() -> Result<u16, String> {
    match std::env::var(ENV_PAIR_UDP_PORT) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(PAIR_UDP_PORT)
            } else {
                trimmed
                    .parse::<u16>()
                    .map_err(|e| format!("{ENV_PAIR_UDP_PORT} '{trimmed}' is invalid: {e}"))
            }
        }
        Err(_) => Ok(PAIR_UDP_PORT),
    }
}

fn parse_pair_host(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err("--pair-host must be HOST:PORT (for example 192.168.1.5:51234)".into());
    }
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        if sa.port() == 0 {
            return Err("--pair-host port must be non-zero".into());
        }
        return Ok(sa.to_string());
    }
    let Some((host, port_str)) = trimmed.rsplit_once(':') else {
        return Err("--pair-host must include :PORT (for example 192.168.1.5:51234)".into());
    };
    if host.is_empty() || host.contains(':') {
        return Err(
            "--pair-host must be HOST:PORT (wrap IPv6 addresses in brackets: [::1]:PORT)".into(),
        );
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| "--pair-host port must be a valid TCP port (1..=65535)".to_string())?;
    if port == 0 {
        return Err("--pair-host port must be non-zero".into());
    }
    Ok(format!("{host}:{port}"))
}

fn aead_nonce(seq: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..12].copy_from_slice(&seq.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

fn derive_session_keys(key_k: &[u8]) -> GridResult<PairSessionKeys> {
    let prk = Salt::new(HKDF_SHA256, HKDF_SALT).extract(key_k);
    let mut k_i2j = [0u8; 32];
    let mut k_j2i = [0u8; 32];

    let okm_i2j = prk
        .expand(&[HKDF_INFO_I2J], KeyLen32)
        .map_err(|_| GridError::Config("HKDF expand failed for pairing i2j key".into()))?;
    okm_i2j
        .fill(&mut k_i2j)
        .map_err(|_| GridError::Config("HKDF fill failed for pairing i2j key".into()))?;

    let okm_j2i = prk
        .expand(&[HKDF_INFO_J2I], KeyLen32)
        .map_err(|_| GridError::Config("HKDF expand failed for pairing j2i key".into()))?;
    okm_j2i
        .fill(&mut k_j2i)
        .map_err(|_| GridError::Config("HKDF fill failed for pairing j2i key".into()))?;

    Ok(PairSessionKeys {
        hmac_key: hmac::Key::new(hmac::HMAC_SHA256, key_k),
        k_i2j,
        k_j2i,
    })
}

fn seal_aead(key_bytes: &[u8; 32], seq: u64, aad: &[u8], plaintext: &[u8]) -> GridResult<Vec<u8>> {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
        .map_err(|_| GridError::Config("failed to initialize ChaCha20-Poly1305 key".into()))?;
    let key = LessSafeKey::new(unbound);
    let mut buf = plaintext.to_vec();
    key.seal_in_place_append_tag(aead_nonce(seq), Aad::from(aad), &mut buf)
        .map_err(|_| GridError::Config("AEAD encryption failed during pairing".into()))?;
    if buf.len() > MAX_PAIR_MESSAGE_BYTES {
        return Err(GridError::Config(format!(
            "pairing message ({} bytes) exceeds 4096-byte limit",
            buf.len()
        )));
    }
    Ok(buf)
}

fn open_aead<'a>(
    key_bytes: &[u8; 32],
    seq: u64,
    aad: &[u8],
    ciphertext: &'a mut [u8],
) -> GridResult<&'a [u8]> {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
        .map_err(|_| GridError::Config("failed to initialize ChaCha20-Poly1305 key".into()))?;
    let key = LessSafeKey::new(unbound);
    key.open_in_place(aead_nonce(seq), Aad::from(aad), ciphertext)
        .map(|slice| &*slice)
        .map_err(|_| GridError::Config("AEAD authentication failed during pairing".into()))
}

async fn send_frame_with_timeout<S: AsyncWrite + Unpin>(
    stream: &mut S,
    data: &[u8],
    step_timeout: Duration,
) -> Result<(), FrameIoError> {
    if data.is_empty() {
        return Err(FrameIoError::Malformed("empty pairing frame"));
    }
    if data.len() > MAX_PAIR_MESSAGE_BYTES {
        return Err(FrameIoError::Oversized(data.len()));
    }
    let len_bytes = (data.len() as u32).to_be_bytes();
    tokio::time::timeout(step_timeout, async {
        stream.write_all(&len_bytes).await?;
        stream.write_all(data).await?;
        stream.flush().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| FrameIoError::Timeout)?
    .map_err(|e| match e.kind() {
        std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::UnexpectedEof => FrameIoError::Closed,
        _ => FrameIoError::Io(e),
    })
}

async fn recv_frame_with_timeout<S: AsyncRead + Unpin>(
    stream: &mut S,
    step_timeout: Duration,
) -> Result<Vec<u8>, FrameIoError> {
    tokio::time::timeout(step_timeout, async {
        let mut len_buf = [0u8; 4];
        if let Err(e) = stream.read_exact(&mut len_buf).await {
            return Err(classify_read_err(e));
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 {
            return Err(FrameIoError::Malformed("zero-length pairing frame"));
        }
        if len > MAX_PAIR_MESSAGE_BYTES {
            return Err(FrameIoError::Oversized(len));
        }
        let mut payload = vec![0u8; len];
        if let Err(e) = stream.read_exact(&mut payload).await {
            return Err(classify_read_err(e));
        }
        Ok(payload)
    })
    .await
    .map_err(|_| FrameIoError::Timeout)?
}

fn classify_read_err(err: std::io::Error) -> FrameIoError {
    match err.kind() {
        std::io::ErrorKind::UnexpectedEof
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted => FrameIoError::Closed,
        _ => FrameIoError::Io(err),
    }
}

fn resolve_master_port(
    local_master: Option<&str>,
    config_file: Option<&ConfigFile>,
    connect_addr: &str,
) -> u16 {
    let parse_port = |s: &str| {
        normalize_master_addr(s)
            .parse::<SocketAddr>()
            .ok()
            .map(|sa| sa.port())
            .filter(|&p| p != 0)
            .or_else(|| {
                s.rsplit_once(':')
                    .and_then(|(_, p)| p.parse::<u16>().ok())
                    .filter(|&p| p != 0)
            })
    };
    local_master
        .and_then(parse_port)
        .or_else(|| {
            config_file
                .and_then(|c| c.master.as_ref())
                .and_then(|m| m.listen.as_deref())
                .and_then(|l| l.parse::<SocketAddr>().ok())
                .map(|sa| sa.port())
                .filter(|&p| p != 0)
        })
        .or_else(|| parse_port(connect_addr))
        .unwrap_or(DEFAULT_MASTER_PORT)
}

/// Computes the reachable `(master, ticket)` targets to encode inside the `InviteToken` delivered
/// to the LAN joiner over the authenticated TCP pairing session.
fn resolve_pair_invite_targets(
    cli_master: Option<&str>,
    local_master: Option<String>,
    local_ticket: Option<String>,
    p2p_ticket: Option<String>,
    config_file: Option<&ConfigFile>,
    connect_addr: &str,
    tcp_local_ip: IpAddr,
) -> GridResult<(Option<String>, Option<String>)> {
    let tcp_local_ip = normalize_ip(tcp_local_ip);
    let port = resolve_master_port(local_master.as_deref(), config_file, connect_addr);

    let adjusted_master = match (cli_master, local_master) {
        // Explicit `--master <HOST:PORT>` from CLI: keep concrete LAN/DNS host verbatim,
        // substituting only `0.0.0.0`/`::` or loopback when the joiner arrived over a non-loopback NIC.
        (Some(_), Some(m)) => {
            if let Ok(sa) = m.parse::<SocketAddr>() {
                let ip = normalize_ip(sa.ip());
                if ip.is_unspecified() || (ip.is_loopback() && !tcp_local_ip.is_loopback()) {
                    Some(SocketAddr::new(tcp_local_ip, sa.port()).to_string())
                } else {
                    Some(m)
                }
            } else {
                Some(m)
            }
        }
        // Admin passed `--master <p2p-ticket>` -> keep `(None, ticket)`.
        (Some(_), None) => None,
        // No `--master` flag: prefer non-loopback configured host if set, otherwise use the NIC IP
        // of the pairing TCP socket itself paired with the master port.
        (None, Some(m)) => {
            let is_loopback_or_unspecified = if let Ok(sa) = m.parse::<SocketAddr>() {
                let ip = normalize_ip(sa.ip());
                ip.is_unspecified() || ip.is_loopback()
            } else {
                m.to_ascii_lowercase().starts_with("localhost:")
            };
            if is_loopback_or_unspecified {
                Some(SocketAddr::new(tcp_local_ip, port).to_string())
            } else {
                Some(m)
            }
        }
        (None, None) => {
            if tcp_local_ip.is_unspecified() {
                None
            } else {
                Some(SocketAddr::new(tcp_local_ip, port).to_string())
            }
        }
    };

    finalize_invite_targets(adjusted_master, local_ticket, p2p_ticket)
}

fn format_pairing_check(digits: &str) -> String {
    let clean: String = digits.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean.len() == 6 {
        format!("{} {}", &clean[..3], &clean[3..])
    } else {
        sanitize_terminal_text(digits)
    }
}

/// Core inviter-side SPAKE2 exchange + burn enforcement + encrypted `InviteToken` /
/// `PairPendingNotice` exchange over an already-accepted TCP connection.
#[allow(clippy::too_many_arguments)]
async fn run_inviter_session_on_stream<F, Fut>(
    stream: &mut TcpStream,
    code: &PairCode,
    step_timeout: Duration,
    pending_notice_timeout: Duration,
    build_invite_token: F,
) -> InviterExchangeOutcome
where
    F: FnOnce(IpAddr) -> Fut,
    Fut: std::future::Future<Output = GridResult<String>>,
{
    let local_ip = match stream.local_addr() {
        Ok(addr) => normalize_ip(addr.ip()),
        Err(e) => {
            return InviterExchangeOutcome::StallOrMalformed(format!(
                "cannot read local socket address: {e}"
            ))
        }
    };
    run_inviter_session_on_io(
        stream,
        local_ip,
        code,
        step_timeout,
        pending_notice_timeout,
        build_invite_token,
    )
    .await
}

async fn run_inviter_session_on_io<S, F, Fut>(
    stream: &mut S,
    local_ip: IpAddr,
    code: &PairCode,
    step_timeout: Duration,
    pending_notice_timeout: Duration,
    build_invite_token: F,
) -> InviterExchangeOutcome
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(IpAddr) -> Fut,
    Fut: std::future::Future<Output = GridResult<String>>,
{
    // Step 1 (pre-msg_i): read joiner's SPAKE2 message and verify group element BEFORE sending
    // `msg_i`. Stalls or malformed probes here do NOT burn the short code.
    let msg_j = match recv_frame_with_timeout(stream, step_timeout).await {
        Ok(bytes) => bytes,
        Err(e) => return InviterExchangeOutcome::StallOrMalformed(e.to_string()),
    };

    let pw = Password::new(code.spake2_password());
    let (state, msg_i) = Spake2::<Ed25519Group>::start_b(
        &pw,
        &Identity::new(SPAKE2_IDENTITY_JOINER),
        &Identity::new(SPAKE2_IDENTITY_INVITER),
    );
    let mut key_k = match state.finish(&msg_j) {
        Ok(k) => k,
        Err(e) => {
            return InviterExchangeOutcome::StallOrMalformed(format!(
                "invalid initial SPAKE2 probe: {e:?}"
            ))
        }
    };
    let keys_res = derive_session_keys(&key_k);
    key_k.zeroize();
    let keys = match keys_res {
        Ok(k) => k,
        Err(e) => return InviterExchangeOutcome::StallOrMalformed(e.to_string()),
    };

    // Step 2: send `msg_i`. From this point on, the burn rule is armed: any failure to obtain a
    // valid joiner confirmation MUST burn (revoke) the underlying invite and exit with failure.
    if send_frame_with_timeout(stream, &msg_i, step_timeout)
        .await
        .is_err()
    {
        return InviterExchangeOutcome::Burned;
    }

    let confirm_j = match recv_frame_with_timeout(stream, step_timeout).await {
        Ok(bytes) => bytes,
        Err(_) => return InviterExchangeOutcome::Burned,
    };

    if hmac::verify(&keys.hmac_key, CONFIRM_LABEL_JOINER, &confirm_j).is_err() {
        return InviterExchangeOutcome::Burned;
    }

    // Step 3: joiner proved knowledge of the password; send inviter confirmation and sealed invite.
    let confirm_i = hmac::sign(&keys.hmac_key, CONFIRM_LABEL_INVITER);
    if send_frame_with_timeout(stream, confirm_i.as_ref(), step_timeout)
        .await
        .is_err()
    {
        return InviterExchangeOutcome::Burned;
    }

    let invite_encoded = match build_invite_token(local_ip).await {
        Ok(s) => RedactedString(s),
        Err(_) => return InviterExchangeOutcome::Burned,
    };

    let Ok(sealed_invite) = seal_aead(&keys.k_i2j, 0, AAD_INVITE_V1, invite_encoded.0.as_bytes())
    else {
        return InviterExchangeOutcome::Burned;
    };
    drop(invite_encoded);

    if send_frame_with_timeout(stream, &sealed_invite, step_timeout)
        .await
        .is_err()
    {
        return InviterExchangeOutcome::Burned;
    }

    // Step 4: receive encrypted `PairPendingNotice` once the joiner submits `EnrollWithInvite`.
    let mut sealed_pending = match recv_frame_with_timeout(stream, pending_notice_timeout).await {
        Ok(bytes) => bytes,
        Err(_) => return InviterExchangeOutcome::Burned,
    };
    let parsed_notice = open_aead(&keys.k_j2i, 1, AAD_PENDING_V1, &mut sealed_pending)
        .ok()
        .and_then(|plain_pending| serde_json::from_slice::<PairPendingNotice>(plain_pending).ok());
    sealed_pending.zeroize();
    let Some(notice) = parsed_notice else {
        return InviterExchangeOutcome::Burned;
    };

    InviterExchangeOutcome::Paired(notice)
}

/// Core joiner-side SPAKE2 exchange over TCP. Returns `(invite_token_string, k_j2i, tcp_stream)`
/// so the caller can deliver the encrypted `PairPendingNotice` once `EnrollPending` returns.
async fn run_joiner_exchange_on_stream(
    stream: TcpStream,
    code: &PairCode,
    step_timeout: Duration,
) -> GridResult<(RedactedString, Zeroizing<[u8; 32]>, TcpStream)> {
    run_joiner_exchange_on_io(stream, code, step_timeout).await
}

async fn run_joiner_exchange_on_io<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    code: &PairCode,
    step_timeout: Duration,
) -> GridResult<(RedactedString, Zeroizing<[u8; 32]>, S)> {
    let pw = Password::new(code.spake2_password());
    let (state, msg_j) = Spake2::<Ed25519Group>::start_a(
        &pw,
        &Identity::new(SPAKE2_IDENTITY_JOINER),
        &Identity::new(SPAKE2_IDENTITY_INVITER),
    );

    send_frame_with_timeout(&mut stream, &msg_j, step_timeout)
        .await
        .map_err(|e| GridError::Config(format!("failed sending SPAKE2 handshake: {e}")))?;

    let msg_i = recv_frame_with_timeout(&mut stream, step_timeout)
        .await
        .map_err(|e| GridError::Config(format!("failed receiving inviter SPAKE2 reply: {e}")))?;

    let mut key_k = state
        .finish(&msg_i)
        .map_err(|e| GridError::Config(format!("SPAKE2 key agreement failed: {e:?}")))?;
    let keys_res = derive_session_keys(&key_k);
    key_k.zeroize();
    let keys = keys_res?;

    // Joiner confirms first (`design 0052` D3 step 2).
    let confirm_j = hmac::sign(&keys.hmac_key, CONFIRM_LABEL_JOINER);
    send_frame_with_timeout(&mut stream, confirm_j.as_ref(), step_timeout)
        .await
        .map_err(|e| GridError::Config(format!("failed sending pairing confirmation: {e}")))?;

    let confirm_i = recv_frame_with_timeout(&mut stream, step_timeout)
        .await
        .map_err(|e| match e {
            FrameIoError::Closed | FrameIoError::Timeout => GridError::Config(
                "pairing code rejected or closed by inviter (check that the two words match)"
                    .into(),
            ),
            other => GridError::Config(format!("failed receiving inviter confirmation: {other}")),
        })?;

    hmac::verify(&keys.hmac_key, CONFIRM_LABEL_INVITER, &confirm_i).map_err(|_| {
        GridError::Config(
            "pairing confirmation from inviter did not match (possible wrong code or tampered channel)"
                .into(),
        )
    })?;

    let mut sealed_invite = recv_frame_with_timeout(&mut stream, step_timeout)
        .await
        .map_err(|e| GridError::Config(format!("failed receiving encrypted invite: {e}")))?;

    let invite_res =
        open_aead(&keys.k_i2j, 0, AAD_INVITE_V1, &mut sealed_invite).and_then(|plain_invite| {
            std::str::from_utf8(plain_invite)
                .map(str::to_string)
                .map_err(|_| GridError::Config("decrypted invite is not valid UTF-8".into()))
        });
    sealed_invite.zeroize();
    let invite_text = invite_res?;

    Ok((
        RedactedString(invite_text),
        Zeroizing::new(keys.k_j2i),
        stream,
    ))
}

async fn discover_inviter_tcp_addr(
    code: &PairCode,
    pair_host: Option<&str>,
    udp_port: u16,
    bind_host: IpAddr,
    discovery_timeout: Duration,
) -> GridResult<String> {
    if let Some(explicit) = pair_host {
        return parse_pair_host(explicit).map_err(GridError::Config);
    }

    let loopback_only = bind_host.is_loopback();
    let client_bind = if loopback_only {
        SocketAddr::new(bind_host, 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let sock = UdpSocket::bind(client_bind).await.map_err(|e| {
        GridError::Config(format!(
            "cannot bind UDP discovery socket on {client_bind}: {e}"
        ))
    })?;
    if !loopback_only {
        let _ = sock.set_broadcast(true);
    }

    let targets = build_discovery_targets(bind_host, udp_port);
    discover_inviter_over_targets(code, &sock, &targets, udp_port, discovery_timeout).await
}

/// Returns `true` for per-datagram transient UDP receive errors that must be ignored while
/// waiting for another peer's reply — most notably Windows `WSAECONNRESET` (`10054`) delivered
/// when a broadcast/loopback probe hits an unbound port (ICMP Port Unreachable).
fn is_transient_udp_recv_err(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    ) || err.raw_os_error() == Some(10054)
}

async fn discover_inviter_over_targets(
    code: &PairCode,
    sock: &UdpSocket,
    targets: &[SocketAddr],
    udp_port: u16,
    discovery_timeout: Duration,
) -> GridResult<String> {
    if discovery_timeout.is_zero() {
        return Err(GridError::Config(format!(
            "no inviter answered for pairing code nameplate {} on UDP port {udp_port} within 0s (pass --pair-host HOST:PORT if broadcasts are blocked)",
            code.nameplate
        )));
    }
    let query = serde_json::to_vec(&PairDiscoveryQuery {
        kind: DISCOVERY_KIND_QUERY.to_string(),
        v: PAIR_PROTOCOL_VERSION,
        nameplate: code.nameplate,
    })
    .map_err(|e| GridError::Config(format!("cannot serialize discovery query: {e}")))?;

    let bounded_timeout = discovery_timeout.min(PAIR_TOTAL_TIMEOUT);
    let deadline = Instant::now()
        .checked_add(bounded_timeout)
        .unwrap_or_else(Instant::now);
    let mut recv_buf = [0u8; MAX_PAIR_MESSAGE_BYTES];

    loop {
        for target in targets {
            let _ = sock.send_to(&query, target).await;
        }

        let next_tick = Instant::now()
            .checked_add(DISCOVERY_QUERY_INTERVAL)
            .unwrap_or(deadline);
        let wait_until = next_tick.min(deadline);

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(GridError::Config(format!(
                    "no inviter answered for pairing code nameplate {} on UDP port {udp_port} within {}s (pass --pair-host HOST:PORT if broadcasts are blocked)",
                    code.nameplate,
                    bounded_timeout.as_secs()
                )));
            }
            if now >= wait_until {
                break;
            }
            let remaining = wait_until - now;
            match tokio::time::timeout(remaining, sock.recv_from(&mut recv_buf)).await {
                Ok(Ok((n, src))) => {
                    if let Some(reply) =
                        serde_json::from_slice::<PairDiscoveryReply>(&recv_buf[..n])
                            .ok()
                            .filter(|r| {
                                r.kind == DISCOVERY_KIND_REPLY
                                    && r.v == PAIR_PROTOCOL_VERSION
                                    && r.nameplate == code.nameplate
                                    && r.port != 0
                            })
                    {
                        let peer_ip = normalize_ip(src.ip());
                        return Ok(SocketAddr::new(peer_ip, reply.port).to_string());
                    }
                }
                Ok(Err(e)) if is_transient_udp_recv_err(&e) => continue,
                Ok(Err(_)) => {
                    tokio::time::sleep_until(wait_until).await;
                    break;
                }
                Err(_) => break,
            }
        }
    }
}

fn build_discovery_targets(bind_host: IpAddr, udp_port: u16) -> Vec<SocketAddr> {
    if bind_host.is_loopback() {
        return vec![SocketAddr::new(bind_host, udp_port)];
    }
    let candidates = [
        IpAddr::V4(Ipv4Addr::BROADCAST),
        get_subnet_broadcast_ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    ];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for ip in candidates {
        if seen.insert(ip) {
            out.push(SocketAddr::new(ip, udp_port));
        }
    }
    out
}

async fn handle_udp_discovery_packet(
    sock: &UdpSocket,
    packet: &[u8],
    peer: SocketAddr,
    nameplate: u16,
    tcp_port: u16,
) {
    let Ok(query) = serde_json::from_slice::<PairDiscoveryQuery>(packet) else {
        return;
    };
    if query.kind != DISCOVERY_KIND_QUERY
        || query.v != PAIR_PROTOCOL_VERSION
        || query.nameplate != nameplate
    {
        return;
    }
    if let Ok(reply) = serde_json::to_vec(&PairDiscoveryReply {
        kind: DISCOVERY_KIND_REPLY.to_string(),
        v: PAIR_PROTOCOL_VERSION,
        nameplate,
        port: tcp_port,
    }) {
        let _ = sock.send_to(&reply, peer).await;
    }
}

async fn revoke_invite_best_effort(
    connect_addr: &str,
    cluster_secret: Option<&ClusterSecret>,
    invite_id: &str,
) {
    let Ok(mut transport) = connect_master(connect_addr, cluster_secret).await else {
        return;
    };
    if transport
        .send_msg(&ClientMessage::RevokeInvite {
            invite_id: invite_id.to_string(),
        })
        .await
        .is_ok()
    {
        let _ = transport.recv_msg::<ClientResponse>().await;
    }
}

async fn find_pending_enrollment(
    connect_addr: &str,
    cluster_secret: Option<&ClusterSecret>,
    pending_id: &str,
    invite_id: &str,
    master_fp: &str,
) -> GridResult<PendingEnrollmentInfo> {
    let deadline = Instant::now() + PENDING_POLL_TIMEOUT;
    let mut transport = connect_master(connect_addr, cluster_secret).await?;

    loop {
        transport
            .send_msg(&ClientMessage::ListPendingEnrollments)
            .await?;
        match transport.recv_msg::<ClientResponse>().await? {
            Some(ClientResponse::PendingEnrollmentsList { pending }) => {
                if let Some(found) = pending.into_iter().find(|p| p.pending_id == pending_id) {
                    if found.invite_id != invite_id {
                        return Err(GridError::Config(format!(
                            "pending enrollment {pending_id} belongs to a different invite"
                        )));
                    }
                    if found.master_fingerprint != master_fp {
                        return Err(GridError::Config(
                            "pending enrollment master fingerprint mismatch".into(),
                        ));
                    }
                    return Ok(found);
                }
            }
            Some(ClientResponse::Error { message }) => {
                return Err(GridError::Config(message));
            }
            other => {
                return Err(GridError::Config(format!(
                    "unexpected response querying pending enrollments: {other:?}"
                )));
            }
        }

        if Instant::now() >= deadline {
            return Err(GridError::Config(format!(
                "pending enrollment {pending_id} did not appear on the master"
            )));
        }
        tokio::time::sleep(PENDING_POLL_INTERVAL).await;
    }
}

/// Runs `oxideswarm invite --code` (`JOIN-2`).
pub async fn run_invite_code(
    args: InviteArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let connect_addr = resolve_admin_connect_addr(args.master.clone(), config_file.as_ref());
    let insecure = peer_insecure(args.insecure, cfg_client_insecure(config_file.as_ref()));
    let cluster_secret = match client_secret(
        &secret_opts,
        config_file.as_ref(),
        SecretSection::Submit,
        &connect_addr,
        insecure,
    ) {
        Ok(secret) => secret,
        Err(code) => return code,
    };
    let had_credential =
        cluster_secret.is_some() || active_client_v3_auth().ok().flatten().is_some();

    let roles = match parse_roles_csv(&args.roles) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("--roles: {e}");
            return ExitCode::FAILURE;
        }
    };
    let requested_expires = match parse_duration_secs(&args.expires) {
        Ok(secs) => secs,
        Err(e) => {
            eprintln!("--expires: {e}");
            return ExitCode::FAILURE;
        }
    };
    let max_secs = PAIR_TOTAL_TIMEOUT.as_secs();
    let expires_in_secs = if requested_expires > max_secs {
        if args.expires.trim() != "24h" {
            eprintln!("Note: --expires capped to 10m ({max_secs}s) for --code pairing.");
        }
        max_secs
    } else {
        requested_expires
    };

    let (local_master, local_ticket) =
        match resolve_local_invite_targets(&args, config_file.as_ref()) {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };

    let bind_ip = match pair_bind_ip() {
        Ok(ip) => ip,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let udp_port = match pair_udp_port() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let udp_override_active = std::env::var(ENV_PAIR_UDP_PORT)
        .ok()
        .is_some_and(|v| !v.trim().is_empty());

    // Bind both pairing sockets before creating an invite on the master so port conflicts (e.g.
    // another active `invite --code` holding UDP 8087) never leave an orphaned invite behind.
    let udp_bind_addr = SocketAddr::new(bind_ip, udp_port);
    let udp_sock = match UdpSocket::bind(udp_bind_addr).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "Cannot bind pairing UDP listener on {udp_bind_addr}: {e}. Only one `invite --code` can listen on UDP port {PAIR_UDP_PORT} at a time."
            );
            return ExitCode::FAILURE;
        }
    };
    let actual_udp_addr = match udp_sock.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Cannot inspect pairing UDP listener address: {e}");
            return ExitCode::FAILURE;
        }
    };

    let tcp_bind_addr = SocketAddr::new(bind_ip, 0);
    let tcp_listener = match TcpListener::bind(tcp_bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Cannot bind pairing TCP listener on {tcp_bind_addr}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tcp_addr = match tcp_listener.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Cannot inspect pairing TCP listener address: {e}");
            return ExitCode::FAILURE;
        }
    };

    let code = match PairCode::generate() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let mut transport = match connect_master(&connect_addr, cluster_secret.as_ref()).await {
        Ok(t) => t,
        Err(e) => {
            return report_master_failure(
                &connect_addr,
                had_credential,
                "Failed to create pairing invite",
                &e,
            )
        }
    };
    if let Err(e) = transport
        .send_msg(&ClientMessage::CreateInvite {
            roles: roles.clone(),
            max_uses: 1,
            expires_in_secs,
            require_approval: true,
        })
        .await
    {
        eprintln!("Failed to send CreateInvite request: {e}");
        return ExitCode::FAILURE;
    }

    let (invite_id, invite_secret, expires_at, master_key, p2p_ticket): (
        String,
        rusty_grid_core::noise_auth::RedactedBytes32,
        u64,
        PublicKey,
        Option<String>,
    ) = match transport.recv_msg::<ClientResponse>().await {
        Ok(Some(ClientResponse::InviteCreated {
            invite_id,
            invite_secret,
            expires_at,
            master_key,
            p2p_ticket,
            ..
        })) => (invite_id, invite_secret, expires_at, master_key, p2p_ticket),
        Ok(Some(ClientResponse::Error { message })) => {
            eprintln!("Error: {message}");
            return ExitCode::FAILURE;
        }
        Ok(other) => {
            eprintln!("Unexpected response from Master: {other:?}");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("Failed to read response from Master: {e}");
            return ExitCode::FAILURE;
        }
    };
    drop(transport);

    let hint_host = if !tcp_addr.ip().is_unspecified() {
        normalize_ip(tcp_addr.ip())
    } else {
        rusty_grid_core::discovery::get_local_ip_or_loopback()
    };
    let pair_host_hint = SocketAddr::new(hint_host, tcp_addr.port());

    println!(
        "Invite {invite_id} ready (roles: {}, expires in {expires_in_secs}s).",
        format_roles(&roles)
    );
    println!("Pairing code: {code}");
    println!("On the new machine run: oxideswarm join --code {code}");
    if udp_override_active {
        println!(
            "Fallback if broadcasts are blocked: oxideswarm join --code {code} --pair-host {pair_host_hint}  (udp {actual_udp_addr})"
        );
    } else {
        println!(
            "Fallback if broadcasts are blocked: oxideswarm join --code {code} --pair-host {pair_host_hint}"
        );
    }
    let _ = std::io::stdout().flush();

    let total_deadline = Instant::now() + Duration::from_secs(expires_in_secs);
    let cli_master_flag = args.master.clone();
    let cfg_ref = config_file.as_ref();
    let mut udp_buf = [0u8; MAX_PAIR_MESSAGE_BYTES];

    let pending_notice = loop {
        let now = Instant::now();
        if now >= total_deadline {
            revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
            eprintln!("Pairing code expired after {expires_in_secs}s; invite revoked.");
            return ExitCode::FAILURE;
        }

        tokio::select! {
            ctrl_c = tokio::signal::ctrl_c() => {
                let _ = ctrl_c;
                revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
                eprintln!("Cancelled; invite revoked.");
                return ExitCode::FAILURE;
            }
            _ = tokio::time::sleep_until(total_deadline) => {
                revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
                eprintln!("Pairing code expired after {expires_in_secs}s; invite revoked.");
                return ExitCode::FAILURE;
            }
            recv_res = udp_sock.recv_from(&mut udp_buf) => {
                if let Ok((n, peer)) = recv_res {
                    handle_udp_discovery_packet(
                        &udp_sock,
                        &udp_buf[..n],
                        peer,
                        code.nameplate,
                        tcp_addr.port(),
                    ).await;
                }
            }
            accept_res = tcp_listener.accept() => {
                let Ok((mut stream, _peer_addr)) = accept_res else {
                    continue;
                };
                let now_after_accept = Instant::now();
                if now_after_accept >= total_deadline {
                    revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
                    eprintln!("Pairing code expired; invite revoked.");
                    return ExitCode::FAILURE;
                }
                let remaining_total = total_deadline - now_after_accept;
                let notice_timeout = PENDING_NOTICE_TIMEOUT.min(remaining_total);

                let lm = local_master.clone();
                let lt = local_ticket.clone();
                let pt = p2p_ticket.clone();
                let cm = cli_master_flag.clone();
                let iid = invite_id.clone();
                let isec = invite_secret;
                let mk = master_key;
                let rls = roles.clone();
                let ca = connect_addr.clone();

                let outcome = run_inviter_session_on_stream(
                    &mut stream,
                    &code,
                    PAIR_STEP_TIMEOUT,
                    notice_timeout,
                    move |local_ip| async move {
                        let (master, ticket) = resolve_pair_invite_targets(
                            cm.as_deref(),
                            lm,
                            lt,
                            pt,
                            cfg_ref,
                            &ca,
                            local_ip,
                        )?;
                        let token = InviteToken {
                            master,
                            ticket,
                            master_key: mk,
                            invite_id: iid,
                            invite_secret: isec,
                            expires_at,
                            roles: rls,
                            require_approval: true,
                        };
                        Ok(token.encode())
                    },
                )
                .await;

                match outcome {
                    InviterExchangeOutcome::StallOrMalformed(_reason) => {
                        // Single slot held for <= 5 s before `msg_i` was ever sent; keep waiting.
                        continue;
                    }
                    InviterExchangeOutcome::Burned => {
                        revoke_invite_best_effort(
                            &connect_addr,
                            cluster_secret.as_ref(),
                            &invite_id,
                        )
                        .await;
                        eprintln!("{PAIR_BURN_MESSAGE}");
                        return ExitCode::FAILURE;
                    }
                    InviterExchangeOutcome::Paired(notice) => break notice,
                }
            }
        }
    };

    drop(udp_sock);
    drop(tcp_listener);

    let master_fp = master_key.fingerprint();
    if pending_notice.master_fingerprint != master_fp {
        revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
        eprintln!("Joiner reported mismatched master fingerprint; invite revoked.");
        return ExitCode::FAILURE;
    }

    let pending_info = match find_pending_enrollment(
        &connect_addr,
        cluster_secret.as_ref(),
        &pending_notice.pending_id,
        &invite_id,
        &master_fp,
    )
    .await
    {
        Ok(info) => info,
        Err(e) => {
            revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
            eprintln!("Failed to verify pending enrollment on master: {e}");
            return ExitCode::FAILURE;
        }
    };

    let safe_name = sanitize_terminal_text(&pending_info.name);
    let safe_os = sanitize_terminal_text(&pending_info.os);
    let safe_arch = sanitize_terminal_text(&pending_info.arch);
    let safe_addr = sanitize_terminal_text(&pending_info.remote_addr);
    let pairing_check = format_pairing_check(&pending_notice.pairing_code);

    print!(
        "{safe_name} ({safe_os}/{safe_arch}, {safe_addr}) wants to join. Pairing check {pairing_check}. Approve? [y/N] "
    );
    let _ = std::io::stdout().flush();

    let (line_tx, line_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let res = std::io::stdin().read_line(&mut line).map(|n| (n, line));
        let _ = line_tx.send(res);
    });

    let approved_by_user = tokio::select! {
        res = line_rx => {
            match res {
                Ok(Ok((n, line))) if n > 0 => parse_yes_no_confirmation(&line),
                _ => false,
            }
        }
        _ = tokio::time::sleep_until(total_deadline) => {
            eprintln!("\nApproval prompt timed out.");
            false
        }
    };

    if !approved_by_user {
        if let Ok(mut t) = connect_master(&connect_addr, cluster_secret.as_ref()).await {
            let _ = t
                .send_msg(&ClientMessage::RejectEnrollment {
                    pending_id: pending_info.pending_id.clone(),
                })
                .await;
            let _ = t.recv_msg::<ClientResponse>().await;
        }
        revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
        eprintln!("Enrollment declined; invite revoked.");
        return ExitCode::FAILURE;
    }

    let clean_digits: String = pending_notice
        .pairing_code
        .trim()
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    let pairing_payload = format!("{clean_digits}@{master_fp}");

    let mut approve_transport = match connect_master(&connect_addr, cluster_secret.as_ref()).await {
        Ok(t) => t,
        Err(e) => {
            revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
            return report_master_failure(
                &connect_addr,
                had_credential,
                "Failed to connect to approve enrollment",
                &e,
            );
        }
    };

    if let Err(e) = approve_transport
        .send_msg(&ClientMessage::ApproveEnrollment {
            pending_id: pending_info.pending_id.clone(),
            pairing_code: RedactedString(pairing_payload),
        })
        .await
    {
        revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
        eprintln!("Failed to send ApproveEnrollment request: {e}");
        return ExitCode::FAILURE;
    }

    match approve_transport.recv_msg::<ClientResponse>().await {
        Ok(Some(ClientResponse::EnrollmentApproved {
            member_id,
            name,
            roles,
            ..
        })) => {
            println!(
                "Approved {} ({}, roles: {}).",
                sanitize_terminal_text(&name),
                sanitize_terminal_text(&member_id),
                format_roles(&roles)
            );
            ExitCode::SUCCESS
        }
        Ok(Some(ClientResponse::Error { message })) => {
            revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
            eprintln!(
                "Enrollment approval failed: {}",
                sanitize_terminal_text(&message)
            );
            ExitCode::FAILURE
        }
        Ok(other) => {
            revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
            eprintln!("Unexpected response from Master: {other:?}");
            ExitCode::FAILURE
        }
        Err(e) => {
            revoke_invite_best_effort(&connect_addr, cluster_secret.as_ref(), &invite_id).await;
            eprintln!("Failed to read approval response from Master: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Runs `oxideswarm join --code <CODE> [--pair-host HOST:PORT]` (`JOIN-2`).
pub async fn run_join_code(
    args: JoinArgs,
    secret_opts: &SecretOpts,
    config: Option<&ConfigFile>,
) -> ExitCode {
    let raw_code = match args.code.as_deref() {
        Some(c) => c,
        None => {
            eprintln!("--code is required for short-code pairing");
            return ExitCode::FAILURE;
        }
    };
    let code = match PairCode::parse(raw_code) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let bind_host = match pair_bind_ip() {
        Ok(ip) => ip,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let udp_port = match pair_udp_port() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let tcp_target = match discover_inviter_tcp_addr(
        &code,
        args.pair_host.as_deref(),
        udp_port,
        bind_host,
        PAIR_DISCOVERY_TIMEOUT,
    )
    .await
    {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let stream =
        match tokio::time::timeout(PAIR_STEP_TIMEOUT, TcpStream::connect(&tcp_target)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                eprintln!("Cannot connect to pairing listener at {tcp_target}: {e}");
                return ExitCode::FAILURE;
            }
            Err(_) => {
                eprintln!("Timed out connecting to pairing listener at {tcp_target}");
                return ExitCode::FAILURE;
            }
        };

    let (invite_text, k_j2i, mut pair_stream) =
        match run_joiner_exchange_on_stream(stream, &code, PAIR_STEP_TIMEOUT).await {
            Ok(res) => res,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };

    let (notice_tx, notice_rx) = tokio::sync::oneshot::channel::<PairPendingNotice>();
    let notice_task = tokio::spawn(async move {
        if let Ok(notice) = notice_rx.await {
            if let Ok(json) = serde_json::to_vec(&notice) {
                if let Ok(sealed) = seal_aead(&k_j2i, 1, AAD_PENDING_V1, &json) {
                    let _ =
                        send_frame_with_timeout(&mut pair_stream, &sealed, PAIR_STEP_TIMEOUT).await;
                }
            }
        }
        let _ = pair_stream.shutdown().await;
    });

    let exit_code = run_join_invite_with_pair(
        args,
        secret_opts,
        config,
        invite_text.0,
        true,
        Some(notice_tx),
    )
    .await;

    let _ = tokio::time::timeout(Duration::from_millis(500), notice_task).await;
    exit_code
}

/// Fuzzing hooks for `fuzz/fuzz_targets/pair_exchange.rs` (`E4` / `MA4`, design 0058 LV-1).
/// Not part of the public CLI API.
#[doc(hidden)]
pub mod fuzzing {
    use super::*;

    /// Parses `--pair-host` inputs.
    pub fn parse_pair_host(raw: &str) -> Result<String, String> {
        super::parse_pair_host(raw)
    }

    /// Decodes a UDP pairing discovery query frame (`PairDiscoveryQuery`).
    pub fn parse_discovery_query(bytes: &[u8]) -> Option<(String, u8, u16)> {
        let q: PairDiscoveryQuery = serde_json::from_slice(bytes).ok()?;
        Some((q.kind, q.v, q.nameplate))
    }

    /// Decodes a UDP pairing discovery reply frame (`PairDiscoveryReply`).
    pub fn parse_discovery_reply(bytes: &[u8]) -> Option<(String, u8, u16, u16)> {
        let r: PairDiscoveryReply = serde_json::from_slice(bytes).ok()?;
        Some((r.kind, r.v, r.nameplate, r.port))
    }

    /// Exercises `derive_session_keys` + `open_aead` on arbitrary ciphertext bytes.
    pub fn try_open_aead(key_material: &[u8], seq: u64, aad: &[u8], buf: &mut [u8]) -> bool {
        let Ok(keys) = derive_session_keys(key_material) else {
            return false;
        };
        open_aead(&keys.k_i2j, seq, aad, buf).is_ok()
    }

    /// Runs the inviter-side SPAKE2 + HMAC + AEAD + `PairPendingNotice` exchange on an arbitrary
    /// in-memory stream (`S: AsyncRead + AsyncWrite + Unpin`). Returns `true` iff paired.
    pub async fn run_inviter_on_io<S: AsyncRead + AsyncWrite + Unpin>(
        stream: &mut S,
        code: &PairCode,
        invite_text: &str,
    ) -> bool {
        let invite_owned = invite_text.to_string();
        matches!(
            run_inviter_session_on_io(
                stream,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                code,
                Duration::from_millis(50),
                Duration::from_millis(50),
                move |_| async move { Ok(invite_owned) },
            )
            .await,
            InviterExchangeOutcome::Paired(_)
        )
    }

    /// Runs the joiner-side SPAKE2 + HMAC + AEAD invite exchange on an arbitrary in-memory stream.
    /// Returns `true` iff an invite was decrypted and decoded as UTF-8.
    pub async fn run_joiner_on_io<S: AsyncRead + AsyncWrite + Unpin>(
        stream: S,
        code: &PairCode,
    ) -> bool {
        run_joiner_exchange_on_io(stream, code, Duration::from_millis(50))
            .await
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::noise_auth::{MemberRole, NodeKeypair, RedactedBytes32};

    fn sample_invite_string() -> String {
        let mk = *NodeKeypair::generate().unwrap().public_key();
        InviteToken {
            master: Some("192.168.1.5:8088".into()),
            ticket: None,
            master_key: mk,
            invite_id: "01".repeat(16),
            invite_secret: RedactedBytes32([0x5a; 32]),
            expires_at: 4_102_444_800,
            roles: vec![MemberRole::Worker],
            require_approval: true,
        }
        .encode()
    }

    #[tokio::test]
    async fn spake2_and_aead_roundtrip_delivers_invite_and_pending_notice() {
        let code = PairCode::parse("42-rocket-violin").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let invite_str = sample_invite_string();
        let invite_clone = invite_str.clone();

        let inviter_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            run_inviter_session_on_stream(
                &mut stream,
                &code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_ip| async move { Ok(invite_clone) },
            )
            .await
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let (received_invite, k_j2i, mut pair_stream) =
            run_joiner_exchange_on_stream(stream, &code, Duration::from_secs(2))
                .await
                .unwrap();
        assert_eq!(received_invite.0, invite_str);

        let expected_notice = PairPendingNotice {
            pending_id: "pend-abc".into(),
            pairing_code: "418302".into(),
            master_fingerprint: "SHA256:testfp".into(),
        };
        let json = serde_json::to_vec(&expected_notice).unwrap();
        let sealed = seal_aead(&k_j2i, 1, AAD_PENDING_V1, &json).unwrap();
        send_frame_with_timeout(&mut pair_stream, &sealed, Duration::from_secs(2))
            .await
            .unwrap();

        match inviter_task.await.unwrap() {
            InviterExchangeOutcome::Paired(notice) => assert_eq!(notice, expected_notice),
            other => panic!("expected Paired, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn burn_rule_triggers_on_wrong_mac_and_never_sends_confirm_inviter() {
        let inviter_code = PairCode::parse("7-rocket-violin").unwrap();
        let wrong_code = PairCode::parse("7-abandon-zoo").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let inviter_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            run_inviter_session_on_stream(
                &mut stream,
                &inviter_code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_| async move { unreachable!("must not build invite on failed MAC") },
            )
            .await
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let err = run_joiner_exchange_on_stream(stream, &wrong_code, Duration::from_secs(2))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("rejected or closed"),
            "unexpected joiner error: {msg}"
        );

        assert!(matches!(
            inviter_task.await.unwrap(),
            InviterExchangeOutcome::Burned
        ));
    }

    #[tokio::test]
    async fn burn_rule_triggers_on_post_msg_i_timeout() {
        let code = PairCode::parse("15-castle-dolphin").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let inviter_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            run_inviter_session_on_stream(
                &mut stream,
                &code,
                Duration::from_millis(120),
                Duration::from_millis(120),
                move |_| async move { unreachable!() },
            )
            .await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let pw = Password::new(code.spake2_password());
        let (_state, msg_j) = Spake2::<Ed25519Group>::start_a(
            &pw,
            &Identity::new(SPAKE2_IDENTITY_JOINER),
            &Identity::new(SPAKE2_IDENTITY_INVITER),
        );
        send_frame_with_timeout(&mut client, &msg_j, Duration::from_secs(1))
            .await
            .unwrap();
        // Read `msg_i`, then intentionally stall without sending `confirm_joiner`.
        let _msg_i = recv_frame_with_timeout(&mut client, Duration::from_secs(1))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;

        assert!(matches!(
            inviter_task.await.unwrap(),
            InviterExchangeOutcome::Burned
        ));
    }

    #[tokio::test]
    async fn burn_rule_triggers_on_post_msg_i_closed_connection() {
        let code = PairCode::parse("19-galaxy-harbor").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let inviter_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            run_inviter_session_on_stream(
                &mut stream,
                &code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_| async move { unreachable!() },
            )
            .await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let pw = Password::new(code.spake2_password());
        let (_state, msg_j) = Spake2::<Ed25519Group>::start_a(
            &pw,
            &Identity::new(SPAKE2_IDENTITY_JOINER),
            &Identity::new(SPAKE2_IDENTITY_INVITER),
        );
        send_frame_with_timeout(&mut client, &msg_j, Duration::from_secs(1))
            .await
            .unwrap();
        let _msg_i = recv_frame_with_timeout(&mut client, Duration::from_secs(1))
            .await
            .unwrap();
        drop(client);

        assert!(matches!(
            inviter_task.await.unwrap(),
            InviterExchangeOutcome::Burned
        ));
    }

    #[tokio::test]
    async fn pre_msg_j_stall_does_not_burn_and_subsequent_valid_joiner_succeeds() {
        let code = PairCode::parse("88-lemon-anchor").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let invite_str = sample_invite_string();
        let invite_clone = invite_str.clone();

        let inviter_task = tokio::spawn(async move {
            // 1. Stalling client connects and never sends `msg_j`.
            let (mut s1, _) = listener.accept().await.unwrap();
            let first = run_inviter_session_on_stream(
                &mut s1,
                &code,
                Duration::from_millis(80),
                Duration::from_secs(1),
                move |_| async move { unreachable!() },
            )
            .await;
            assert!(
                matches!(first, InviterExchangeOutcome::StallOrMalformed(_)),
                "stall before msg_j must not burn: {first:?}"
            );
            drop(s1);

            // 2. Genuine joiner connects next on the same listener and succeeds.
            let (mut s2, _) = listener.accept().await.unwrap();
            run_inviter_session_on_stream(
                &mut s2,
                &code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_ip| async move { Ok(invite_clone) },
            )
            .await
        });

        // Client 1 stalls without sending anything.
        let _staller = TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Client 2 completes genuine pairing.
        let s2 = TcpStream::connect(addr).await.unwrap();
        let (received, k_j2i, mut pair_stream) =
            run_joiner_exchange_on_stream(s2, &code, Duration::from_secs(2))
                .await
                .unwrap();
        assert_eq!(received.0, invite_str);

        let notice = PairPendingNotice {
            pending_id: "pend-after-stall".into(),
            pairing_code: "123456".into(),
            master_fingerprint: "SHA256:ok".into(),
        };
        let sealed = seal_aead(
            &k_j2i,
            1,
            AAD_PENDING_V1,
            &serde_json::to_vec(&notice).unwrap(),
        )
        .unwrap();
        send_frame_with_timeout(&mut pair_stream, &sealed, Duration::from_secs(2))
            .await
            .unwrap();

        match inviter_task.await.unwrap() {
            InviterExchangeOutcome::Paired(got) => assert_eq!(got, notice),
            other => panic!("expected Paired after harmless stall, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn oversized_frame_over_4096_bytes_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            recv_frame_with_timeout(&mut s, Duration::from_secs(1)).await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let hdr = ((MAX_PAIR_MESSAGE_BYTES + 1) as u32).to_be_bytes();
        client.write_all(&hdr).await.unwrap();
        client.flush().await.unwrap();

        let res = server.await.unwrap();
        assert!(matches!(res, Err(FrameIoError::Oversized(4097))));
    }

    #[tokio::test]
    async fn udp_discovery_ignores_other_nameplate_and_resolves_matching_reply() {
        let inviter_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = inviter_udp.local_addr().unwrap().port();
        let expected_tcp_port = 45_123u16;
        let code = PairCode::parse("77-rocket-violin").unwrap();

        let responder = tokio::spawn(async move {
            let mut buf = [0u8; MAX_PAIR_MESSAGE_BYTES];
            loop {
                let Ok((n, peer)) = inviter_udp.recv_from(&mut buf).await else {
                    break;
                };
                if let Ok(q) = serde_json::from_slice::<PairDiscoveryQuery>(&buf[..n]) {
                    if q.nameplate == 77 {
                        // Send a bogus other-nameplate reply first, then the matching reply.
                        let wrong = serde_json::to_vec(&PairDiscoveryReply {
                            kind: DISCOVERY_KIND_REPLY.into(),
                            v: PAIR_PROTOCOL_VERSION,
                            nameplate: 99,
                            port: 11_111,
                        })
                        .unwrap();
                        let _ = inviter_udp.send_to(&wrong, peer).await;
                        handle_udp_discovery_packet(
                            &inviter_udp,
                            &buf[..n],
                            peer,
                            77,
                            expected_tcp_port,
                        )
                        .await;
                        break;
                    }
                }
            }
        });

        let resolved = discover_inviter_tcp_addr(
            &code,
            None,
            udp_port,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert_eq!(resolved, format!("127.0.0.1:{expected_tcp_port}"));
    }

    #[test]
    fn parse_pair_host_and_target_resolution_cases() {
        assert_eq!(
            parse_pair_host("192.168.1.5:51234").unwrap(),
            "192.168.1.5:51234"
        );
        assert_eq!(parse_pair_host("[::1]:51234").unwrap(), "[::1]:51234");
        assert_eq!(
            parse_pair_host("studio.local:51234").unwrap(),
            "studio.local:51234"
        );
        assert!(parse_pair_host("192.168.1.5").is_err());
        assert!(parse_pair_host("192.168.1.5:0").is_err());
        assert!(parse_pair_host("192.168.1.5:9000\nevil").is_err());

        // Loopback local master substituted with LAN TCP IP when joiner arrived over LAN.
        let (m, _) = resolve_pair_invite_targets(
            None,
            Some("127.0.0.1:18088".into()),
            None,
            None,
            None,
            "127.0.0.1:18088",
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 22)),
        )
        .unwrap();
        assert_eq!(m.as_deref(), Some("192.168.1.22:18088"));

        // Explicit LAN `--master` kept untouched even if local TCP IP differs.
        let (m2, _) = resolve_pair_invite_targets(
            Some("10.0.0.9:8088"),
            Some("10.0.0.9:8088".into()),
            None,
            None,
            None,
            "10.0.0.9:8088",
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 22)),
        )
        .unwrap();
        assert_eq!(m2.as_deref(), Some("10.0.0.9:8088"));

        assert_eq!(format_pairing_check("418302"), "418 302");
        assert_eq!(format_pairing_check("418-302"), "418 302");
        assert_eq!(format_pairing_check("12345"), "12345");
        assert_eq!(format_pairing_check("ab\x1b[31mcd"), "ab[31mcd");
    }

    #[test]
    fn frame_io_error_display_covers_all_variants() {
        assert!(FrameIoError::Closed.to_string().contains("closed"));
        assert!(FrameIoError::Timeout.to_string().contains("timed out"));
        let oversized = FrameIoError::Oversized(5000).to_string();
        assert!(oversized.contains("5000") && oversized.contains("4096"));
        assert!(FrameIoError::Malformed("zero-length")
            .to_string()
            .contains("zero-length"));
        let io_err = FrameIoError::Io(std::io::Error::other("disk failed")).to_string();
        assert!(io_err.contains("disk failed"));
    }

    #[test]
    fn normalize_ip_unmaps_ipv4_mapped_ipv6_and_preserves_others() {
        let mapped: IpAddr = "::ffff:192.168.1.5".parse().unwrap();
        assert_eq!(
            normalize_ip(mapped),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5))
        );
        let pure_v6: IpAddr = "2001:db8::1".parse().unwrap();
        assert_eq!(normalize_ip(pure_v6), pure_v6);
        let pure_v4: IpAddr = "10.0.0.7".parse().unwrap();
        assert_eq!(normalize_ip(pure_v4), pure_v4);
    }

    #[test]
    fn pair_env_overrides_validate_and_default_cleanly() {
        let _env_guard = crate::test_env_lock::lock_blocking();
        {
            let _b = crate::test_env_lock::ScopedEnvVar::remove(ENV_PAIR_BIND_HOST);
            let _p = crate::test_env_lock::ScopedEnvVar::remove(ENV_PAIR_UDP_PORT);
            assert_eq!(pair_bind_ip().unwrap(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            assert_eq!(pair_udp_port().unwrap(), PAIR_UDP_PORT);
        }
        {
            let _b = crate::test_env_lock::ScopedEnvVar::set(ENV_PAIR_BIND_HOST, "   ");
            let _p = crate::test_env_lock::ScopedEnvVar::set(ENV_PAIR_UDP_PORT, "  ");
            assert_eq!(pair_bind_ip().unwrap(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            assert_eq!(pair_udp_port().unwrap(), PAIR_UDP_PORT);
        }
        {
            let _b = crate::test_env_lock::ScopedEnvVar::set(ENV_PAIR_BIND_HOST, "127.0.0.1");
            let _p = crate::test_env_lock::ScopedEnvVar::set(ENV_PAIR_UDP_PORT, "18087");
            assert_eq!(pair_bind_ip().unwrap(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert_eq!(pair_udp_port().unwrap(), 18087);
        }
        {
            let _b = crate::test_env_lock::ScopedEnvVar::set(ENV_PAIR_BIND_HOST, "not-an-ip");
            let _p = crate::test_env_lock::ScopedEnvVar::set(ENV_PAIR_UDP_PORT, "70000");
            assert!(pair_bind_ip().unwrap_err().contains(ENV_PAIR_BIND_HOST));
            assert!(pair_udp_port().unwrap_err().contains(ENV_PAIR_UDP_PORT));
        }
    }

    #[test]
    fn parse_pair_host_rejects_malformed_inputs_and_zero_ports() {
        assert!(parse_pair_host("").is_err());
        assert!(parse_pair_host("   ").is_err());
        assert!(parse_pair_host("127.0.0.1 :51234").is_err());
        assert!(parse_pair_host("host name:51234").is_err());
        assert!(parse_pair_host(":51234").is_err());
        assert!(parse_pair_host("fe80::1:51234").is_err());
        assert!(parse_pair_host("studio.local:0").is_err());
        assert!(parse_pair_host("studio.local:99999").is_err());
        assert!(parse_pair_host("[::1]:0").is_err());
        assert_eq!(
            parse_pair_host("  studio.local:51234  ").unwrap(),
            "studio.local:51234"
        );
    }

    #[test]
    fn derive_keys_and_aead_enforce_nonce_aad_key_and_4096_limit() {
        let k1 = derive_session_keys(b"shared-secret-alpha").unwrap();
        let k2 = derive_session_keys(b"shared-secret-alpha").unwrap();
        let k3 = derive_session_keys(b"shared-secret-beta").unwrap();
        assert_eq!(k1.k_i2j, k2.k_i2j);
        assert_eq!(k1.k_j2i, k2.k_j2i);
        assert_ne!(k1.k_i2j, [0u8; 32]);
        assert_ne!(k1.k_j2i, [0u8; 32]);
        assert_ne!(k1.k_i2j, k1.k_j2i);
        assert_ne!(k1.k_i2j, k3.k_i2j);

        let pt = b"invite-secret-payload";
        let ct_seq0 = seal_aead(&k1.k_i2j, 0, AAD_INVITE_V1, pt).unwrap();
        let ct_seq1 = seal_aead(&k1.k_i2j, 1, AAD_INVITE_V1, pt).unwrap();
        assert_ne!(
            ct_seq0, ct_seq1,
            "distinct nonce sequences must produce distinct ciphertexts"
        );

        // Wrong seq, wrong AAD, wrong key, and tampered tag must all fail authentication.
        let mut wrong_seq = ct_seq1.clone();
        assert!(open_aead(&k1.k_i2j, 0, AAD_INVITE_V1, &mut wrong_seq).is_err());
        let mut wrong_aad = ct_seq0.clone();
        assert!(open_aead(&k1.k_i2j, 0, AAD_PENDING_V1, &mut wrong_aad).is_err());
        let mut wrong_key = ct_seq0.clone();
        assert!(open_aead(&k1.k_j2i, 0, AAD_INVITE_V1, &mut wrong_key).is_err());
        let mut tampered = ct_seq0.clone();
        tampered[0] ^= 0x01;
        assert!(open_aead(&k1.k_i2j, 0, AAD_INVITE_V1, &mut tampered).is_err());

        // Exact 4096-byte ciphertext boundary (4080 plaintext + 16 Poly1305 tag = 4096).
        let exact_pt = vec![0x42u8; MAX_PAIR_MESSAGE_BYTES - 16];
        let mut exact_ct = seal_aead(&k1.k_i2j, 7, AAD_INVITE_V1, &exact_pt).unwrap();
        assert_eq!(exact_ct.len(), MAX_PAIR_MESSAGE_BYTES);
        let opened = open_aead(&k1.k_i2j, 7, AAD_INVITE_V1, &mut exact_ct).unwrap();
        assert_eq!(opened, exact_pt.as_slice());

        // 4081 plaintext -> 4097 bytes -> must be rejected by MAX_PAIR_MESSAGE_BYTES.
        let over_pt = vec![0x42u8; MAX_PAIR_MESSAGE_BYTES - 15];
        assert!(seal_aead(&k1.k_i2j, 7, AAD_INVITE_V1, &over_pt).is_err());
    }

    #[test]
    fn classify_read_err_maps_closed_and_io_variants() {
        for kind in [
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionAborted,
        ] {
            assert!(matches!(
                classify_read_err(std::io::Error::new(kind, "peer gone")),
                FrameIoError::Closed
            ));
        }
        assert!(matches!(
            classify_read_err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied"
            )),
            FrameIoError::Io(_)
        ));
    }

    #[tokio::test]
    async fn frame_io_enforces_empty_exact_4096_oversized_and_closed_bounds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let exact = recv_frame_with_timeout(&mut s, Duration::from_secs(2))
                .await
                .unwrap();
            assert_eq!(exact.len(), MAX_PAIR_MESSAGE_BYTES);
            assert!(exact.iter().all(|&b| b == 0xab));

            let zero = recv_frame_with_timeout(&mut s, Duration::from_secs(2)).await;
            assert!(matches!(zero, Err(FrameIoError::Malformed(_))));

            let truncated = recv_frame_with_timeout(&mut s, Duration::from_secs(2)).await;
            assert!(matches!(truncated, Err(FrameIoError::Closed)));
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        // Empty payload rejected before touching wire.
        assert!(matches!(
            send_frame_with_timeout(&mut client, &[], Duration::from_secs(1)).await,
            Err(FrameIoError::Malformed(_))
        ));
        // Over-4096 payload rejected before touching wire.
        let over = vec![0xcd; MAX_PAIR_MESSAGE_BYTES + 1];
        assert!(matches!(
            send_frame_with_timeout(&mut client, &over, Duration::from_secs(1)).await,
            Err(FrameIoError::Oversized(4097))
        ));
        // Exact 4096-byte frame succeeds end-to-end.
        let exact = vec![0xab; MAX_PAIR_MESSAGE_BYTES];
        send_frame_with_timeout(&mut client, &exact, Duration::from_secs(2))
            .await
            .unwrap();
        // Zero-length raw header triggers Malformed on receiver.
        client.write_all(&0u32.to_be_bytes()).await.unwrap();
        // Truncated body (claims 10 bytes, sends 3, then closes) triggers Closed on receiver.
        client.write_all(&10u32.to_be_bytes()).await.unwrap();
        client.write_all(&[1, 2, 3]).await.unwrap();
        client.flush().await.unwrap();
        drop(client);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn send_frame_to_reset_peer_reports_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let accept = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            drop(s);
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        accept.await.unwrap();

        let payload = vec![0x55u8; MAX_PAIR_MESSAGE_BYTES];
        let mut got_closed = false;
        for _ in 0..256 {
            match send_frame_with_timeout(&mut client, &payload, Duration::from_secs(1)).await {
                Err(FrameIoError::Closed) => {
                    got_closed = true;
                    break;
                }
                Ok(()) => tokio::task::yield_now().await,
                Err(other) => panic!("expected Closed on reset peer, got {other:?}"),
            }
        }
        assert!(got_closed, "expected FrameIoError::Closed after peer drop");
    }

    #[test]
    fn resolve_master_port_and_invite_targets_cover_precedence_and_edge_cases() {
        let cfg_9200: ConfigFile = toml::from_str("[master]\nlisten = \"0.0.0.0:9200\"\n").unwrap();
        let cfg_zero: ConfigFile = toml::from_str("[master]\nlisten = \"0.0.0.0:0\"\n").unwrap();

        // Non-zero local_master wins (SocketAddr and hostname).
        assert_eq!(
            resolve_master_port(Some("127.0.0.1:9100"), Some(&cfg_9200), "10.0.0.1:9300"),
            9100
        );
        assert_eq!(
            resolve_master_port(Some("grid.local:9400"), Some(&cfg_9200), "10.0.0.1:9300"),
            9400
        );
        // Zero port in local_master (both IP and hostname) falls through to config.master.listen.
        assert_eq!(
            resolve_master_port(Some("127.0.0.1:0"), Some(&cfg_9200), "10.0.0.1:9300"),
            9200
        );
        assert_eq!(
            resolve_master_port(Some("grid.local:0"), Some(&cfg_9200), "10.0.0.1:9300"),
            9200
        );
        // Zero port in config.master.listen falls through to connect_addr.
        assert_eq!(
            resolve_master_port(None, Some(&cfg_zero), "10.0.0.1:9300"),
            9300
        );
        // All zero/invalid falls back to DEFAULT_MASTER_PORT.
        assert_eq!(
            resolve_master_port(Some("bad"), Some(&cfg_zero), "bad:0"),
            DEFAULT_MASTER_PORT
        );

        let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 22));
        let v6_loopback = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);

        // Explicit --master with 0.0.0.0 is substituted with tcp_local_ip.
        let (m, _) = resolve_pair_invite_targets(
            Some("0.0.0.0:9000"),
            Some("0.0.0.0:9000".into()),
            None,
            None,
            None,
            "127.0.0.1:8088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m.as_deref(), Some("192.168.1.22:9000"));

        // Explicit --master with loopback is substituted when joiner came over LAN,
        // but preserved verbatim when joiner came over loopback (distinguished via ::1).
        let (m_lan, _) = resolve_pair_invite_targets(
            Some("127.0.0.1:9000"),
            Some("127.0.0.1:9000".into()),
            None,
            None,
            None,
            "127.0.0.1:8088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m_lan.as_deref(), Some("192.168.1.22:9000"));

        let (m_lo, _) = resolve_pair_invite_targets(
            Some("127.0.0.1:9000"),
            Some("127.0.0.1:9000".into()),
            None,
            None,
            None,
            "127.0.0.1:8088",
            v6_loopback,
        )
        .unwrap();
        assert_eq!(m_lo.as_deref(), Some("127.0.0.1:9000"));

        // Explicit DNS --master preserved verbatim.
        let (m_dns, _) = resolve_pair_invite_targets(
            Some("grid.example.com:9000"),
            Some("grid.example.com:9000".into()),
            None,
            None,
            None,
            "127.0.0.1:8088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m_dns.as_deref(), Some("grid.example.com:9000"));

        // Explicit --master <p2p-ticket> keeps master=None and forwards ticket.
        let (m_t, t_t) = resolve_pair_invite_targets(
            Some("p2p-ticket-raw"),
            None,
            Some("ticket-123".into()),
            None,
            None,
            "127.0.0.1:8088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m_t, None);
        assert_eq!(t_t.as_deref(), Some("ticket-123"));

        // No --master: unspecified and localhost local_master both substitute tcp_local_ip.
        let (m_unspec, _) = resolve_pair_invite_targets(
            None,
            Some("0.0.0.0:18088".into()),
            None,
            None,
            None,
            "127.0.0.1:18088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m_unspec.as_deref(), Some("192.168.1.22:18088"));

        let (m_localhost, _) = resolve_pair_invite_targets(
            None,
            Some("LOCALHOST:18088".into()),
            None,
            None,
            None,
            "127.0.0.1:18088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m_localhost.as_deref(), Some("192.168.1.22:18088"));

        // No --master + concrete LAN local_master preserved verbatim.
        let (m_concrete, _) = resolve_pair_invite_targets(
            None,
            Some("10.0.0.9:18088".into()),
            None,
            None,
            None,
            "10.0.0.9:18088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m_concrete.as_deref(), Some("10.0.0.9:18088"));

        // (None, None): uses concrete tcp_local_ip:port, or None when tcp_local_ip is unspecified.
        let (m_none_lan, _) = resolve_pair_invite_targets(
            None,
            None,
            None,
            None,
            Some(&cfg_9200),
            "127.0.0.1:8088",
            lan_ip,
        )
        .unwrap();
        assert_eq!(m_none_lan.as_deref(), Some("192.168.1.22:9200"));

        let (m_none_unspec, t_p2p) = resolve_pair_invite_targets(
            None,
            None,
            None,
            Some("p2p-fallback".into()),
            None,
            "127.0.0.1:8088",
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        )
        .unwrap();
        assert_eq!(m_none_unspec, None);
        assert_eq!(t_p2p.as_deref(), Some("p2p-fallback"));
    }

    #[tokio::test]
    async fn inviter_rejects_malformed_probe_without_burning_and_burns_on_bad_pending_notice() {
        let code = PairCode::parse("33-rocket-violin").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1. Malformed initial SPAKE2 probe -> StallOrMalformed (not burned).
            let (mut s1, _) = listener.accept().await.unwrap();
            let o1 = run_inviter_session_on_stream(
                &mut s1,
                &code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_| async move { unreachable!() },
            )
            .await;
            assert!(matches!(o1, InviterExchangeOutcome::StallOrMalformed(_)));

            // 2. build_invite_token error -> Burned.
            let (mut s2, _) = listener.accept().await.unwrap();
            let o2 = run_inviter_session_on_stream(
                &mut s2,
                &code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_| async move { Err(GridError::Config("invite build failed".into())) },
            )
            .await;
            assert!(matches!(o2, InviterExchangeOutcome::Burned));

            // 3. Tampered AEAD pending notice -> Burned.
            let (mut s3, _) = listener.accept().await.unwrap();
            let invite3 = sample_invite_string();
            let o3 = run_inviter_session_on_stream(
                &mut s3,
                &code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_| async move { Ok(invite3) },
            )
            .await;
            assert!(matches!(o3, InviterExchangeOutcome::Burned));

            // 4. Valid AEAD but invalid JSON pending notice -> Burned.
            let (mut s4, _) = listener.accept().await.unwrap();
            let invite4 = sample_invite_string();
            let o4 = run_inviter_session_on_stream(
                &mut s4,
                &code,
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |_| async move { Ok(invite4) },
            )
            .await;
            assert!(matches!(o4, InviterExchangeOutcome::Burned));
        });

        // 1. Send garbage probe.
        {
            let mut c1 = TcpStream::connect(addr).await.unwrap();
            send_frame_with_timeout(&mut c1, b"not-a-spake2-point", Duration::from_secs(1))
                .await
                .unwrap();
        }
        // 2. Joiner completes confirmation, inviter fails to build invite and drops stream.
        {
            let c2 = TcpStream::connect(addr).await.unwrap();
            assert!(
                run_joiner_exchange_on_stream(c2, &code, Duration::from_secs(2))
                    .await
                    .is_err()
            );
        }
        // 3. Joiner sends tampered pending notice frame.
        {
            let c3 = TcpStream::connect(addr).await.unwrap();
            let (_inv, k_j2i, mut s3) =
                run_joiner_exchange_on_stream(c3, &code, Duration::from_secs(2))
                    .await
                    .unwrap();
            let mut sealed = seal_aead(&k_j2i, 1, AAD_PENDING_V1, b"{}").unwrap();
            sealed[0] ^= 0xff;
            send_frame_with_timeout(&mut s3, &sealed, Duration::from_secs(1))
                .await
                .unwrap();
        }
        // 4. Joiner sends validly sealed non-JSON bytes as pending notice.
        {
            let c4 = TcpStream::connect(addr).await.unwrap();
            let (_inv, k_j2i, mut s4) =
                run_joiner_exchange_on_stream(c4, &code, Duration::from_secs(2))
                    .await
                    .unwrap();
            let sealed = seal_aead(&k_j2i, 1, AAD_PENDING_V1, b"not-json").unwrap();
            send_frame_with_timeout(&mut s4, &sealed, Duration::from_secs(1))
                .await
                .unwrap();
        }

        server.await.unwrap();
    }

    #[tokio::test]
    async fn joiner_rejects_bad_inviter_mac_bad_aead_and_non_utf8_invite() {
        let code = PairCode::parse("51-castle-dolphin").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for mode in [0u8, 1, 2] {
                let (mut s, _) = listener.accept().await.unwrap();
                let msg_j = recv_frame_with_timeout(&mut s, Duration::from_secs(2))
                    .await
                    .unwrap();
                let pw = Password::new(code.spake2_password());
                let (state, msg_i) = Spake2::<Ed25519Group>::start_b(
                    &pw,
                    &Identity::new(SPAKE2_IDENTITY_JOINER),
                    &Identity::new(SPAKE2_IDENTITY_INVITER),
                );
                let key_k = state.finish(&msg_j).unwrap();
                let keys = derive_session_keys(&key_k).unwrap();
                send_frame_with_timeout(&mut s, &msg_i, Duration::from_secs(2))
                    .await
                    .unwrap();
                let _confirm_j = recv_frame_with_timeout(&mut s, Duration::from_secs(2))
                    .await
                    .unwrap();

                match mode {
                    0 => {
                        // Bad confirm_i MAC.
                        send_frame_with_timeout(&mut s, &[0xde; 32], Duration::from_secs(2))
                            .await
                            .unwrap();
                    }
                    1 => {
                        // Valid confirm_i, tampered AEAD invite.
                        let confirm_i = hmac::sign(&keys.hmac_key, CONFIRM_LABEL_INVITER);
                        send_frame_with_timeout(&mut s, confirm_i.as_ref(), Duration::from_secs(2))
                            .await
                            .unwrap();
                        let mut sealed = seal_aead(&keys.k_i2j, 0, AAD_INVITE_V1, b"ok").unwrap();
                        sealed[0] ^= 0x80;
                        send_frame_with_timeout(&mut s, &sealed, Duration::from_secs(2))
                            .await
                            .unwrap();
                    }
                    _ => {
                        // Valid confirm_i + valid AEAD, but non-UTF-8 plaintext.
                        let confirm_i = hmac::sign(&keys.hmac_key, CONFIRM_LABEL_INVITER);
                        send_frame_with_timeout(&mut s, confirm_i.as_ref(), Duration::from_secs(2))
                            .await
                            .unwrap();
                        let sealed =
                            seal_aead(&keys.k_i2j, 0, AAD_INVITE_V1, &[0xff, 0xfe, 0xfd]).unwrap();
                        send_frame_with_timeout(&mut s, &sealed, Duration::from_secs(2))
                            .await
                            .unwrap();
                    }
                }
            }
        });

        let c0 = TcpStream::connect(addr).await.unwrap();
        let e0 = run_joiner_exchange_on_stream(c0, &code, Duration::from_secs(2))
            .await
            .unwrap_err()
            .to_string();
        assert!(e0.contains("did not match"), "unexpected error: {e0}");

        let c1 = TcpStream::connect(addr).await.unwrap();
        let e1 = run_joiner_exchange_on_stream(c1, &code, Duration::from_secs(2))
            .await
            .unwrap_err()
            .to_string();
        assert!(e1.contains("AEAD"), "unexpected error: {e1}");

        let c2 = TcpStream::connect(addr).await.unwrap();
        let e2 = run_joiner_exchange_on_stream(c2, &code, Duration::from_secs(2))
            .await
            .unwrap_err()
            .to_string();
        assert!(e2.contains("UTF-8"), "unexpected error: {e2}");

        server.await.unwrap();
    }

    #[test]
    fn build_discovery_targets_loopback_and_broadcast_dedup() {
        let lo = build_discovery_targets(IpAddr::V4(Ipv4Addr::LOCALHOST), 8087);
        assert_eq!(
            lo,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8087)]
        );

        let lan = build_discovery_targets(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8087);
        assert!(lan.contains(&SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), 8087)));
        assert!(lan.contains(&SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8087)));
        let unique: HashSet<_> = lan.iter().copied().collect();
        assert_eq!(unique.len(), lan.len());
    }

    #[tokio::test]
    async fn handle_udp_discovery_packet_filters_kind_version_and_nameplate() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_sock.local_addr().unwrap();

        let bad_packets = [
            b"not-json".to_vec(),
            serde_json::to_vec(&PairDiscoveryQuery {
                kind: "wrong-kind".into(),
                v: PAIR_PROTOCOL_VERSION,
                nameplate: 77,
            })
            .unwrap(),
            serde_json::to_vec(&PairDiscoveryQuery {
                kind: DISCOVERY_KIND_QUERY.into(),
                v: PAIR_PROTOCOL_VERSION + 1,
                nameplate: 77,
            })
            .unwrap(),
            serde_json::to_vec(&PairDiscoveryQuery {
                kind: DISCOVERY_KIND_QUERY.into(),
                v: PAIR_PROTOCOL_VERSION,
                nameplate: 78,
            })
            .unwrap(),
        ];

        for pkt in &bad_packets {
            handle_udp_discovery_packet(&server_sock, pkt, client_addr, 77, 45_123).await;
        }
        // None of the invalid queries should produce a reply; send a valid query now and verify
        // the very first packet received is the valid reply for nameplate 77 / port 45_123.
        let good = serde_json::to_vec(&PairDiscoveryQuery {
            kind: DISCOVERY_KIND_QUERY.into(),
            v: PAIR_PROTOCOL_VERSION,
            nameplate: 77,
        })
        .unwrap();
        handle_udp_discovery_packet(&server_sock, &good, client_addr, 77, 45_123).await;

        let mut buf = [0u8; MAX_PAIR_MESSAGE_BYTES];
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), client_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let reply: PairDiscoveryReply = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(reply.kind, DISCOVERY_KIND_REPLY);
        assert_eq!(reply.v, PAIR_PROTOCOL_VERSION);
        assert_eq!(reply.nameplate, 77);
        assert_eq!(reply.port, 45_123);
        // Confirm no extra unexpected replies were queued from the bad queries.
        assert!(
            tokio::time::timeout(Duration::from_millis(40), client_sock.recv_from(&mut buf))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn discover_inviter_filters_bogus_replies_supports_explicit_host_and_times_out() {
        let code = PairCode::parse("77-rocket-violin").unwrap();

        // Explicit --pair-host bypasses UDP completely.
        let explicit = discover_inviter_tcp_addr(
            &code,
            Some("192.168.1.9:51234"),
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        assert_eq!(explicit, "192.168.1.9:51234");

        // Bogus replies (wrong kind, wrong version, wrong nameplate, port 0) must all be ignored
        // until the genuinely valid reply arrives.
        let inviter_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = inviter_udp.local_addr().unwrap().port();
        let responder = tokio::spawn(async move {
            let mut buf = [0u8; MAX_PAIR_MESSAGE_BYTES];
            let (n, peer) = inviter_udp.recv_from(&mut buf).await.unwrap();
            let bogus = [
                PairDiscoveryReply {
                    kind: "wrong-reply".into(),
                    v: PAIR_PROTOCOL_VERSION,
                    nameplate: 77,
                    port: 11_111,
                },
                PairDiscoveryReply {
                    kind: DISCOVERY_KIND_REPLY.into(),
                    v: PAIR_PROTOCOL_VERSION + 1,
                    nameplate: 77,
                    port: 11_112,
                },
                PairDiscoveryReply {
                    kind: DISCOVERY_KIND_REPLY.into(),
                    v: PAIR_PROTOCOL_VERSION,
                    nameplate: 78,
                    port: 11_113,
                },
                PairDiscoveryReply {
                    kind: DISCOVERY_KIND_REPLY.into(),
                    v: PAIR_PROTOCOL_VERSION,
                    nameplate: 77,
                    port: 0,
                },
            ];
            for b in bogus {
                let bytes = serde_json::to_vec(&b).unwrap();
                let _ = inviter_udp.send_to(&bytes, peer).await;
            }
            handle_udp_discovery_packet(&inviter_udp, &buf[..n], peer, 77, 45_999).await;
        });

        let resolved = discover_inviter_tcp_addr(
            &code,
            None,
            udp_port,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert_eq!(resolved, "127.0.0.1:45999");

        // Unanswered UDP port times out cleanly with actionable error message.
        let silent_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent_udp.local_addr().unwrap().port();
        let err = discover_inviter_tcp_addr(
            &code,
            None,
            silent_port,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Duration::from_millis(120),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("no inviter answered"),
            "unexpected timeout err: {err}"
        );
    }

    async fn spawn_mock_pair_master<F, Fut>(
        _env_guard: &tokio::sync::RwLockReadGuard<'static, ()>,
        secret: ClusterSecret,
        handler: F,
    ) -> (String, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(rusty_grid_core::protocol::MessageTransport<TcpStream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let codec = crate::connect::resolve_client_wire_codec().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut transport =
                rusty_grid_core::protocol::MessageTransport::with_codec(stream, codec);
            let session_key =
                rusty_grid_core::cluster_auth::server_handshake(&mut transport, &secret)
                    .await
                    .unwrap();
            transport.enable_encryption(
                &session_key,
                rusty_grid_core::protocol::EndpointRole::Server,
            );
            let hello = transport.recv_msg::<ClientMessage>().await.unwrap();
            assert!(matches!(hello, Some(ClientMessage::Hello)));
            transport
                .send_msg(&ClientResponse::Hello {
                    min_compatible_version:
                        rusty_grid_core::protocol::PROTOCOL_VERSION_MIN_COMPATIBLE,
                })
                .await
                .unwrap();
            handler(transport).await;
        });
        (addr, handle)
    }

    fn sample_pending(pending_id: &str, invite_id: &str, master_fp: &str) -> PendingEnrollmentInfo {
        PendingEnrollmentInfo {
            pending_id: pending_id.to_string(),
            member_id: "mem-1".to_string(),
            public_key: PublicKey::from_bytes([0x33u8; 32]),
            name: "joiner".to_string(),
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            roles: vec![rusty_grid_core::noise_auth::MemberRole::Worker],
            invite_id: invite_id.to_string(),
            master_fingerprint: master_fp.to_string(),
            remote_addr: "127.0.0.1:50000".to_string(),
            requested_at: 1_700_000_000,
            expires_at: 1_700_000_600,
        }
    }

    #[tokio::test]
    async fn revoke_invite_best_effort_sends_revoke_invite_to_master() {
        let env_guard = crate::test_env_lock::lock_read_async().await;
        let secret = ClusterSecret::from_bytes(&[0x41u8; 32]).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (addr, server) = spawn_mock_pair_master(
            &env_guard,
            secret.clone(),
            move |mut transport| async move {
                let msg = transport.recv_msg::<ClientMessage>().await.unwrap();
                let _ = tx.send(msg);
                transport
                    .send_msg(&ClientResponse::InviteRevoked {
                        invite_id: "inv-burn-1".to_string(),
                    })
                    .await
                    .unwrap();
            },
        )
        .await;

        crate::connect::with_client_v3_auth(None, async {
            revoke_invite_best_effort(&addr, Some(&secret), "inv-burn-1").await;
        })
        .await;
        server.await.unwrap();

        match rx.await.unwrap() {
            Some(ClientMessage::RevokeInvite { invite_id }) => {
                assert_eq!(invite_id, "inv-burn-1");
            }
            other => panic!("expected RevokeInvite, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn find_pending_enrollment_polls_and_enforces_invite_and_master_fingerprint() {
        let env_guard = crate::test_env_lock::lock_read_async().await;
        let secret = ClusterSecret::from_bytes(&[0x42u8; 32]).unwrap();

        // 1. Poll 1 returns only an unrelated pending entry; poll 2 returns both the distraction
        //    and the target pending entry. Proves polling retries past poll 1 and matches exact
        //    pending_id.
        let (addr_ok, srv_ok) =
            spawn_mock_pair_master(&env_guard, secret.clone(), |mut transport| async move {
                let unrelated = sample_pending("pend-other", "inv-other", "fp-other");
                let wanted = sample_pending("pend-target", "inv-1", "fp-master");

                let req1 = transport.recv_msg::<ClientMessage>().await.unwrap();
                assert!(matches!(req1, Some(ClientMessage::ListPendingEnrollments)));
                transport
                    .send_msg(&ClientResponse::PendingEnrollmentsList {
                        pending: vec![unrelated.clone()],
                    })
                    .await
                    .unwrap();

                let req2 = transport.recv_msg::<ClientMessage>().await.unwrap();
                assert!(matches!(req2, Some(ClientMessage::ListPendingEnrollments)));
                transport
                    .send_msg(&ClientResponse::PendingEnrollmentsList {
                        pending: vec![unrelated, wanted],
                    })
                    .await
                    .unwrap();
            })
            .await;

        let found = crate::connect::with_client_v3_auth(None, async {
            find_pending_enrollment(&addr_ok, Some(&secret), "pend-target", "inv-1", "fp-master")
                .await
        })
        .await
        .expect("delayed matching pending enrollment must succeed");
        srv_ok.await.unwrap();
        assert_eq!(found.pending_id, "pend-target");
        assert_eq!(found.invite_id, "inv-1");
        assert_eq!(found.master_fingerprint, "fp-master");

        // 2. Invite ID mismatch must be rejected.
        let (addr_inv, srv_inv) =
            spawn_mock_pair_master(&env_guard, secret.clone(), |mut transport| async move {
                let _ = transport.recv_msg::<ClientMessage>().await.unwrap();
                transport
                    .send_msg(&ClientResponse::PendingEnrollmentsList {
                        pending: vec![sample_pending("pend-target", "inv-WRONG", "fp-master")],
                    })
                    .await
                    .unwrap();
            })
            .await;

        let inv_err = crate::connect::with_client_v3_auth(None, async {
            find_pending_enrollment(
                &addr_inv,
                Some(&secret),
                "pend-target",
                "inv-1",
                "fp-master",
            )
            .await
        })
        .await
        .expect_err("wrong invite_id must fail")
        .to_string();
        srv_inv.await.unwrap();
        assert!(
            inv_err.contains("different invite"),
            "unexpected invite mismatch error: {inv_err}"
        );

        // 3. Master fingerprint mismatch must be rejected (MITM guard).
        let (addr_fp, srv_fp) =
            spawn_mock_pair_master(&env_guard, secret.clone(), |mut transport| async move {
                let _ = transport.recv_msg::<ClientMessage>().await.unwrap();
                transport
                    .send_msg(&ClientResponse::PendingEnrollmentsList {
                        pending: vec![sample_pending("pend-target", "inv-1", "fp-EVIL")],
                    })
                    .await
                    .unwrap();
            })
            .await;

        let fp_err = crate::connect::with_client_v3_auth(None, async {
            find_pending_enrollment(&addr_fp, Some(&secret), "pend-target", "inv-1", "fp-master")
                .await
        })
        .await
        .expect_err("wrong master_fingerprint must fail")
        .to_string();
        srv_fp.await.unwrap();
        assert!(
            fp_err.contains("master fingerprint mismatch"),
            "unexpected fp mismatch error: {fp_err}"
        );

        // 4. Master error response is surfaced immediately.
        let (addr_err, srv_err) =
            spawn_mock_pair_master(&env_guard, secret.clone(), |mut transport| async move {
                let _ = transport.recv_msg::<ClientMessage>().await.unwrap();
                transport
                    .send_msg(&ClientResponse::Error {
                        message: "admin scope required".to_string(),
                    })
                    .await
                    .unwrap();
            })
            .await;

        let master_err = crate::connect::with_client_v3_auth(None, async {
            find_pending_enrollment(
                &addr_err,
                Some(&secret),
                "pend-target",
                "inv-1",
                "fp-master",
            )
            .await
        })
        .await
        .expect_err("master Error must fail")
        .to_string();
        srv_err.await.unwrap();
        assert!(
            master_err.contains("admin scope required"),
            "unexpected master error: {master_err}"
        );
    }

    #[tokio::test]
    async fn test129_pair_mock_master_read_lock_excludes_concurrent_wire_codec_mutation() {
        let secret = ClusterSecret::from_bytes(&[0x43u8; 32]).unwrap();
        let writer = tokio::spawn(async {
            let _write = crate::test_env_lock::lock_async().await;
            let _xml = crate::test_env_lock::ScopedEnvVar::set("RUSTY_GRID_WIRE_CODEC", "xml");
            tokio::task::yield_now().await;
        });
        let reader = tokio::spawn(async move {
            let env_guard = crate::test_env_lock::lock_read_async().await;
            let (addr, srv) =
                spawn_mock_pair_master(&env_guard, secret.clone(), |mut transport| async move {
                    let _ = transport.recv_msg::<ClientMessage>().await.unwrap();
                    transport
                        .send_msg(&ClientResponse::PendingEnrollmentsList {
                            pending: vec![sample_pending("pend-129", "inv-129", "fp-129")],
                        })
                        .await
                        .unwrap();
                })
                .await;
            let found = crate::connect::with_client_v3_auth(None, async {
                find_pending_enrollment(&addr, Some(&secret), "pend-129", "inv-129", "fp-129").await
            })
            .await
            .expect(
                "read-locked pair test must never observe concurrent RUSTY_GRID_WIRE_CODEC=xml",
            );
            srv.await.unwrap();
            assert_eq!(found.pending_id, "pend-129");
        });
        let (w, r) = tokio::join!(writer, reader);
        w.unwrap();
        r.unwrap();
    }

    #[tokio::test]
    async fn ma3_pair_parsers_and_partial_frame_header_reject_malformed_inputs() {
        // parse_pair_host error branches: missing colon, empty port, negative/non-numeric/overflow
        // port, bracketed IPv6 without port or overflow port, IPv4 port 0.
        for bad in [
            "127.0.0.1",
            "studio.local",
            "studio.local:",
            "studio.local:-1",
            "studio.local:abc",
            "studio.local:65536",
            "127.0.0.1:0",
            "[::1]",
            "[::1]:65536",
            "host\tname:51234",
            "host\nname:51234",
        ] {
            assert!(
                parse_pair_host(bad).is_err(),
                "parse_pair_host({bad:?}) must fail"
            );
        }
        assert_eq!(parse_pair_host("[::1]:51234").unwrap(), "[::1]:51234");

        // Serde error paths on untrusted PairDiscoveryQuery, PairDiscoveryReply, and
        // PairPendingNotice JSON payloads (truncated, wrong types, integer overflow, missing keys).
        for bad_query in [
            "",
            "[]",
            "{}",
            r#"{"kind":"oxs-pair-query","v":256,"nameplate":1}"#,
            r#"{"kind":"oxs-pair-query","v":1,"nameplate":65536}"#,
            r#"{"kind":"oxs-pair-query","v":1,"nameplate":-1}"#,
            r#"{"kind":123,"v":1,"nameplate":1}"#,
        ] {
            assert!(
                serde_json::from_str::<PairDiscoveryQuery>(bad_query).is_err(),
                "bad PairDiscoveryQuery must fail: {bad_query}"
            );
        }
        for bad_reply in [
            "",
            "{}",
            r#"{"kind":"oxs-pair","v":1,"nameplate":1}"#,
            r#"{"kind":"oxs-pair","v":1,"nameplate":1,"port":65536}"#,
            r#"{"kind":"oxs-pair","v":1,"nameplate":1,"port":"51234"}"#,
        ] {
            assert!(
                serde_json::from_str::<PairDiscoveryReply>(bad_reply).is_err(),
                "bad PairDiscoveryReply must fail: {bad_reply}"
            );
        }
        for bad_notice in [
            "",
            "{}",
            r#"{"pending_id":"p1","pairing_code":"123456"}"#,
            r#"{"pending_id":42,"pairing_code":"123456","master_fingerprint":"fp"}"#,
        ] {
            assert!(
                serde_json::from_str::<PairPendingNotice>(bad_notice).is_err(),
                "bad PairPendingNotice must fail: {bad_notice}"
            );
        }

        // Partial 4-byte length prefix (EOF after 2 bytes) must fail as Closed cleanly.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let err = recv_frame_with_timeout(&mut s, Duration::from_secs(2))
                .await
                .unwrap_err();
            assert!(matches!(err, FrameIoError::Closed));
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&[0x00, 0x00]).await.unwrap();
        client.flush().await.unwrap();
        drop(client);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn discover_inviter_handles_duration_max_without_panicking() {
        let inviter_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = inviter_udp.local_addr().unwrap().port();
        let code = PairCode::parse("77-rocket-violin").unwrap();

        let responder = tokio::spawn(async move {
            let mut buf = [0u8; MAX_PAIR_MESSAGE_BYTES];
            if let Ok((n, peer)) = inviter_udp.recv_from(&mut buf).await {
                handle_udp_discovery_packet(&inviter_udp, &buf[..n], peer, 77, 45_200).await;
            }
        });

        let resolved = discover_inviter_tcp_addr(
            &code,
            None,
            udp_port,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Duration::MAX,
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert_eq!(resolved, "127.0.0.1:45200");
    }

    #[tokio::test]
    async fn discover_inviter_zero_timeout_fails_promptly_without_sending() {
        let observer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = observer.local_addr().unwrap().port();
        let code = PairCode::parse("77-rocket-violin").unwrap();

        let err = discover_inviter_tcp_addr(
            &code,
            None,
            udp_port,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no inviter answered"));

        let mut buf = [0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(40), observer.recv_from(&mut buf))
                .await
                .is_err(),
            "Duration::ZERO discovery must not emit UDP queries"
        );
    }

    #[tokio::test]
    async fn discover_inviter_does_not_spin_on_unbound_peer_icmp_reset() {
        // Bind then drop a loopback UDP socket so `dead_addr` has no listener; on Windows sending
        // a UDP packet to an unbound loopback port yields WSAECONNRESET (10054) on the next
        // recv_from, which previously broke the 1s wait loop and spun hundreds of times.
        let dead_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_sock.local_addr().unwrap();
        drop(dead_sock);

        let responder_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let responder_addr = responder_sock.local_addr().unwrap();
        let code = PairCode::parse("77-rocket-violin").unwrap();

        let responder = tokio::spawn(async move {
            let mut buf = [0u8; MAX_PAIR_MESSAGE_BYTES];
            let mut count = 0usize;
            let mut first_peer = None;
            let mut first_pkt = Vec::new();
            let stop_at = Instant::now() + Duration::from_millis(180);
            while Instant::now() < stop_at {
                let rem = stop_at.saturating_duration_since(Instant::now());
                match tokio::time::timeout(rem, responder_sock.recv_from(&mut buf)).await {
                    Ok(Ok((n, peer))) => {
                        count += 1;
                        if first_peer.is_none() {
                            first_peer = Some(peer);
                            first_pkt = buf[..n].to_vec();
                        }
                    }
                    _ => break,
                }
            }
            if let Some(peer) = first_peer {
                handle_udp_discovery_packet(&responder_sock, &first_pkt, peer, 77, 45_201).await;
            }
            count
        });

        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let resolved = discover_inviter_over_targets(
            &code,
            &client_sock,
            &[dead_addr, responder_addr],
            responder_addr.port(),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let received_queries = responder.await.unwrap();
        assert_eq!(resolved, "127.0.0.1:45201");
        assert!(
            received_queries <= 2,
            "UDP discovery must not spin on ICMP reset: responder received {received_queries} queries in 180ms (expected <= 2)"
        );
    }

    #[test]
    fn transient_udp_recv_err_classification_matches_icmp_and_non_transient_errors() {
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::WouldBlock,
        ] {
            assert!(is_transient_udp_recv_err(&std::io::Error::new(kind, "t")));
        }
        assert!(is_transient_udp_recv_err(
            &std::io::Error::from_raw_os_error(10054)
        ));
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::NotFound,
        ] {
            assert!(!is_transient_udp_recv_err(&std::io::Error::new(kind, "nt")));
        }
    }
}
