#![no_main]
//! E4 / MA4 target: `oxideswarm update` untrusted remote parsers — GitHub Release JSON metadata,
//! `SemVer`, HTTP redirect/host allowlist (`UpdateHttpPolicy`), `SHA256SUMS` + `SHA256SUMS.sig`
//! Ed25519 signature decoding/verification, archive member path sanitization, and bounded
//! `.tar.gz` / `.zip` extraction (`crates/cli/src/update/{release,verify,extract}.rs`).
//!
//! Input: first byte selects a parser mode (`data[0] % 8`); the remaining bytes are untrusted
//! network or archive bytes. Archive extraction uses a single per-process scratch directory under
//! `std::env::temp_dir()` and removes any extracted file immediately after checking containment;
//! no real network sockets, `~/.oxideswarm` paths, or subprocesses are touched.
//!
//! Modes 6 and 7 (`crates/cli/src/usb_kit.rs`, `update/release.rs`):
//! - Mode 6 (`parse_sha256sums` of `usb create`): every accepted name has no path part, every
//!   digest is 64 lowercase hex digits, and the accepted list reads back identically;
//! - Mode 7 (the two HTTP response readers, of `usb create` and of `update`): no body beyond the
//!   limit, and the same answer however the bytes are split into reads.
//!
//! Checks, besides no panic:
//! - Mode 0 (`ReleaseMetadata` JSON + `SemVer` + asset URL validation): parses arbitrary JSON
//!   release payloads, runs `SemVer::parse` on `tag_name`, looks up mandatory assets, and checks
//!   every `browser_download_url` against the default `UpdateHttpPolicy`;
//! - Mode 1 (`SemVer::parse` + `UpdateHttpPolicy::from_override` / `validate_url`): accepted
//!   `SemVer` values normalize and re-parse identically; any URL accepted under HTTPS default
//!   policy uses `https`, has no embedded credentials, and matches an allowlisted host;
//! - Mode 2 (`decode_ed25519_signature` + `verify_sha256sums_signature` + `verify_sha256_equal`):
//!   exercises raw-64, 128-hex, and base64 signature formats against a fixed test public key;
//! - Mode 3 (`lookup_expected_sha256`): exercises coreutils-format `SHA256SUMS` parsing, duplicate
//!   conflict detection, and constant-time equality checks;
//! - Mode 4 (`validate_archive_entry_path`): any accepted path is non-empty, relative, and made
//!   strictly of `Component::Normal` segments (never `..`, root, or drive prefix);
//! - Mode 5 (`extract_verified_binary` for `.tar.gz` and `.zip`): exercises gzip/tar/PAX and
//!   stored/deflate zip parsing; any extracted file must stay strictly inside `dest_dir` and not
//!   be a symbolic link.

use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};

use libfuzzer_sys::fuzz_target;
use rusty_grid_cli::update::extract::{extract_verified_binary, validate_archive_entry_path};
use rusty_grid_cli::update::release::fuzzing::exchange;
use rusty_grid_cli::update::release::{
    expected_asset_name, is_loopback_host, ReleaseMetadata, SemVer, UpdateHttpPolicy,
    ALLOWED_GITHUB_HOSTS,
};
use rusty_grid_cli::update::verify::{
    decode_ed25519_signature, lookup_expected_sha256, verify_sha256_equal,
    verify_sha256sums_signature,
};
use rusty_grid_cli::usb_kit::{fuzzing::read_response, parse_sha256sums};
use rusty_grid_fuzz::{block_on, FuzzIo};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use url::Url;

/// Fixed non-secret Ed25519 test public key (RFC 8032 test vector 1 public key).
const TEST_PUBKEY: [u8; 32] = [
    0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a,
    0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
];

fn default_policy() -> &'static UpdateHttpPolicy {
    static POLICY: OnceLock<UpdateHttpPolicy> = OnceLock::new();
    POLICY.get_or_init(|| UpdateHttpPolicy::from_override(None).expect("default policy"))
}

fn scratch_dirs() -> &'static (PathBuf, PathBuf) {
    static DIRS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    DIRS.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("ox_fuzz_upd_{}", std::process::id()));
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).expect("create fuzz update scratch dir");
        (base, dest)
    })
}

