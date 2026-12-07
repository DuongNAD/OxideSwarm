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
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn hex_lower(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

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
    fn resolve_verifying_key_loopback_and_production_fail_closed() {
        let loopback = UpdateHttpPolicy::from_override(Some("http://127.0.0.1:18080")).unwrap();
        // Loopback accepts non-zero explicit test key.
        let key = [0x42u8; 32];
        assert_eq!(resolve_verifying_key(&loopback, Some(key)).unwrap(), key);

        // Loopback refuses all-zero explicit key.
        let zero_err = resolve_verifying_key(&loopback, Some([0u8; 32])).unwrap_err();
        assert_eq!(
            zero_err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
        assert!(zero_err.to_string().contains("all-zero"));

        // Non-loopback production policy with all-zero compiled key fails closed.
        let prod = UpdateHttpPolicy::from_override(None).unwrap();
        let prod_err = resolve_verifying_key(&prod, None).unwrap_err();
        assert_eq!(
            prod_err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
        assert!(prod_err.to_string().contains("Q109/Q111"));
    }

    #[test]
    fn decode_32_byte_key_accepts_hex_and_base64_and_rejects_invalid() {
        let expected = [0xabu8; 32];
        let hex_lo = hex_lower(&expected);
        let hex_hi = hex_lo.to_ascii_uppercase();
        let b64 = base64::engine::general_purpose::STANDARD.encode(expected);

        assert_eq!(decode_32_byte_key(&hex_lo).unwrap(), expected);
        assert_eq!(decode_32_byte_key(&hex_hi).unwrap(), expected);
        assert_eq!(decode_32_byte_key(&b64).unwrap(), expected);

        // Wrong decoded byte length in base64 (16 bytes instead of 32).
        let short_b64 = base64::engine::general_purpose::STANDARD.encode([1u8; 16]);
        let err = decode_32_byte_key(&short_b64).unwrap_err();
        assert_eq!(
            err.exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // 64-char non-hex string that is also invalid base64.
        let bad = format!("{}!", "g".repeat(63));
        assert_eq!(
            decode_32_byte_key(&bad).unwrap_err().exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn decode_ed25519_signature_formats_and_rejections() {
        let mut raw = [0u8; 64];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(3).wrapping_add(1);
        }
        assert_eq!(decode_ed25519_signature(&raw).unwrap(), raw);

        let hex_with_ws = format!("  {}\r\n", hex_lower(&raw).to_ascii_uppercase());
        assert_eq!(
            decode_ed25519_signature(hex_with_ws.as_bytes()).unwrap(),
            raw
        );

        let b64_with_ws = format!(
            "\n{}\n",
            base64::engine::general_purpose::STANDARD.encode(raw)
        );
        assert_eq!(
            decode_ed25519_signature(b64_with_ws.as_bytes()).unwrap(),
            raw
        );

        // Non-UTF-8 buffer of length != 64 fails closed.
        let bad_utf8 = vec![0xffu8; 63];
        assert_eq!(
            decode_ed25519_signature(&bad_utf8).unwrap_err().exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Valid base64 decoding to 32 bytes (not 64) fails closed.
        let b64_short = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        assert_eq!(
            decode_ed25519_signature(b64_short.as_bytes())
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Invalid ASCII / garbage text fails closed.
        assert_eq!(
            decode_ed25519_signature(b"not-a-signature!!!")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn ed25519_signature_verification_roundtrips_and_rejects_tampering() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let mut pubkey = [0u8; 32];
        pubkey.copy_from_slice(kp.public_key().as_ref());

        let sums =
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  oxideswarm.zip\n";
        let sig_raw = kp.sign(sums);
        let sig_hex = format!("{}\n", hex_lower(sig_raw.as_ref()));
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig_raw.as_ref());

        verify_sha256sums_signature(&pubkey, sums, sig_raw.as_ref()).unwrap();
        verify_sha256sums_signature(&pubkey, sums, sig_hex.as_bytes()).unwrap();
        verify_sha256sums_signature(&pubkey, sums, sig_b64.as_bytes()).unwrap();

        // Single-bit message tamper must fail.
        let mut tampered_sums = sums.to_vec();
        tampered_sums[0] ^= 0x01;
        assert_eq!(
            verify_sha256sums_signature(&pubkey, &tampered_sums, sig_raw.as_ref())
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Single-bit signature tamper must fail.
        let mut tampered_sig = sig_raw.as_ref().to_vec();
        tampered_sig[63] ^= 0x80;
        assert_eq!(
            verify_sha256sums_signature(&pubkey, sums, &tampered_sig)
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Wrong verifying key must fail.
        let mut wrong_key = pubkey;
        wrong_key[0] ^= 0xff;
        assert_eq!(
            verify_sha256sums_signature(&wrong_key, sums, sig_raw.as_ref())
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
    }

    #[test]
    fn sums_parser_handles_comments_prefixes_duplicates_and_rejects_malformed() {
        let digest = [0x1au8; 32];
        let hex = hex_lower(&digest);
        let upper = hex.to_ascii_uppercase();

        // Comments, blank lines, lines without whitespace, binary `*` and `./` prefixes,
        // and identical duplicate entries all parse cleanly.
        let valid = format!(
            "\n# SHA256SUMS\nmalformed-without-space\n{hex}  ./other.tar.gz\n{hex} *./pkg.zip\n{upper}  pkg.zip\n"
        );
        assert_eq!(
            lookup_expected_sha256(valid.as_bytes(), "pkg.zip").unwrap(),
            digest
        );
        assert_eq!(
            lookup_expected_sha256(valid.as_bytes(), "other.tar.gz").unwrap(),
            digest
        );

        // Missing asset returns verify error.
        assert_eq!(
            lookup_expected_sha256(valid.as_bytes(), "missing.zip")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Non-UTF-8 SHA256SUMS returns verify error.
        assert_eq!(
            lookup_expected_sha256(&[0xff, 0xfe], "pkg.zip")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );

        // Short hash (63 chars) or non-hex hash returns verify error.
        let short = format!("{}  pkg.zip\n", "a".repeat(63));
        assert_eq!(
            lookup_expected_sha256(short.as_bytes(), "pkg.zip")
                .unwrap_err()
                .exit_code(),
            crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
        );
        let non_hex = format!("{}g  pkg.zip\n", "a".repeat(63));
        assert_eq!(
            lookup_expected_sha256(non_hex.as_bytes(), "pkg.zip")
                .unwrap_err()
                .exit_code(),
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

    #[test]
    fn verify_sha256_equal_detects_single_bit_flips_at_boundaries() {
        let expected = [0x5au8; 32];
        verify_sha256_equal(&expected, &expected, "pkg.zip").unwrap();

        for idx in [0usize, 15, 31] {
            let mut actual = expected;
            actual[idx] ^= 0x01;
            let err = verify_sha256_equal(&expected, &actual, "pkg.zip").unwrap_err();
            assert_eq!(
                err.exit_code(),
                crate::update::UPDATE_VERIFY_ERROR_EXIT_CODE
            );
        }
    }

    #[test]
    fn hex_decode_rejects_odd_length_and_invalid_nibbles() {
        assert_eq!(hex_decode("09afAF").unwrap(), vec![0x09, 0xaf, 0xaf]);
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("0g").is_err());
        assert!(hex_decode("/0").is_err());
        assert!(hex_decode(":0").is_err());
    }
}
