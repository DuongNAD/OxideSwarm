//! Release metadata lookup, SemVer comparison, and strict HTTP/HTTPS fetching (`UPD-1`, `design 0118`).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ring::digest::{Context, SHA256};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use url::Url;

use super::UpdateError;

/// Default GitHub Releases API base URL for OxideSwarm.
pub const DEFAULT_API_BASE_URL: &str = "https://api.github.com/repos/DuongNAD/OxideSwarm";

/// Allowlisted GitHub hosts for release metadata and asset redirects.
pub const ALLOWED_GITHUB_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// Maximum number of HTTP redirects followed per request.
pub const MAX_REDIRECTS: usize = 5;
/// TCP + TLS connection timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Total timeout for metadata / checksum / signature fetches.
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
/// Total timeout for release archive downloads.
pub const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum release metadata JSON payload size (1 MiB).
pub const MAX_RELEASE_JSON_BYTES: usize = 1024 * 1024;
/// Maximum `SHA256SUMS` payload size (64 KiB).
pub const MAX_SHA256SUMS_BYTES: usize = 64 * 1024;
/// Maximum `SHA256SUMS.sig` payload size (4 KiB).
pub const MAX_SIG_BYTES: usize = 4 * 1024;
/// Maximum release archive download size (256 MiB).
pub const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;

/// Parsed SemVer 2.0.0 version (ignoring `+build` metadata for precedence).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
}

/// Pre-release identifier per SemVer 2.0.0 §11.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreId {
    Numeric(u64),
    AlphaNum(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreId::Numeric(a), PreId::Numeric(b)) => a.cmp(b),
            (PreId::Numeric(_), PreId::AlphaNum(_)) => Ordering::Less,
            (PreId::AlphaNum(_), PreId::Numeric(_)) => Ordering::Greater,
            (PreId::AlphaNum(a), PreId::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl SemVer {
    /// Parses a version string such as `"0.4.8"`, `"v0.4.9"`, or `"0.5.0-rc.1"`.
    pub fn parse(raw: &str) -> Result<Self, UpdateError> {
        let trimmed = raw.trim();
        let without_v = trimmed.strip_prefix('v').unwrap_or(trimmed);
        let core_and_pre = without_v.split('+').next().unwrap_or("");
        let (core, pre_str) = match core_and_pre.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (core_and_pre, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return Err(UpdateError::Verify(format!(
                "invalid SemVer version '{raw}': expected MAJOR.MINOR.PATCH"
            )));
        }
        let major = parse_numeric_part(parts[0], raw)?;
        let minor = parse_numeric_part(parts[1], raw)?;
        let patch = parse_numeric_part(parts[2], raw)?;
        let mut pre = Vec::new();
        if let Some(p) = pre_str {
            if p.is_empty() {
                return Err(UpdateError::Verify(format!(
                    "invalid SemVer version '{raw}': empty pre-release"
                )));
            }
            for seg in p.split('.') {
                if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return Err(UpdateError::Verify(format!(
                        "invalid SemVer pre-release identifier '{seg}' in '{raw}'"
                    )));
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) {
                    let n = seg.parse::<u64>().map_err(|_| {
                        UpdateError::Verify(format!("invalid numeric pre-release in '{raw}'"))
                    })?;
                    pre.push(PreId::Numeric(n));
                } else {
                    pre.push(PreId::AlphaNum(seg.to_string()));
                }
            }
        }
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// Canonical version string without leading `v`.
    pub fn normalized(&self) -> String {
        if self.pre.is_empty() {
            format!("{}.{}.{}", self.major, self.minor, self.patch)
        } else {
            let pre_s: Vec<String> = self
                .pre
                .iter()
                .map(|id| match id {
                    PreId::Numeric(n) => n.to_string(),
                    PreId::AlphaNum(s) => s.clone(),
                })
                .collect();
            format!(
                "{}.{}.{}-{}",
                self.major,
                self.minor,
                self.patch,
                pre_s.join(".")
            )
        }
    }
}

fn parse_numeric_part(part: &str, raw: &str) -> Result<u64, UpdateError> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UpdateError::Verify(format!(
            "invalid SemVer numeric component '{part}' in '{raw}'"
        )));
    }
    part.parse::<u64>().map_err(|_| {
        UpdateError::Verify(format!(
            "SemVer numeric component overflow '{part}' in '{raw}'"
        ))
    })
}

/// Returns `true` when `host` is a loopback address (`127.0.0.1`, `::1`, `[::1]`, or `localhost`).
pub fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
        || host.eq_ignore_ascii_case("localhost")
}

/// Network and redirect security policy for release fetches (`design 0118` D3).
#[derive(Debug, Clone)]
pub struct UpdateHttpPolicy {
    base_url: Url,
    custom_base: bool,
    loopback_base: bool,
}

impl UpdateHttpPolicy {
    /// Builds a validated policy from an optional base URL override.
    pub fn from_override(base_url_override: Option<&str>) -> Result<Self, UpdateError> {
        let (raw, custom_base) = match base_url_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => (s, true),
            None => (DEFAULT_API_BASE_URL, false),
        };
        let parsed = Url::parse(raw)
            .map_err(|e| UpdateError::Verify(format!("invalid update base URL '{raw}': {e}")))?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(UpdateError::Verify(
                "update base URL must not contain embedded credentials".into(),
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(UpdateError::Verify(
                "update base URL must not contain a query string or fragment".into(),
            ));
        }
        if parsed.port() == Some(0) {
            return Err(UpdateError::Verify(
                "update base URL must not use port 0".into(),
            ));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| UpdateError::Verify(format!("update base URL '{raw}' has no host")))?;
        let loopback_base = is_loopback_host(host);
        match parsed.scheme() {
            "https" => {}
            "http" if loopback_base => {}
            other => {
                return Err(UpdateError::Verify(format!(
                    "update base URL must use https:// (got '{other}://' for non-loopback host '{host}')"
                )));
            }
        }
        Ok(Self {
            base_url: parsed,
            custom_base,
            loopback_base,
        })
    }

