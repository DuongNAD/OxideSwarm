//! In-process loopback fake GitHub Releases server for offline `UPD-1` tests (`design 0118`).
//!
//! No test ever contacts real `api.github.com` or `github.com`. This module generates an ephemeral
//! ed25519 signing keypair (`ring`), dynamically packs `.tar.gz` and `.zip` release archives, signs
//! `SHA256SUMS` into `SHA256SUMS.sig`, and supports fault injection for every security invariant.

use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;

use flate2::write::{DeflateEncoder, GzEncoder};
use flate2::Compression;
use ring::digest::{Context, SHA256};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Fault mode injected by [`FakeReleaseServer`] for negative security & transport tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultMode {
    /// Serve valid release JSON, signed `SHA256SUMS`, `SHA256SUMS.sig`, and archive.
    Ok,
    /// Flip one bit in `SHA256SUMS.sig`.
    TamperedSignature,
    /// Return 404 for `SHA256SUMS.sig`.
    MissingSignature,
    /// Modify one byte of the archive after signing `SHA256SUMS`.
    TamperedArchiveHash,
    /// Redirect the archive download to an external non-allowlisted host.
    CrossHostRedirect { target_url: String },
    /// Redirect within the same loopback server (must succeed).
    SameHostRedirect,
    /// Advertise an oversized `Content-Length` exceeding `MAX_ARCHIVE_BYTES`.
    OversizedAsset,
    /// Return HTTP 500 on `/releases/latest` and `/releases/tags/...`.
    Http500,
    /// Pack a `.tar.gz` / `.zip` containing a `../escape` path traversal entry.
    ArchivePathTraversal,
    /// Pack a `.tar.gz` containing a symlink entry.
    ArchiveSymlink,
}

/// Configuration for [`FakeReleaseServer`].
#[derive(Debug, Clone)]
pub struct FakeReleaseConfig {
    /// Release version without leading `v`, e.g. `"0.4.9"` or `"9.9.9"`.
    pub version: String,
    /// Target triple to pack (defaults to current compile target).
    pub target_triple: String,
    /// Whether to pack the `-gpu` asset variant.
    pub gpu_flavour: bool,
    /// Executable payload bytes placed inside the archive as `oxideswarm` / `oxideswarm.exe`.
    pub binary_bytes: Vec<u8>,
    /// Fault injection mode.
    pub fault: FaultMode,
    /// Encode `SHA256SUMS.sig` as hex text instead of raw 64 bytes (tests format flexibility).
    pub hex_signature: bool,
    /// More programs in the archive, as `(file name, bytes)`.
    pub extra_programs: Vec<(String, Vec<u8>)>,
}

impl FakeReleaseConfig {
    /// Creates a happy-path config for the running host's target and GPU flavour.
    pub fn for_host(version: impl Into<String>, binary_bytes: Vec<u8>) -> Self {
        Self {
            version: version.into(),
            target_triple: crate::update::current_target_triple().to_string(),
            gpu_flavour: crate::update::is_gpu_flavour(),
            binary_bytes,
            fault: FaultMode::Ok,
            hex_signature: false,
            extra_programs: Vec::new(),
        }
    }
}

/// Running loopback fake GitHub Releases server. Stops cleanly when dropped.
pub struct FakeReleaseServer {
    addr: SocketAddr,
    pubkey: [u8; 32],
    asset_name: String,
    shutdown: Option<oneshot::Sender<()>>,
}

impl FakeReleaseServer {
    /// Starts a fake release server bound to `127.0.0.1:0`.
    pub async fn start(cfg: FakeReleaseConfig) -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate test ed25519 key");
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse test ed25519 key");
        let mut pubkey = [0u8; 32];
        pubkey.copy_from_slice(kp.public_key().as_ref());

        let is_windows = cfg.target_triple.contains("windows");
        let ext = if is_windows { "zip" } else { "tar.gz" };
        let gpu_suffix = if cfg.gpu_flavour { "-gpu" } else { "" };
        let asset_name = format!(
            "oxideswarm-{}-{}{gpu_suffix}.{ext}",
            cfg.version, cfg.target_triple
        );
        let exe_name = if is_windows {
            "oxideswarm.exe"
        } else {
            "oxideswarm"
        };

