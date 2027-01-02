//! Shared OXS-AUTH v3 invite token encoding and checksummed parsing (`oxs1-invite:...`,
//! design 0051 / design 0130 D4–D5).

use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};

use rusty_grid_core::noise_auth::{
    invite_payload_check_hex, is_control_or_format_char, MemberRole, PublicKey, RedactedBytes32,
};

/// Every invite token starts with this prefix.
pub const INVITE_PREFIX: &str = "oxs1-invite:";

/// Bytes of SHA-256 kept in the `<check>` suffix (8 bytes = 16 hex characters).
const CHECK_BYTES: usize = 8;

/// Longest address or ticket field allowed inside an invite payload.
pub const MAX_FIELD_LEN: usize = 2048;

/// Decoded contents of an `oxs1-invite:<base64url payload>.<check>` invite string.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteToken {
    /// Address of the master's grid port (`host:port`), if the invite carries one.
    pub master: Option<String>,
    /// P2P connection ticket of the master, if the invite carries one.
    pub ticket: Option<String>,
    /// Master's static OXS-AUTH v3 X25519 public key.
    pub master_key: PublicKey,
    /// 16-byte random invite identifier (32 lowercase hex chars).
    pub invite_id: String,
    /// 32-byte random invite secret used to compute the `ENROLL` proof.
    pub invite_secret: RedactedBytes32,
    /// Unix timestamp (seconds) when the invite expires.
    pub expires_at: u64,
    /// Roles granted to a machine that redeems this invite.
    pub roles: Vec<MemberRole>,
    /// Whether an admin must approve the enrollment request before it completes.
    pub require_approval: bool,
}

impl std::fmt::Debug for InviteToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InviteToken")
            .field("master", &self.master)
            .field("ticket", &self.ticket.as_ref().map(|_| "<present>"))
            .field("master_key", &self.master_key)
            .field("invite_id", &self.invite_id)
            .field("invite_secret", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("roles", &self.roles)
            .field("require_approval", &self.require_approval)
            .finish()
    }
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
struct InvitePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    m: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
    mk: String,
    id: String,
    s: String,
    exp: u64,
    r: Vec<MemberRole>,
    #[serde(default = "default_true")]
    ap: bool,
}

/// Why an invite string was refused. Never contains the invite text or secret.
#[derive(Debug, PartialEq, Eq)]
pub enum InviteTokenError {
    NotAnInvite,
    Corrupt,
    Invalid(&'static str),
}

impl std::fmt::Display for InviteTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnInvite => {
                write!(f, "this is not an invite (it must start with {INVITE_PREFIX})")
            }
            Self::Corrupt => f.write_str(
                "the invite is damaged: its checksum failed (a character was changed, lost or added while copying). Ask the cluster admin for a fresh `oxideswarm invite` and copy it whole",
            ),
            Self::Invalid(why) => write!(f, "the invite is invalid: {why}"),
        }
    }
}

impl std::error::Error for InviteTokenError {}

/// Returns `true` when `value` is a non-empty, whitespace-free invite address or ticket field
/// within [`MAX_FIELD_LEN`].
pub fn field_ok(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_FIELD_LEN && !value.chars().any(char::is_whitespace)
}

/// Strips Unicode control and bidirectional format characters before displaying peer-supplied text.
pub fn sanitize_terminal_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !is_control_or_format_char(*c))
        .collect()
}

impl InviteToken {
    /// Encodes the invite as `oxs1-invite:<base64url payload>.<check>`.
    pub fn encode(&self) -> String {
        let payload = InvitePayload {
            m: self.master.clone(),
            t: self.ticket.clone(),
            mk: self.master_key.to_hex(),
            id: self.invite_id.clone(),
            s: self.invite_secret.to_hex(),
            exp: self.expires_at,
            r: self.roles.clone(),
            ap: self.require_approval,
        };
        let json = serde_json::to_vec(&payload).expect("InvitePayload serializes to JSON");
        let text = URL_SAFE_NO_PAD.encode(json);
        let check = invite_payload_check_hex(&text);
        format!("{INVITE_PREFIX}{text}.{check}")
    }

