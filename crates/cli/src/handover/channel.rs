//! SPAKE2 short-code control channel (`oxs-handover-*` labels, D2) and `cluster_auth` (`0x04`
//! AEAD) data-plane transport + BLAKE3-verified blob transfer routines (`blob_transfer.rs`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::hmac;
use rusty_grid_core::blob::{BlobHasher, BlobId};
use rusty_grid_core::blob_transfer::{
    check_chunk_len, missing_blobs, BlobChannel, BlobError, BlobReply, BlobRequest,
    BLOB_CHUNK_BYTES,
};
use rusty_grid_core::cluster_auth::{client_handshake, server_handshake, ClusterSecret};
use rusty_grid_core::discovery::get_subnet_broadcast_ip;
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::protocol::{EndpointRole, MessageTransport, WireCodec};
use rusty_grid_core::task::Bytes;
use rusty_grid_master::store::blob_object_path;
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Mutex;
use tokio::time::Instant;
use zeroize::Zeroize;

use crate::wordlist::PairCode;

use super::protocol::{
    DataMessage, GiverControlReply, TakerHello, HANDOVER_PROTOCOL_VERSION, HANDOVER_UDP_PORT,
    MAX_HANDOVER_CONTROL_BYTES,
};

/// Domain-separated SPAKE2 / HKDF / AEAD labels (`oxs-handover-*`, design 0127 D2).
/// Distinct from `oxs-pair-*` so an invite code can never start a handover.
const SPAKE2_IDENTITY_TAKER: &[u8] = b"oxs-handover-taker";
const SPAKE2_IDENTITY_GIVER: &[u8] = b"oxs-handover-giver";
const CONFIRM_LABEL_TAKER: &[u8] = b"oxs-handover-confirm-taker";
const CONFIRM_LABEL_GIVER: &[u8] = b"oxs-handover-confirm-giver";
const HKDF_SALT: &[u8] = b"oxs-handover-v1-aead-salt";
const HKDF_INFO_G2T: &[u8] = b"oxs-handover-v1-key-g2t";
const HKDF_INFO_T2G: &[u8] = b"oxs-handover-v1-key-t2g";
const HKDF_INFO_CHECK: &[u8] = b"oxs-handover-v1-check-digits";
const AAD_HELLO_V1: &[u8] = b"oxs-handover-v1-hello";
const AAD_REPLY_V1: &[u8] = b"oxs-handover-v1-reply";

const DISCOVERY_KIND_QUERY: &str = "oxs-handover-query";
const DISCOVERY_KIND_REPLY: &str = "oxs-handover";
const DISCOVERY_QUERY_INTERVAL: Duration = Duration::from_secs(1);

const ENV_HANDOVER_BIND_HOST: &str = "RUSTY_GRID_HANDOVER_BIND_HOST";
const ENV_HANDOVER_UDP_PORT: &str = "RUSTY_GRID_HANDOVER_UDP_PORT";