        let archive_bytes = match &cfg.fault {
            FaultMode::ArchivePathTraversal => {
                if is_windows {
                    pack_zip_entries(&[("../escape.txt", b"evil")])
                } else {
                    pack_tar_gz_entries(&[("../escape.txt", b"evil", b'0', 0o644)])
                }
            }
            FaultMode::ArchiveSymlink => {
                if is_windows {
                    pack_zip_symlink_entry(exe_name, b"/etc/passwd")
                } else {
                    pack_tar_gz_entries(&[(exe_name, b"/etc/passwd", b'2', 0o777)])
                }
            }
            _ => {
                let mut programs = vec![(exe_name, cfg.binary_bytes.as_slice())];
                programs.extend(
                    cfg.extra_programs
                        .iter()
                        .map(|(name, bytes)| (name.as_str(), bytes.as_slice())),
                );
                if is_windows {
                    pack_zip_entries(&programs)
                } else {
                    let entries: Vec<_> = programs
                        .iter()
                        .map(|(name, bytes)| (*name, *bytes, b'0', 0o755))
                        .collect();
                    pack_tar_gz_entries(&entries)
                }
            }
        };

        let archive_sha = sha256_hex(&archive_bytes);
        let sums_text = format!("{archive_sha}  {asset_name}\n");
        let sig = kp.sign(sums_text.as_bytes());
        let mut sig_bytes = sig.as_ref().to_vec();
        if matches!(cfg.fault, FaultMode::TamperedSignature) {
            sig_bytes[0] ^= 0xff;
        }
        let sig_payload = if cfg.hex_signature {
            hex_encode(&sig_bytes).into_bytes()
        } else {
            sig_bytes
        };

        let mut served_archive = archive_bytes;
        if matches!(cfg.fault, FaultMode::TamperedArchiveHash) && !served_archive.is_empty() {
            let last = served_archive.len() - 1;
            served_archive[last] ^= 0x55;
        }

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback fake release server");
        let addr = listener.local_addr().expect("fake server local_addr");
        let base_url = format!("http://{addr}");

        let tag_name = format!("v{}", cfg.version);
        let release_json = serde_json::json!({
            "tag_name": tag_name,
            "html_url": format!("{base_url}/releases/tag/{tag_name}"),
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("{base_url}/download/{asset_name}")
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": format!("{base_url}/download/SHA256SUMS")
                },
                {
                    "name": "SHA256SUMS.sig",
                    "browser_download_url": format!("{base_url}/download/SHA256SUMS.sig")
                }
            ]
        })
        .to_string()
        .into_bytes();

        let mut routes: HashMap<String, Vec<u8>> = HashMap::new();
        routes.insert("/releases/latest".to_string(), release_json.clone());
        routes.insert(format!("/releases/tags/{tag_name}"), release_json);
        routes.insert("/download/SHA256SUMS".to_string(), sums_text.into_bytes());
        if !matches!(cfg.fault, FaultMode::MissingSignature) {
            routes.insert("/download/SHA256SUMS.sig".to_string(), sig_payload);
        }
        routes.insert(format!("/download/{asset_name}"), served_archive.clone());
        routes.insert(format!("/cdn/{asset_name}"), served_archive);

        let state = Arc::new((routes, cfg.fault, asset_name.clone(), base_url));
        let (tx, mut rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut sock, _)) = accepted else { break; };
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let n = match sock.read(&mut buf).await {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let req_str = String::from_utf8_lossy(&buf[..n]);
                            let path = req_str
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let (routes, fault, asset_name, base_url) = &*st;

                            if matches!(fault, FaultMode::Http500) && path.starts_with("/releases/") {
                                let resp = b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror";
                                let _ = sock.write_all(resp).await;
                                return;
                            }
                            if path == format!("/download/{asset_name}") {
                                match fault {
                                    FaultMode::CrossHostRedirect { target_url } => {
                                        let resp = format!(
                                            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        );
                                        let _ = sock.write_all(resp.as_bytes()).await;
                                        return;
                                    }
                                    FaultMode::SameHostRedirect => {
                                        let resp = format!(
                                            "HTTP/1.1 302 Found\r\nLocation: {base_url}/cdn/{asset_name}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        );
                                        let _ = sock.write_all(resp.as_bytes()).await;
                                        return;
                                    }
                                    FaultMode::OversizedAsset => {
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                            300u64 * 1024 * 1024
                                        );
                                        let _ = sock.write_all(resp.as_bytes()).await;
                                        return;
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(body) = routes.get(path) {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                                let _ = sock.write_all(body).await;
                            } else {
                                let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                                let _ = sock.write_all(resp).await;
                            }
                        });
                    }
                }
            }
        });

        Self {
            addr,
            pubkey,
            asset_name,
            shutdown: Some(tx),
        }
    }

    /// Loopback base URL suitable for `OXIDESWARM_UPDATE_BASE_URL`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Raw 32-byte ed25519 verifying key for this test server.
    pub fn pubkey(&self) -> [u8; 32] {
        self.pubkey
    }

    /// 64-char hex verifying key suitable for `OXIDESWARM_UPDATE_TEST_PUBKEY`.
    pub fn pubkey_hex(&self) -> String {
        hex_encode(&self.pubkey)
    }

    /// Name of the asset served by this test server.
    pub fn asset_name(&self) -> &str {
        &self.asset_name
    }
}

