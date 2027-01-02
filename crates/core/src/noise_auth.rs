//! Per-machine X25519 identity keys and the OXS-AUTH v3 (`Noise_IK_25519_ChaChaPoly_BLAKE2s`)
//! handshake (design record `docs/design/0051-machine-identity-and-invites.md`, ENROLL-1a).
//!
//! # Protocol (OXS-AUTH v3)
//!
//! All pre-authentication frames use `WIRE_FORMAT_AUTH` (`0x03`) and are capped at
//! [`PRE_AUTH_MAX_FRAME`] (1 KiB).
//!
//! ```text
//!   Client (Initiator, static key s_i)            Master (Responder, static key s_r)
//!   ----------------------------------            ----------------------------------
//!   1. [0x03][0x01 HELLO][0x03 (v3)][proto_ver: u32 BE][purpose ("member" | "enroll")]
//!      ----------------------------------------->
//!                                                 verify is_protocol_version_compatible(proto_ver)
//!                                                 verify purpose
//!   2. [0x03][0x06 NOISE_MSG1][Noise IK -> e, es, s, ss]
//!      (prologue = exact HELLO frame bytes)
//!      ----------------------------------------->
//!                                                 Noise IK read_message(msg1)
//!                                                 extract remote static key s_i
//!                                                 verify s_i is an admitted member
//!                                                 [0x03][0x07 NOISE_MSG2][Noise IK <- e, ee, se]
//!      <-----------------------------------------
//!   Noise Split() -> (k_i2r, k_r2i)               Noise Split() -> (k_i2r, k_r2i)
//!   session_key = HMAC-SHA256("oxs3-split-session-key", k_i2r || k_r2i)
//!   enable_encryption(session_key, Client)        enable_encryption(session_key, Server)
//!   3. First 0x04 AEAD transport record --------> decrypts under fresh Split() keys ->
//!                                                 peer is now treated as authenticated
//! ```
//!
//! Because Noise `IK` message 1 (`-> e, es, s, ss`) does not depend on the responder's ephemeral
//! key `e_r`, an attacker who recorded a genuine message 1 can replay it. However, the responder's
//! fresh `e_r` in message 2 mixes `ee = DH(e_i, e_r)` and `se = DH(s_i, e_r)` into the chaining
//! key before `Split()`, so a replayed message 1 cannot produce a valid `0x04` transport record.
//! The master therefore treats a v3 peer as authenticated **only after** its first encrypted
//! transport record decrypts ([`v3_server_confirm_first_record`]).

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use bytes::Bytes;
use ring::{digest, hmac};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::cluster_auth::{
    auth_frame, config_detail, error_from_reject, handshake_read_error, hex_decode, hex_encode,
    path_exists_no_follow, random_bytes, read_auth_file_bounded, recv_auth_frame, reject_peer,
    save_auth_file_atomic, send_reject, split_auth_frame, SecretByteBuf, AUTH_VERSION_V3,
    KIND_HELLO, KIND_REJECT, MAC_LEN, MAX_AUTH_FILE_BYTES, MAX_REJECT_REASON, PRE_AUTH_MAX_FRAME,
    REJECT_AUTH_FAILED, REJECT_AUTH_REQUIRED, REJECT_WRONG_MASTER_KEY,
};
use crate::error::{GridError, GridResult};
use crate::protocol::{
    format_incompatible_version_error, is_protocol_version_compatible, EndpointRole,
    MessageTransport, ProtocolError, WireCodec, PROTOCOL_VERSION_CURRENT,
};

/// Length in bytes of an X25519 private or public key.
pub const KEY_LEN: usize = 32;

/// Number of leading lowercase hex characters of `SHA-256(public_key)` used as a member ID.
pub const MEMBER_ID_HEX_LEN: usize = 16;

/// Noise handshake pattern for OXS-AUTH v3.
pub const NOISE_PATTERN: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Default file name for a node's X25519 private key inside `~/.oxideswarm/`.
pub const NODE_KEY_FILE_NAME: &str = "node.key";

/// Default file name for the master's X25519 private key inside `~/.oxideswarm/` or `--state-dir`.
pub const MASTER_NOISE_KEY_FILE_NAME: &str = "master_noise.key";

/// Environment variable holding the pinned master v3 public key as 64 hex characters.
pub const ENV_MASTER_KEY: &str = "RUSTY_GRID_MASTER_KEY";

/// Pre-auth frame kind for Noise IK message 1 (`-> e, es, s, ss`).
pub(crate) const KIND_NOISE_MSG1: u8 = 0x06;

/// Pre-auth frame kind for Noise IK message 2 (`<- e, ee, se`).
pub(crate) const KIND_NOISE_MSG2: u8 = 0x07;

/// Maximum frame size (64 KiB) accepted for the first encrypted OXS-AUTH v3 transport record
/// before the peer has proven liveness on the `Split()` session key.
pub const V3_FIRST_RECORD_MAX_FRAME: usize = 64 * 1024;

/// Domain-separation label used to derive the 32-byte record-layer `session_key` from the two raw
/// directional `Split()` keys `(k_i2r, k_r2i)` produced by `snow`.
const LABEL_V3_SESSION_KEY: &[u8] = b"oxs3-split-session-key";

/// Formats 16 lowercase hex characters into 4 hyphen-separated groups (`xxxx-xxxx-xxxx-xxxx`).
pub fn format_fingerprint(member_id: &str) -> String {
    debug_assert_eq!(member_id.len(), MEMBER_ID_HEX_LEN);
    format!(
        "{}-{}-{}-{}",
        &member_id[0..4],
        &member_id[4..8],
        &member_id[8..12],
        &member_id[12..16]
    )
}

/// Computes the 16-hex-character member ID (`first 16 hex chars of SHA-256(public_key)`).
pub fn compute_member_id(public_key: &[u8; KEY_LEN]) -> String {
    let digest = digest::digest(&digest::SHA256, public_key);
    hex_encode(&digest.as_ref()[..8])
}

/// Computes the human-readable fingerprint (`xxxx-xxxx-xxxx-xxxx`) of `public_key`.
pub fn compute_fingerprint(public_key: &[u8; KEY_LEN]) -> String {
    format_fingerprint(&compute_member_id(public_key))
}

/// Computes the 8-byte SHA-256 checksum (16 lowercase hex characters) over an invite's
/// base64url payload string (design 0051 D3).
pub fn invite_payload_check_hex(payload_text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, payload_text.as_bytes());
    hex_encode(&digest.as_ref()[..8])
}

/// An X25519 public key (32 bytes). Safe to log, serialize, and display.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey([u8; KEY_LEN]);

impl PublicKey {
    /// Wraps a 32-byte X25519 public key.
    pub const fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Parses a 64-character hex string (ignoring surrounding whitespace) into a [`PublicKey`].
    pub fn from_hex(text: &str) -> GridResult<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(GridError::Config("public key is empty".into()));
        }
        let bytes = hex_decode(trimmed).ok_or_else(|| {
            GridError::Config("public key must be 64 hexadecimal characters (0-9, a-f)".to_string())
        })?;
        if bytes.len() != KEY_LEN {
            return Err(GridError::Config(format!(
                "public key must be {KEY_LEN} bytes ({} hex characters), got {} bytes",
                KEY_LEN * 2,
                bytes.len()
            )));
        }
        let mut arr = [0u8; KEY_LEN];
        arr.copy_from_slice(&bytes);
        Ok(Self(arr))
    }

    /// Raw 32-byte public key slice.
    pub const fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    /// Lowercase 64-character hex representation.
    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }

    /// First 16 lowercase hex characters of `SHA-256(public_key)`.
    pub fn member_id(&self) -> String {
        compute_member_id(&self.0)
    }

    /// Human-readable fingerprint (`xxxx-xxxx-xxxx-xxxx`).
    pub fn fingerprint(&self) -> String {
        compute_fingerprint(&self.0)
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.to_hex())
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for PublicKey {
    type Err = GridError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

impl Serialize for PublicKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

struct KeypairInner {
    private: [u8; KEY_LEN],
    public: PublicKey,
}

impl Drop for KeypairInner {
    fn drop(&mut self) {
        for b in &mut self.private {
            // SAFETY: `b` is a valid mutable byte in `self.private`, live for this loop body.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Static X25519 key pair (`node.key` or `master_noise.key`).
///
/// Cheap to clone (`Arc` inside); `Debug` redacts the private key and `Drop` zeroes it.
#[derive(Clone)]
pub struct NodeKeypair(Arc<KeypairInner>);

impl fmt::Debug for NodeKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NodeKeypair(<redacted>)")
    }
}

impl PartialEq for NodeKeypair {
    fn eq(&self, other: &Self) -> bool {
        let k1 = hmac::Key::new(hmac::HMAC_SHA256, &self.0.private);
        let k2 = hmac::Key::new(hmac::HMAC_SHA256, &other.0.private);
        let tag2 = hmac::sign(&k2, b"oxs3-eq");
        hmac::verify(&k1, b"oxs3-eq", tag2.as_ref()).is_ok() && self.0.public == other.0.public
    }
}

impl Eq for NodeKeypair {}

fn derive_x25519_public(private: &[u8; KEY_LEN]) -> GridResult<PublicKey> {
    use snow::resolvers::{CryptoResolver, DefaultResolver};
    let mut dh = DefaultResolver
        .resolve_dh(&snow::params::DHChoice::Curve25519)
        .ok_or_else(|| GridError::Config("Curve25519 DH resolver unavailable".into()))?;
    dh.set(private);
    let mut pub_bytes = [0u8; KEY_LEN];
    pub_bytes.copy_from_slice(&dh.pubkey()[..KEY_LEN]);
    Ok(PublicKey(pub_bytes))
}

impl NodeKeypair {
    /// Generates a fresh 32-byte X25519 key pair from the OS CSPRNG.
    pub fn generate() -> GridResult<Self> {
        let mut priv_bytes = [0u8; KEY_LEN];
        random_bytes(&mut priv_bytes)?;
        Self::from_private_bytes(priv_bytes)
    }

    /// Constructs a [`NodeKeypair`] from a 32-byte X25519 private key and derives its public key.
    pub fn from_private_bytes(private: [u8; KEY_LEN]) -> GridResult<Self> {
        let public = derive_x25519_public(&private)?;
        Ok(Self(Arc::new(KeypairInner { private, public })))
    }

    /// Parses a 64-character hex string (ignoring surrounding whitespace) as a private key.
    pub fn from_private_hex(text: &str) -> GridResult<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(GridError::Config("private key is empty".into()));
        }
        let bytes = hex_decode(trimmed).ok_or_else(|| {
            GridError::Config(
                "private key must be 64 hexadecimal characters (0-9, a-f)".to_string(),
            )
        })?;
        if bytes.len() != KEY_LEN {
            return Err(GridError::Config(format!(
                "private key must be {KEY_LEN} bytes ({} hex characters), got {} bytes",
                KEY_LEN * 2,
                bytes.len()
            )));
        }
        let mut arr = [0u8; KEY_LEN];
        arr.copy_from_slice(&bytes);
        Self::from_private_bytes(arr)
    }

    /// Returns the public key.
    pub fn public_key(&self) -> &PublicKey {
        &self.0.public
    }

    /// Returns the public key encoded as 64 lowercase hex characters.
    pub fn public_key_hex(&self) -> String {
        self.0.public.to_hex()
    }

    /// Returns the 16-hex-character member ID (`first 16 hex chars of SHA-256(public_key)`).
    pub fn member_id(&self) -> String {
        self.0.public.member_id()
    }

    /// Returns the human-readable fingerprint (`xxxx-xxxx-xxxx-xxxx`) of the public key.
    pub fn fingerprint(&self) -> String {
        self.0.public.fingerprint()
    }

    /// Raw 32-byte private key for `snow` handshake construction.
    pub(crate) fn private_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0.private
    }

    /// Encodes the private key as 64 lowercase hex characters for saving to a private key file.
    fn private_hex(&self) -> String {
        hex_encode(&self.0.private)
    }

    /// Reads a key pair from `path` (accepts either a 64-char hex line or raw 32 bytes).
    ///
    /// Warns if the file is readable by other local users.
    pub fn load_file(path: &Path) -> GridResult<Self> {
        let raw = read_auth_file_bounded(path, "key file", MAX_AUTH_FILE_BYTES)?;

        if raw.as_slice().len() == KEY_LEN {
            let mut arr = [0u8; KEY_LEN];
            arr.copy_from_slice(raw.as_slice());
            let res = Self::from_private_bytes(arr);
            arr.fill(0);
            std::hint::black_box(&arr);
            return res;
        }

        let text = std::str::from_utf8(raw.as_slice()).map_err(|_| {
            GridError::Config(format!(
                "key file '{}' is invalid: expected 64 hex characters or 32 raw bytes",
                path.display()
            ))
        })?;
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .ok_or_else(|| GridError::Config(format!("key file '{}' is empty", path.display())))?;
        Self::from_private_hex(line).map_err(|e| {
            GridError::Config(format!(
                "key file '{}' is invalid: {}",
                path.display(),
                config_detail(&e)
            ))
        })
    }

    /// Writes the private key to `path` as a private file (mode `0600` on Unix, protected
    /// owner/SYSTEM/Administrators DACL on Windows via `private_file.rs`).
    pub fn save_file(&self, path: &Path, overwrite: bool) -> GridResult<()> {
        let hex_line = SecretByteBuf::new(format!("{}\n", self.private_hex()).into_bytes());
        let exists_msg = format!(
            "refusing to overwrite existing key file '{}'",
            path.display()
        );
        save_auth_file_atomic(
            path,
            "key file",
            NODE_KEY_FILE_NAME,
            &exists_msg,
            hex_line.as_slice(),
            overwrite,
        )
    }

    /// Loads the key pair at `path`, generating and saving a new private file when missing.
    /// Returns `(keypair, created_now)`.
    pub fn load_or_generate_file(path: &Path) -> GridResult<(Self, bool)> {
        if path_exists_no_follow(path, "key file")? {
            return Self::load_file(path).map(|k| (k, false));
        }
        let key = Self::generate()?;
        match key.save_file(path, false) {
            Ok(()) => Ok((key, true)),
            Err(_) if path_exists_no_follow(path, "key file")? => {
                Self::load_file(path).map(|k| (k, false))
            }
            Err(e) => Err(e),
        }
    }
}