static BLOB_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HandoverDiscoveryQuery {
    kind: String,
    v: u8,
    nameplate: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HandoverDiscoveryReply {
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

struct KeyLen4;
impl KeyType for KeyLen4 {
    fn len(&self) -> usize {
        4
    }
}

pub(crate) struct HandoverSessionKeys {
    hmac_key: hmac::Key,
    pub k_g2t: [u8; 32],
    pub k_t2g: [u8; 32],
    /// Formatted 6-digit check code (`"NNN NNN"`), derived identically on both sides.
    pub check_digits: String,
}

impl Drop for HandoverSessionKeys {
    fn drop(&mut self) {
        self.k_g2t.zeroize();
        self.k_t2g.zeroize();
    }
}

/// Outcome of the giver-side SPAKE2 control exchange before user confirmation.
pub(crate) enum GiverSpakeOutcome {
    /// Pre-`msg_g` peer stalled or sent malformed SPAKE2 bytes; code is NOT burned.
    StallOrMalformed(String),
    /// Peer triggered `msg_g` and failed confirmation; code MUST be burned immediately.
    Burned,
    /// Mutual SPAKE2 proof succeeded; caller inspects `TakerHello`, asks `[y/N]`, and calls
    /// [`send_giver_control_reply`].
    Authenticated {
        hello: Box<TakerHello>,
        keys: Box<HandoverSessionKeys>,
        peer_ip: IpAddr,
        local_ip: IpAddr,
        stream: TcpStream,
    },
}

pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

pub(crate) fn handover_bind_ip() -> Result<IpAddr, String> {
    match std::env::var(ENV_HANDOVER_BIND_HOST) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<IpAddr>()
            .map_err(|e| format!("{ENV_HANDOVER_BIND_HOST} '{}' is invalid: {e}", raw.trim())),
        _ => Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
    }
}

pub(crate) fn handover_udp_port() -> Result<u16, String> {
    match std::env::var(ENV_HANDOVER_UDP_PORT) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("{ENV_HANDOVER_UDP_PORT} '{}' is invalid: {e}", raw.trim())),
        _ => Ok(HANDOVER_UDP_PORT),
    }
}

