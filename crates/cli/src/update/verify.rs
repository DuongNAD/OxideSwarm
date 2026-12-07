//! Cryptographic verification of release checksums and archives (`UPD-1`, `design 0118`).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use ring::signature::{UnparsedPublicKey, ED25519};

use super::release::UpdateHttpPolicy;
use super::UpdateError;

/// Compiled-in ed25519 verifying key for `SHA256SUMS.sig`.
///
/// Remains all-zero until the owner generates the offline release signing key (`Q109`/`Q111`).
/// Production updates fail closed with exit `21` whenever this key is all-zero.
pub const RELEASE_SIGNING_PUBLIC_KEY: [u8; 32] = [0u8; 32];

/// Environment variable allowing a test verifying key strictly against a loopback fake server.
pub const TEST_PUBKEY_ENV: &str = "OXIDESWARM_UPDATE_TEST_PUBKEY";

/// Resolves the 32-byte ed25519 verifying key, failing closed if unset or misused off-loopback.
pub fn resolve_verifying_key(
    policy: &UpdateHttpPolicy,
    explicit_override: Option<[u8; 32]>,
) -> Result<[u8; 32], UpdateError> {
    if let Some(key) = explicit_override {
        if !policy.is_loopback_base() {
            return Err(UpdateError::Verify(
                "test signing public key override is only permitted against a loopback OXIDESWARM_UPDATE_BASE_URL".into(),
            ));
        }
        if key == [0u8; 32] {
            return Err(UpdateError::Verify(
                "refusing all-zero test verifying public key".into(),
            ));
        }
        return Ok(key);
    }

    if let Ok(raw_env) = std::env::var(TEST_PUBKEY_ENV) {
        let trimmed = raw_env.trim();
        if !trimmed.is_empty() {
            if !policy.is_loopback_base() {
                return Err(UpdateError::Verify(format!(
                    "{TEST_PUBKEY_ENV} is only permitted when OXIDESWARM_UPDATE_BASE_URL points to loopback"
                )));
            }
            let key = decode_32_byte_key(trimmed)?;
            if key == [0u8; 32] {
                return Err(UpdateError::Verify(format!(
                    "refusing all-zero verifying key in {TEST_PUBKEY_ENV}"
                )));
            }
            return Ok(key);
        }
    }

    if RELEASE_SIGNING_PUBLIC_KEY == [0u8; 32] {
        return Err(UpdateError::Verify(
            "release signing public key is not yet configured in this build (Q109/Q111); refusing unverified remote update".into(),
        ));
    }

    Ok(RELEASE_SIGNING_PUBLIC_KEY)
}

/// Decodes a 64-byte ed25519 signature from raw 64 bytes, 128-char hex, or standard base64.
pub fn decode_ed25519_signature(raw: &[u8]) -> Result<[u8; 64], UpdateError> {
    if raw.len() == 64 {
        let mut sig = [0u8; 64];
        sig.copy_from_slice(raw);
        return Ok(sig);
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| {
            UpdateError::Verify(format!(
                "SHA256SUMS.sig has invalid length {} bytes (expected 64 raw bytes, 128 hex chars, or base64)",
                raw.len()
            ))
        })?
        .trim();

    if text.len() == 128 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex_decode(text)?;
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&bytes);
        return Ok(sig);
    }

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| {
            UpdateError::Verify(
                "SHA256SUMS.sig is neither 64 raw bytes, 128-char hex, nor valid base64".into(),
            )
        })?;
    if decoded.len() != 64 {
        return Err(UpdateError::Verify(format!(
            "decoded SHA256SUMS.sig length is {} bytes, expected 64",
            decoded.len()
        )));
    }
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&decoded);
    Ok(sig)
}

/// Verifies the ed25519 signature over the exact `SHA256SUMS` bytes.
pub fn verify_sha256sums_signature(
    pubkey: &[u8; 32],
    sums_bytes: &[u8],
    sig_raw: &[u8],
) -> Result<(), UpdateError> {
    let sig = decode_ed25519_signature(sig_raw)?;
    let verifier = UnparsedPublicKey::new(&ED25519, pubkey);
    verifier.verify(sums_bytes, &sig).map_err(|_| {
        UpdateError::Verify(
            "ed25519 signature verification failed for SHA256SUMS.sig; refusing update".into(),
        )
    })
}