/// Default `~/.oxideswarm` directory (`OXIDESWARM_HOME` if set, otherwise `<HOME>/.oxideswarm`).
pub fn default_oxideswarm_dir() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("OXIDESWARM_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(custom));
    }
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".oxideswarm"))
}

/// Default path for the machine's node key: `~/.oxideswarm/node.key`.
pub fn default_node_key_path() -> Option<PathBuf> {
    default_oxideswarm_dir().map(|d| d.join(NODE_KEY_FILE_NAME))
}

/// Path for `node.key`, preferring `state_dir` when given, otherwise `~/.oxideswarm/node.key`.
pub fn node_key_path(state_dir: Option<&Path>) -> Option<PathBuf> {
    state_dir
        .map(|d| d.join(NODE_KEY_FILE_NAME))
        .or_else(default_node_key_path)
}

/// Path for `master_noise.key`, preferring `state_dir` when given, otherwise `~/.oxideswarm/master_noise.key`.
pub fn master_noise_key_path(state_dir: Option<&Path>) -> Option<PathBuf> {
    state_dir
        .map(|d| d.join(MASTER_NOISE_KEY_FILE_NAME))
        .or_else(|| default_oxideswarm_dir().map(|d| d.join(MASTER_NOISE_KEY_FILE_NAME)))
}

// ---------------------------------------------------------------------------------------------
// Redacted Wire Wrappers, Member Roles, Entries, Invites, and Enrollment Proofs (ENROLL-1b)
// ---------------------------------------------------------------------------------------------

/// A 32-byte secret, proof, or handshake hash whose [`fmt::Debug`] output is always `"<redacted>"`.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RedactedBytes32(pub [u8; KEY_LEN]);

impl RedactedBytes32 {
    pub const fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    /// Lowercase 64-character hex representation.
    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }

    /// Parses a 64-character hex string (ignoring surrounding whitespace) into [`RedactedBytes32`].
    pub fn from_hex(text: &str) -> Option<Self> {
        let bytes = hex_decode(text.trim())?;
        let arr: [u8; KEY_LEN] = bytes.try_into().ok()?;
        Some(Self(arr))
    }
}

impl fmt::Debug for RedactedBytes32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"<redacted>\"")
    }
}

/// A sensitive string (such as a 6-digit pairing check) whose [`fmt::Debug`] output is always
/// `"<redacted>"`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RedactedString(pub String);

impl RedactedString {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"<redacted>\"")
    }
}

/// Role granted to an enrolled machine in `members.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberRole {
    Worker,
    Client,
    Admin,
}

impl MemberRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Client => "client",
            Self::Admin => "admin",
        }
    }
}

impl fmt::Display for MemberRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MemberRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "worker" => Ok(Self::Worker),
            "client" => Ok(Self::Client),
            "admin" => Ok(Self::Admin),
            other => Err(format!(
                "invalid member role '{other}': expected worker, client, or admin"
            )),
        }
    }
}

fn default_member_roles() -> Vec<MemberRole> {
    vec![MemberRole::Worker]
}

/// A single enrolled machine entry in `members.json` and in `ClientResponse::MembersList`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub public_key: PublicKey,
    #[serde(default = "default_member_roles")]
    pub roles: Vec<MemberRole>,
    #[serde(default)]
    pub enrolled_at: Option<u64>,
    #[serde(default)]
    pub last_seen: Option<u64>,
    #[serde(default, alias = "enrolled_via")]
    pub via_invite: Option<String>,
}

impl MemberEntry {
    /// Creates a new [`MemberEntry`] deriving `id` from `public_key.member_id()`.
    pub fn new(
        name: impl Into<String>,
        public_key: PublicKey,
        roles: impl IntoIterator<Item = MemberRole>,
    ) -> Self {
        Self {
            id: public_key.member_id(),
            name: name.into(),
            public_key,
            roles: roles.into_iter().collect(),
            enrolled_at: None,
            last_seen: None,
            via_invite: None,
        }
    }

    /// Canonical member ID derived from `self.public_key`.
    pub fn effective_id(&self) -> String {
        self.public_key.member_id()
    }

    /// Returns `true` if this member has any role at all.
    pub fn has_any_role(&self) -> bool {
        !self.roles.is_empty()
    }

    /// Returns `true` if this member is permitted to register as a worker.
    ///
    /// Per design 0051 D3, `admin` implies `client` but does **not** imply `worker`.
    pub fn has_worker_role(&self) -> bool {
        self.roles.contains(&MemberRole::Worker)
    }

    /// Returns `true` if this member may issue client task/blob commands (`client` or `admin`).
    pub fn has_client_role(&self) -> bool {
        self.roles
            .iter()
            .any(|r| matches!(r, MemberRole::Client | MemberRole::Admin))
    }

    /// Returns `true` if this member has the `admin` role.
    pub fn has_admin_role(&self) -> bool {
        self.roles.contains(&MemberRole::Admin)
    }
}

/// Summary of an invite returned by `ListInvites` (never carries `invite_secret`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteSummary {
    pub invite_id: String,
    pub roles: Vec<MemberRole>,
    pub uses_remaining: u32,
    pub max_uses: u32,
    pub expires_at: u64,
    pub require_approval: bool,
    pub revoked: bool,
}

/// Summary of a pending enrollment request returned by `ListPendingEnrollments`.
///
/// Intentionally omits `pairing_code` so the cluster administrator must obtain the 6-digit
/// pairing code out-of-band from the joining machine before running `oxideswarm members approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEnrollmentInfo {
    pub pending_id: String,
    pub member_id: String,
    pub public_key: PublicKey,
    pub name: String,
    pub os: String,
    pub arch: String,
    pub roles: Vec<MemberRole>,
    pub invite_id: String,
    pub master_fingerprint: String,
    pub remote_addr: String,
    pub requested_at: u64,
    pub expires_at: u64,
}

/// Domain-separation prefix for the OXS-AUTH v3 enrollment proof (`HMAC-SHA256`).
pub const LABEL_ENROLL_PROOF: &[u8] = b"oxs3-enroll";

/// Returns `true` if `c` is a Unicode control character (`Cc`) or a Unicode format character
/// (`Cf`, including BiDi overrides `U+202A..=U+202E`, isolates `U+2066..=U+2069`, directional
/// marks `U+200E..=U+200F`, `U+061C`, zero-width joiners/spaces, BOM, and tag characters).
pub fn is_control_or_format_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c as u32,
            0x00AD
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0001
                | 0xE0020..=0xE007F
        )
}

/// Domain-separation prefix for the 6-digit pairing check derived from `handshake_hash`.
const LABEL_PAIRING_CODE: &[u8] = b"oxs3-pairing-check:";

/// Computes `HMAC-SHA256(invite_secret, "oxs3-enroll" || handshake_hash)`.
pub fn compute_enroll_proof(
    invite_secret: &[u8; KEY_LEN],
    handshake_hash: &[u8; KEY_LEN],
) -> RedactedBytes32 {
    let key = hmac::Key::new(hmac::HMAC_SHA256, invite_secret);
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(LABEL_ENROLL_PROOF);
    ctx.update(handshake_hash);
    let tag = ctx.sign();
    let mut out = [0u8; KEY_LEN];
    out.copy_from_slice(tag.as_ref());
    RedactedBytes32(out)
}

/// Verifies `proof` in constant time against `HMAC-SHA256(invite_secret, "oxs3-enroll" || handshake_hash)`.
pub fn verify_enroll_proof(
    invite_secret: &[u8; KEY_LEN],
    handshake_hash: &[u8; KEY_LEN],
    proof: &RedactedBytes32,
) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, invite_secret);
    let mut msg = Vec::with_capacity(LABEL_ENROLL_PROOF.len() + KEY_LEN);
    msg.extend_from_slice(LABEL_ENROLL_PROOF);
    msg.extend_from_slice(handshake_hash);
    hmac::verify(&key, &msg, &proof.0).is_ok()
}