    /// Parses and verifies the `<check>` suffix of an invite string.
    pub fn decode(token: &str) -> Result<Self, InviteTokenError> {
        let body = token
            .trim()
            .strip_prefix(INVITE_PREFIX)
            .ok_or(InviteTokenError::NotAnInvite)?;
        let (text, check) = body.rsplit_once('.').ok_or(InviteTokenError::Corrupt)?;
        if text.is_empty() || check.len() != CHECK_BYTES * 2 {
            return Err(InviteTokenError::Corrupt);
        }
        let expected = invite_payload_check_hex(text);
        let same = expected.len() == check.len()
            && expected
                .bytes()
                .zip(check.bytes())
                .fold(0u8, |acc, (a, b)| {
                    acc | (a.to_ascii_lowercase() ^ b.to_ascii_lowercase())
                })
                == 0;
        if !same {
            return Err(InviteTokenError::Corrupt);
        }
        let json = URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| InviteTokenError::Corrupt)?;
        let payload: InvitePayload =
            serde_json::from_slice(&json).map_err(|_| InviteTokenError::Corrupt)?;

        let master_key = PublicKey::from_hex(&payload.mk)
            .map_err(|_| InviteTokenError::Invalid("master key is malformed"))?;
        let invite_secret = RedactedBytes32::from_hex(&payload.s)
            .ok_or(InviteTokenError::Invalid("invite secret is malformed"))?;
        if payload.id.len() != 32 || !payload.id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(InviteTokenError::Invalid("invite id is malformed"));
        }
        if payload.r.is_empty() {
            return Err(InviteTokenError::Invalid("invite grants no roles"));
        }
        if payload.m.is_none() && payload.t.is_none() {
            return Err(InviteTokenError::Invalid(
                "it has neither a master address nor a P2P ticket",
            ));
        }
        if payload.m.as_deref().is_some_and(|m| !field_ok(m)) {
            return Err(InviteTokenError::Invalid("the master address is malformed"));
        }
        if payload.t.as_deref().is_some_and(|t| !field_ok(t)) {
            return Err(InviteTokenError::Invalid("the P2P ticket is malformed"));
        }

        Ok(Self {
            master: payload.m,
            ticket: payload.t,
            master_key,
            invite_id: payload.id.to_ascii_lowercase(),
            invite_secret,
            expires_at: payload.exp,
            roles: payload.r,
            require_approval: payload.ap,
        })
    }

    /// Returns `true` if `now_secs >= self.expires_at`.
    pub fn is_expired_at(&self, now_secs: u64) -> bool {
        now_secs >= self.expires_at
    }

    /// Returns `true` if the invite is expired according to the system clock.
    pub fn is_expired(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.is_expired_at(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::noise_auth::NodeKeypair;

    #[test]
    fn invite_token_roundtrip_and_redacted_debug() {
        let kp = NodeKeypair::generate().unwrap();
        let token = InviteToken {
            master: Some("192.168.1.5:8088".into()),
            ticket: Some("node1exampleticket".into()),
            master_key: *kp.public_key(),
            invite_id: "ab".repeat(16),
            invite_secret: RedactedBytes32([0x42; 32]),
            expires_at: 2_000_000_000,
            roles: vec![MemberRole::Admin],
            require_approval: true,
        };
        let encoded = token.encode();
        assert!(encoded.starts_with(INVITE_PREFIX));
        let decoded = InviteToken::decode(&encoded).unwrap();
        assert_eq!(decoded, token);

        let dbg = format!("{decoded:?}");
        assert!(!dbg.contains("42424242"));
        assert!(!dbg.contains("node1exampleticket"));

        let mut tampered = encoded.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'a' { 'b' } else { 'a' });
        assert_eq!(
            InviteToken::decode(&tampered),
            Err(InviteTokenError::Corrupt)
        );
    }
}