fn aead_nonce(seq: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..12].copy_from_slice(&seq.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

pub(crate) fn derive_handover_keys(key_k: &[u8]) -> GridResult<HandoverSessionKeys> {
    let prk = Salt::new(HKDF_SHA256, HKDF_SALT).extract(key_k);
    let mut k_g2t = [0u8; 32];
    let mut k_t2g = [0u8; 32];
    let mut check_raw = [0u8; 4];

    prk.expand(&[HKDF_INFO_G2T], KeyLen32)
        .and_then(|okm| okm.fill(&mut k_g2t))
        .map_err(|_| GridError::Config("HKDF expand failed for handover g2t key".into()))?;
    prk.expand(&[HKDF_INFO_T2G], KeyLen32)
        .and_then(|okm| okm.fill(&mut k_t2g))
        .map_err(|_| GridError::Config("HKDF expand failed for handover t2g key".into()))?;
    prk.expand(&[HKDF_INFO_CHECK], KeyLen4)
        .and_then(|okm| okm.fill(&mut check_raw))
        .map_err(|_| GridError::Config("HKDF expand failed for handover check digits".into()))?;

    let num = u32::from_be_bytes(check_raw) % 1_000_000;
    let check_digits = format!("{:03} {:03}", num / 1000, num % 1000);

    Ok(HandoverSessionKeys {
        hmac_key: hmac::Key::new(hmac::HMAC_SHA256, key_k),
        k_g2t,
        k_t2g,
        check_digits,
    })
}

fn seal_aead(key_bytes: &[u8; 32], seq: u64, aad: &[u8], plaintext: &[u8]) -> GridResult<Vec<u8>> {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
        .map_err(|_| GridError::Config("failed to initialize handover AEAD key".into()))?;
    let key = LessSafeKey::new(unbound);
    let mut buf = plaintext.to_vec();
    key.seal_in_place_append_tag(aead_nonce(seq), Aad::from(aad), &mut buf)
        .map_err(|_| GridError::Config("handover AEAD encryption failed".into()))?;
    if buf.len() > MAX_HANDOVER_CONTROL_BYTES {
        return Err(GridError::Config(format!(
            "handover control message ({} bytes) exceeds limit",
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
        .map_err(|_| GridError::Config("failed to initialize handover AEAD key".into()))?;
    let key = LessSafeKey::new(unbound);
    key.open_in_place(aead_nonce(seq), Aad::from(aad), ciphertext)
        .map(|slice| &*slice)
        .map_err(|_| GridError::Config("handover AEAD authentication failed".into()))
}

async fn send_control_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    data: &[u8],
    timeout: Duration,
) -> GridResult<()> {
    if data.is_empty() || data.len() > MAX_HANDOVER_CONTROL_BYTES {
        return Err(GridError::Config(
            "invalid handover control frame size".into(),
        ));
    }
    let len_bytes = (data.len() as u32).to_be_bytes();
    tokio::time::timeout(timeout, async {
        stream.write_all(&len_bytes).await?;
        stream.write_all(data).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| GridError::Timeout {
        operation: "handover control write".into(),
        duration_secs: timeout.as_secs(),
    })?
    .map_err(GridError::Io)
}

async fn recv_control_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    timeout: Duration,
) -> GridResult<Vec<u8>> {
    tokio::time::timeout(timeout, async {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_HANDOVER_CONTROL_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("handover control frame length {len} out of bounds"),
            ));
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await?;
        Ok(buf)
    })
    .await
    .map_err(|_| GridError::Timeout {
        operation: "handover control read".into(),
        duration_secs: timeout.as_secs(),
    })?
    .map_err(GridError::Io)
}

/// Runs the giver side of the SPAKE2 handshake and decrypts `TakerHello` (step 1).
pub(crate) async fn run_giver_spake2(
    mut stream: TcpStream,
    code: &PairCode,
    step_timeout: Duration,
) -> GiverSpakeOutcome {
    let peer_ip = match stream.peer_addr() {
        Ok(a) => normalize_ip(a.ip()),
        Err(e) => return GiverSpakeOutcome::StallOrMalformed(e.to_string()),
    };
    let local_ip = match stream.local_addr() {
        Ok(a) => normalize_ip(a.ip()),
        Err(e) => return GiverSpakeOutcome::StallOrMalformed(e.to_string()),
    };

    let msg_t = match recv_control_frame(&mut stream, step_timeout).await {
        Ok(b) => b,
        Err(e) => return GiverSpakeOutcome::StallOrMalformed(e.to_string()),
    };
    let pw = Password::new(code.spake2_password());
    let (state, msg_g) = Spake2::<Ed25519Group>::start_b(
        &pw,
        &Identity::new(SPAKE2_IDENTITY_TAKER),
        &Identity::new(SPAKE2_IDENTITY_GIVER),
    );
    let key_k = match state.finish(&msg_t) {
        Ok(k) => k,
        Err(e) => {
            return GiverSpakeOutcome::StallOrMalformed(format!(
                "invalid initial SPAKE2 probe: {e:?}"
            ))
        }
    };
    let keys = match derive_handover_keys(&key_k) {
        Ok(k) => k,
        Err(e) => return GiverSpakeOutcome::StallOrMalformed(e.to_string()),
    };

    // Burn rule armed once `msg_g` is transmitted (design 0052 D3 / design 0127 D2).
    if send_control_frame(&mut stream, &msg_g, step_timeout)
        .await
        .is_err()
    {
        return GiverSpakeOutcome::Burned;
    }
    let Ok(confirm_t) = recv_control_frame(&mut stream, step_timeout).await else {
        return GiverSpakeOutcome::Burned;
    };
    if hmac::verify(&keys.hmac_key, CONFIRM_LABEL_TAKER, &confirm_t).is_err() {
        return GiverSpakeOutcome::Burned;
    }

    let confirm_g = hmac::sign(&keys.hmac_key, CONFIRM_LABEL_GIVER);
    if send_control_frame(&mut stream, confirm_g.as_ref(), step_timeout)
        .await
        .is_err()
    {
        return GiverSpakeOutcome::Burned;
    }

    let Ok(mut sealed_hello) = recv_control_frame(&mut stream, step_timeout).await else {
        return GiverSpakeOutcome::Burned;
    };
    let Ok(plain_hello) = open_aead(&keys.k_t2g, 0, AAD_HELLO_V1, &mut sealed_hello) else {
        return GiverSpakeOutcome::Burned;
    };
    let Ok(hello) = serde_json::from_slice::<TakerHello>(plain_hello) else {
        return GiverSpakeOutcome::Burned;
    };

    GiverSpakeOutcome::Authenticated {
        hello: Box::new(hello),
        keys: Box::new(keys),
        peer_ip,
        local_ip,
        stream,
    }
}

/// Encrypts and sends the giver's single control reply (`Accepted` with the 32-byte handover
/// secret, or `Refused`) over the SPAKE2-AEAD channel.
pub(crate) async fn send_giver_control_reply(
    stream: &mut TcpStream,
    keys: &HandoverSessionKeys,
    reply: &GiverControlReply,
    step_timeout: Duration,
) -> GridResult<()> {
    let mut plain = serde_json::to_vec(reply)?;
    let sealed = seal_aead(&keys.k_g2t, 0, AAD_REPLY_V1, &plain);
    plain.zeroize();
    send_control_frame(stream, &sealed?, step_timeout).await
}

/// Runs the taker side of the SPAKE2 exchange, sends `TakerHello`, invokes `on_check_digits` to
/// display the 6-digit check code, and awaits the giver's `GiverControlReply`.
pub(crate) async fn run_taker_spake2<F>(
    mut stream: TcpStream,
    code: &PairCode,
    hello: &TakerHello,
    step_timeout: Duration,
    decision_timeout: Duration,
    on_check_digits: F,
) -> GridResult<(GiverControlReply, IpAddr)>
where
    F: FnOnce(&str),
{
    let peer_ip = normalize_ip(stream.peer_addr().map_err(GridError::Io)?.ip());
    let pw = Password::new(code.spake2_password());
    let (state, msg_t) = Spake2::<Ed25519Group>::start_a(
        &pw,
        &Identity::new(SPAKE2_IDENTITY_TAKER),
        &Identity::new(SPAKE2_IDENTITY_GIVER),
    );
    send_control_frame(&mut stream, &msg_t, step_timeout).await?;
    let msg_g = recv_control_frame(&mut stream, step_timeout).await?;
    let key_k = state
        .finish(&msg_g)
        .map_err(|e| GridError::AuthFailed(format!("SPAKE2 key agreement failed: {e:?}")))?;
    let keys = derive_handover_keys(&key_k)?;

    let confirm_t = hmac::sign(&keys.hmac_key, CONFIRM_LABEL_TAKER);
    send_control_frame(&mut stream, confirm_t.as_ref(), step_timeout).await?;
    let confirm_g = recv_control_frame(&mut stream, step_timeout)
        .await
        .map_err(|_| {
            GridError::AuthFailed(
                "handover code rejected by old master (check that the two words match)".into(),
            )
        })?;
    hmac::verify(&keys.hmac_key, CONFIRM_LABEL_GIVER, &confirm_g).map_err(|_| {
        GridError::AuthFailed("handover confirmation from old master did not match".into())
    })?;

    on_check_digits(&keys.check_digits);

    let plain_hello = serde_json::to_vec(hello)?;
    let sealed_hello = seal_aead(&keys.k_t2g, 0, AAD_HELLO_V1, &plain_hello)?;
    send_control_frame(&mut stream, &sealed_hello, step_timeout).await?;

    let mut sealed_reply = recv_control_frame(&mut stream, decision_timeout).await?;
    let plain_reply = open_aead(&keys.k_g2t, 0, AAD_REPLY_V1, &mut sealed_reply)?;
    let reply: GiverControlReply = serde_json::from_slice(plain_reply)?;
    Ok((reply, peer_ip))
}

/// Answers one incoming UDP handover discovery packet if its nameplate matches.
pub(crate) async fn handle_handover_udp_packet(
    sock: &UdpSocket,
    packet: &[u8],
    peer: SocketAddr,
    nameplate: u16,
    tcp_port: u16,
) {
    let Ok(query) = serde_json::from_slice::<HandoverDiscoveryQuery>(packet) else {
        return;
    };
    if query.kind != DISCOVERY_KIND_QUERY
        || query.v != HANDOVER_PROTOCOL_VERSION
        || query.nameplate != nameplate
    {
        return;
    }
    if let Ok(reply) = serde_json::to_vec(&HandoverDiscoveryReply {
        kind: DISCOVERY_KIND_REPLY.to_string(),
        v: HANDOVER_PROTOCOL_VERSION,
        nameplate,
        port: tcp_port,
    }) {
        let _ = sock.send_to(&reply, peer).await;
    }
}

/// Discovers the giver's handover control TCP address via LAN UDP broadcast or explicit `--host`.
pub(crate) async fn discover_giver_control_addr(
    code: &PairCode,
    explicit_host: Option<&str>,
    udp_port: u16,
    bind_host: IpAddr,
    timeout: Duration,
) -> GridResult<String> {
    if let Some(host) = explicit_host {
        let trimmed = host.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return Err(GridError::Config(
                "--host must be HOST:PORT (for example 192.168.1.5:51234)".into(),
            ));
        }
        return Ok(trimmed.to_string());
    }

    let loopback_only = bind_host.is_loopback();
    let bind_addr = if loopback_only {
        SocketAddr::new(bind_host, 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let sock = UdpSocket::bind(bind_addr).await.map_err(GridError::Io)?;
    if !loopback_only {
        let _ = sock.set_broadcast(true);
    }

    let targets = build_udp_targets(bind_host, udp_port);
    let query = serde_json::to_vec(&HandoverDiscoveryQuery {
        kind: DISCOVERY_KIND_QUERY.to_string(),
        v: HANDOVER_PROTOCOL_VERSION,
        nameplate: code.nameplate,
    })?;
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 2048];

    loop {
        for target in &targets {
            let _ = sock.send_to(&query, target).await;
        }
        let wait_until = (Instant::now() + DISCOVERY_QUERY_INTERVAL).min(deadline);
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(GridError::Timeout {
                    operation: format!(
                        "discover handover giver nameplate {} on UDP port {udp_port} (pass --host HOST:PORT if broadcasts are blocked)",
                        code.nameplate
                    ),
                    duration_secs: timeout.as_secs(),
                });
            }
            if now >= wait_until {
                break;
            }
            match tokio::time::timeout(wait_until - now, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, src))) => {
                    if let Some(reply) = serde_json::from_slice::<HandoverDiscoveryReply>(&buf[..n])
                        .ok()
                        .filter(|r| {
                            r.kind == DISCOVERY_KIND_REPLY
                                && r.v == HANDOVER_PROTOCOL_VERSION
                                && r.nameplate == code.nameplate
                                && r.port != 0
                        })
                    {
                        return Ok(SocketAddr::new(normalize_ip(src.ip()), reply.port).to_string());
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
    }
}

fn build_udp_targets(bind_host: IpAddr, udp_port: u16) -> Vec<SocketAddr> {
    if bind_host.is_loopback() {
        return vec![SocketAddr::new(bind_host, udp_port)];
    }
    let candidates = [
        IpAddr::V4(Ipv4Addr::BROADCAST),
        get_subnet_broadcast_ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    ];
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|ip| seen.insert(*ip))
        .map(|ip| SocketAddr::new(ip, udp_port))
        .collect()
}

