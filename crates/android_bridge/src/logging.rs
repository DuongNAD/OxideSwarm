//! Android logcat tracing subscriber and sensitive-value redaction (`AND-4`, design 0128 AN2 (e)).
//!
//! Routes `tracing` events emitted by `rusty_grid_worker`, `rusty_grid_core`, and
//! `rusty_grid_android_bridge` to Android's native `logcat` (`__android_log_write` in `liblog`)
//! after scrubbing the active cluster secret and P2P ticket so credentials never leave the app
//! through logs.

use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

#[derive(Default)]
struct RedactionState {
    cluster_secret_hex: Option<String>,
    p2p_ticket: Option<String>,
}

static REDACTION_STATE: OnceLock<Mutex<RedactionState>> = OnceLock::new();
static LOG_INIT: OnceLock<()> = OnceLock::new();
static TEST_LOG_SINK: OnceLock<Mutex<Option<Vec<String>>>> = OnceLock::new();

fn redaction_state() -> &'static Mutex<RedactionState> {
    REDACTION_STATE.get_or_init(|| Mutex::new(RedactionState::default()))
}

fn test_log_sink() -> &'static Mutex<Option<Vec<String>>> {
    TEST_LOG_SINK.get_or_init(|| Mutex::new(None))
}

/// Updates the active cluster secret hex scrubbed from all emitted log lines.
pub fn set_redacted_secret(secret_hex: Option<String>) {
    let mut guard = redaction_state().lock().unwrap_or_else(|e| e.into_inner());
    guard.cluster_secret_hex = secret_hex.and_then(|s| {
        let t = s.trim().to_string();
        (!t.is_empty()).then_some(t)
    });
}

/// Updates the active P2P ticket scrubbed from all emitted log lines.
pub fn set_redacted_ticket(ticket: Option<String>) {
    let mut guard = redaction_state().lock().unwrap_or_else(|e| e.into_inner());
    guard.p2p_ticket = ticket.and_then(|s| {
        let t = s.trim().to_string();
        (!t.is_empty()).then_some(t)
    });
}

/// Replaces all ASCII case-insensitive occurrences of `needle` in `haystack` with `replacement`.
fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_string();
    }
    let hay_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    if hay_lower.len() != haystack.len() {
        // Non-ASCII byte length mismatch guard: fall back to exact match.
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0;
    while let Some(rel_idx) = hay_lower[cursor..].find(&needle_lower) {
        let match_start = cursor + rel_idx;
        out.push_str(&haystack[cursor..match_start]);
        out.push_str(replacement);
        cursor = match_start + needle.len();
    }
    out.push_str(&haystack[cursor..]);
    out
}

/// Scrubs `secret` and `ticket` (plus any embedded JSON P2P ticket payloads) from `line`.
pub fn redact_with_patterns(line: &str, secret: Option<&str>, ticket: Option<&str>) -> String {
    let mut out = line.to_string();
    if let Some(t) = ticket.map(str::trim).filter(|t| !t.is_empty()) {
        if out.contains(t) {
            out = out.replace(t, "[REDACTED_TICKET]");
        }
        // Also scrub escaped-quote variants (e.g. from Debug formatting of a JSON ticket string).
        let escaped = t.replace('"', "\\\"");
        if escaped != t && out.contains(&escaped) {
            out = out.replace(&escaped, "[REDACTED_TICKET]");
        }
    }
    if let Some(sec) = secret.map(str::trim).filter(|s| !s.is_empty()) {
        out = replace_ascii_case_insensitive(&out, sec, "[REDACTED_SECRET]");
    }
    out
}

/// Scrubs currently registered cluster secret and P2P ticket from `line`.
pub fn redact_log_line(line: &str) -> String {
    let (sec, ticket) = {
        let guard = redaction_state().lock().unwrap_or_else(|e| e.into_inner());
        (guard.cluster_secret_hex.clone(), guard.p2p_ticket.clone())
    };
    redact_with_patterns(line, sec.as_deref(), ticket.as_deref())
}