    pub fn is_custom_base(&self) -> bool {
        self.custom_base
    }

    pub fn is_loopback_base(&self) -> bool {
        self.loopback_base
    }

    /// Builds the release lookup URL (`/releases/latest` or `/releases/tags/v<ver>`).
    pub fn release_endpoint(&self, requested_version: Option<&SemVer>) -> String {
        let base = self.base_url.as_str().trim_end_matches('/');
        match requested_version {
            Some(v) => format!("{base}/releases/tags/v{}", v.normalized()),
            None => format!("{base}/releases/latest"),
        }
    }

    /// Enforces D3 URL & redirect host allowlist and forbids HTTPS -> HTTP downgrades.
    pub fn validate_url(&self, next: &Url, prev_was_https: bool) -> Result<(), UpdateError> {
        if !next.username().is_empty() || next.password().is_some() {
            return Err(UpdateError::Verify(
                "refusing URL with embedded credentials".into(),
            ));
        }
        if next.port() == Some(0) {
            return Err(UpdateError::Verify("refusing URL with port 0".into()));
        }
        let scheme = next.scheme();
        if prev_was_https && scheme != "https" {
            return Err(UpdateError::Verify(format!(
                "refusing redirect downgrade from https to '{scheme}'"
            )));
        }
        let host = next
            .host_str()
            .ok_or_else(|| UpdateError::Verify(format!("URL '{next}' has no host")))?;
        let next_port = next.port_or_known_default();
        let base_host = self.base_url.host_str().unwrap_or("");
        let base_port = self.base_url.port_or_known_default();
        let matches_base = scheme == self.base_url.scheme()
            && host.eq_ignore_ascii_case(base_host)
            && next_port == base_port;

        if self.loopback_base {
            // Loopback test/mirror mode stays strictly pinned to the exact loopback origin.
            if !matches_base {
                return Err(UpdateError::Verify(format!(
                    "refusing cross-host redirect/URL '{next}' outside configured loopback origin '{}'",
                    self.base_url
                )));
            }
            return Ok(());
        }

        if scheme != "https" {
            return Err(UpdateError::Verify(format!(
                "refusing non-HTTPS URL '{next}'"
            )));
        }
        let host_lower = host.to_ascii_lowercase();
        let allowed_github =
            ALLOWED_GITHUB_HOSTS.contains(&host_lower.as_str()) && next_port == Some(443);
        if !(allowed_github || matches_base) {
            return Err(UpdateError::Verify(format!(
                "refusing URL/redirect to non-allowlisted host '{host}'"
            )));
        }
        Ok(())
    }
}

/// Subset of the GitHub Release API response used by `oxideswarm update`.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseMetadata {
    pub tag_name: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// Single asset entry inside a GitHub Release response.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

impl ReleaseMetadata {
    pub fn find_asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// Computes the expected GitHub Release archive name for `(version, target_triple, gpu)`.
pub fn expected_asset_name(
    version: &str,
    target_triple: &str,
    gpu: bool,
) -> Result<String, UpdateError> {
    let ext = match target_triple {
        "aarch64-apple-darwin" | "x86_64-apple-darwin" | "x86_64-unknown-linux-gnu" => "tar.gz",
        "x86_64-pc-windows-msvc" => "zip",
        other => {
            return Err(UpdateError::General(format!(
                "unsupported platform target '{other}' for automatic release lookup"
            )));
        }
    };
    let gpu_suffix = if gpu { "-gpu" } else { "" };
    Ok(format!(
        "oxideswarm-{version}-{target_triple}{gpu_suffix}.{ext}"
    ))
}

/// Expected executable filename inside the release archive.
pub fn expected_exe_name(target_triple: &str) -> &'static str {
    if target_triple.contains("windows") {
        "oxideswarm.exe"
    } else {
        "oxideswarm"
    }
}

/// Fetches a bounded byte buffer over HTTPS (or loopback HTTP).
///
/// When `missing_404_is_verify` is `true`, an HTTP 404 is returned as [`UpdateError::Verify`]
/// (used for mandatory `SHA256SUMS` / `SHA256SUMS.sig` assets).
pub async fn fetch_bytes(
    policy: &UpdateHttpPolicy,
    url_str: &str,
    max_bytes: usize,
    timeout: Duration,
    accept: &str,
    missing_404_is_verify: bool,
) -> Result<Vec<u8>, UpdateError> {
    let mut buf = Vec::new();
    fetch_into_sink(
        policy,
        url_str,
        max_bytes,
        timeout,
        accept,
        missing_404_is_verify,
        |chunk| {
            buf.extend_from_slice(chunk);
            Ok(())
        },
    )
    .await?;
    Ok(buf)
}

/// Streams a bounded asset directly into `dest_path` while computing its SHA-256 digest.
pub async fn download_to_file_and_hash(
    policy: &UpdateHttpPolicy,
    url_str: &str,
    dest_path: &Path,
    max_bytes: usize,
    timeout: Duration,
) -> Result<[u8; 32], UpdateError> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest_path)
        .map_err(|e| {
            UpdateError::General(format!(
                "failed to create staging file '{}': {e}",
                dest_path.display()
            ))
        })?;
    let mut hasher = Context::new(&SHA256);
    fetch_into_sink(
        policy,
        url_str,
        max_bytes,
        timeout,
        "application/octet-stream, */*",
        false,
        |chunk| {
            hasher.update(chunk);
            file.write_all(chunk).map_err(|e| {
                UpdateError::General(format!(
                    "failed writing staging file '{}': {e}",
                    dest_path.display()
                ))
            })
        },
    )
    .await?;
    file.flush().map_err(|e| {
        UpdateError::General(format!(
            "failed flushing staging file '{}': {e}",
            dest_path.display()
        ))
    })?;
    let digest = hasher.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Ok(out)
}