fn fuzz_release_metadata(rest: &[u8]) {
    if let Ok(meta) = serde_json::from_slice::<ReleaseMetadata>(rest) {
        let _ = SemVer::parse(&meta.tag_name);
        let _ = meta.find_asset("SHA256SUMS");
        let _ = meta.find_asset("SHA256SUMS.sig");
        let policy = default_policy();
        for asset in meta.assets.iter().take(16) {
            if let Ok(parsed) = Url::parse(&asset.browser_download_url) {
                if policy.validate_url(&parsed, true).is_ok() {
                    assert_eq!(parsed.scheme(), "https");
                    assert!(parsed.username().is_empty());
                    assert!(parsed.password().is_none());
                }
            }
        }
    }
}

fn fuzz_semver_and_urls(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    if let Ok(v) = SemVer::parse(&text) {
        let norm = v.normalized();
        let reparsed = SemVer::parse(&norm).expect("normalized SemVer must re-parse");
        assert_eq!(reparsed, v);
        let _ = expected_asset_name(&norm, "x86_64-unknown-linux-gnu", false);
        let _ = expected_asset_name(&norm, "x86_64-pc-windows-msvc", true);
    }

    let _ = is_loopback_host(&text);

    if let Ok(policy) = UpdateHttpPolicy::from_override(Some(&text)) {
        let _ = policy.release_endpoint(None);
        if let Ok(parsed) = Url::parse(text.trim()) {
            let _ = policy.validate_url(&parsed, parsed.scheme() == "https");
        }
    }

    if let Ok(parsed) = Url::parse(text.trim()) {
        let policy = default_policy();
        if policy.validate_url(&parsed, true).is_ok() {
            assert_eq!(parsed.scheme(), "https");
            assert!(parsed.username().is_empty());
            assert!(parsed.password().is_none());
            let host = parsed.host_str().expect("validated URL has host");
            assert!(ALLOWED_GITHUB_HOSTS.contains(&host.to_ascii_lowercase().as_str()));
        }
        let _ = policy.validate_url(&parsed, false);
    }
}

fn fuzz_signature_and_verify(rest: &[u8]) {
    let _ = decode_ed25519_signature(rest);
    let Some((&split_sel, body)) = rest.split_first() else {
        return;
    };
    let split_at = if body.is_empty() {
        0
    } else {
        (split_sel as usize) % (body.len() + 1)
    };
    let (sums, sig) = body.split_at(split_at);
    let _ = verify_sha256sums_signature(&TEST_PUBKEY, sums, sig);

    if body.len() >= 32 {
        let mut a = [0u8; 32];
        a.copy_from_slice(&body[..32]);
        assert!(verify_sha256_equal(&a, &a, "asset.tar.gz").is_ok());
        let mut b = a;
        b[0] ^= 1;
        assert!(verify_sha256_equal(&a, &b, "asset.tar.gz").is_err());
    }
}

fn fuzz_sha256sums_lookup(rest: &[u8]) {
    let fixed_asset = "oxideswarm-0.4.9-x86_64-unknown-linux-gnu.tar.gz";
    let _ = lookup_expected_sha256(rest, fixed_asset);
    let _ = lookup_expected_sha256(rest, "oxideswarm-0.4.9-x86_64-pc-windows-msvc.zip");
    if let Some((&split_sel, body)) = rest.split_first() {
        let split_at = if body.is_empty() {
            0
        } else {
            (split_sel as usize) % (body.len() + 1)
        };
        let (name_bytes, sums) = body.split_at(split_at);
        let name = String::from_utf8_lossy(name_bytes);
        let _ = lookup_expected_sha256(sums, &name);
    }
}

fn fuzz_entry_path(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    if let Ok(clean) = validate_archive_entry_path(&text) {
        assert!(!clean.as_os_str().is_empty());
        assert!(!clean.is_absolute());
        for comp in clean.components() {
            assert!(
                matches!(comp, Component::Normal(_)),
                "validated archive entry path must contain only normal components: {clean:?}"
            );
        }
    }
}