/// Installs an in-memory log capture buffer (for host unit tests verifying log routing and
/// secret/ticket redaction).
#[doc(hidden)]
pub fn enable_log_capture_for_testing() {
    let mut sink = test_log_sink().lock().unwrap_or_else(|e| e.into_inner());
    *sink = Some(Vec::new());
}

/// Drains and disables the test log capture buffer.
#[doc(hidden)]
pub fn take_captured_logs_for_testing() -> Vec<String> {
    let mut sink = test_log_sink().lock().unwrap_or_else(|e| e.into_inner());
    sink.take().unwrap_or_default()
}

/// Emits one already-redacted line to Android logcat (on Android) and to the test capture sink
/// when enabled.
fn emit_line(level: tracing::Level, raw_line: &str) {
    let trimmed = raw_line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return;
    }
    let clean = redact_log_line(trimmed);

    if let Some(buf) = test_log_sink()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        buf.push(format!("[{level}] {clean}"));
    }

    #[cfg(target_os = "android")]
    write_android_logcat(level, &clean);
}

#[cfg(target_os = "android")]
// LV-4: Android NDK `liblog` `__android_log_write` C ABI requires `unsafe_code`.
#[allow(unsafe_code)]
fn write_android_logcat(level: tracing::Level, msg: &str) {
    use std::ffi::{c_char, c_int, CString};

    const ANDROID_LOG_VERBOSE: c_int = 2;
    const ANDROID_LOG_DEBUG: c_int = 3;
    const ANDROID_LOG_INFO: c_int = 4;
    const ANDROID_LOG_WARN: c_int = 5;
    const ANDROID_LOG_ERROR: c_int = 6;

    #[link(name = "log")]
    extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }

    let prio = match level {
        tracing::Level::ERROR => ANDROID_LOG_ERROR,
        tracing::Level::WARN => ANDROID_LOG_WARN,
        tracing::Level::INFO => ANDROID_LOG_INFO,
        tracing::Level::DEBUG => ANDROID_LOG_DEBUG,
        tracing::Level::TRACE => ANDROID_LOG_VERBOSE,
    };

    let tag = c"OxideWorker";
    let sanitized: String = msg
        .chars()
        .map(|c| if c == '\0' { ' ' } else { c })
        .collect();
    if let Ok(c_msg) = CString::new(sanitized) {
        // SAFETY: `tag` is a static NUL-terminated C string and `c_msg` is a valid NUL-terminated
        // `CString` alive for the duration of the synchronous `__android_log_write` call.
        unsafe {
            let _ = __android_log_write(prio, tag.as_ptr(), c_msg.as_ptr());
        }
    }
}

/// `tracing_subscriber::fmt::MakeWriter` that buffers one formatted event and emits it redacted.
#[derive(Clone, Copy, Default)]
pub(crate) struct AndroidLogMakeWriter;

pub(crate) struct AndroidLogWriter {
    level: tracing::Level,
    buf: Vec<u8>,
}

impl<'a> MakeWriter<'a> for AndroidLogMakeWriter {
    type Writer = AndroidLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        AndroidLogWriter {
            level: tracing::Level::INFO,
            buf: Vec::with_capacity(128),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        AndroidLogWriter {
            level: *meta.level(),
            buf: Vec::with_capacity(128),
        }
    }
}

impl Write for AndroidLogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for AndroidLogWriter {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            let text = String::from_utf8_lossy(&self.buf);
            for line in text.lines() {
                emit_line(self.level, line);
            }
        }
    }
}

/// Installs the Android logcat / redacted `tracing` subscriber once per process.
///
/// Uses `try_init()` so host test harnesses that already set a subscriber do not panic.
pub fn init_android_logging() {
    LOG_INIT.get_or_init(|| {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .without_time()
            .with_writer(AndroidLogMakeWriter)
            .try_init();
    });
}