/// Accepts the giver's data-plane TCP connection and establishes `cluster_auth` (`0x04` AEAD).
///
/// Retries until `timeout` expires if a stray connection (such as a port scan) sends malformed
/// bytes, disconnects early, or fails the one-time handover secret handshake.
pub(crate) async fn accept_encrypted_data_channel(
    listener: &TcpListener,
    secret: &ClusterSecret,
    timeout: Duration,
) -> GridResult<MessageTransport<TcpStream>> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(GridError::Timeout {
                operation: "accept handover data connection".into(),
                duration_secs: timeout.as_secs(),
            });
        }
        let (stream, peer) = tokio::time::timeout(remaining, listener.accept())
            .await
            .map_err(|_| GridError::Timeout {
                operation: "accept handover data connection".into(),
                duration_secs: timeout.as_secs(),
            })?
            .map_err(GridError::Io)?;
        let _ = rusty_grid_core::transport::configure_tcp_stream(&stream);
        let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
        let hs_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5));
        if hs_timeout.is_zero() {
            return Err(GridError::Timeout {
                operation: "handover data-channel server handshake".into(),
                duration_secs: timeout.as_secs(),
            });
        }
        match tokio::time::timeout(hs_timeout, server_handshake(&mut transport, secret)).await {
            Ok(Ok(session_key)) => {
                transport.enable_encryption(&session_key, EndpointRole::Server);
                return Ok(transport);
            }
            Ok(Err(e)) => {
                tracing::debug!(
                    %peer,
                    error = %e,
                    "Ignoring failed handshake on handover data port; continuing to wait for taker"
                );
            }
            Err(_) => {
                tracing::debug!(
                    %peer,
                    "Ignoring stalled connection on handover data port; continuing to wait for taker"
                );
            }
        }
    }
}