/// Looks up the expected 32-byte SHA-256 digest for `asset_name` inside verified `SHA256SUMS`.
pub fn lookup_expected_sha256(
    sums_bytes: &[u8],
    asset_name: &str,
) -> Result<[u8; 32], UpdateError> {
    let text = std::str::from_utf8(sums_bytes)
        .map_err(|_| UpdateError::Verify("SHA256SUMS is not valid UTF-8".into()))?;

    let mut found: Option<[u8; 32]> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Standard coreutils format: `<64-hex>  <name>` or `<64-hex> *<name>`.
        let Some((hash_part, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let filename = rest.trim_start().trim_start_matches('*');
        let filename = filename.strip_prefix("./").unwrap_or(filename);
        if filename != asset_name {
            continue;
        }
        if hash_part.len() != 64 || !hash_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(UpdateError::Verify(format!(
                "malformed SHA-256 entry for '{asset_name}' in SHA256SUMS"
            )));
        }
        let decoded = hex_decode(hash_part)?;
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&decoded);
        if let Some(prev) = found {
            if prev != digest {
                return Err(UpdateError::Verify(format!(
                    "conflicting duplicate SHA256SUMS entries for '{asset_name}'"
                )));
            }
        }
        found = Some(digest);
    }

    found.ok_or_else(|| {
        UpdateError::Verify(format!(
            "asset '{asset_name}' not listed in verified SHA256SUMS"
        ))
    })
}

/// Compares expected and actual SHA-256 digests in constant time.
pub fn verify_sha256_equal(
    expected: &[u8; 32],
    actual: &[u8; 32],
    asset_name: &str,
) -> Result<(), UpdateError> {
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(actual.iter()) {
        diff |= a ^ b;
    }
    if std::hint::black_box(diff) == 0 {
        Ok(())
    } else {
        Err(UpdateError::Verify(format!(
            "SHA-256 checksum mismatch for '{asset_name}'; downloaded archive may be corrupted or tampered"
        )))
    }
}

/// Optional secondary verification via `gh attestation verify` when downloading from real GitHub.
///
/// Skipped (returns `Ok(None)`) when `OXIDESWARM_UPDATE_BASE_URL` is set or `gh` is not installed.
pub async fn maybe_verify_gh_attestation(
    policy: &UpdateHttpPolicy,
    archive_path: &Path,
) -> Result<Option<String>, UpdateError> {
    if policy.is_custom_base() {
        return Ok(None);
    }
    let child = match tokio::process::Command::new("gh")
        .args(["attestation", "verify"])
        .arg(archive_path)
        .args(["--repo", "DuongNAD/OxideSwarm"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Ok(None),
    };

    match tokio::time::timeout(Duration::from_secs(30), child.wait_with_output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(Some("gh attestation verified".into())),
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            // If `gh` is unauthenticated or offline, do not fail a valid ed25519 signature;
            // only treat explicit verification mismatches as fatal.
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("not logged into")
                || lower.contains("authentication")
                || lower.contains("unknown command")
            {
                Ok(None)
            } else {
                Err(UpdateError::Verify(format!(
                    "gh attestation verify failed: {}",
                    stderr.trim()
                )))
            }
        }
        Ok(Err(_)) | Err(_) => Ok(None),
    }
}

fn decode_32_byte_key(text: &str) -> Result<[u8; 32], UpdateError> {
    if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex_decode(text)?;
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        return Ok(out);
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| {
            UpdateError::Verify(
                "invalid verifying public key (expected 64-char hex or base64)".into(),
            )
        })?;
    if decoded.len() != 32 {
        return Err(UpdateError::Verify(format!(
            "verifying public key must be 32 bytes (got {})",
            decoded.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Ok(out)
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, UpdateError> {
    if !hex.len().is_multiple_of(2) {
        return Err(UpdateError::Verify("odd-length hex string".into()));
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, UpdateError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(UpdateError::Verify(format!("invalid hex byte 0x{b:02x}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_loopback_rejects_test_pubkey_override() {
        let p = UpdateHttpPolicy::from_override(None).unwrap();
        let err = resolve_verifying_key(&p, Some([7u8; 32])).unwrap_err();
        assert_eq!(
            err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn sums_parser_rejects_conflicting_duplicates() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let text = format!("{a}  pkg.tar.gz\n{b}  pkg.tar.gz\n");
        let err = lookup_expected_sha256(text.as_bytes(), "pkg.tar.gz").unwrap_err();
        assert_eq!(
            err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }
}