/// Derives a 6-digit decimal pairing check (`"000000"`..=`"999999"`) from `handshake_hash`.
pub fn derive_pairing_code(handshake_hash: &[u8; KEY_LEN]) -> RedactedString {
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(LABEL_PAIRING_CODE);
    ctx.update(handshake_hash);
    let d = ctx.finish();
    let b = d.as_ref();
    let code = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) % 1_000_000;
    RedactedString(format!("{code:06}"))
}

/// Verifies a 6-digit pairing check in constant time (ignoring surrounding whitespace and
/// optional hyphens).
pub fn verify_pairing_code(expected: &str, candidate: &str) -> bool {
    let exp = expected.trim();
    let cand: String = candidate.trim().chars().filter(|c| *c != '-').collect();
    if exp.len() != 6 || cand.len() != 6 || !cand.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in exp.bytes().zip(cand.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

// ---------------------------------------------------------------------------------------------
// OXS-AUTH v3 Handshake (Noise_IK_25519_ChaChaPoly_BLAKE2s)
// ---------------------------------------------------------------------------------------------

/// Purpose carried in the cleartext v3 `HELLO` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakePurpose {
    /// Normal connection from an enrolled cluster member (`"member"`).
    Member,
    /// Enrollment connection carrying an invite proof (`"enroll"`, used in ENROLL-1b).
    Enroll,
}

impl HandshakePurpose {
    /// Wire string representation (`"member"` or `"enroll"`).
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Enroll => "enroll",
        }
    }

    fn from_wire_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes {
            b"member" | [0x01] => Some(Self::Member),
            b"enroll" | [0x02] => Some(Self::Enroll),
            _ => None,
        }
    }
}

/// Builds the cleartext v3 `HELLO` frame (`[0x03, KIND_HELLO, 0x03, proto_ver_be4, purpose...]`).
///
/// The exact bytes of this frame are also passed to `snow::Builder::prologue` on both sides.
pub fn build_v3_hello_frame(protocol_version: u32, purpose: HandshakePurpose) -> Bytes {
    let ver_bytes = protocol_version.to_be_bytes();
    auth_frame(
        KIND_HELLO,
        &[&[AUTH_VERSION_V3], &ver_bytes, purpose.as_str().as_bytes()],
    )
}

/// Parses the body (after `[0x03, KIND_HELLO]`) of a v3 `HELLO` frame into
/// `(peer_protocol_version, purpose)`.
pub fn parse_v3_hello_body(body: &[u8]) -> Option<(u32, HandshakePurpose)> {
    if body.first() != Some(&AUTH_VERSION_V3) || body.len() < 1 + 4 + 1 {
        return None;
    }
    let proto_ver = u32::from_be_bytes([body[1], body[2], body[3], body[4]]);
    let purpose = HandshakePurpose::from_wire_bytes(&body[5..])?;
    Some((proto_ver, purpose))
}

/// Derives the 32-byte record-layer `session_key` from snow's two raw `Split()` directional keys
/// `(k_i2r, k_r2i)` using `HMAC-SHA256(key = "oxs3-split-session-key", k_i2r || k_r2i)`, along
/// with the 32-byte Noise `IK` `handshake_hash` captured before `Split()`.
fn derive_v3_session_key_and_hash(hs: &mut snow::HandshakeState) -> ([u8; MAC_LEN], [u8; KEY_LEN]) {
    let mut handshake_hash = [0u8; KEY_LEN];
    handshake_hash.copy_from_slice(hs.get_handshake_hash());
    let (mut k1, mut k2) = hs.dangerously_get_raw_split();
    let key = hmac::Key::new(hmac::HMAC_SHA256, LABEL_V3_SESSION_KEY);
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(&k1);
    ctx.update(&k2);
    let tag = ctx.sign();
    let mut out = [0u8; MAC_LEN];
    out.copy_from_slice(tag.as_ref());
    for b in k1.iter_mut().chain(k2.iter_mut()) {
        // SAFETY: `b` is a valid mutable stack byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    (out, handshake_hash)
}

/// Runs the client (initiator) side of the OXS-AUTH v3 handshake using
/// [`PROTOCOL_VERSION_CURRENT`].
///
/// On success returns the 32-byte session key for
/// `MessageTransport::enable_encryption(&session_key, EndpointRole::Client)`.
pub async fn v3_client_handshake<T>(
    t: &mut MessageTransport<T>,
    node_key: &NodeKeypair,
    pinned_master_key: &PublicKey,
    purpose: HandshakePurpose,
) -> GridResult<[u8; MAC_LEN]>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    v3_client_handshake_with_version(
        t,
        node_key,
        pinned_master_key,
        purpose,
        PROTOCOL_VERSION_CURRENT,
    )
    .await
}

/// Runs the client (initiator) side of the OXS-AUTH v3 handshake and returns both
/// `(session_key, handshake_hash)` (used by `oxideswarm join` with an invite to compute the
/// enrollment proof and 6-digit pairing check).
pub async fn v3_client_handshake_with_hash<T>(
    t: &mut MessageTransport<T>,
    node_key: &NodeKeypair,
    pinned_master_key: &PublicKey,
    purpose: HandshakePurpose,
) -> GridResult<([u8; MAC_LEN], [u8; KEY_LEN])>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    v3_client_handshake_with_version_and_hash(
        t,
        node_key,
        pinned_master_key,
        purpose,
        PROTOCOL_VERSION_CURRENT,
    )
    .await
}

/// Like [`v3_client_handshake`], with an explicit `protocol_version` (used by version-mismatch
/// unit tests).
pub async fn v3_client_handshake_with_version<T>(
    t: &mut MessageTransport<T>,
    node_key: &NodeKeypair,
    pinned_master_key: &PublicKey,
    purpose: HandshakePurpose,
    protocol_version: u32,
) -> GridResult<[u8; MAC_LEN]>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let (sk, _) = v3_client_handshake_with_version_and_hash(
        t,
        node_key,
        pinned_master_key,
        purpose,
        protocol_version,
    )
    .await?;
    Ok(sk)
}

fn v3_error_from_reject(body: &[u8], purpose: HandshakePurpose) -> GridError {
    let body = &body[..body.len().min(MAX_REJECT_REASON)];
    let reason: String = String::from_utf8_lossy(body)
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect();
    if reason == REJECT_AUTH_FAILED {
        return match purpose {
            HandshakePurpose::Member => GridError::AuthFailed(
                "this device is no longer a member of this cluster (its key was revoked or is not \
                 enrolled); ask an admin for a fresh invite and run `oxideswarm join`"
                    .to_string(),
            ),
            HandshakePurpose::Enroll => GridError::AuthFailed(
                "enrollment handshake was rejected by the master (authentication failed)"
                    .to_string(),
            ),
        };
    }
    error_from_reject(body)
}

async fn v3_client_handshake_with_version_and_hash<T>(
    t: &mut MessageTransport<T>,
    node_key: &NodeKeypair,
    pinned_master_key: &PublicKey,
    purpose: HandshakePurpose,
    protocol_version: u32,
) -> GridResult<([u8; MAC_LEN], [u8; KEY_LEN])>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let hello_frame = build_v3_hello_frame(protocol_version, purpose);
    let params: snow::params::NoiseParams = NOISE_PATTERN
        .parse()
        .map_err(|e| GridError::Config(format!("invalid noise pattern: {e}")))?;
    let mut hs = snow::Builder::new(params)
        .local_private_key(node_key.private_bytes())
        .and_then(|b| b.remote_public_key(pinned_master_key.as_bytes()))
        .and_then(|b| b.prologue(&hello_frame))
        .and_then(|b| b.build_initiator())
        .map_err(|e| GridError::AuthFailed(format!("failed to initialize v3 handshake: {e}")))?;

    let mut msg1_buf = [0u8; PRE_AUTH_MAX_FRAME];
    let msg1_len = hs
        .write_message(&[], &mut msg1_buf)
        .map_err(|e| GridError::AuthFailed(format!("failed to build Noise IK message 1: {e}")))?;

    t.send_raw_frame(hello_frame).await?;
    if let Err(send_err) = t
        .send_raw_frame(auth_frame(KIND_NOISE_MSG1, &[&msg1_buf[..msg1_len]]))
        .await
    {
        if let Ok(Some(frame)) = recv_auth_frame(t).await {
            if let Some((KIND_REJECT, body)) = split_auth_frame(&frame) {
                return Err(v3_error_from_reject(body, purpose));
            }
        }
        return Err(send_err.into());
    }

    let reply = recv_auth_frame(t)
        .await
        .map_err(handshake_read_error)?
        .ok_or_else(|| {
            GridError::HandshakeFailed(
                "master closed the connection during v3 authentication".to_string(),
            )
        })?;
    let (kind, body) = split_auth_frame(&reply).ok_or_else(|| {
        GridError::AuthFailed(
            "peer answered with a non-authentication frame; it does not speak OXS-AUTH v3"
                .to_string(),
        )
    })?;
    match kind {
        KIND_NOISE_MSG2 => {}
        KIND_REJECT => return Err(v3_error_from_reject(body, purpose)),
        _ => {
            return Err(GridError::AuthFailed(
                "unexpected frame during OXS-AUTH v3 handshake".to_string(),
            ))
        }
    }

    let mut payload_buf = [0u8; PRE_AUTH_MAX_FRAME];
    hs.read_message(body, &mut payload_buf).map_err(|_| {
        GridError::AuthFailed(
            "the master could not be authenticated (wrong pinned key or altered handshake)"
                .to_string(),
        )
    })?;

    Ok(derive_v3_session_key_and_hash(&mut hs))
}

/// Server-side result after completing the two Noise `IK` handshake messages, **before** the
/// peer's first encrypted `0x04` transport record has been decrypted.
///
/// Per D2 step 4, a peer is only treated as authenticated once its first encrypted transport
/// record decrypts under `session_key` (because `IK` message 1 can be replayed).
pub struct PendingV3Session {
    session_key: [u8; MAC_LEN],
    handshake_hash: [u8; KEY_LEN],
    peer_public_key: PublicKey,
    purpose: HandshakePurpose,
    master_fingerprint: String,
}

impl fmt::Debug for PendingV3Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingV3Session")
            .field("session_key", &"<redacted>")
            .field("handshake_hash", &"<redacted>")
            .field("peer_public_key", &self.peer_public_key)
            .field("purpose", &self.purpose)
            .field("master_fingerprint", &self.master_fingerprint)
            .finish()
    }
}