fn clean_dir_files(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && !p.is_symlink() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

fn fuzz_archive_extract(rest: &[u8]) {
    let Some((&kind, archive_bytes)) = rest.split_first() else {
        return;
    };
    // Keep archives small so decompression inside the fuzz loop stays fast.
    if archive_bytes.len() > 8192 {
        return;
    }
    let (base, dest) = scratch_dirs();
    let (archive_name, exe_name) = if kind & 1 == 0 {
        ("release.tar.gz", "oxideswarm")
    } else {
        ("release.zip", "oxideswarm.exe")
    };
    let archive_path = base.join(archive_name);
    if std::fs::write(&archive_path, archive_bytes).is_err() {
        return;
    }
    if let Ok(extracted) = extract_verified_binary(&archive_path, archive_name, dest, exe_name) {
        assert!(
            extracted.starts_with(dest),
            "extracted binary escaped destination directory: {}",
            extracted.display()
        );
        if let Ok(meta) = std::fs::symlink_metadata(&extracted) {
            assert!(!meta.file_type().is_symlink());
            assert!(meta.file_type().is_file());
        }
        let _ = std::fs::remove_file(&extracted);
    }
    clean_dir_files(dest);
}

fn fuzz_usb_sha256sums(rest: &[u8]) {
    let Ok(map) = parse_sha256sums(&String::from_utf8_lossy(rest)) else {
        return;
    };
    assert!(!map.is_empty());
    let mut again = String::new();
    for (name, digest) in &map {
        assert!(!name.is_empty() && !name.contains(['/', '\\', '\n']) && !name.contains(".."));
        assert_eq!(digest.len(), 64);
        assert!(digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        again.push_str(&format!("{digest} *{name}\n"));
    }
    assert_eq!(parse_sha256sums(&again).expect("accepted list"), map);
}

/// [`FuzzIo`] handing out at most `step` bytes a read.
struct Trickle {
    io: FuzzIo,
    step: usize,
}

impl AsyncRead for Trickle {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let step = self.step.min(buf.remaining());
        let mut small = vec![0u8; step];
        let mut part = ReadBuf::new(&mut small);
        let poll = Pin::new(&mut self.io).poll_read(cx, &mut part);
        buf.put_slice(part.filled());
        poll
    }
}

impl AsyncWrite for Trickle {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// The first byte after the mode picks the size of the small reads and the body limit.
fn fuzz_http_response(rest: &[u8]) {
    let Some((&sel, response)) = rest.split_first() else {
        return;
    };
    let step = usize::from(sel & 0x0f) + 1;
    let max = [0usize, 16, 256, 4096][usize::from(sel >> 6)];
    let url = Url::parse("https://example.invalid/SHA256SUMS").expect("url");
    let read = |step| Trickle {
        io: FuzzIo::new(response),
        step,
    };
    let usb = [8192, step].map(|s| block_on(read_response(read(s), &url, max)).ok());
    let upd = [8192, step].map(|s| block_on(exchange(read(s), &url, max)).ok());
    assert_eq!(usb[0], usb[1], "usb reader depends on the reads ({step})");
    assert_eq!(
        upd[0], upd[1],
        "update reader depends on the reads ({step})"
    );
    for body in usb.iter().chain(&upd).flatten().flatten() {
        assert!(body.len() <= max, "body {} over {max}", body.len());
    }
    if let (Some(Ok(a)), Some(Ok(b))) = (&usb[0], &upd[0]) {
        assert_eq!(a, b, "the two readers disagree on a body");
    }
}

fuzz_target!(|data: &[u8]| {
    let data = &data[..data.len().min(8192)];
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 8 {
        0 => fuzz_release_metadata(rest),
        1 => fuzz_semver_and_urls(rest),
        2 => fuzz_signature_and_verify(rest),
        3 => fuzz_sha256sums_lookup(rest),
        4 => fuzz_entry_path(rest),
        5 => fuzz_archive_extract(rest),
        6 => fuzz_usb_sha256sums(rest),
        _ => fuzz_http_response(rest),
    }
});