impl Drop for FakeReleaseServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Builds a tiny executable POSIX shell script that prints `rusty-grid <version>` on `--version`.
pub fn fake_unix_binary_bytes(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho \"rusty-grid {version}\"\n").into_bytes()
}

/// Packs `(name, data, typeflag, mode)` entries into a standard ustar `.tar.gz` archive.
pub fn pack_tar_gz_entries(entries: &[(&str, &[u8], u8, u32)]) -> Vec<u8> {
    let mut tar_buf = Vec::new();
    for (name, data, typeflag, mode) in entries {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        let nlen = name_bytes.len().min(100);
        header[0..nlen].copy_from_slice(&name_bytes[..nlen]);
        write_octal(&mut header[100..108], u64::from(*mode));
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        let size = if *typeflag == b'2' {
            0
        } else {
            data.len() as u64
        };
        write_octal(&mut header[124..136], size);
        write_octal(&mut header[136..148], 0);
        header[148..156].fill(b' ');
        header[156] = *typeflag;
        if *typeflag == b'2' {
            let llen = data.len().min(100);
            header[157..157 + llen].copy_from_slice(&data[..llen]);
        }
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let chksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        write_octal(&mut header[148..155], u64::from(chksum));
        header[155] = b' ';
        tar_buf.extend_from_slice(&header);
        if *typeflag != b'2' {
            tar_buf.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                tar_buf.resize(tar_buf.len() + (512 - rem), 0);
            }
        }
    }
    tar_buf.resize(tar_buf.len() + 1024, 0);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar_buf).expect("gzip write");
    enc.finish().expect("gzip finish")
}

/// Packs `(name, data)` entries into a deflate-compressed `.zip` archive.
pub fn pack_zip_entries(entries: &[(&str, &[u8])]) -> Vec<u8> {
    pack_zip_entries_with_attrs(entries, 0)
}

/// Packs a single symlink-flagged entry into a `.zip` archive (for negative security tests).
pub fn pack_zip_symlink_entry(name: &str, target: &[u8]) -> Vec<u8> {
    pack_zip_entries_with_attrs(&[(name, target)], 0o120_777u32 << 16)
}

fn pack_zip_entries_with_attrs(entries: &[(&str, &[u8])], external_attrs: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let local_offset = out.len() as u32;
        let crc = crc32(data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).expect("deflate write");
        let compressed = enc.finish().expect("deflate finish");
        let name_b = name.as_bytes();

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&8u16.to_le_bytes()); // method = deflate
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_b);
        out.extend_from_slice(&compressed);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&external_attrs.to_le_bytes()); // external attrs
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_b);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn write_octal(dst: &mut [u8], val: u64) {
    let width = dst.len() - 1;
    let s = format!("{val:0width$o}");
    let sb = s.as_bytes();
    let start = sb.len().saturating_sub(width);
    dst[..width].copy_from_slice(&sb[start..]);
    dst[width] = 0;
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(bytes);
    hex_encode(ctx.finish().as_ref())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}