/// Dials the giver's data-plane TCP listener and establishes `cluster_auth` (`0x04` AEAD),
/// returning both the encrypted transport and the local socket IP address.
pub(crate) async fn connect_encrypted_data_channel(
    addr: SocketAddr,
    secret: &ClusterSecret,
    timeout: Duration,
) -> GridResult<(MessageTransport<TcpStream>, IpAddr)> {
    let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| GridError::Timeout {
            operation: format!("connect handover data port {addr}"),
            duration_secs: timeout.as_secs(),
        })?
        .map_err(GridError::Io)?;
    let _ = rusty_grid_core::transport::configure_tcp_stream(&stream);
    let local_ip = normalize_ip(stream.local_addr().map_err(GridError::Io)?.ip());
    let mut transport = MessageTransport::with_codec(stream, WireCodec::Bincode);
    let session_key = tokio::time::timeout(timeout, client_handshake(&mut transport, secret))
        .await
        .map_err(|_| GridError::Timeout {
            operation: "handover data-channel client handshake".into(),
            duration_secs: timeout.as_secs(),
        })??;
    transport.enable_encryption(&session_key, EndpointRole::Client);
    Ok((transport, local_ip))
}

/// Sends one `DataMessage` over the encrypted data channel with a bounded timeout.
pub(crate) async fn send_data_msg(
    transport: &mut MessageTransport<TcpStream>,
    msg: &DataMessage,
    timeout: Duration,
) -> GridResult<()> {
    tokio::time::timeout(timeout, transport.send_msg(msg))
        .await
        .map_err(|_| GridError::Timeout {
            operation: "send handover data frame".into(),
            duration_secs: timeout.as_secs(),
        })??;
    Ok(())
}