impl Drop for PendingV3Session {
    fn drop(&mut self) {
        for b in self
            .session_key
            .iter_mut()
            .chain(self.handshake_hash.iter_mut())
        {
            // SAFETY: `b` is a valid mutable byte in `self`.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl PendingV3Session {
    /// The peer's static X25519 public key from Noise `IK` message 1.
    pub fn peer_public_key(&self) -> &PublicKey {
        &self.peer_public_key
    }

    /// The purpose declared in the peer's `HELLO`.
    pub fn purpose(&self) -> HandshakePurpose {
        self.purpose
    }

    /// The derived 32-byte record-layer session key.
    pub fn session_key(&self) -> &[u8; MAC_LEN] {
        &self.session_key
    }

    /// The 32-byte Noise `IK` handshake hash `h` captured before `Split()`.
    pub fn handshake_hash(&self) -> &[u8; KEY_LEN] {
        &self.handshake_hash
    }
}

/// A v3 peer whose Noise `IK` handshake **and** first encrypted `0x04` transport record have both
/// been verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedV3Peer {
    pub public_key: PublicKey,
    pub member_id: String,
    pub purpose: HandshakePurpose,
    pub handshake_hash: RedactedBytes32,
    pub master_fingerprint: String,
    pub remote_addr: String,
}

/// Runs the server (responder) side of the OXS-AUTH v3 handshake from the start of the stream.
pub async fn v3_server_handshake<T, F>(
    t: &mut MessageTransport<T>,
    master_key: &NodeKeypair,
    is_admitted_member: F,
) -> GridResult<PendingV3Session>
where
    T: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&PublicKey) -> bool,
{
    let hello = match recv_auth_frame(t).await {
        Ok(Some(frame)) => frame,
        Ok(None) => return Err(GridError::ConnectionClosed),
        Err(ProtocolError::FrameTooLarge { max, .. }) => {
            return Err(reject_peer(
                t,
                REJECT_AUTH_REQUIRED,
                format!("first frame exceeds the {max} byte pre-authentication limit"),
            )
            .await)
        }
        Err(e) => return Err(e.into()),
    };
    v3_server_handshake_from_hello(t, &hello, master_key, is_admitted_member).await
}

/// Completes the server (responder) side of the OXS-AUTH v3 handshake given an already-read
/// `hello_frame`.
///
/// 1. Validates the cleartext `HELLO` (`auth_version == 3`, protocol version compatibility via
///    design 0040's [`is_protocol_version_compatible`], and `purpose` in `{Member, Enroll}`).
/// 2. Reads Noise `IK` message 1 (capped at [`PRE_AUTH_MAX_FRAME`]) with `prologue = hello_frame`.
/// 3. For `HandshakePurpose::Member`, checks the peer's static public key against
///    `is_admitted_member`. For `HandshakePurpose::Enroll`, admission is checked when the first
///    encrypted `ENROLL` record arrives (D2 step 5 / D4).
/// 4. Sends Noise `IK` message 2 and derives the record-layer key and `handshake_hash` from
///    `Split()`.
pub async fn v3_server_handshake_from_hello<T, F>(
    t: &mut MessageTransport<T>,
    hello_frame: &[u8],
    master_key: &NodeKeypair,
    is_admitted_member: F,
) -> GridResult<PendingV3Session>
where
    T: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&PublicKey) -> bool,
{
    if hello_frame.len() > PRE_AUTH_MAX_FRAME {
        return Err(reject_peer(
            t,
            REJECT_AUTH_REQUIRED,
            format!("first frame exceeds the {PRE_AUTH_MAX_FRAME} byte pre-authentication limit"),
        )
        .await);
    }
    let body = match split_auth_frame(hello_frame) {
        Some((KIND_HELLO, body)) => body,
        _ => {
            return Err(reject_peer(
                t,
                REJECT_AUTH_REQUIRED,
                "first frame was not an authentication HELLO",
            )
            .await)
        }
    };
    let Some((peer_protocol_version, purpose)) = parse_v3_hello_body(body) else {
        return Err(reject_peer(t, REJECT_AUTH_FAILED, "malformed v3 HELLO").await);
    };

    // Design 0040 / 0051 D2 step 1: check protocol version compatibility first, before any crypto.
    if !is_protocol_version_compatible(peer_protocol_version) {
        let message = format_incompatible_version_error("peer", peer_protocol_version);
        let _ = send_reject(t, &message).await;
        return Err(GridError::IncompatibleVersion(message));
    }

    let msg1_frame = match recv_auth_frame(t).await {
        Ok(Some(frame)) => frame,
        Ok(None) => return Err(GridError::ConnectionClosed),
        Err(ProtocolError::FrameTooLarge { max, .. }) => {
            return Err(reject_peer(
                t,
                REJECT_AUTH_FAILED,
                format!("Noise IK message 1 exceeds the {max} byte pre-authentication limit"),
            )
            .await)
        }
        Err(e) => return Err(e.into()),
    };
    let msg1_bytes = match split_auth_frame(&msg1_frame) {
        Some((KIND_NOISE_MSG1, bytes)) if !bytes.is_empty() => bytes,
        _ => {
            return Err(
                reject_peer(t, REJECT_AUTH_FAILED, "expected Noise IK message 1 frame").await,
            )
        }
    };

    let params: snow::params::NoiseParams = NOISE_PATTERN
        .parse()
        .map_err(|e| GridError::Config(format!("invalid noise pattern: {e}")))?;
    let mut hs = snow::Builder::new(params)
        .local_private_key(master_key.private_bytes())
        .and_then(|b| b.prologue(hello_frame))
        .and_then(|b| b.build_responder())
        .map_err(|e| GridError::AuthFailed(format!("failed to initialize v3 responder: {e}")))?;

    let mut payload_buf = [0u8; PRE_AUTH_MAX_FRAME];
    if hs.read_message(msg1_bytes, &mut payload_buf).is_err() {
        return Err(reject_peer(
            t,
            REJECT_WRONG_MASTER_KEY,
            "Noise IK message 1 decryption failed (wrong pinned key or altered handshake)",
        )
        .await);
    }

    let remote_static = hs.get_remote_static().ok_or_else(|| {
        GridError::AuthFailed("Noise IK message 1 did not provide a remote static key".into())
    })?;
    if remote_static.len() != KEY_LEN {
        return Err(reject_peer(t, REJECT_AUTH_FAILED, "invalid remote static key length").await);
    }
    let mut peer_pub_bytes = [0u8; KEY_LEN];
    peer_pub_bytes.copy_from_slice(remote_static);
    let peer_public_key = PublicKey::from_bytes(peer_pub_bytes);

    if purpose == HandshakePurpose::Member && !is_admitted_member(&peer_public_key) {
        return Err(reject_peer(
            t,
            REJECT_AUTH_FAILED,
            format!(
                "peer member {} (public key {}) is not in members.json",
                peer_public_key.member_id(),
                peer_public_key.to_hex()
            ),
        )
        .await);
    }

    let mut msg2_buf = [0u8; PRE_AUTH_MAX_FRAME];
    let msg2_len = hs
        .write_message(&[], &mut msg2_buf)
        .map_err(|e| GridError::AuthFailed(format!("failed to build Noise IK message 2: {e}")))?;
    t.send_raw_frame(auth_frame(KIND_NOISE_MSG2, &[&msg2_buf[..msg2_len]]))
        .await?;

    let (session_key, handshake_hash) = derive_v3_session_key_and_hash(&mut hs);
    Ok(PendingV3Session {
        session_key,
        handshake_hash,
        peer_public_key,
        purpose,
        master_fingerprint: master_key.fingerprint(),
    })
}

/// Enables record-layer encryption on `t` with `pending`'s `Split()` key, reads and decrypts the
/// peer's first `0x04` transport record, and only then returns the confirmed
/// [`AuthenticatedV3Peer`].
///
/// This enforces D2 step 4 & step 5: a replayed Noise `IK` message 1 cannot decrypt or
/// authenticate any transport record after the responder's fresh ephemeral key in message 2 is
/// mixed into `Split()`, and an `enroll` connection is capped at [`PRE_AUTH_MAX_FRAME`] (1 KiB).
pub async fn v3_server_confirm_first_record<T, M>(
    t: &mut MessageTransport<T>,
    pending: PendingV3Session,
) -> GridResult<(AuthenticatedV3Peer, M, WireCodec)>
where
    T: AsyncRead + AsyncWrite + Unpin,
    M: DeserializeOwned + 'static,
{
    t.enable_encryption(pending.session_key(), EndpointRole::Server);
    let max_frame = match pending.purpose {
        HandshakePurpose::Member => V3_FIRST_RECORD_MAX_FRAME,
        HandshakePurpose::Enroll => PRE_AUTH_MAX_FRAME,
    };
    match t.recv_msg_with_codec_max::<M>(max_frame).await {
        Ok(Some((msg, codec))) => {
            let auth_peer = AuthenticatedV3Peer {
                member_id: pending.peer_public_key.member_id(),
                public_key: pending.peer_public_key,
                purpose: pending.purpose,
                handshake_hash: RedactedBytes32(pending.handshake_hash),
                master_fingerprint: pending.master_fingerprint.clone(),
                remote_addr: String::new(),
            };
            Ok((auth_peer, msg, codec))
        }
        Ok(None) => Err(GridError::ConnectionClosed),
        Err(e) => Err(e.into()),
    }
}