enum HopOutcome {
    Complete,
    Redirect(String),
}

async fn fetch_into_sink<F>(
    policy: &UpdateHttpPolicy,
    url_str: &str,
    max_bytes: usize,
    timeout: Duration,
    accept: &str,
    missing_404_is_verify: bool,
    mut on_chunk: F,
) -> Result<(), UpdateError>
where
    F: FnMut(&[u8]) -> Result<(), UpdateError>,
{
    let mut current = Url::parse(url_str)
        .map_err(|e| UpdateError::Verify(format!("invalid download URL '{url_str}': {e}")))?;
    policy.validate_url(&current, false)?;
    let mut connector: Option<TlsConnector> = None;

    for _hop in 0..=MAX_REDIRECTS {
        let was_https = current.scheme() == "https";
        let (host, port, host_header) = format_http_target(&current)?;
        let path_query = match current.query() {
            Some(q) => format!("{}?{q}", current.path()),
            None => current.path().to_string(),
        };
        let path_query = if path_query.is_empty() {
            "/".to_string()
        } else {
            path_query
        };

        if path_query.bytes().any(|b| b == b'\r' || b == b'\n')
            || host_header.bytes().any(|b| b == b'\r' || b == b'\n')
            || accept.bytes().any(|b| b == b'\r' || b == b'\n')
        {
            return Err(UpdateError::Verify(
                "refusing HTTP request parameter containing CR/LF".into(),
            ));
        }

        let req = format!(
            "GET {path_query} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: oxideswarm-cli/{}\r\nAccept: {accept}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
            env!("CARGO_PKG_VERSION")
        );

        let hop_res = tokio::time::timeout(timeout, async {
            let tcp =
                tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port)))
                    .await
                    .map_err(|_| {
                        UpdateError::Network(format!("timed out connecting to {host}:{port}"))
                    })?
                    .map_err(|e| {
                        UpdateError::Network(format!("TCP connect to {host}:{port} failed: {e}"))
                    })?;

            if was_https {
                let tls_conn = match connector.as_ref() {
                    Some(c) => c,
                    None => {
                        connector = Some(build_tls_connector()?);
                        connector.as_ref().expect("connector initialized")
                    }
                };
                let server_name = ServerName::try_from(host.clone()).map_err(|_| {
                    UpdateError::Verify(format!("invalid TLS server name '{host}'"))
                })?;
                let tls = tokio::time::timeout(CONNECT_TIMEOUT, tls_conn.connect(server_name, tcp))
                    .await
                    .map_err(|_| {
                        UpdateError::Network(format!("TLS handshake timed out with {host}:{port}"))
                    })?
                    .map_err(|e| {
                        UpdateError::Network(format!(
                            "TLS handshake with {host}:{port} failed: {e}"
                        ))
                    })?;
                exchange_http(
                    tls,
                    &req,
                    &current,
                    max_bytes,
                    missing_404_is_verify,
                    &mut on_chunk,
                )
                .await
            } else {
                exchange_http(
                    tcp,
                    &req,
                    &current,
                    max_bytes,
                    missing_404_is_verify,
                    &mut on_chunk,
                )
                .await
            }
        })
        .await
        .map_err(|_| {
            UpdateError::Network(format!(
                "timed out after {}s fetching {current}",
                timeout.as_secs()
            ))
        })??;

        match hop_res {
            HopOutcome::Complete => return Ok(()),
            HopOutcome::Redirect(location) => {
                let next = current.join(&location).map_err(|e| {
                    UpdateError::Verify(format!("invalid redirect Location '{location}': {e}"))
                })?;
                policy.validate_url(&next, was_https)?;
                current = next;
            }
        }
    }

    Err(UpdateError::Verify(format!(
        "exceeded {MAX_REDIRECTS} HTTP redirects fetching {url_str}"
    )))
}