/// Receives one `DataMessage` over the encrypted data channel with a bounded timeout.
pub(crate) async fn recv_data_msg(
    transport: &mut MessageTransport<TcpStream>,
    timeout: Duration,
) -> GridResult<DataMessage> {
    let opt = tokio::time::timeout(timeout, transport.recv_msg::<DataMessage>())
        .await
        .map_err(|_| GridError::Timeout {
            operation: "receive handover data frame".into(),
            duration_secs: timeout.as_secs(),
        })??;
    opt.ok_or(GridError::ConnectionClosed)
}

/// Adapter letting `rusty_grid_core::blob_transfer` operate over the encrypted handover channel.
pub(crate) struct HandoverBlobChannel<'a> {
    transport: Mutex<&'a mut MessageTransport<TcpStream>>,
    timeout: Duration,
}

impl<'a> HandoverBlobChannel<'a> {
    pub(crate) fn new(transport: &'a mut MessageTransport<TcpStream>, timeout: Duration) -> Self {
        Self {
            transport: Mutex::new(transport),
            timeout,
        }
    }
}

impl BlobChannel for HandoverBlobChannel<'_> {
    async fn call(&self, request: BlobRequest) -> Result<BlobReply, BlobError> {
        let mut guard = self.transport.lock().await;
        send_data_msg(&mut guard, &DataMessage::BlobReq(request), self.timeout)
            .await
            .map_err(|e| BlobError::Transport(e.to_string()))?;
        match recv_data_msg(&mut guard, self.timeout)
            .await
            .map_err(|e| BlobError::Transport(e.to_string()))?
        {
            DataMessage::BlobResp(reply) => Ok(reply),
            DataMessage::Abort { reason } => Err(BlobError::Refused(reason)),
            _ => Err(BlobError::Transport(
                "unexpected message while transferring handover blobs".into(),
            )),
        }
    }
}