/// Runs [`v3_server_handshake`] followed by [`v3_server_confirm_first_record`], returning an
/// [`AuthenticatedV3Peer`] only after the peer's first encrypted transport record decrypts.
pub async fn v3_server_accept_authenticated<T, M, F>(
    t: &mut MessageTransport<T>,
    master_key: &NodeKeypair,
    is_admitted_member: F,
) -> GridResult<(AuthenticatedV3Peer, M, WireCodec)>
where
    T: AsyncRead + AsyncWrite + Unpin,
    M: DeserializeOwned + 'static,
    F: FnOnce(&PublicKey) -> bool,
{
    let pending = v3_server_handshake(t, master_key, is_admitted_member).await?;
    v3_server_confirm_first_record(t, pending).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MasterMessage, WorkerMessage, WIRE_FORMAT_AUTH, WIRE_FORMAT_ENCRYPTED};
    use tokio::io::DuplexStream;
    use uuid::Uuid;

    type Duplex = MessageTransport<DuplexStream>;

    fn pair() -> (Duplex, Duplex) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        (MessageTransport::new(a), MessageTransport::new(b))
    }

    fn keypair(seed: u8) -> NodeKeypair {
        let mut priv_bytes = [0u8; KEY_LEN];
        for (i, b) in priv_bytes.iter_mut().enumerate() {
            *b = seed.wrapping_mul(31).wrapping_add(i as u8);
        }
        NodeKeypair::from_private_bytes(priv_bytes).unwrap()
    }

    fn sample_heartbeat() -> WorkerMessage {
        WorkerMessage::Heartbeat {
            worker_id: Uuid::new_v4(),
            timestamp: 42,
            active_tasks: 1,
            cpu_usage_pct: 12.5,
            ram_available_mb: 1024,
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn keypair_debug_redacts_private_key_and_computes_member_id_and_fingerprint() {
        let kp = keypair(7);
        let priv_hex = kp.private_hex();
        let pub_hex = kp.public_key_hex();
        assert_eq!(priv_hex.len(), 64);
        assert_eq!(pub_hex.len(), 64);
        assert_ne!(priv_hex, pub_hex);

        let dbg = format!("{kp:?}");
        assert_eq!(dbg, "NodeKeypair(<redacted>)");
        assert!(!dbg.contains(&priv_hex));

        let member_id = kp.member_id();
        assert_eq!(member_id.len(), 16);
        assert!(member_id.chars().all(|c| c.is_ascii_hexdigit()));
        let fp = kp.fingerprint();
        assert_eq!(fp.len(), 19);
        assert_eq!(fp.replace('-', ""), member_id);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn keypair_file_save_and_load_preserves_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("node.key");
        let (created, was_new) = NodeKeypair::load_or_generate_file(&path).unwrap();
        assert!(was_new);
        let (reloaded, was_new2) = NodeKeypair::load_or_generate_file(&path).unwrap();
        assert!(!was_new2);
        assert_eq!(created, reloaded);
        assert_eq!(created.public_key(), reloaded.public_key());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "node.key must be mode 0600");
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    async fn v3_round_trip_and_record_layer_works_both_directions_after_split() {
        let master_kp = keypair(1);
        let worker_kp = keypair(2);
        let allowed_pub = *worker_kp.public_key();
        let master_pub = *master_kp.public_key();

        let (mut client, mut server) = pair();
        let (client_res, server_res) = tokio::join!(
            v3_client_handshake(
                &mut client,
                &worker_kp,
                &master_pub,
                HandshakePurpose::Member
            ),
            v3_server_handshake(&mut server, &master_kp, |pk| *pk == allowed_pub)
        );
        let client_session_key = client_res.expect("client v3 handshake");
        let pending = server_res.expect("server v3 handshake");
        assert_eq!(pending.peer_public_key(), &allowed_pub);
        assert_eq!(&client_session_key, pending.session_key());

        let pending_dbg = format!("{pending:?}");
        assert!(
            !pending_dbg.contains(&hex_encode(&client_session_key)),
            "PendingV3Session Debug must redact session_key: {pending_dbg}"
        );

        client.enable_encryption(&client_session_key, EndpointRole::Client);

        // Client -> Server first encrypted record (confirms authentication) + Server -> Client reply
        let hb = sample_heartbeat();
        let hb_clone = hb.clone();
        let client_io = async move {
            client.send_msg(&hb_clone).await.unwrap();
            let reply: MasterMessage = client.recv_msg().await.unwrap().unwrap();
            reply
        };
        let server_io = async move {
            let (peer, msg, _codec): (AuthenticatedV3Peer, WorkerMessage, WireCodec) =
                v3_server_confirm_first_record(&mut server, pending)
                    .await
                    .expect("first transport record must decrypt");
            assert_eq!(peer.public_key, allowed_pub);
            assert_eq!(peer.member_id, allowed_pub.member_id());
            assert_eq!(msg, hb);
            let ack = MasterMessage::HeartbeatAck { timestamp: 99 };
            server.send_msg(&ack).await.unwrap();
            ack
        };
        let (got_reply, sent_ack) = tokio::join!(client_io, server_io);
        assert_eq!(got_reply, sent_ack);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    async fn replayed_ik_message_1_never_becomes_an_authenticated_session() {
        let master_kp = keypair(10);
        let worker_kp = keypair(11);
        let allowed_pub = *worker_kp.public_key();
        let master_pub = *master_kp.public_key();

        // 1. Run a genuine session through a recording proxy (or inspect raw frames) to capture
        // the exact cleartext HELLO, Noise IK message 1, and the first encrypted 0x04 record.
        let (mut real_client, mut proxy_c) = pair();
        let (mut proxy_s, mut real_server) = pair();

        let worker_kp_clone = worker_kp.clone();
        let client_task = tokio::spawn(async move {
            let key = v3_client_handshake(
                &mut real_client,
                &worker_kp_clone,
                &master_pub,
                HandshakePurpose::Member,
            )
            .await
            .unwrap();
            real_client.enable_encryption(&key, EndpointRole::Client);
            real_client.send_msg(&sample_heartbeat()).await.unwrap();
        });

        let master_kp_clone = master_kp.clone();
        let server_task = tokio::spawn(async move {
            v3_server_accept_authenticated::<_, WorkerMessage, _>(
                &mut real_server,
                &master_kp_clone,
                |pk| *pk == allowed_pub,
            )
            .await
            .unwrap()
        });

        let captured_hello = proxy_c.recv_raw_frame().await.unwrap().unwrap();
        let captured_msg1 = proxy_c.recv_raw_frame().await.unwrap().unwrap();
        proxy_s
            .send_raw_frame(captured_hello.clone())
            .await
            .unwrap();
        proxy_s.send_raw_frame(captured_msg1.clone()).await.unwrap();

        let captured_msg2 = proxy_s.recv_raw_frame().await.unwrap().unwrap();
        proxy_c.send_raw_frame(captured_msg2).await.unwrap();

        let captured_encrypted_record = proxy_c.recv_raw_frame().await.unwrap().unwrap();
        assert_eq!(captured_encrypted_record[0], WIRE_FORMAT_ENCRYPTED);
        proxy_s
            .send_raw_frame(captured_encrypted_record.clone())
            .await
            .unwrap();

        client_task.await.unwrap();
        let (verified, _, _) = server_task.await.unwrap();
        assert_eq!(verified.public_key, allowed_pub);

        // 2. Replay (captured_hello, captured_msg1, captured_encrypted_record) on a new connection.
        // Because the responder generates a fresh ephemeral key in message 2, the Split() keys
        // differ and captured_encrypted_record MUST fail AEAD decryption.
        let (mut attacker, mut server2) = pair();
        let master_kp2 = master_kp.clone();
        let srv2 = tokio::spawn(async move {
            v3_server_accept_authenticated::<_, WorkerMessage, _>(&mut server2, &master_kp2, |pk| {
                *pk == allowed_pub
            })
            .await
        });

        attacker
            .send_raw_frame(captured_hello.clone())
            .await
            .unwrap();
        attacker
            .send_raw_frame(captured_msg1.clone())
            .await
            .unwrap();
        let _msg2 = attacker.recv_raw_frame().await.unwrap().unwrap();
        attacker
            .send_raw_frame(captured_encrypted_record)
            .await
            .unwrap();

        let replay_res = srv2.await.unwrap();
        assert!(
            replay_res.is_err(),
            "replayed IK message 1 + replayed record must never become an authenticated session: {replay_res:?}"
        );

        // 3. Replay (captured_hello, captured_msg1) and then close the connection without a valid record.
        let (mut attacker_eof, mut server3) = pair();
        let master_kp3 = master_kp.clone();
        let srv3 = tokio::spawn(async move {
            v3_server_accept_authenticated::<_, WorkerMessage, _>(&mut server3, &master_kp3, |pk| {
                *pk == allowed_pub
            })
            .await
        });
        attacker_eof.send_raw_frame(captured_hello).await.unwrap();
        attacker_eof.send_raw_frame(captured_msg1).await.unwrap();
        let _msg2 = attacker_eof.recv_raw_frame().await.unwrap().unwrap();
        drop(attacker_eof);

        let eof_res = srv3.await.unwrap();
        assert!(
            matches!(eof_res, Err(GridError::ConnectionClosed)),
            "replayed IK message 1 followed by EOF must not authenticate: {eof_res:?}"
        );
    }

    #[tokio::test]
    async fn wrong_pinned_master_key_is_refused() {
        let real_master_kp = keypair(20);
        let wrong_master_kp = keypair(21);
        let worker_kp = keypair(22);
        let allowed_pub = *worker_kp.public_key();
        let wrong_master_pub = *wrong_master_kp.public_key();

        let (mut client, mut server) = pair();
        let srv = tokio::spawn(async move {
            v3_server_handshake(&mut server, &real_master_kp, |pk| *pk == allowed_pub).await
        });
        let client_err = v3_client_handshake(
            &mut client,
            &worker_kp,
            &wrong_master_pub,
            HandshakePurpose::Member,
        )
        .await
        .expect_err("client with wrong pinned master key must be refused");

        let srv_err = srv
            .await
            .unwrap()
            .expect_err("server must refuse message 1 encrypted to wrong master key");
        assert!(
            matches!(client_err, GridError::AuthFailed(_)),
            "{client_err:?}"
        );
        assert!(
            client_err.to_string().contains(
                "the master could not be authenticated (wrong pinned key or altered handshake)"
            ),
            "error must use neutral authentication failure wording: {client_err}"
        );
        assert!(!client_err.to_string().contains("re-join"), "{client_err}");
        assert!(matches!(srv_err, GridError::AuthFailed(_)), "{srv_err:?}");
    }

    #[tokio::test]
    async fn hello_altered_in_transit_fails_at_message_1() {
        let master_kp = keypair(25);
        let worker_kp = keypair(26);
        let allowed_pub = *worker_kp.public_key();
        let master_pub = *master_kp.public_key();

        let (mut real_client, mut proxy_c) = pair();
        let (mut proxy_s, mut real_server) = pair();

        let client_task = tokio::spawn(async move {
            v3_client_handshake(
                &mut real_client,
                &worker_kp,
                &master_pub,
                HandshakePurpose::Member,
            )
            .await
        });
        let server_task = tokio::spawn(async move {
            v3_server_handshake(&mut real_server, &master_kp, |pk| *pk == allowed_pub).await
        });

        let orig_hello = proxy_c.recv_raw_frame().await.unwrap().unwrap();
        let msg1 = proxy_c.recv_raw_frame().await.unwrap().unwrap();

        // Alter the cleartext HELLO in transit into another syntactically valid v3 Member HELLO
        // (`[0x01]` instead of `b"member"` for purpose), so the server's prologue differs from
        // the client's prologue and Noise IK message 1 must fail AEAD verification.
        let ver_bytes = PROTOCOL_VERSION_CURRENT.to_be_bytes();
        let altered_hello = auth_frame(KIND_HELLO, &[&[AUTH_VERSION_V3], &ver_bytes, &[0x01]]);
        assert_ne!(orig_hello, altered_hello);
        assert_eq!(
            parse_v3_hello_body(&altered_hello[2..]),
            Some((PROTOCOL_VERSION_CURRENT, HandshakePurpose::Member))
        );

        proxy_s.send_raw_frame(altered_hello).await.unwrap();
        proxy_s.send_raw_frame(msg1).await.unwrap();

        let reject = proxy_s.recv_raw_frame().await.unwrap().unwrap();
        proxy_c.send_raw_frame(reject).await.unwrap();

        let srv_err = server_task
            .await
            .unwrap()
            .expect_err("server must reject message 1 when HELLO was altered in transit");
        assert!(
            srv_err
                .to_string()
                .contains("Noise IK message 1 decryption failed"),
            "unexpected server error: {srv_err}"
        );

        let client_err = client_task
            .await
            .unwrap()
            .expect_err("client must fail when HELLO was altered in transit");
        assert!(
            client_err.to_string().contains(
                "the master could not be authenticated (wrong pinned key or altered handshake)"
            ),
            "expected neutral authentication failure wording, got: {client_err}"
        );
        assert!(
            !client_err.to_string().contains("re-join"),
            "must not blame wrong key / re-join when handshake may be altered: {client_err}"
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    async fn non_member_is_refused() {
        let master_kp = keypair(30);
        let enrolled_kp = keypair(31);
        let stranger_kp = keypair(32);
        let enrolled_pub = *enrolled_kp.public_key();
        let master_pub = *master_kp.public_key();

        let (mut client, mut server) = pair();
        let srv = tokio::spawn(async move {
            v3_server_handshake(&mut server, &master_kp, |pk| *pk == enrolled_pub).await
        });
        let client_err = v3_client_handshake(
            &mut client,
            &stranger_kp,
            &master_pub,
            HandshakePurpose::Member,
        )
        .await
        .expect_err("non-member must be refused");
        let srv_err = srv
            .await
            .unwrap()
            .expect_err("server must refuse non-member");
        assert!(
            matches!(client_err, GridError::AuthFailed(_)),
            "{client_err:?}"
        );
        assert!(matches!(srv_err, GridError::AuthFailed(_)), "{srv_err:?}");
    }

    #[tokio::test]
    async fn pre_auth_frame_over_1_kib_is_refused() {
        let master_kp = keypair(40);
        let worker_kp = keypair(41);
        let allowed_pub = *worker_kp.public_key();

        // 1. Oversized first frame (HELLO > 1 KiB)
        let (mut client1, mut server1) = pair();
        let master_kp1 = master_kp.clone();
        let srv1 = tokio::spawn(async move {
            v3_server_handshake(&mut server1, &master_kp1, |pk| *pk == allowed_pub).await
        });
        let oversized = Bytes::from(vec![WIRE_FORMAT_AUTH; PRE_AUTH_MAX_FRAME + 1]);
        client1.send_raw_frame(oversized).await.unwrap();
        let err1 = srv1
            .await
            .unwrap()
            .expect_err("oversized HELLO must be refused");
        assert!(matches!(err1, GridError::AuthFailed(_)), "{err1:?}");
        assert!(
            err1.to_string().contains(&PRE_AUTH_MAX_FRAME.to_string()),
            "{err1}"
        );

        // 2. Valid HELLO followed by oversized IK message 1 (> 1 KiB)
        let (mut client2, mut server2) = pair();
        let master_kp2 = master_kp.clone();
        let srv2 = tokio::spawn(async move {
            v3_server_handshake(&mut server2, &master_kp2, |pk| *pk == allowed_pub).await
        });
        let hello = build_v3_hello_frame(PROTOCOL_VERSION_CURRENT, HandshakePurpose::Member);
        client2.send_raw_frame(hello).await.unwrap();
        let oversized_msg1 = Bytes::from(vec![WIRE_FORMAT_AUTH; PRE_AUTH_MAX_FRAME + 1]);
        client2.send_raw_frame(oversized_msg1).await.unwrap();
        let err2 = srv2
            .await
            .unwrap()
            .expect_err("oversized IK message 1 must be refused");
        assert!(matches!(err2, GridError::AuthFailed(_)), "{err2:?}");
        assert!(
            err2.to_string().contains(&PRE_AUTH_MAX_FRAME.to_string()),
            "{err2}"
        );
    }

    #[tokio::test]
    async fn protocol_version_mismatch_is_reported_explicitly() {
        let master_kp = keypair(50);
        let worker_kp = keypair(51);
        let allowed_pub = *worker_kp.public_key();
        let master_pub = *master_kp.public_key();

        let (mut client, mut server) = pair();
        let srv = tokio::spawn(async move {
            v3_server_handshake(&mut server, &master_kp, |pk| *pk == allowed_pub).await
        });
        let incompatible_ver = PROTOCOL_VERSION_CURRENT + 10;
        let client_err = v3_client_handshake_with_version(
            &mut client,
            &worker_kp,
            &master_pub,
            HandshakePurpose::Member,
            incompatible_ver,
        )
        .await
        .expect_err("incompatible protocol version must fail");
        let srv_err = srv
            .await
            .unwrap()
            .expect_err("server must refuse incompatible protocol version");

        match &client_err {
            GridError::IncompatibleVersion(msg) => {
                assert!(
                    msg.contains(&format!("Incompatible protocol version {incompatible_ver}")),
                    "{msg}"
                );
            }
            other => panic!("expected GridError::IncompatibleVersion on client, got {other:?}"),
        }
        match &srv_err {
            GridError::IncompatibleVersion(msg) => {
                assert!(
                    msg.contains(&format!("Incompatible protocol version {incompatible_ver}")),
                    "{msg}"
                );
            }
            other => panic!("expected GridError::IncompatibleVersion on server, got {other:?}"),
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    async fn oversized_first_record_after_valid_or_replayed_msg1_is_refused_without_allocation() {
        use tokio::io::AsyncWriteExt;

        let master_kp = keypair(60);
        let worker_kp = keypair(61);
        let allowed_pub = *worker_kp.public_key();

        let (mut raw_client, raw_server) = tokio::io::duplex(64 * 1024);
        let mut server = MessageTransport::new(raw_server);

        let hello = build_v3_hello_frame(PROTOCOL_VERSION_CURRENT, HandshakePurpose::Member);
        let params: snow::params::NoiseParams = NOISE_PATTERN.parse().unwrap();
        let mut init_hs = snow::Builder::new(params)
            .local_private_key(worker_kp.private_bytes())
            .and_then(|b| b.remote_public_key(master_kp.public_key().as_bytes()))
            .and_then(|b| b.prologue(&hello))
            .and_then(|b| b.build_initiator())
            .unwrap();
        let mut msg1_buf = [0u8; PRE_AUTH_MAX_FRAME];
        let msg1_len = init_hs.write_message(&[], &mut msg1_buf).unwrap();
        let msg1 = auth_frame(KIND_NOISE_MSG1, &[&msg1_buf[..msg1_len]]);

        // Write length-prefixed HELLO and valid/replayed IK message 1, followed ONLY by a 4-byte
        // length header announcing a 1 MiB first encrypted record (without sending 1 MiB of data).
        for frame in [&hello, &msg1] {
            raw_client
                .write_all(&(frame.len() as u32).to_be_bytes())
                .await
                .unwrap();
            raw_client.write_all(frame).await.unwrap();
        }
        let announced_len: u32 = 1024 * 1024;
        raw_client
            .write_all(&announced_len.to_be_bytes())
            .await
            .unwrap();
        raw_client.flush().await.unwrap();

        let pending = v3_server_handshake(&mut server, &master_kp, |pk| *pk == allowed_pub)
            .await
            .expect("valid/replayed msg1 reaches pending confirmation");

        let confirm_err = v3_server_confirm_first_record::<_, WorkerMessage>(&mut server, pending)
            .await
            .expect_err("oversized first encrypted frame must be refused immediately");

        assert!(
            confirm_err
                .to_string()
                .contains(&V3_FIRST_RECORD_MAX_FRAME.to_string()),
            "expected FrameTooLarge with max {V3_FIRST_RECORD_MAX_FRAME}, got: {confirm_err}"
        );
        assert!(
            server.read_buffer_capacity() < V3_FIRST_RECORD_MAX_FRAME,
            "server read buffer must not allocate the announced 1 MiB frame (capacity = {})",
            server.read_buffer_capacity()
        );

        // Once the first valid encrypted record decrypts and the peer is authenticated, the normal
        // MAX_FRAME_SIZE limit is restored so larger records (> 64 KiB) succeed.
        let (c2, s2) = tokio::io::duplex(512 * 1024);
        let mut client2 = MessageTransport::new(c2);
        let mut server2 = MessageTransport::new(s2);
        let master_pub = *master_kp.public_key();
        let master_kp2 = master_kp.clone();
        let srv_task = tokio::spawn(async move {
            let (peer, first, _): (_, WorkerMessage, _) =
                v3_server_accept_authenticated(&mut server2, &master_kp2, |pk| *pk == allowed_pub)
                    .await
                    .unwrap();
            let second = server2
                .recv_msg::<WorkerMessage>()
                .await
                .unwrap()
                .expect("second larger record must succeed after auth confirmation");
            (peer, first, second)
        });
        let sk = v3_client_handshake(
            &mut client2,
            &worker_kp,
            &master_pub,
            HandshakePurpose::Member,
        )
        .await
        .unwrap();
        client2.enable_encryption(&sk, EndpointRole::Client);
        client2.send_msg(&sample_heartbeat()).await.unwrap();
        let large_msg = WorkerMessage::TaskResult {
            worker_id: Uuid::nil(),
            task_id: crate::task::TaskId(Uuid::nil()),
            exit_code: 0,
            stdout: crate::task::Bytes(Bytes::from(vec![
                b'x';
                V3_FIRST_RECORD_MAX_FRAME + 16 * 1024
            ])),
            stderr: crate::task::Bytes(Bytes::new()),
            execution_time_ms: 1,
            is_gpu_executed: false,
            device_name: None,
            error: None,
            asset_bytes: None,
            artifacts: vec![],
            outputs: vec![],
        };
        client2.send_msg(&large_msg).await.unwrap();
        let (peer, _, second) = srv_task.await.unwrap();
        assert_eq!(peer.public_key, allowed_pub);
        match second {
            WorkerMessage::TaskResult { stdout, .. } => {
                assert_eq!(stdout.len(), V3_FIRST_RECORD_MAX_FRAME + 16 * 1024);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    async fn enroll_purpose_derives_matching_handshake_hash_proof_and_1kib_first_record_cap() {
        let master_kp = keypair(70);
        let candidate_kp = keypair(71);
        let master_pub = *master_kp.public_key();
        let invite_secret = [0x42u8; KEY_LEN];

        let (mut client1, mut server1) = pair();
        let (c1, s1) = tokio::join!(
            v3_client_handshake_with_hash(
                &mut client1,
                &candidate_kp,
                &master_pub,
                HandshakePurpose::Enroll
            ),
            v3_server_handshake(&mut server1, &master_kp, |_pk| false)
        );
        let (c_key1, c_hash1) = c1.expect("enroll client handshake");
        let pending1 = s1.expect("enroll server handshake");
        assert_eq!(pending1.purpose(), HandshakePurpose::Enroll);
        assert_eq!(pending1.handshake_hash(), &c_hash1);

        let proof1 = compute_enroll_proof(&invite_secret, &c_hash1);
        let pairing1 = derive_pairing_code(&c_hash1);
        assert_eq!(format!("{proof1:?}"), "\"<redacted>\"");
        assert_eq!(format!("{pairing1:?}"), "\"<redacted>\"");
        assert_eq!(pairing1.as_str().len(), 6);
        assert!(pairing1.as_str().chars().all(|c| c.is_ascii_digit()));
        assert!(verify_enroll_proof(&invite_secret, &c_hash1, &proof1));
        assert!(!verify_enroll_proof(&[0x99u8; KEY_LEN], &c_hash1, &proof1));

        // A second enrollment handshake produces a fresh ephemeral handshake_hash, so proof1
        // from handshake 1 does not verify against handshake 2.
        let (mut client2, mut server2) = pair();
        let (c2, s2) = tokio::join!(
            v3_client_handshake_with_hash(
                &mut client2,
                &candidate_kp,
                &master_pub,
                HandshakePurpose::Enroll
            ),
            v3_server_handshake(&mut server2, &master_kp, |_pk| false)
        );
        let (c_key2, c_hash2) = c2.unwrap();
        let pending2 = s2.unwrap();
        assert_ne!(c_hash1, c_hash2);
        assert!(!verify_enroll_proof(&invite_secret, &c_hash2, &proof1));

        // First encrypted record on an Enroll session is capped at PRE_AUTH_MAX_FRAME (1 KiB).
        let _ = (c_key1, pending1);
        client2.enable_encryption(&c_key2, EndpointRole::Client);
        let oversized_enroll = WorkerMessage::Disconnecting {
            worker_id: Uuid::nil(),
            reason: "x".repeat(PRE_AUTH_MAX_FRAME),
        };
        client2.send_msg(&oversized_enroll).await.unwrap();
        let err = v3_server_confirm_first_record::<_, WorkerMessage>(&mut server2, pending2)
            .await
            .expect_err("enroll first record over 1 KiB must be refused");
        assert!(
            err.to_string().contains(&PRE_AUTH_MAX_FRAME.to_string()),
            "expected 1 KiB cap error, got: {err}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn invite_checksum_public_key_and_keypair_eq_edge_cases() {
        // invite_payload_check_hex must equal the first 16 lowercase hex chars of SHA-256(payload).
        let digest_a = ring::digest::digest(&ring::digest::SHA256, b"test-payload-a");
        let expected_a = hex_encode(&digest_a.as_ref()[..8]);
        assert_eq!(invite_payload_check_hex("test-payload-a"), expected_a);
        assert_ne!(
            invite_payload_check_hex("test-payload-a"),
            invite_payload_check_hex("test-payload-b")
        );

        // PublicKey::from_hex, Debug, and Display.
        let kp1 = keypair(80);
        let pk = *kp1.public_key();
        let pk_hex = pk.to_hex();
        assert_eq!(PublicKey::from_hex(&format!("  {pk_hex}  ")).unwrap(), pk);
        let short_err = PublicKey::from_hex("aabb").unwrap_err();
        assert!(short_err.to_string().contains("32 bytes"), "{short_err}");
        assert_eq!(format!("{pk:?}"), format!("PublicKey({pk_hex})"));
        assert_eq!(pk.to_string(), pk_hex);

        // NodeKeypair::eq must compare both private keys and derived public keys.
        let kp1_dup = NodeKeypair::from_private_bytes(*kp1.private_bytes()).unwrap();
        let kp2 = keypair(81);
        assert_eq!(kp1, kp1_dup);
        assert_ne!(kp1, kp2);

        // Two distinct raw 32-byte private keys that clamp to the same X25519 scalar share the
        // same public key, yet NodeKeypair::eq must still return false (&& rather than ||).
        let mut raw_a = [0x11u8; KEY_LEN];
        raw_a[0] = 0x00;
        raw_a[31] = 0x40;
        let mut raw_b = raw_a;
        raw_b[0] = 0x01;
        let clamped_a = NodeKeypair::from_private_bytes(raw_a).unwrap();
        let clamped_b = NodeKeypair::from_private_bytes(raw_b).unwrap();
        assert_eq!(clamped_a.public_key(), clamped_b.public_key());
        assert_ne!(clamped_a, clamped_b);

        // RedactedBytes32 hex round-trip and rejection of malformed inputs.
        let rb = RedactedBytes32([0xab; KEY_LEN]);
        let rb_hex = rb.to_hex();
        assert_eq!(rb_hex, "ab".repeat(KEY_LEN));
        assert_eq!(
            RedactedBytes32::from_hex(&format!("  {rb_hex}\n")),
            Some(rb)
        );
        assert_eq!(RedactedBytes32::from_hex("aabb"), None);
        assert_eq!(RedactedBytes32::from_hex("zzzz"), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn keypair_file_comments_overwrite_and_missing_parent_errors() {
        let dir = tempfile::tempdir().unwrap();
        let kp1 = keypair(82);
        let kp2 = keypair(83);

        // load_file skips comment lines and blank lines before the hex key line.
        let commented = dir.path().join("commented.key");
        let content = format!("# OxideSwarm node key\n\n  {}  \n", kp1.private_hex());
        std::fs::write(&commented, content).unwrap();
        assert_eq!(NodeKeypair::load_file(&commented).unwrap(), kp1);

        // save_file(overwrite=false) creates new files and refuses to overwrite existing ones;
        // save_file(overwrite=true) atomically replaces an existing key file.
        let key_path = dir.path().join("node.key");
        kp1.save_file(&key_path, false).unwrap();
        let refuse_err = kp2.save_file(&key_path, false).unwrap_err();
        assert!(
            refuse_err
                .to_string()
                .contains("refusing to overwrite existing key file"),
            "{refuse_err}"
        );
        assert_eq!(NodeKeypair::load_file(&key_path).unwrap(), kp1);

        kp2.save_file(&key_path, true).unwrap();
        assert_eq!(NodeKeypair::load_file(&key_path).unwrap(), kp2);

        // load_or_generate_file surfaces save_file's directory creation error directly when the
        // path does not exist (instead of falling into load_file).
        let blocker = dir.path().join("not_a_dir");
        std::fs::write(&blocker, b"file").unwrap();
        let dir_err = NodeKeypair::load_or_generate_file(&blocker.join("node.key")).unwrap_err();
        assert!(
            dir_err.to_string().contains("cannot create directory"),
            "{dir_err}"
        );
    }

    #[test]
    fn default_and_explicit_key_paths_resolve_expected_filenames() {
        let custom = Path::new("custom_state_dir");
        assert_eq!(
            node_key_path(Some(custom)),
            Some(custom.join(NODE_KEY_FILE_NAME))
        );
        assert_eq!(
            master_noise_key_path(Some(custom)),
            Some(custom.join(MASTER_NOISE_KEY_FILE_NAME))
        );

        let has_env_home = std::env::var_os("OXIDESWARM_HOME")
            .filter(|s| !s.is_empty())
            .is_some()
            || std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .filter(|s| !s.is_empty())
                .is_some();
        if has_env_home {
            let default_dir = default_oxideswarm_dir().expect("default dir from env");
            assert!(!default_dir.as_os_str().is_empty());
            let expected_node = default_dir.join(NODE_KEY_FILE_NAME);
            let expected_master = default_dir.join(MASTER_NOISE_KEY_FILE_NAME);
            assert_eq!(default_node_key_path(), Some(expected_node.clone()));
            assert_eq!(node_key_path(None), Some(expected_node));
            assert_eq!(master_noise_key_path(None), Some(expected_master));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn member_roles_entries_and_control_format_char_predicates() {
        assert_eq!(MemberRole::Worker.as_str(), "worker");
        assert_eq!(MemberRole::Client.as_str(), "client");
        assert_eq!(MemberRole::Admin.as_str(), "admin");
        assert_eq!(MemberRole::Worker.to_string(), "worker");
        assert_eq!(MemberRole::Client.to_string(), "client");
        assert_eq!(MemberRole::Admin.to_string(), "admin");

        let pk = *keypair(84).public_key();
        // Omitting `roles` in JSON falls back to default_member_roles() = [Worker].
        let raw_json = format!(r#"{{"public_key":"{}"}}"#, pk.to_hex());
        let defaulted: MemberEntry = serde_json::from_str(&raw_json).unwrap();
        assert_eq!(defaulted.roles, vec![MemberRole::Worker]);
        assert_eq!(defaulted.effective_id(), pk.member_id());

        let none = MemberEntry::new("none", pk, []);
        assert!(!none.has_any_role());
        assert!(!none.has_worker_role());
        assert!(!none.has_client_role());
        assert!(!none.has_admin_role());

        let worker = MemberEntry::new("w", pk, [MemberRole::Worker]);
        assert!(worker.has_any_role());
        assert!(worker.has_worker_role());
        assert!(!worker.has_client_role());
        assert!(!worker.has_admin_role());

        let client = MemberEntry::new("c", pk, [MemberRole::Client]);
        assert!(client.has_any_role());
        assert!(!client.has_worker_role());
        assert!(client.has_client_role());
        assert!(!client.has_admin_role());

        // Per design 0051 D3, admin implies client but not worker.
        let admin = MemberEntry::new("a", pk, [MemberRole::Admin]);
        assert!(admin.has_any_role());
        assert!(!admin.has_worker_role());
        assert!(admin.has_client_role());
        assert!(admin.has_admin_role());

        assert!(!is_control_or_format_char('a'));
        assert!(is_control_or_format_char('\x07'));
        assert!(is_control_or_format_char('\u{202E}'));
        assert!(is_control_or_format_char('\u{FEFF}'));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn pairing_code_derivation_and_verification_edge_cases() {
        let hash = [0x5Au8; KEY_LEN];
        let mut ctx = digest::Context::new(&digest::SHA256);
        ctx.update(LABEL_PAIRING_CODE);
        ctx.update(&hash);
        let d = ctx.finish();
        let b = d.as_ref();
        let expected_num = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) % 1_000_000;
        let expected = format!("{expected_num:06}");
        assert_eq!(derive_pairing_code(&hash).as_str(), expected);

        assert!(verify_pairing_code("123456", "123456"));
        assert!(verify_pairing_code(" 123456 ", " 123-456 "));
        assert!(!verify_pairing_code("123456", "123457"));
        assert!(!verify_pairing_code("12345", "123456"));
        assert!(!verify_pairing_code("123456", "12345"));
        assert!(!verify_pairing_code("12345a", "12345a"));
        assert!(!verify_pairing_code("123456", "12345a"));
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    async fn parse_v3_hello_and_server_handshake_from_hello_boundaries() {
        assert_eq!(
            parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0, 10, 0x01]),
            Some((10, HandshakePurpose::Member))
        );
        assert_eq!(parse_v3_hello_body(&[0x02, 0, 0, 0, 10, 0x01]), None);
        assert_eq!(parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0]), None);

        let master_kp = keypair(85);
        let worker_kp = keypair(86);

        // Over-limit hello_frame (> PRE_AUTH_MAX_FRAME) fails with the pre-auth limit message.
        let (_c1, mut s1) = pair();
        let over_hello = vec![0u8; PRE_AUTH_MAX_FRAME + 1];
        let over_err = v3_server_handshake_from_hello(&mut s1, &over_hello, &master_kp, |_| true)
            .await
            .unwrap_err();
        assert!(
            over_err.to_string().contains("pre-authentication limit"),
            "{over_err}"
        );

        // Exact PRE_AUTH_MAX_FRAME length passes the size check and fails at frame validation.
        let (_c2, mut s2) = pair();
        let exact_hello = vec![0u8; PRE_AUTH_MAX_FRAME];
        let exact_err = v3_server_handshake_from_hello(&mut s2, &exact_hello, &master_kp, |_| true)
            .await
            .unwrap_err();
        assert!(
            exact_err
                .to_string()
                .contains("first frame was not an authentication HELLO"),
            "{exact_err}"
        );

        // Valid HELLO followed by an empty KIND_NOISE_MSG1 frame fails before Noise decryption.
        let (mut c3, mut s3) = pair();
        let valid_hello = build_v3_hello_frame(PROTOCOL_VERSION_CURRENT, HandshakePurpose::Member);
        let empty_msg1 = auth_frame(KIND_NOISE_MSG1, &[]);
        c3.send_raw_frame(empty_msg1).await.unwrap();
        let msg1_err = v3_server_handshake_from_hello(&mut s3, &valid_hello, &master_kp, |_| true)
            .await
            .unwrap_err();
        assert!(
            msg1_err
                .to_string()
                .contains("expected Noise IK message 1 frame"),
            "{msg1_err}"
        );

        // PendingV3Session::Debug prints the struct name, peer pubkey, and redacted secrets.
        let (mut c4, mut s4) = pair();
        let master_pub = *master_kp.public_key();
        let worker_pub = *worker_kp.public_key();
        let (c_res, s_res) = tokio::join!(
            v3_client_handshake(&mut c4, &worker_kp, &master_pub, HandshakePurpose::Member),
            v3_server_handshake(&mut s4, &master_kp, |pk| *pk == worker_pub)
        );
        c_res.unwrap();
        let pending = s_res.unwrap();
        let dbg = format!("{pending:?}");
        assert!(dbg.contains("PendingV3Session"), "{dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
        assert!(dbg.contains(&worker_kp.public_key_hex()), "{dbg}");
        assert!(!dbg.contains(&hex_encode(pending.session_key())), "{dbg}");
        assert!(
            !dbg.contains(&hex_encode(pending.handshake_hash())),
            "{dbg}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        miri,
        ignore = "Miri: ring detects CPU features in C and assembly and touches host filesystem"
    )]
    fn bug89_node_keypair_refuses_symlinks_linked_parents_and_dangling_links() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real_dir");
        let real_key = real_dir.join(NODE_KEY_FILE_NAME);
        let kp = NodeKeypair::generate().unwrap();
        kp.save_file(&real_key, false).unwrap();

        // 1. Direct symlink to real key refused on load and overwrite save.
        let link_file = tmp.path().join("link.key");
        symlink(&real_key, &link_file).unwrap();
        let err_load = NodeKeypair::load_file(&link_file).unwrap_err();
        assert!(
            err_load.to_string().contains("symbolic link")
                || err_load.to_string().contains("reparse"),
            "load_file must refuse symlink key, got: {err_load}"
        );
        let err_save = kp.save_file(&link_file, true).unwrap_err();
        assert!(
            err_save.to_string().contains("symbolic link")
                || err_save.to_string().contains("reparse"),
            "save_file must refuse symlink key target, got: {err_save}"
        );

        // 2. Linked parent dir refused on load and save.
        let link_dir = tmp.path().join("link_dir");
        symlink(&real_dir, &link_dir).unwrap();
        let via_link_dir = link_dir.join(NODE_KEY_FILE_NAME);
        assert!(NodeKeypair::load_file(&via_link_dir).is_err());
        assert!(kp.save_file(&via_link_dir, true).is_err());

        // 3. Dangling symlink refused by load_or_generate_file.
        let dangling = tmp.path().join("dangling.key");
        symlink(tmp.path().join("missing_target"), &dangling).unwrap();
        let err_gen = NodeKeypair::load_or_generate_file(&dangling).unwrap_err();
        assert!(
            err_gen.to_string().contains("symbolic link")
                || err_gen.to_string().contains("reparse"),
            "load_or_generate_file must refuse dangling symlink, got: {err_gen}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri: filesystem permissions and ring")]
    fn key_file_load_warns_only_on_group_or_world_bits_and_save_preserves_existing_parent_mode() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct WarnCounter(Arc<AtomicUsize>);
        impl tracing::Subscriber for WarnCounter {
            fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }
            fn event(&self, event: &tracing::Event<'_>) {
                if *event.metadata().level() == tracing::Level::WARN {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            fn enter(&self, _span: &tracing::span::Id) {}
            fn exit(&self, _span: &tracing::span::Id) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let kp = NodeKeypair::generate().unwrap();

        // 1. New parent directory created by save_file is locked down to 0700.
        let new_parent = dir.path().join("fresh-dir");
        let new_key = new_parent.join("node.key");
        kp.save_file(&new_key, false).unwrap();
        let new_parent_mode = std::fs::metadata(&new_parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(new_parent_mode, 0o700, "new parent dir must be 0700");

        // 2. Pre-existing parent directory keeps its existing mode instead of being chmod'd.
        let existing_parent = dir.path().join("existing-dir");
        std::fs::create_dir(&existing_parent).unwrap();
        std::fs::set_permissions(&existing_parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let existing_key = existing_parent.join("node.key");
        kp.save_file(&existing_key, false).unwrap();
        let existing_mode = std::fs::metadata(&existing_parent)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            existing_mode, 0o755,
            "pre-existing parent dir mode must not be clobbered"
        );

        // 3. load_file emits zero warnings for 0600 and warns on group (0640) or world (0604) bits.
        let count_warns = |mode: u32| -> usize {
            std::fs::set_permissions(&new_key, std::fs::Permissions::from_mode(mode)).unwrap();
            let warns = Arc::new(AtomicUsize::new(0));
            let sub = WarnCounter(Arc::clone(&warns));
            let loaded =
                tracing::subscriber::with_default(sub, || NodeKeypair::load_file(&new_key))
                    .expect("load key file");
            assert_eq!(loaded, kp);
            warns.load(Ordering::SeqCst)
        };
        assert_eq!(count_warns(0o600), 0, "0600 key file must not warn");
        assert_eq!(count_warns(0o640), 1, "group-readable key file must warn");
        assert_eq!(count_warns(0o604), 1, "world-readable key file must warn");
    }

    #[test]
    fn ma3_noise_auth_hello_and_purpose_parser_error_paths() {
        // 1. parse_v3_hello_body rejects empty, wrong version, truncated length, unknown purpose,
        //    and trailing bytes after Member/Enroll purpose.
        assert_eq!(parse_v3_hello_body(&[]), None);
        assert_eq!(parse_v3_hello_body(&[AUTH_VERSION_V3]), None);
        assert_eq!(parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0, 11]), None);
        assert_eq!(parse_v3_hello_body(&[0x01, 0, 0, 0, 11, 0x01]), None);
        assert_eq!(parse_v3_hello_body(&[0x04, 0, 0, 0, 11, 0x01]), None);
        assert_eq!(
            parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0, 11, 0x00]),
            None
        );
        assert_eq!(
            parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0, 11, 0x03]),
            None
        );
        assert_eq!(
            parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0, 11, 0xff]),
            None
        );
        assert_eq!(
            parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0, 11, 0x01, 0x99]),
            None
        );

        // 2. Valid Member and Enroll encodings parse cleanly.
        assert_eq!(
            parse_v3_hello_body(&[AUTH_VERSION_V3, 0, 0, 0, 11, 0x01]),
            Some((11, HandshakePurpose::Member))
        );
        let enroll_body = [AUTH_VERSION_V3, 0, 0, 0, 11, 0x02];
        assert!(matches!(
            parse_v3_hello_body(&enroll_body),
            Some((11, HandshakePurpose::Enroll))
        ));

        // 3. PublicKey::from_hex rejects wrong length, non-hex, and non-ASCII inputs.
        assert!(PublicKey::from_hex("").is_err());
        assert!(PublicKey::from_hex(&"ab".repeat(31)).is_err());
        assert!(PublicKey::from_hex(&"ab".repeat(33)).is_err());
        assert!(PublicKey::from_hex(&format!("{}zz", "ab".repeat(31))).is_err());
        assert!(PublicKey::from_hex(&"é".repeat(32)).is_err());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    async fn bug181_revoked_v3_member_reports_membership_not_cluster_secret() {
        let master_kp = NodeKeypair::generate().unwrap();
        let revoked_kp = NodeKeypair::generate().unwrap();
        let (c_stream, s_stream) = tokio::io::duplex(4096);
        let mut client_t = MessageTransport::new(c_stream);
        let mut server_t = MessageTransport::new(s_stream);

        let master_pub = *master_kp.public_key();
        let server_fut =
            async move { v3_server_handshake(&mut server_t, &master_kp, |_| false).await };
        let client_fut = async move {
            v3_client_handshake(
                &mut client_t,
                &revoked_kp,
                &master_pub,
                HandshakePurpose::Member,
            )
            .await
        };

        let (server_res, client_res) = tokio::join!(server_fut, client_fut);
        assert!(server_res.is_err());
        let err = client_res.unwrap_err().to_string();
        assert!(
            err.contains("no longer a member"),
            "revoked v3 member must see membership text, got: {err}"
        );
        assert!(
            !err.to_ascii_lowercase().contains("cluster secret"),
            "revoked v3 member must not be told the cluster secret is wrong, got: {err}"
        );

        // Verify the master still sends only the generic `REJECT_AUTH_FAILED` frame to strangers.
        let master_kp2 = NodeKeypair::generate().unwrap();
        let stranger_kp = NodeKeypair::generate().unwrap();
        let (c2, s2) = tokio::io::duplex(4096);
        let mut ct2 = MessageTransport::new(c2);
        let mut st2 = MessageTransport::new(s2);
        let master_pub2 = *master_kp2.public_key();
        let srv = tokio::spawn(async move {
            let _ = v3_server_handshake(&mut st2, &master_kp2, |_| false).await;
        });
        let hello = build_v3_hello_frame(PROTOCOL_VERSION_CURRENT, HandshakePurpose::Member);
        let params: snow::params::NoiseParams = NOISE_PATTERN.parse().unwrap();
        let mut hs = snow::Builder::new(params)
            .local_private_key(stranger_kp.private_bytes())
            .unwrap()
            .remote_public_key(master_pub2.as_bytes())
            .unwrap()
            .prologue(&hello)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut msg1 = [0u8; PRE_AUTH_MAX_FRAME];
        let n = hs.write_message(&[], &mut msg1).unwrap();
        ct2.send_raw_frame(hello).await.unwrap();
        ct2.send_raw_frame(auth_frame(KIND_NOISE_MSG1, &[&msg1[..n]]))
            .await
            .unwrap();
        let frame = recv_auth_frame(&mut ct2).await.unwrap().unwrap();
        let (kind, body) = split_auth_frame(&frame).unwrap();
        assert_eq!(kind, KIND_REJECT);
        assert_eq!(body, REJECT_AUTH_FAILED.as_bytes());
        srv.await.unwrap();
    }
}