async fn exchange_http<S, F>(
    mut stream: S,
    req: &str,
    url: &Url,
    max_bytes: usize,
    missing_404_is_verify: bool,
    on_chunk: &mut F,
) -> Result<HopOutcome, UpdateError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(&[u8]) -> Result<(), UpdateError>,
{
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| UpdateError::Network(format!("HTTP write to {url} failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| UpdateError::Network(format!("HTTP flush to {url} failed: {e}")))?;

    let mut head_buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let header_end;
    loop {
        if let Some(pos) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if head_buf.len() >= 64 * 1024 {
            return Err(UpdateError::Verify(
                "HTTP response headers too large".into(),
            ));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| UpdateError::Network(format!("HTTP read from {url} failed: {e}")))?;
        if n == 0 {
            return Err(UpdateError::Network(format!(
                "connection closed by {url} before HTTP headers completed"
            )));
        }
        head_buf.extend_from_slice(&chunk[..n]);
    }

    let leftover = head_buf.split_off(header_end + 4);
    let head_str = std::str::from_utf8(&head_buf[..header_end])
        .map_err(|_| UpdateError::Network("HTTP headers are not valid UTF-8".into()))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut status_parts = status_line.split_whitespace();
    let http_version = status_parts.next().unwrap_or("");
    if http_version != "HTTP/1.0" && http_version != "HTTP/1.1" {
        return Err(UpdateError::Network(format!(
            "malformed HTTP status line '{status_line}'"
        )));
    }
    let status_code: u16 = status_parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            UpdateError::Network(format!("malformed HTTP status line '{status_line}'"))
        })?;

    let mut headers: HashMap<String, String> = HashMap::new();
    let mut duplicate_location = false;
    let mut duplicate_content_length = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "location" && headers.contains_key("location") {
                duplicate_location = true;
            }
            if key == "content-length" && headers.contains_key("content-length") {
                duplicate_content_length = true;
            }
            headers
                .entry(key)
                .and_modify(|existing| {
                    existing.push_str(", ");
                    existing.push_str(val);
                })
                .or_insert_with(|| val.to_string());
        }
    }

    if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
        if duplicate_location {
            return Err(UpdateError::Verify(format!(
                "HTTP {status_code} redirect contained duplicate Location headers"
            )));
        }
        let location = headers.get("location").ok_or_else(|| {
            UpdateError::Verify(format!(
                "HTTP {status_code} redirect without Location header"
            ))
        })?;
        return Ok(HopOutcome::Redirect(location.clone()));
    }

    if status_code == 404 && missing_404_is_verify {
        return Err(UpdateError::Verify(format!(
            "required verification file missing at {url} (HTTP 404)"
        )));
    }
    if status_code != 200 {
        return Err(UpdateError::Network(format!(
            "HTTP GET {url} returned HTTP {status_code}"
        )));
    }

    if duplicate_content_length {
        return Err(UpdateError::Verify(
            "ambiguous response with duplicate Content-Length headers".into(),
        ));
    }
    if let Some(ce) = headers.get("content-encoding") {
        if !ce.trim().eq_ignore_ascii_case("identity") {
            return Err(UpdateError::Verify(format!(
                "unsupported Content-Encoding '{ce}'"
            )));
        }
    }
    let is_chunked = match headers.get("transfer-encoding") {
        Some(te) => {
            if te.trim().eq_ignore_ascii_case("chunked") {
                true
            } else {
                return Err(UpdateError::Verify(format!(
                    "unsupported Transfer-Encoding '{te}'"
                )));
            }
        }
        None => false,
    };
    let content_length = headers
        .get("content-length")
        .map(|v| {
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(UpdateError::Verify(format!("invalid Content-Length '{v}'")));
            }
            v.parse::<usize>()
                .map_err(|_| UpdateError::Verify(format!("invalid Content-Length '{v}'")))
        })
        .transpose()?;

    if is_chunked && content_length.is_some() {
        return Err(UpdateError::Verify(
            "ambiguous response with both Transfer-Encoding and Content-Length".into(),
        ));
    }

    if let Some(len) = content_length {
        if len > max_bytes {
            return Err(UpdateError::Verify(format!(
                "download Content-Length {len} bytes exceeds limit ({max_bytes} bytes)"
            )));
        }
    }

    if is_chunked {
        stream_chunked_body(stream, leftover, max_bytes, on_chunk).await?;
    } else {
        let mut total = 0usize;
        if !leftover.is_empty() {
            if leftover.len() > max_bytes {
                return Err(UpdateError::Verify(format!(
                    "download exceeds limit ({max_bytes} bytes)"
                )));
            }
            if let Some(expected) = content_length {
                if leftover.len() > expected {
                    return Err(UpdateError::Network(format!(
                        "response body from {url} exceeds declared Content-Length ({expected} bytes)"
                    )));
                }
            }
            on_chunk(&leftover)?;
            total += leftover.len();
        }
        loop {
            let n = stream.read(&mut chunk).await.map_err(|e| {
                UpdateError::Network(format!("HTTP body read from {url} failed: {e}"))
            })?;
            if n == 0 {
                break;
            }
            if total.saturating_add(n) > max_bytes {
                return Err(UpdateError::Verify(format!(
                    "download exceeds limit ({max_bytes} bytes)"
                )));
            }
            if let Some(expected) = content_length {
                if total.saturating_add(n) > expected {
                    return Err(UpdateError::Network(format!(
                        "response body from {url} exceeds declared Content-Length ({expected} bytes)"
                    )));
                }
            }
            on_chunk(&chunk[..n])?;
            total += n;
        }
        if let Some(expected) = content_length {
            if total != expected {
                return Err(UpdateError::Network(format!(
                    "truncated download from {url}: got {total} bytes, expected {expected}"
                )));
            }
        }
    }

    Ok(HopOutcome::Complete)
}