/// Streams all blobs in `ids` present under `blob_dir` that the taker does not already hold.
pub(crate) async fn push_missing_blobs(
    transport: &mut MessageTransport<TcpStream>,
    blob_dir: &Path,
    ids: &[BlobId],
    timeout: Duration,
) -> GridResult<u64> {
    let present: Vec<BlobId> = ids
        .iter()
        .copied()
        .filter(|id| blob_object_path(blob_dir, id).is_file())
        .collect();
    if present.is_empty() {
        return Ok(0);
    }
    let channel = HandoverBlobChannel::new(transport, timeout);
    let missing = missing_blobs(&channel, &present)
        .await
        .map_err(|e| GridError::Storage(format!("handover blob check failed: {e}")))?;
    let mut bytes_sent = 0u64;
    for id in missing {
        let path = blob_object_path(blob_dir, &id);
        let mut file = File::open(&path).map_err(GridError::Io)?;
        let total = file.metadata().map_err(GridError::Io)?.len();
        let mut offset = 0u64;
        let mut chunk_buf = vec![0u8; BLOB_CHUNK_BYTES];
        loop {
            let to_read = ((total - offset) as usize).min(BLOB_CHUNK_BYTES);
            let n = if to_read == 0 {
                0
            } else {
                file.seek(SeekFrom::Start(offset)).map_err(GridError::Io)?;
                read_exact_or_eof(&mut file, &mut chunk_buf[..to_read]).map_err(GridError::Io)?
            };
            let reply = channel
                .call(BlobRequest::Write {
                    id,
                    total_size: total,
                    offset,
                    data: Bytes(chunk_buf[..n].to_vec().into()),
                })
                .await
                .map_err(|e| GridError::Storage(format!("handover blob upload failed: {e}")))?;
            match reply {
                BlobReply::Written {
                    received, complete, ..
                } => {
                    offset = received;
                    bytes_sent = bytes_sent.saturating_add(n as u64);
                    if complete {
                        break;
                    }
                }
                BlobReply::Failed { message } => {
                    return Err(GridError::Storage(format!(
                        "taker refused blob {id}: {message}"
                    )));
                }
                other => {
                    return Err(GridError::Storage(format!(
                        "unexpected blob reply for {id}: {other:?}"
                    )));
                }
            }
        }
    }
    Ok(bytes_sent)
}

fn read_exact_or_eof(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let n = file.read(&mut buf[done..])?;
        if n == 0 {
            break;
        }
        done += n;
    }
    Ok(done)
}

/// Active blob upload staged into `<incoming_dir>/blobs/tmp/` until verified by BLAKE3.
struct StagedBlobUpload {
    tmp_path: PathBuf,
    file: File,
    hasher: BlobHasher,
    received: u64,
    total: u64,
}

/// Taker-side blob receiver: processes `DataMessage::BlobReq` messages, verifies every blob's
/// BLAKE3 hash before installing into `<blob_dir>/objects/<xx>/<hex>`, and returns the first
/// non-blob `DataMessage` (`PreCopyDone`, `InstallBundle`, or `Abort`).
pub(crate) async fn receive_blobs_until_control(
    transport: &mut MessageTransport<TcpStream>,
    blob_dir: &Path,
    timeout: Duration,
) -> GridResult<DataMessage> {
    let mut uploads: HashMap<BlobId, StagedBlobUpload> = HashMap::new();
    let result = loop {
        match recv_data_msg(transport, timeout).await? {
            DataMessage::BlobReq(req) => {
                let reply = handle_taker_blob_req(blob_dir, &mut uploads, req);
                send_data_msg(transport, &DataMessage::BlobResp(reply), timeout).await?;
            }
            other => break Ok(other),
        }
    };
    for (_, up) in uploads {
        drop(up.file);
        let _ = fs::remove_file(&up.tmp_path);
    }
    result
}