async fn stream_chunked_body<R, F>(
    mut stream: R,
    initial: Vec<u8>,
    max_bytes: usize,
    on_chunk: &mut F,
) -> Result<(), UpdateError>
where
    R: AsyncRead + Unpin,
    F: FnMut(&[u8]) -> Result<(), UpdateError>,
{
    let mut raw = initial;
    let mut total = 0usize;
    let mut tmp = [0u8; 8192];

    loop {
        let line_end = loop {
            if let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if raw.len() > 4096 {
                return Err(UpdateError::Network(
                    "HTTP chunk header line too long".into(),
                ));
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| UpdateError::Network(format!("chunked read failed: {e}")))?;
            if n == 0 {
                return Err(UpdateError::Network(
                    "unexpected EOF in chunked HTTP response".into(),
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        };

        let size_line = std::str::from_utf8(&raw[..line_end])
            .map_err(|_| UpdateError::Network("invalid UTF-8 in chunk size line".into()))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(UpdateError::Network(format!(
                "malformed HTTP chunk size '{hex_part}'"
            )));
        }
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| UpdateError::Network(format!("malformed HTTP chunk size '{hex_part}'")))?;
        raw.drain(..line_end + 2);

        if chunk_size == 0 {
            consume_chunked_trailers(&mut stream, &mut raw, &mut tmp).await?;
            return Ok(());
        }
        if chunk_size > max_bytes.saturating_sub(total) {
            return Err(UpdateError::Verify(format!(
                "chunked download exceeds limit ({max_bytes} bytes)"
            )));
        }

        // Stream chunk payload incrementally so large single chunks never buffer unbounded RAM.
        let mut remaining = chunk_size;
        while remaining > 0 {
            if !raw.is_empty() {
                let take = raw.len().min(remaining);
                on_chunk(&raw[..take])?;
                raw.drain(..take);
                remaining -= take;
                total += take;
                continue;
            }
            let want = remaining.min(tmp.len());
            let n = stream
                .read(&mut tmp[..want])
                .await
                .map_err(|e| UpdateError::Network(format!("chunked body read failed: {e}")))?;
            if n == 0 {
                return Err(UpdateError::Network(
                    "unexpected EOF inside HTTP chunk payload".into(),
                ));
            }
            on_chunk(&tmp[..n])?;
            remaining -= n;
            total += n;
        }
        while raw.len() < 2 {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| UpdateError::Network(format!("chunked trailer read failed: {e}")))?;
            if n == 0 {
                return Err(UpdateError::Network(
                    "unexpected EOF awaiting CRLF after HTTP chunk".into(),
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        if &raw[..2] != b"\r\n" {
            return Err(UpdateError::Network("missing CRLF after HTTP chunk".into()));
        }
        raw.drain(..2);
    }
}

async fn consume_chunked_trailers<R>(
    stream: &mut R,
    raw: &mut Vec<u8>,
    tmp: &mut [u8],
) -> Result<(), UpdateError>
where
    R: AsyncRead + Unpin,
{
    const MAX_TRAILER_BYTES: usize = 4096;
    let mut consumed = 0usize;
    loop {
        let line_end = loop {
            if let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if consumed.saturating_add(raw.len()) > MAX_TRAILER_BYTES {
                return Err(UpdateError::Network(
                    "HTTP chunked trailers too large".into(),
                ));
            }
            let n = stream
                .read(tmp)
                .await
                .map_err(|e| UpdateError::Network(format!("chunked trailer read failed: {e}")))?;
            if n == 0 {
                return Err(UpdateError::Network(
                    "unexpected EOF awaiting HTTP chunked terminator".into(),
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        };
        consumed = consumed.saturating_add(line_end + 2);
        if consumed > MAX_TRAILER_BYTES {
            return Err(UpdateError::Network(
                "HTTP chunked trailers too large".into(),
            ));
        }
        raw.drain(..line_end + 2);
        if line_end == 0 {
            return Ok(());
        }
    }
}

fn build_tls_connector() -> Result<TlsConnector, UpdateError> {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let cert_res = rustls_native_certs::load_native_certs();
    let mut store = RootCertStore::empty();
    for cert in cert_res.certs {
        let _ = store.add(cert);
    }
    if store.is_empty() {
        let detail = cert_res
            .errors
            .into_iter()
            .next()
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no native CA roots found".to_string());
        return Err(UpdateError::Network(format!(
            "failed to load system TLS root certificates: {detail}"
        )));
    }
    let config = ClientConfig::builder()
        .with_root_certificates(store)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn format_http_target(url: &Url) -> Result<(String, u16, String), UpdateError> {
    let raw_host = url
        .host_str()
        .ok_or_else(|| UpdateError::Verify("URL missing host".into()))?;
    let bare_host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    let port = url.port_or_known_default().unwrap_or(default_port);
    let is_ipv6 = raw_host.starts_with('[') || bare_host.contains(':');
    let host_header = if is_ipv6 {
        if url.port().is_some() {
            format!("[{bare_host}]:{port}")
        } else {
            format!("[{bare_host}]")
        }
    } else if url.port().is_some() {
        format!("{bare_host}:{port}")
    } else {
        bare_host.clone()
    };
    Ok((bare_host, port, host_header))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_and_downgrade_detection() {
        let v047 = SemVer::parse("0.4.7").unwrap();
        let v048 = SemVer::parse("v0.4.8").unwrap();
        let v049_rc1 = SemVer::parse("0.4.9-rc.1").unwrap();
        let v049 = SemVer::parse("0.4.9").unwrap();
        assert!(v047 < v048);
        assert!(v048 < v049_rc1);
        assert!(v049_rc1 < v049);
        assert_eq!(SemVer::parse("0.4.8+meta").unwrap(), v048);
    }

    #[test]
    fn policy_blocks_non_loopback_http_and_cross_host_redirects() {
        assert!(UpdateHttpPolicy::from_override(Some("http://example.com")).is_err());
        let p = UpdateHttpPolicy::from_override(None).unwrap();
        assert!(p
            .validate_url(
                &Url::parse("https://objects.githubusercontent.com/a").unwrap(),
                true
            )
            .is_ok());
        assert!(p
            .validate_url(
                &Url::parse("http://objects.githubusercontent.com/a").unwrap(),
                true
            )
            .is_err());
        assert!(p
            .validate_url(&Url::parse("https://evil.example/a").unwrap(), true)
            .is_err());
    }

    #[test]
    fn asset_name_matches_target_and_gpu_flavour() {
        assert_eq!(
            expected_asset_name("0.4.9", "aarch64-apple-darwin", true).unwrap(),
            "oxideswarm-0.4.9-aarch64-apple-darwin-gpu.tar.gz"
        );
        assert_eq!(
            expected_asset_name("0.4.9", "x86_64-pc-windows-msvc", false).unwrap(),
            "oxideswarm-0.4.9-x86_64-pc-windows-msvc.zip"
        );
        assert_eq!(
            expected_asset_name("0.4.9", "x86_64-unknown-linux-gnu", false).unwrap(),
            "oxideswarm-0.4.9-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert!(expected_asset_name("0.4.9", "sparc-unknown-none", false).is_err());
        assert_eq!(
            expected_exe_name("x86_64-pc-windows-msvc"),
            "oxideswarm.exe"
        );
        assert_eq!(expected_exe_name("aarch64-apple-darwin"), "oxideswarm");
    }

    #[test]
    fn semver_preid_ordering_normalization_and_invalid_inputs() {
        // Constants exact bounds.
        assert_eq!(MAX_RELEASE_JSON_BYTES, 1_048_576);
        assert_eq!(MAX_SHA256SUMS_BYTES, 65_536);
        assert_eq!(MAX_SIG_BYTES, 4_096);
        assert_eq!(MAX_ARCHIVE_BYTES, 268_435_456);

        // PreId SemVer §11 ordering: numeric < alphanum, numeric compared numerically, alphanum lex.
        assert!(PreId::Numeric(2) < PreId::Numeric(10));
        assert!(PreId::Numeric(99) < PreId::AlphaNum("a".into()));
        assert!(PreId::AlphaNum("a".into()) > PreId::Numeric(99));
        assert!(PreId::AlphaNum("alpha".into()) < PreId::AlphaNum("beta".into()));

        let v_pre_num = SemVer::parse("1.2.3-1").unwrap();
        let v_pre_alpha = SemVer::parse("1.2.3-alpha.1").unwrap();
        let v_rel = SemVer::parse("1.2.3").unwrap();
        assert!(v_pre_num < v_pre_alpha);
        assert!(v_pre_alpha < v_rel);
        assert!(v_rel > v_pre_alpha);
        assert_eq!(
            v_rel.cmp(&SemVer::parse("v1.2.3").unwrap()),
            Ordering::Equal
        );
        assert_eq!(v_rel.normalized(), "1.2.3");
        assert_eq!(v_pre_alpha.normalized(), "1.2.3-alpha.1");

        for bad in [
            "",
            "1.2",
            "1.2.3.4",
            "1.2.3-",
            "1.2.3-rc..1",
            "1.2.3-rc_1",
            "1..3",
            "1.a.3",
            "99999999999999999999999.0.0",
        ] {
            assert!(SemVer::parse(bad).is_err(), "expected error for '{bad}'");
        }
    }

    #[test]
    fn http_policy_loopback_credentials_endpoints_and_targets() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(!is_loopback_host("127.0.0.2"));
        assert!(!is_loopback_host("github.com"));

        // Blank override falls back to default non-custom non-loopback policy.
        let def = UpdateHttpPolicy::from_override(Some("   ")).unwrap();
        assert!(!def.is_custom_base());
        assert!(!def.is_loopback_base());
        assert_eq!(
            def.release_endpoint(None),
            format!("{DEFAULT_API_BASE_URL}/releases/latest")
        );
        assert_eq!(
            def.release_endpoint(Some(&SemVer::parse("0.5.0-rc.1").unwrap())),
            format!("{DEFAULT_API_BASE_URL}/releases/tags/v0.5.0-rc.1")
        );

        // Embedded credentials rejected in base URL and validate_url.
        assert!(UpdateHttpPolicy::from_override(Some("https://user@github.com/a")).is_err());
        assert!(UpdateHttpPolicy::from_override(Some("https://:pass@github.com/a")).is_err());
        assert!(def
            .validate_url(&Url::parse("https://user@github.com/a").unwrap(), true)
            .is_err());
        assert!(def
            .validate_url(&Url::parse("https://:pass@github.com/a").unwrap(), true)
            .is_err());
        // Non-HTTPS URL rejected even when prev_was_https == false.
        assert!(def
            .validate_url(&Url::parse("http://github.com/a").unwrap(), false)
            .is_err());

        // Custom HTTPS mirror allows its own origin and GitHub allowlist, blocks other hosts.
        let mirror = UpdateHttpPolicy::from_override(Some("https://mirror.example/api/")).unwrap();
        assert!(mirror.is_custom_base());
        assert!(!mirror.is_loopback_base());
        assert_eq!(
            mirror.release_endpoint(None),
            "https://mirror.example/api/releases/latest"
        );
        assert!(mirror
            .validate_url(&Url::parse("https://mirror.example/file").unwrap(), true)
            .is_ok());
        assert!(mirror
            .validate_url(&Url::parse("https://other.example/file").unwrap(), true)
            .is_err());

        // Loopback policy stays strictly pinned to exact loopback scheme + host + port.
        let lo = UpdateHttpPolicy::from_override(Some("http://127.0.0.1:9999/")).unwrap();
        assert!(lo.is_custom_base());
        assert!(lo.is_loopback_base());
        assert!(lo
            .validate_url(&Url::parse("http://127.0.0.1:9999/asset").unwrap(), false)
            .is_ok());
        assert!(lo
            .validate_url(&Url::parse("http://127.0.0.1:9998/asset").unwrap(), false)
            .is_err());
        assert!(lo
            .validate_url(&Url::parse("https://127.0.0.1:9999/asset").unwrap(), false)
            .is_err());
        assert!(lo
            .validate_url(&Url::parse("https://github.com/asset").unwrap(), false)
            .is_err());

        // ReleaseMetadata::find_asset
        let meta = ReleaseMetadata {
            tag_name: "v0.4.9".into(),
            html_url: String::new(),
            assets: vec![ReleaseAsset {
                name: "SHA256SUMS".into(),
                browser_download_url: "https://github.com/a".into(),
            }],
        };
        assert_eq!(
            meta.find_asset("SHA256SUMS").unwrap().browser_download_url,
            "https://github.com/a"
        );
        assert!(meta.find_asset("missing").is_none());

        // format_http_target covers IPv4/IPv6 with & without explicit ports.
        assert_eq!(
            format_http_target(&Url::parse("https://api.github.com/r").unwrap()).unwrap(),
            ("api.github.com".into(), 443, "api.github.com".into())
        );
        assert_eq!(
            format_http_target(&Url::parse("http://127.0.0.1:8080/r").unwrap()).unwrap(),
            ("127.0.0.1".into(), 8080, "127.0.0.1:8080".into())
        );
        assert_eq!(
            format_http_target(&Url::parse("http://[::1]/r").unwrap()).unwrap(),
            ("::1".into(), 80, "[::1]".into())
        );
        assert_eq!(
            format_http_target(&Url::parse("https://[::1]:8443/r").unwrap()).unwrap(),
            ("::1".into(), 8443, "[::1]:8443".into())
        );
    }

    async fn run_exchange(
        raw_response: &[u8],
        max_bytes: usize,
        missing_404_is_verify: bool,
    ) -> Result<(HopOutcome, Vec<u8>), UpdateError> {
        let (mut server, client) = tokio::io::duplex(128 * 1024);
        let resp = raw_response.to_vec();
        let writer = tokio::spawn(async move {
            let mut req_buf = [0u8; 512];
            let _ = server.read(&mut req_buf).await;
            let _ = server.write_all(&resp).await;
            let _ = server.shutdown().await;
        });
        let url = Url::parse("http://127.0.0.1:8080/test").unwrap();
        let mut body = Vec::new();
        let outcome = exchange_http(
            client,
            "GET /test HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n",
            &url,
            max_bytes,
            missing_404_is_verify,
            &mut |c| {
                body.extend_from_slice(c);
                Ok(())
            },
        )
        .await;
        let _ = writer.await;
        outcome.map(|o| (o, body))
    }

    #[tokio::test]
    async fn exchange_http_enforces_redirects_status_size_caps_and_truncation() {
        // 200 OK exact boundary.
        let (out, body) = run_exchange(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
            5,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(out, HopOutcome::Complete));
        assert_eq!(body, b"hello");

        // Redirects 301/302/303/307/308 return Redirect; missing Location returns Verify error.
        for code in [301, 302, 303, 307, 308] {
            let resp = format!("HTTP/1.1 {code} Move\r\nLocation: /next\r\n\r\n");
            let (out, _) = run_exchange(resp.as_bytes(), 16, false).await.unwrap();
            assert!(matches!(out, HopOutcome::Redirect(ref l) if l == "/next"));
        }
        assert!(matches!(
            run_exchange(b"HTTP/1.1 302 Found\r\n\r\n", 16, false).await,
            Err(UpdateError::Verify(_))
        ));

        // 404 classification depends on missing_404_is_verify; 500 is Network.
        assert!(matches!(
            run_exchange(b"HTTP/1.1 404 Not Found\r\n\r\n", 16, true).await,
            Err(UpdateError::Verify(_))
        ));
        assert!(matches!(
            run_exchange(b"HTTP/1.1 404 Not Found\r\n\r\n", 16, false).await,
            Err(UpdateError::Network(_))
        ));
        assert!(matches!(
            run_exchange(b"HTTP/1.1 500 Error\r\n\r\n", 16, true).await,
            Err(UpdateError::Network(_))
        ));

        // Content-Length > max_bytes, body > max_bytes without CL, and truncated body.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n123456",
                5,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));
        assert!(matches!(
            run_exchange(b"HTTP/1.1 200 OK\r\n\r\n123456", 5, false).await,
            Err(UpdateError::Verify(_))
        ));
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort",
                16,
                false
            )
            .await,
            Err(UpdateError::Network(_))
        ));
        // Invalid Content-Length header, malformed status, premature EOF, oversized headers.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));
        assert!(matches!(
            run_exchange(b"BADSTATUS\r\n\r\n", 16, false).await,
            Err(UpdateError::Network(_))
        ));
        assert!(matches!(
            run_exchange(b"HTTP/1.1 200 OK\r\n", 16, false).await,
            Err(UpdateError::Network(_))
        ));
        let mut huge_hdr = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
        huge_hdr.extend(std::iter::repeat_n(b'a', 65 * 1024));
        assert!(matches!(
            run_exchange(&huge_hdr, 16, false).await,
            Err(UpdateError::Verify(_))
        ));
    }

    #[tokio::test]
    async fn stream_chunked_body_handles_multi_chunk_extensions_bounds_and_errors() {
        // Valid multi-chunk with extension, initial leftover bytes, and exact max_bytes match.
        let (out, body) = run_exchange(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4;ext=1\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n",
            9,
            false,
        )
        .await
        .unwrap();
        assert!(matches!(out, HopOutcome::Complete));
        assert_eq!(body, b"Wikipedia");

        // Cumulative chunk size exceeding max_bytes fails with Verify.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n",
                8,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));

        // Bad hex size, missing CRLF after chunk, and truncated chunk body fail with Network.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nZZ\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Network(_))
        ));
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWikiXX0\r\n\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Network(_))
        ));
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\nWiki",
                16,
                false
            )
            .await,
            Err(UpdateError::Network(_))
        ));
    }

    #[tokio::test]
    async fn ma3_release_parser_untested_error_paths() {
        // 1. SemVer numeric pre-release overflow (u64::MAX + 1).
        let err = SemVer::parse("1.0.0-18446744073709551616").unwrap_err();
        assert!(
            matches!(err, UpdateError::Verify(ref m) if m.contains("numeric pre-release")),
            "expected numeric pre-release overflow error, got: {err:?}"
        );

        async fn expect_exchange_err(raw: &[u8]) -> UpdateError {
            match run_exchange(raw, 16, false).await {
                Err(e) => e,
                Ok(_) => panic!("expected exchange_http error"),
            }
        }

        // 2. Non-UTF-8 bytes in HTTP response headers -> Network error.
        let non_utf8_hdr = b"HTTP/1.1 200 OK\r\nX-Bad: \xff\xfe\r\n\r\n";
        let err = expect_exchange_err(non_utf8_hdr).await;
        assert!(
            matches!(err, UpdateError::Network(ref m) if m.contains("not valid UTF-8")),
            "expected non-UTF-8 header error, got: {err:?}"
        );

        // 3. Chunk header line longer than 4096 bytes without CRLF -> Network error.
        let mut long_chunk_hdr =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1;ext=".to_vec();
        long_chunk_hdr.extend(std::iter::repeat_n(b'a', 4200));
        let err = expect_exchange_err(&long_chunk_hdr).await;
        assert!(
            matches!(err, UpdateError::Network(ref m) if m.contains("chunk header line too long")),
            "expected long chunk header error, got: {err:?}"
        );

        // 4. Unexpected EOF inside chunk size header line before CRLF -> Network error.
        let eof_chunk_hdr = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4";
        let err = expect_exchange_err(eof_chunk_hdr).await;
        assert!(
            matches!(err, UpdateError::Network(ref m) if m.contains("unexpected EOF in chunked")),
            "expected EOF in chunk header error, got: {err:?}"
        );

        // 5. Non-UTF-8 bytes in chunk size header line -> Network error.
        let bad_utf8_chunk_hdr = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\xff\r\n";
        let err = expect_exchange_err(bad_utf8_chunk_hdr).await;
        assert!(
            matches!(err, UpdateError::Network(ref m) if m.contains("invalid UTF-8 in chunk size")),
            "expected non-UTF-8 chunk size error, got: {err:?}"
        );

        // 6. Unexpected EOF awaiting trailing CRLF immediately after chunk payload -> Network error.
        let eof_after_chunk = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki";
        let err = expect_exchange_err(eof_after_chunk).await;
        assert!(
            matches!(err, UpdateError::Network(ref m) if m.contains("awaiting CRLF after HTTP chunk")),
            "expected EOF awaiting CRLF error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn bug114_update_http_policy_and_response_framing_guards() {
        // 1. Malformed bracketed loopback hosts must be rejected.
        for bad_host in [
            "[localhost]",
            "[127.0.0.1]",
            "[[::1]]",
            "[::1",
            "::1]",
            "localhost]",
        ] {
            assert!(
                !is_loopback_host(bad_host),
                "malformed loopback host '{bad_host}' must be rejected"
            );
        }

        // 2. Base URLs with query/fragment or port 0, and non-443 GitHub allowlist redirects, must be rejected.
        assert!(
            UpdateHttpPolicy::from_override(Some("https://mirror.example/api?foo=bar")).is_err()
        );
        assert!(UpdateHttpPolicy::from_override(Some("https://mirror.example/api#frag")).is_err());
        assert!(UpdateHttpPolicy::from_override(Some("http://127.0.0.1:0/")).is_err());
        let def = UpdateHttpPolicy::from_override(None).unwrap();
        assert!(def
            .validate_url(
                &Url::parse("https://objects.githubusercontent.com:8443/a").unwrap(),
                true
            )
            .is_err());
        assert!(def
            .validate_url(
                &Url::parse("https://objects.githubusercontent.com:0/a").unwrap(),
                true
            )
            .is_err());

        // 3. Non-HTTP status line prefix must fail.
        assert!(matches!(
            run_exchange(b"GARBAGE 200 OK\r\nContent-Length: 2\r\n\r\nhi", 16, false).await,
            Err(UpdateError::Network(_))
        ));

        // 4. Duplicate Location header on redirect must fail with Verify.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 302 Found\r\nLocation: /a\r\nLocation: /b\r\n\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));

        // 5. Conflicting Transfer-Encoding + Content-Length must fail.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));

        // 6. Unsupported Transfer-Encoding or Content-Encoding must fail closed.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\nraw",
                16,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3\r\nraw\r\n0\r\n\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\n\r\nraw",
                16,
                false
            )
            .await,
            Err(UpdateError::Verify(_))
        ));
        // Explicit identity Content-Encoding remains valid.
        let (_, id_body) = run_exchange(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: identity\r\nContent-Length: 2\r\n\r\nok",
            16,
            false,
        )
        .await
        .unwrap();
        assert_eq!(id_body, b"ok");

        // 7. Signed chunk size (`+4`) and truncated zero-chunk terminator (`0\r\n` with EOF) must fail.
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+4\r\nWiki\r\n0\r\n\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Network(_))
        ));
        assert!(matches!(
            run_exchange(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n0\r\n",
                16,
                false
            )
            .await,
            Err(UpdateError::Network(_))
        ));
        // Chunked response with optional trailer headers terminated by CRLF CRLF must still succeed.
        let (_, tr_body) = run_exchange(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n0\r\nX-Trailer: ok\r\n\r\n",
            16,
            false,
        )
        .await
        .unwrap();
        assert_eq!(tr_body, b"Wiki");

        // 8. Body exceeding declared Content-Length must fail before writing excess bytes to sink.
        let (mut server, client) = tokio::io::duplex(4096);
        let writer = tokio::spawn(async move {
            let mut req_buf = [0u8; 512];
            let _ = server.read(&mut req_buf).await;
            let _ = server
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n12345678")
                .await;
            let _ = server.shutdown().await;
        });
        let url = Url::parse("http://127.0.0.1:8080/test").unwrap();
        let mut received = Vec::new();
        let res = exchange_http(
            client,
            "GET /test HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n",
            &url,
            16,
            false,
            &mut |c| {
                received.extend_from_slice(c);
                Ok(())
            },
        )
        .await;
        let _ = writer.await;
        assert!(matches!(res, Err(UpdateError::Network(_))));
        assert!(
            received.len() <= 4,
            "sink received {} bytes exceeding Content-Length 4",
            received.len()
        );
    }
}