fn handle_taker_blob_req(
    blob_dir: &Path,
    uploads: &mut HashMap<BlobId, StagedBlobUpload>,
    req: BlobRequest,
) -> BlobReply {
    match req {
        BlobRequest::Missing { ids } => {
            let missing = ids
                .into_iter()
                .filter(|id| !blob_object_path(blob_dir, id).is_file())
                .collect();
            BlobReply::Missing { ids: missing }
        }
        BlobRequest::Write {
            id,
            total_size,
            offset,
            data,
        } => match apply_taker_blob_chunk(blob_dir, uploads, id, total_size, offset, &data.0) {
            Ok((received, complete)) => BlobReply::Written {
                id,
                received,
                complete,
            },
            Err(message) => BlobReply::Failed { message },
        },
        BlobRequest::Read { .. } => BlobReply::Failed {
            message: "Read is not supported on handover taker receiver".into(),
        },
    }
}

fn apply_taker_blob_chunk(
    blob_dir: &Path,
    uploads: &mut HashMap<BlobId, StagedBlobUpload>,
    id: BlobId,
    total_size: u64,
    offset: u64,
    data: &[u8],
) -> Result<(u64, bool), String> {
    let dest = blob_object_path(blob_dir, &id);
    if dest.is_file() {
        let meta = fs::symlink_metadata(&dest).map_err(|e| e.to_string())?;
        if is_link_or_reparse(&meta) {
            return Err("refusing symlink in taker blob store".into());
        }
        if meta.len() == total_size {
            return Ok((total_size, true));
        }
        return Err(format!("existing blob {id} size mismatch"));
    }

    if offset == 0 && !uploads.contains_key(&id) {
        let tmp_dir = blob_dir.join("tmp");
        create_private_dir(&tmp_dir).map_err(|e| e.to_string())?;
        let seq = BLOB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = tmp_dir.join(format!("handover-{}-{seq}.part", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(&tmp_path).map_err(|e| e.to_string())?;
        uploads.insert(
            id,
            StagedBlobUpload {
                tmp_path,
                file,
                hasher: BlobHasher::new(),
                received: 0,
                total: total_size,
            },
        );
    }

    let up = uploads
        .get_mut(&id)
        .ok_or_else(|| format!("unexpected non-zero offset {offset} for unstarted blob {id}"))?;
    if up.total != total_size || up.received != offset {
        return Err(format!(
            "out-of-order chunk for blob {id}: expected offset {} / total {}, got {offset} / {total_size}",
            up.received, up.total
        ));
    }
    let remaining = up.total.saturating_sub(up.received);
    check_chunk_len(data.len(), remaining)?;
    up.file.write_all(data).map_err(|e| e.to_string())?;
    up.hasher.update(data);
    up.received = up.received.saturating_add(data.len() as u64);

    if up.received < up.total {
        return Ok((up.received, false));
    }

    let completed = uploads.remove(&id).expect("present");
    let computed = completed.hasher.finish();
    if computed != id {
        drop(completed.file);
        let _ = fs::remove_file(&completed.tmp_path);
        return Err(format!(
            "BLAKE3 mismatch for blob {id}: received {computed}"
        ));
    }
    completed.file.sync_all().map_err(|e| e.to_string())?;
    drop(completed.file);
    if let Some(parent) = dest.parent() {
        create_private_dir(parent).map_err(|e| e.to_string())?;
    }
    if let Err(e) = fs::rename(&completed.tmp_path, &dest) {
        let _ = fs::remove_file(&completed.tmp_path);
        return Err(format!("cannot install verified blob {id}: {e}"));
    }
    Ok((total_size, true))
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        rusty_grid_core::private_file::create_private_dir_all(dir)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::create_dir_all(dir)
    }
}
