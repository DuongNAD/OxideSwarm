//! Native Cargo `--build-once` mode (`AX-2`, `docs/design/0103-ax2-sharded-runs.md`).
//!
//! Builds a Rust workspace ONCE on one worker per distinct `(os, arch)` using standard `cargo`
//! (`cargo test --no-run --message-format=json`, requiring no `cargo-nextest` installation),
//! collects only the compiled test executables + a tiny JSON manifest + a tiny pure-`std` test
//! runner as content-addressed `BlobFile`s in the master's `BlobStore`, partitions the enumerated
//! test list deterministically across shards, and dispatches each shard with ONLY the test binary
//! blobs its assigned tests need — with zero wire or master store changes (Protocol 10 / Store v4).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::json;

use rusty_grid_core::blob::{validate_blob_path, BlobFile};
use rusty_grid_core::task::TaskSpec;

/// Maximum accepted size of `.oxideswarm-bo/manifest.json` downloaded from a builder worker.
pub const MAX_CARGO_BUILD_ONCE_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum test names passed to a single libtest invocation (keeps well under Windows' 32 KiB limit).
pub const MAX_TESTS_PER_INVOCATION: usize = 128;

/// Maximum test binary entries accepted in a single build-once manifest.
const MAX_CARGO_MANIFEST_BINARIES: usize = 4096;

/// User-selected backend for `oxideswarm shard --build-once`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuildOnceBackend {
    /// Use `cargo-nextest` if the `(os, arch)` worker group advertises `tool:cargo-nextest*`,
    /// otherwise fall back automatically to native `cargo` test-binary build-once.
    #[default]
    Auto,
    /// Native `cargo test --no-run --message-format=json` build-once (no `cargo-nextest` needed).
    Cargo,
    /// `cargo nextest archive` / `cargo nextest run --archive-file` build-once.
    Nextest,
}

impl BuildOnceBackend {
    /// Parses `auto`, `cargo`, or `nextest` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "cargo" => Ok(Self::Cargo),
            "nextest" => Ok(Self::Nextest),
            other => Err(format!(
                "invalid value '{other}' (expected 'auto', 'cargo', or 'nextest')"
            )),
        }
    }

    /// Canonical lowercase name for CLI/JSON reporting.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cargo => "cargo",
            Self::Nextest => "nextest",
        }
    }
}

/// Concrete resolved backend for one `(os, arch)` group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedBuildOnceBackend {
    Cargo,
    Nextest,
}

impl ResolvedBuildOnceBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Nextest => "nextest",
        }
    }
}

/// One compiled Rust test binary produced by a native Cargo builder task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoTestBinaryEntry {
    pub rel_path: String,
    pub target_name: String,
    pub package_name: String,
    pub manifest_dir: String,
    pub tests: Vec<String>,
}

/// Manifest written by the native Cargo builder helper and downloaded by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoBuildOnceManifest {
    pub binaries: Vec<CargoTestBinaryEntry>,
}

/// One binary's slice of assigned tests inside a shard execution plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoShardBinaryRun {
    pub rel_path: String,
    pub target_name: String,
    pub manifest_dir: String,
    pub tests: Vec<String>,
}

/// Per-shard plan staged into each native Cargo build-once shard sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoShardPlan {
    pub shard_index: usize,
    pub shard_total: usize,
    pub junit_out: Option<String>,
    pub extra_test_args: Vec<String>,
    pub entries: Vec<CargoShardBinaryRun>,
}

/// Resolved native Cargo build-once artifacts for one `(os, arch)` group.
#[derive(Debug, Clone)]
pub struct CargoBuildOnceArtifacts {
    pub manifest_rel: String,
    pub manifest: CargoBuildOnceManifest,
    pub runner_rel: String,
    pub runner_blob: BlobFile,
    pub binary_blobs: BTreeMap<String, BlobFile>,
    pub total_tests: usize,
    pub extra_test_args: Vec<String>,
}

/// Splits trailing `oxideswarm shard --build-once -- <ARGS...>` into:
/// - `cargo_build_args`: arguments before the first `--` (passed to `cargo test --no-run`)
/// - `list_flags`: libtest discovery flags after `--` (`--ignored`, `--include-ignored`)
/// - `run_flags`: libtest execution flags after `--` (e.g. `--nocapture`, `--test-threads=2`, `--ignored`)
/// - `filter_terms`: positional test-name substrings after `--` applied before shard partitioning
pub struct SplitCargoArgs {
    pub cargo_build_args: Vec<String>,
    pub list_flags: Vec<String>,
    pub run_flags: Vec<String>,
    pub filter_terms: Vec<String>,
}

/// Splits and validates trailing arguments for native Cargo build-once mode.
pub fn split_cargo_build_and_test_args(extra_args: &[String]) -> Result<SplitCargoArgs, String> {
    let split_idx = extra_args.iter().position(|a| a == "--");
    let (build_slice, test_slice) = match split_idx {
        Some(i) => (&extra_args[..i], &extra_args[i + 1..]),
        None => (extra_args, &[][..]),
    };

    for arg in build_slice {
        if arg == "--message-format" || arg.starts_with("--message-format=") {
            return Err(
                "--message-format cannot be passed with native cargo --build-once (reserved for artifact discovery)"
                    .to_string(),
            );
        }
        if arg == "--target-dir" || arg.starts_with("--target-dir=") {
            return Err(
                "--target-dir cannot be passed with native cargo --build-once (artifacts must stay inside the task sandbox)"
                    .to_string(),
            );
        }
    }

    let mut list_flags = Vec::new();
    let mut run_flags = Vec::new();
    let mut filter_terms = Vec::new();
    let mut iter = test_slice.iter();
    while let Some(arg) = iter.next() {
        if arg == "--exact" || arg == "--list" || arg == "--format" || arg.starts_with("--format=")
        {
            return Err(format!(
                "test argument '{arg}' is managed automatically by native cargo --build-once"
            ));
        }
        if arg == "--ignored" || arg == "--include-ignored" {
            list_flags.push(arg.clone());
            run_flags.push(arg.clone());
        } else if arg == "--test-threads" || arg == "--color" || arg == "--skip" {
            run_flags.push(arg.clone());
            if let Some(val) = iter.next() {
                if arg == "--skip" {
                    list_flags.push(arg.clone());
                    list_flags.push(val.clone());
                }
                run_flags.push(val.clone());
            }
        } else if arg.starts_with("--skip=") {
            list_flags.push(arg.clone());
            run_flags.push(arg.clone());
        } else if arg.starts_with('-') {
            run_flags.push(arg.clone());
        } else {
            filter_terms.push(arg.clone());
        }
    }

    Ok(SplitCargoArgs {
        cargo_build_args: build_slice.to_vec(),
        list_flags,
        run_flags,
        filter_terms,
    })
}

/// Validates a manifest downloaded from an untrusted builder worker against its actual output blobs.
pub fn validate_cargo_manifest_and_blobs(
    raw_manifest_bytes: &[u8],
    outputs: &[BlobFile],
    out_dir_rel: &str,
    runner_rel: &str,
) -> Result<
    (
        CargoBuildOnceManifest,
        BlobFile,
        BTreeMap<String, BlobFile>,
        usize,
    ),
    String,
> {
    if raw_manifest_bytes.len() as u64 > MAX_CARGO_BUILD_ONCE_MANIFEST_BYTES {
        return Err(format!(
            "build-once manifest exceeds {} bytes",
            MAX_CARGO_BUILD_ONCE_MANIFEST_BYTES
        ));
    }
    let manifest: CargoBuildOnceManifest = serde_json::from_slice(raw_manifest_bytes)
        .map_err(|e| format!("invalid native cargo build-once manifest JSON: {e}"))?;
    if manifest.binaries.len() > MAX_CARGO_MANIFEST_BINARIES {
        return Err(format!(
            "build-once manifest binary count ({}) exceeds maximum of {MAX_CARGO_MANIFEST_BINARIES}",
            manifest.binaries.len()
        ));
    }

    let by_path: BTreeMap<&str, &BlobFile> = outputs.iter().map(|b| (b.path.as_str(), b)).collect();

    let runner_blob = by_path.get(runner_rel).copied().cloned().ok_or_else(|| {
        format!("build-once builder did not produce expected runner output '{runner_rel}'")
    })?;
    if runner_blob.size == 0 {
        return Err(format!("build-once runner '{runner_rel}' is empty"));
    }

    let expected_bin_prefix = format!("{out_dir_rel}/bins/");
    let mut binary_blobs = BTreeMap::new();
    let mut seen_paths = BTreeSet::new();
    let mut total_tests = 0usize;

    for entry in &manifest.binaries {
        validate_blob_path(&entry.rel_path)
            .map_err(|e| format!("invalid test binary path '{}': {e}", entry.rel_path))?;
        if !entry.rel_path.starts_with(&expected_bin_prefix) {
            return Err(format!(
                "test binary path '{}' is outside expected prefix '{expected_bin_prefix}'",
                entry.rel_path
            ));
        }
        if !seen_paths.insert(entry.rel_path.clone()) {
            return Err(format!(
                "duplicate test binary path '{}' in build-once manifest",
                entry.rel_path
            ));
        }
        if entry.manifest_dir != "." {
            validate_blob_path(&entry.manifest_dir)
                .map_err(|e| format!("invalid manifest_dir '{}': {e}", entry.manifest_dir))?;
        }
        let blob = by_path
            .get(entry.rel_path.as_str())
            .copied()
            .cloned()
            .ok_or_else(|| {
                format!(
                    "build-once manifest references '{}' which was not returned in builder outputs",
                    entry.rel_path
                )
            })?;
        if blob.size == 0 {
            return Err(format!(
                "build-once test binary '{}' is empty (0 bytes)",
                entry.rel_path
            ));
        }
        if entry
            .tests
            .iter()
            .any(|t| t.trim().is_empty() || t.contains('\0'))
        {
            return Err(format!(
                "build-once manifest binary '{}' contains an empty or NUL test name",
                entry.rel_path
            ));
        }
        total_tests = total_tests.saturating_add(entry.tests.len());
        binary_blobs.insert(entry.rel_path.clone(), blob);
    }

    Ok((manifest, runner_blob, binary_blobs, total_tests))
}

/// Deterministically partitions every test in `manifest` across `1..=shard_total` using
/// round-robin interleaving so slow/fast tests in the same crate spread evenly.
///
/// Returns the plan for 1-based `shard_index` containing ONLY binaries that have at least one
/// assigned test in this shard.
pub fn build_cargo_shard_plan(
    manifest: &CargoBuildOnceManifest,
    shard_index: usize,
    shard_total: usize,
    junit_out: Option<String>,
    extra_test_args: &[String],
) -> CargoShardPlan {
    if shard_total == 0 || shard_index == 0 || shard_index > shard_total {
        return CargoShardPlan {
            shard_index,
            shard_total,
            junit_out,
            extra_test_args: extra_test_args.to_vec(),
            entries: Vec::new(),
        };
    }

    let mut ordered_bins: Vec<&CargoTestBinaryEntry> = manifest.binaries.iter().collect();
    ordered_bins.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut per_bin_tests: Vec<Vec<String>> = vec![Vec::new(); ordered_bins.len()];
    let mut global_idx = 0usize;
    for (bin_idx, bin) in ordered_bins.iter().enumerate() {
        let mut tests: Vec<&str> = bin.tests.iter().map(String::as_str).collect();
        tests.sort_unstable();
        tests.dedup();
        for t in tests {
            if (global_idx % shard_total) + 1 == shard_index {
                per_bin_tests[bin_idx].push(t.to_string());
            }
            global_idx += 1;
        }
    }

    let mut entries = Vec::new();
    for (bin_idx, bin) in ordered_bins.into_iter().enumerate() {
        if !per_bin_tests[bin_idx].is_empty() {
            entries.push(CargoShardBinaryRun {
                rel_path: bin.rel_path.clone(),
                target_name: bin.target_name.clone(),
                manifest_dir: bin.manifest_dir.clone(),
                tests: std::mem::take(&mut per_bin_tests[bin_idx]),
            });
        }
    }

    CargoShardPlan {
        shard_index,
        shard_total,
        junit_out,
        extra_test_args: extra_test_args.to_vec(),
        entries,
    }
}

/// Builds the JSON config staged into the native Cargo builder sandbox (zero shell interpolation).
pub fn build_cargo_builder_config_json(
    out_dir_rel: &str,
    runner_rel: &str,
    split: &SplitCargoArgs,
) -> Vec<u8> {
    let val = json!({
        "out_dir": out_dir_rel,
        "runner_dest": runner_rel,
        "cargo_args": split.cargo_build_args,
        "list_flags": split.list_flags,
        "filter_terms": split.filter_terms,
    });
    serde_json::to_vec(&val).expect("builder config serializes")
}

/// Builds the fixed, non-interpolating shell command that compiles and runs the embedded helper.
pub fn build_cargo_builder_shell_script(
    os: &str,
    helper_rs_rel: &str,
    cfg_json_rel: &str,
    tmp_runner_rel: &str,
) -> String {
    if os.eq_ignore_ascii_case("windows") {
        let win_helper = helper_rs_rel.replace('/', "\\");
        let win_cfg = cfg_json_rel.replace('/', "\\");
        let win_runner = tmp_runner_rel.replace('/', "\\");
        format!(
            "rustc --edition=2021 --crate-name oxideswarm_bo_helper {win_helper} -o {win_runner} && .\\{win_runner} build {win_cfg}"
        )
    } else {
        format!(
            "rustc --edition=2021 --crate-name oxideswarm_bo_helper {helper_rs_rel} -o {tmp_runner_rel} && ./{tmp_runner_rel} build {cfg_json_rel}"
        )
    }
}

/// Builds the builder [`TaskSpec`] for native Cargo `--build-once`.
///
/// On Windows, uses `cmd.exe /C <script>` directly instead of `TaskSpec::ShellScript` so Git Bash
/// `sh.exe` neither unescapes `.\<runner>.exe` backslashes nor fails under Windows `--isolation fs`
/// (AppContainer), where `cmd.exe` in `%SystemRoot%\System32` executes cleanly.
pub fn build_cargo_builder_task_spec(
    os: &str,
    helper_rs_rel: &str,
    cfg_json_rel: &str,
    tmp_runner_rel: &str,
    env: HashMap<String, String>,
) -> TaskSpec {
    let script = build_cargo_builder_shell_script(os, helper_rs_rel, cfg_json_rel, tmp_runner_rel);
    if os.eq_ignore_ascii_case("windows") {
        TaskSpec::Command {
            program: "cmd.exe".to_string(),
            args: vec!["/C".to_string(), script],
            env,
            working_dir: None,
            stdin: None,
        }
    } else {
        TaskSpec::ShellScript {
            script,
            interpreter: None,
            env,
        }
    }
}

/// Pure-`std` cross-platform Rust helper compiled once on the builder worker with `rustc` and
/// reused as a content-addressed `BlobFile` on shard workers (`build` and `run` subcommands).
pub const CARGO_BUILD_ONCE_HELPER_RS: &str = concat!(
    include_str!("etxtbsy_retry.rs"),
    r#"
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

const MAX_TESTS_PER_BATCH: usize = 128;

#[derive(Debug, Clone)]
enum JVal {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<JVal>),
    Obj(BTreeMap<String, JVal>),
}

impl JVal {
    fn as_str(&self) -> Option<&str> {
        match self { JVal::Str(s) => Some(s), _ => None }
    }
    fn as_bool(&self) -> Option<bool> {
        match self { JVal::Bool(b) => Some(*b), _ => None }
    }
    fn as_u64(&self) -> Option<u64> {
        match self { JVal::Num(n) => n.parse().ok(), _ => None }
    }
    fn as_arr(&self) -> Option<&[JVal]> {
        match self { JVal::Arr(a) => Some(a), _ => None }
    }
    fn get(&self, key: &str) -> Option<&JVal> {
        match self { JVal::Obj(m) => m.get(key), _ => None }
    }
}

struct JParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JParser<'a> {
    fn new(s: &'a str) -> Self { Self { bytes: s.as_bytes(), pos: 0 } }
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
            self.pos += 1;
        }
    }
    fn peek(&self) -> Option<u8> { self.bytes.get(self.pos).copied() }
    fn parse_val(&mut self) -> Result<JVal, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.parse_str().map(JVal::Str),
            Some(b'{') => self.parse_obj(),
            Some(b'[') => self.parse_arr(),
            Some(b't') => { self.expect_lit(b"true")?; Ok(JVal::Bool(true)) }
            Some(b'f') => { self.expect_lit(b"false")?; Ok(JVal::Bool(false)) }
            Some(b'n') => { self.expect_lit(b"null")?; Ok(JVal::Null) }
            Some(b'-' | b'0'..=b'9') => self.parse_num(),
            other => Err(format!("unexpected json byte {other:?} at {}", self.pos)),
        }
    }
    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("expected literal at {}", self.pos))
        }
    }
    fn parse_str(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') { return Err("expected quote".into()); }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' { return Ok(out); }
            if b == b'\\' {
                if self.pos >= self.bytes.len() { return Err("eof in escape".into()); }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() { return Err("short \\u escape".into()); }
                        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).map_err(|e| e.to_string())?;
                        self.pos += 4;
                        let code = u16::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.pos + 6 <= self.bytes.len() && &self.bytes[self.pos..self.pos + 2] == b"\\u" {
                                let lo_hex = std::str::from_utf8(&self.bytes[self.pos + 2..self.pos + 6]).map_err(|e| e.to_string())?;
                                let lo = u16::from_str_radix(lo_hex, 16).map_err(|e| e.to_string())?;
                                if (0xDC00..=0xDFFF).contains(&lo) {
                                    self.pos += 6;
                                    let cp = 0x10000 + (((code as u32 - 0xD800) << 10) | (lo as u32 - 0xDC00));
                                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else {
                                out.push('\u{FFFD}');
                            }
                        } else {
                            out.push(char::from_u32(code as u32).unwrap_or('\u{FFFD}'));
                        }
                    }
                    other => return Err(format!("bad escape byte {other}")),
                }
            } else if b < 0x80 {
                out.push(b as char);
            } else {
                let start = self.pos - 1;
                let rest = std::str::from_utf8(&self.bytes[start..]).map_err(|e| e.to_string())?;
                let ch = rest.chars().next().ok_or_else(|| "utf8 char".to_string())?;
                out.push(ch);
                self.pos = start + ch.len_utf8();
            }
        }
        Err("unterminated string".into())
    }
    fn parse_num(&mut self) -> Result<JVal, String> {
        let start = self.pos;
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        Ok(JVal::Num(s.to_string()))
    }
    fn parse_arr(&mut self) -> Result<JVal, String> {
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b']') { self.pos += 1; return Ok(JVal::Arr(items)); }
            items.push(self.parse_val()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => { self.pos += 1; }
                Some(b']') => { self.pos += 1; return Ok(JVal::Arr(items)); }
                other => return Err(format!("expected , or ] got {other:?}")),
            }
        }
    }
    fn parse_obj(&mut self) -> Result<JVal, String> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b'}') { self.pos += 1; return Ok(JVal::Obj(map)); }
            let key = self.parse_str()?;
            self.skip_ws();
            if self.peek() != Some(b':') { return Err("expected :".into()); }
            self.pos += 1;
            let val = self.parse_val()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => { self.pos += 1; }
                Some(b'}') => { self.pos += 1; return Ok(JVal::Obj(map)); }
                other => return Err(format!("expected , or }} got {other:?}")),
            }
        }
    }
}

fn parse_json(s: &str) -> Result<JVal, String> {
    JParser::new(s).parse_val()
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t') => {}
            c => out.push(c),
        }
    }
    out
}

fn sanitize_name(s: &str) -> String {
    let clean: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    if clean.is_empty() { "test_bin".to_string() } else { clean }
}

fn str_vec(val: Option<&JVal>) -> Vec<String> {
    val.and_then(JVal::as_arr)
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for seg in rel.split('/') {
        if !seg.is_empty() && seg != "." {
            out.push(seg);
        }
    }
    out
}

fn ensure_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o755);
            let _ = fs::set_permissions(path, perms);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn compute_rel_manifest_dir(cwd_canon: &Path, manifest_path: &str) -> String {
    let mp = Path::new(manifest_path);
    let dir = mp.parent().unwrap_or_else(|| Path::new("."));
    let dir_canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    match dir_canon.strip_prefix(cwd_canon) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => ".".to_string(),
    }
}

fn cmd_build(cfg_path: &str) -> Result<(), String> {
    let raw = fs::read_to_string(cfg_path).map_err(|e| format!("read {cfg_path}: {e}"))?;
    let cfg = parse_json(&raw)?;
    let out_dir = cfg.get("out_dir").and_then(JVal::as_str).ok_or("missing out_dir")?;
    let runner_dest = cfg.get("runner_dest").and_then(JVal::as_str).ok_or("missing runner_dest")?;
    let cargo_args = str_vec(cfg.get("cargo_args"));
    let list_flags = str_vec(cfg.get("list_flags"));
    let filter_terms = str_vec(cfg.get("filter_terms"));

    let cwd = env::current_dir().map_err(|e| format!("cwd: {e}"))?;
    let cwd_canon = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    let bins_dir = Path::new(out_dir).join("bins");
    fs::create_dir_all(&bins_dir).map_err(|e| format!("mkdir bins: {e}"))?;

    let target_dir = cwd.join(".oxideswarm-cargo-target");
    let mut cmd = Command::new("cargo");
    cmd.args(["test", "--no-run", "--message-format=json", "--target-dir"])
        .arg(&target_dir)
        .args(&cargo_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let out = cmd.output().map_err(|e| format!("spawn cargo test --no-run: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo test --no-run failed with status {}", out.status));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut seen_exes = BTreeSet::new();
    let mut binaries_json = Vec::new();
    let mut idx = 0usize;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') { continue; }
        let Ok(obj) = parse_json(trimmed) else { continue; };
        if obj.get("reason").and_then(JVal::as_str) != Some("compiler-artifact") { continue; }
        let is_test = obj
            .get("profile")
            .and_then(|p| p.get("test"))
            .and_then(JVal::as_bool)
            .unwrap_or(false);
        if !is_test { continue; }
        let Some(exe_str) = obj.get("executable").and_then(JVal::as_str) else { continue; };
        if exe_str.is_empty() || !seen_exes.insert(exe_str.to_string()) { continue; }

        let exe_path = Path::new(exe_str);
        if !exe_path.is_file() { continue; }

        let target_name = obj
            .get("target")
            .and_then(|t| t.get("name"))
            .and_then(JVal::as_str)
            .unwrap_or("test");
        let package_name = obj
            .get("package_id")
            .and_then(JVal::as_str)
            .unwrap_or(target_name);
        let manifest_path = obj
            .get("manifest_path")
            .and_then(JVal::as_str)
            .unwrap_or("");
        let manifest_dir = if manifest_path.is_empty() {
            ".".to_string()
        } else {
            compute_rel_manifest_dir(&cwd_canon, manifest_path)
        };

        let ext = exe_path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.eq_ignore_ascii_case("exe"))
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let file_name = format!("{idx:03}-{}{ext}", sanitize_name(target_name));
        idx += 1;
        let dest_rel = format!("{out_dir}/bins/{file_name}");
        let dest_path = join_rel(&cwd, &dest_rel);
        fs::copy(exe_path, &dest_path)
            .map_err(|e| format!("copy {} -> {}: {e}", exe_path.display(), dest_path.display()))?;
        ensure_executable(&dest_path);

        let work_dir = if manifest_dir == "." { cwd.clone() } else { join_rel(&cwd, &manifest_dir) };
        let abs_dest = dest_path;
        let mut list_cmd = Command::new(&abs_dest);
        list_cmd
            .args(["--list", "--format", "terse"])
            .args(&list_flags)
            .current_dir(&work_dir)
            .env("CARGO_MANIFEST_DIR", &work_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let list_out = run_output_retry_etxtbsy(&mut list_cmd)
            .map_err(|e| format!("run {} --list: {e}", abs_dest.display()))?;
        if !list_out.status.success() {
            return Err(format!(
                "{} --list failed ({}): {}",
                abs_dest.display(),
                list_out.status,
                String::from_utf8_lossy(&list_out.stderr).trim()
            ));
        }
        let mut tests = Vec::new();
        for l in String::from_utf8_lossy(&list_out.stdout).lines() {
            let l = l.trim();
            if let Some(name) = l.strip_suffix(": test") {
                if !name.is_empty()
                    && (filter_terms.is_empty() || filter_terms.iter().any(|f| name.contains(f.as_str())))
                {
                    tests.push(name.to_string());
                }
            }
        }
        tests.sort();
        tests.dedup();

        let tests_json: Vec<String> = tests.iter().map(|t| json_str(t)).collect();
        binaries_json.push(format!(
            "{{\"rel_path\":{},\"target_name\":{},\"package_name\":{},\"manifest_dir\":{},\"tests\":[{}]}}",
            json_str(&dest_rel),
            json_str(target_name),
            json_str(package_name),
            json_str(&manifest_dir),
            tests_json.join(",")
        ));
    }

    let self_exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let runner_dest_path = join_rel(&cwd, runner_dest);
    if let Some(parent) = runner_dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir runner parent: {e}"))?;
    }
    fs::copy(&self_exe, &runner_dest_path)
        .map_err(|e| format!("copy runner -> {}: {e}", runner_dest_path.display()))?;
    ensure_executable(&runner_dest_path);

    let manifest_path = join_rel(&cwd, out_dir).join("manifest.json");
    let manifest_body = format!("{{\"binaries\":[{}]}}\n", binaries_json.join(","));
    fs::write(&manifest_path, manifest_body)
        .map_err(|e| format!("write manifest: {e}"))?;
    Ok(())
}

struct CaseResult {
    suite: String,
    name: String,
    failed: bool,
    ignored: bool,
    failure_msg: String,
    secs: f64,
}

fn parse_libtest_outcomes(stdout: &str, assigned: &[String]) -> BTreeMap<String, (&'static str, bool)> {
    let mut map = BTreeMap::new();
    let wanted: BTreeSet<&str> = assigned.iter().map(String::as_str).collect();
    for line in stdout.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("test ") else { continue; };
        if let Some((raw_name, status)) = rest.rsplit_once(" ... ") {
            let name = raw_name.strip_suffix(" - should panic").unwrap_or(raw_name);
            if wanted.contains(name) {
                let st = status.trim();
                if st == "ok" {
                    map.insert(name.to_string(), ("ok", false));
                } else if st.starts_with("FAILED") {
                    map.insert(name.to_string(), ("failed", true));
                } else if st.starts_with("ignored") {
                    map.insert(name.to_string(), ("ignored", false));
                }
            }
        }
    }
    map
}

fn cmd_run(plan_path: &str) -> Result<bool, String> {
    let raw = fs::read_to_string(plan_path).map_err(|e| format!("read {plan_path}: {e}"))?;
    let plan = parse_json(&raw)?;
    let shard_index = plan.get("shard_index").and_then(JVal::as_u64).unwrap_or(1);
    let shard_total = plan.get("shard_total").and_then(JVal::as_u64).unwrap_or(1);
    let junit_out = plan.get("junit_out").and_then(JVal::as_str).map(str::to_string);
    let extra_test_args = str_vec(plan.get("extra_test_args"));
    let entries = plan.get("entries").and_then(JVal::as_arr).map(<[JVal]>::to_vec).unwrap_or_default();

    let cwd = env::current_dir().map_err(|e| format!("cwd: {e}"))?;
    let mut all_ok = true;
    let mut cases: Vec<CaseResult> = Vec::new();

    if entries.is_empty() {
        println!("oxideswarm build-once shard {shard_index}/{shard_total}: 0 tests assigned");
    }

    for entry in &entries {
        let rel_path = entry.get("rel_path").and_then(JVal::as_str).ok_or("entry missing rel_path")?;
        let target_name = entry.get("target_name").and_then(JVal::as_str).unwrap_or("test");
        let manifest_dir = entry.get("manifest_dir").and_then(JVal::as_str).unwrap_or(".");
        let tests = str_vec(entry.get("tests"));
        if tests.is_empty() { continue; }

        let exe_path = join_rel(&cwd, rel_path);
        ensure_executable(&exe_path);
        let work_dir = if manifest_dir == "." { cwd.clone() } else { join_rel(&cwd, manifest_dir) };

        for chunk in tests.chunks(MAX_TESTS_PER_BATCH) {
            let started = Instant::now();
            let mut cmd = Command::new(&exe_path);
            cmd.arg("--exact")
                .args(&extra_test_args)
                .args(chunk)
                .current_dir(&work_dir)
                .env("CARGO_MANIFEST_DIR", &work_dir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let out = run_output_retry_etxtbsy(&mut cmd)
                .map_err(|e| format!("exec {}: {e}", exe_path.display()))?;
            let elapsed = started.elapsed().as_secs_f64();
            let per_test = elapsed / (chunk.len().max(1) as f64);

            let stdout_str = String::from_utf8_lossy(&out.stdout);
            let stderr_str = String::from_utf8_lossy(&out.stderr);
            if !stdout_str.is_empty() { print!("{stdout_str}"); }
            if !stderr_str.is_empty() { eprint!("{stderr_str}"); }
            if !out.status.success() { all_ok = false; }

            let outcomes = parse_libtest_outcomes(&stdout_str, chunk);
            let fallback_detail = if !stderr_str.trim().is_empty() {
                stderr_str.trim().to_string()
            } else {
                stdout_str.trim().to_string()
            };
            let truncated_detail: String = fallback_detail.chars().take(4000).collect();

            for tname in chunk {
                match outcomes.get(tname) {
                    Some(("ok", _)) => cases.push(CaseResult {
                        suite: target_name.to_string(),
                        name: tname.clone(),
                        failed: false,
                        ignored: false,
                        failure_msg: String::new(),
                        secs: per_test,
                    }),
                    Some(("ignored", _)) => cases.push(CaseResult {
                        suite: target_name.to_string(),
                        name: tname.clone(),
                        failed: false,
                        ignored: true,
                        failure_msg: String::new(),
                        secs: per_test,
                    }),
                    Some(("failed", _)) => {
                        all_ok = false;
                        cases.push(CaseResult {
                            suite: target_name.to_string(),
                            name: tname.clone(),
                            failed: true,
                            ignored: false,
                            failure_msg: truncated_detail.clone(),
                            secs: per_test,
                        });
                    }
                    _ => {
                        let failed = !out.status.success();
                        if failed { all_ok = false; }
                        cases.push(CaseResult {
                            suite: target_name.to_string(),
                            name: tname.clone(),
                            failed,
                            ignored: false,
                            failure_msg: if failed {
                                format!("test binary exited with {}: {}", out.status, truncated_detail)
                            } else {
                                String::new()
                            },
                            secs: per_test,
                        });
                    }
                }
            }
        }
    }

    if let Some(jpath) = junit_out {
        let total = cases.len();
        let failures = cases.iter().filter(|c| c.failed).count();
        let skipped = cases.iter().filter(|c| c.ignored).count();
        let total_time: f64 = cases.iter().map(|c| c.secs).sum();
        let mut xml = String::new();
        xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        xml.push_str(&format!(
            "<testsuites name=\"oxideswarm-cargo-shard-{shard_index}\" tests=\"{total}\" failures=\"{failures}\" errors=\"0\" skipped=\"{skipped}\" time=\"{total_time:.6}\">\n"
        ));
        xml.push_str(&format!(
            "  <testsuite name=\"cargo.shard.{shard_index}\" tests=\"{total}\" failures=\"{failures}\" errors=\"0\" skipped=\"{skipped}\" time=\"{total_time:.6}\">\n"
        ));
        for c in &cases {
            let cls = xml_escape(&c.suite);
            let nm = xml_escape(&c.name);
            if c.failed {
                let msg = xml_escape(&c.failure_msg);
                xml.push_str(&format!(
                    "    <testcase name=\"{nm}\" classname=\"{cls}\" time=\"{:.6}\"><failure message=\"test failed\">{msg}</failure></testcase>\n",
                    c.secs
                ));
            } else if c.ignored {
                xml.push_str(&format!(
                    "    <testcase name=\"{nm}\" classname=\"{cls}\" time=\"{:.6}\"><skipped/></testcase>\n",
                    c.secs
                ));
            } else {
                xml.push_str(&format!(
                    "    <testcase name=\"{nm}\" classname=\"{cls}\" time=\"{:.6}\"/>\n",
                    c.secs
                ));
            }
        }
        xml.push_str("  </testsuite>\n</testsuites>\n");
        let dest = join_rel(&cwd, &jpath);
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&dest, xml).map_err(|e| format!("write junit {}: {e}", dest.display()))?;
    }

    Ok(all_ok)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: runner <build|run> <json-path>");
        return ExitCode::from(2);
    }
    match args[1].as_str() {
        "build" => match cmd_build(&args[2]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => { eprintln!("{e}"); ExitCode::from(1) }
        },
        "run" => match cmd_run(&args[2]) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(101),
            Err(e) => { eprintln!("{e}"); ExitCode::from(1) }
        },
        other => {
            eprintln!("unknown subcommand: {other}");
            ExitCode::from(2)
        }
    }
}
"#
);

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::blob::BlobId;

    #[test]
    fn build_once_backend_parse_validates() {
        assert_eq!(
            BuildOnceBackend::parse("auto").unwrap(),
            BuildOnceBackend::Auto
        );
        assert_eq!(
            BuildOnceBackend::parse("CARGO").unwrap(),
            BuildOnceBackend::Cargo
        );
        assert_eq!(
            BuildOnceBackend::parse("nextest").unwrap(),
            BuildOnceBackend::Nextest
        );
        assert!(BuildOnceBackend::parse("bazel").is_err());
    }

    #[test]
    fn split_cargo_args_separates_build_flags_list_flags_and_filters() {
        let raw: Vec<String> = [
            "--workspace",
            "-p",
            "alpha",
            "--",
            "--ignored",
            "--nocapture",
            "my_filter",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let split = split_cargo_build_and_test_args(&raw).unwrap();
        assert_eq!(split.cargo_build_args, vec!["--workspace", "-p", "alpha"]);
        assert_eq!(split.list_flags, vec!["--ignored"]);
        assert_eq!(split.run_flags, vec!["--ignored", "--nocapture"]);
        assert_eq!(split.filter_terms, vec!["my_filter"]);

        assert!(split_cargo_build_and_test_args(&["--message-format=short".into()]).is_err());
        assert!(split_cargo_build_and_test_args(&["--target-dir".into(), "/tmp".into()]).is_err());
        assert!(split_cargo_build_and_test_args(&["--".into(), "--exact".into()]).is_err());
    }

    #[test]
    fn partition_cargo_tests_covers_every_test_exactly_once_and_drops_unused_bins() {
        let manifest = CargoBuildOnceManifest {
            binaries: vec![
                CargoTestBinaryEntry {
                    rel_path: ".oxideswarm-bo/bins/000-alpha".into(),
                    target_name: "alpha".into(),
                    package_name: "alpha".into(),
                    manifest_dir: "crates/alpha".into(),
                    tests: vec!["t1".into(), "t2".into(), "t3".into()],
                },
                CargoTestBinaryEntry {
                    rel_path: ".oxideswarm-bo/bins/001-beta".into(),
                    target_name: "beta".into(),
                    package_name: "beta".into(),
                    manifest_dir: "crates/beta".into(),
                    tests: vec!["b1".into(), "b2".into()],
                },
            ],
        };
        let mut seen = Vec::new();
        for idx in 1..=4 {
            let plan = build_cargo_shard_plan(&manifest, idx, 4, None, &[]);
            for e in &plan.entries {
                assert!(!e.tests.is_empty());
                for t in &e.tests {
                    seen.push(format!("{}:{t}", e.target_name));
                }
            }
        }
        seen.sort();
        assert_eq!(
            seen,
            vec!["alpha:t1", "alpha:t2", "alpha:t3", "beta:b1", "beta:b2"]
        );
    }

    #[test]
    fn validate_manifest_rejects_escaped_or_missing_binary_paths() {
        let runner_blob = BlobFile {
            path: ".oxideswarm-bo/runner".into(),
            id: BlobId::of(b"runner"),
            size: 6,
            executable: true,
        };
        let escaped = br#"{"binaries":[{"rel_path":"../evil","target_name":"x","package_name":"x","manifest_dir":".","tests":["a"]}]}"#;
        assert!(validate_cargo_manifest_and_blobs(
            escaped,
            std::slice::from_ref(&runner_blob),
            ".oxideswarm-bo",
            ".oxideswarm-bo/runner",
        )
        .is_err());

        let missing = br#"{"binaries":[{"rel_path":".oxideswarm-bo/bins/000-x","target_name":"x","package_name":"x","manifest_dir":".","tests":["a"]}]}"#;
        assert!(validate_cargo_manifest_and_blobs(
            missing,
            std::slice::from_ref(&runner_blob),
            ".oxideswarm-bo",
            ".oxideswarm-bo/runner",
        )
        .is_err());
    }

    #[test]
    fn build_cargo_builder_task_spec_uses_cmd_exe_on_windows_and_shell_script_on_unix() {
        let mut env = HashMap::new();
        env.insert("RUST_BACKTRACE".to_string(), "1".to_string());

        let win_spec = build_cargo_builder_task_spec(
            "windows",
            ".oxideswarm-bo-helper.rs",
            ".oxideswarm-bo-cfg.json",
            ".oxideswarm-bo-tmp.exe",
            env.clone(),
        );
        match win_spec {
            TaskSpec::Command {
                program,
                args,
                env: got_env,
                working_dir,
                stdin,
            } => {
                assert_eq!(program, "cmd.exe");
                assert_eq!(args.len(), 2);
                assert_eq!(args[0], "/C");
                assert!(
                    args[1].contains(".\\.oxideswarm-bo-tmp.exe build .oxideswarm-bo-cfg.json"),
                    "unexpected Windows cmd script: {}",
                    args[1]
                );
                assert_eq!(got_env, env);
                assert!(working_dir.is_none());
                assert!(stdin.is_none());
            }
            other => panic!("Windows builder must use TaskSpec::Command(cmd.exe), got {other:?}"),
        }

        let unix_spec = build_cargo_builder_task_spec(
            "linux",
            ".oxideswarm-bo-helper.rs",
            ".oxideswarm-bo-cfg.json",
            ".oxideswarm-bo-tmp",
            env.clone(),
        );
        match unix_spec {
            TaskSpec::ShellScript {
                script,
                interpreter,
                env: got_env,
            } => {
                assert!(interpreter.is_none());
                assert!(
                    script.contains("./.oxideswarm-bo-tmp build .oxideswarm-bo-cfg.json"),
                    "unexpected Unix script: {script}"
                );
                assert_eq!(got_env, env);
            }
            other => panic!("Unix builder must use TaskSpec::ShellScript, got {other:?}"),
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: spawns rustc")]
    fn embedded_helper_jparser_handles_unpaired_high_surrogate_without_underflow() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_path = tmp.path().join("helper_jparser_test.rs");
        let bin_name = if cfg!(windows) {
            "helper_jparser_test.exe"
        } else {
            "helper_jparser_test"
        };
        let bin_path = tmp.path().join(bin_name);

        let harness = CARGO_BUILD_ONCE_HELPER_RS
            .replace("fn main() -> ExitCode {", "fn _orig_main() -> ExitCode {")
            + r##"
fn main() {
    let unpaired = parse_json(r#""\uD800\u0041""#).expect("unpaired high surrogate + ASCII escape");
    assert_eq!(unpaired.as_str(), Some("\u{FFFD}A"));
    let two_high = parse_json(r#""\uD800\uD800""#).expect("two high surrogates");
    assert_eq!(two_high.as_str(), Some("\u{FFFD}\u{FFFD}"));
    let lone_low = parse_json(r#""\uDC00""#).expect("lone low surrogate");
    assert_eq!(lone_low.as_str(), Some("\u{FFFD}"));
    let pair = parse_json(r#""\uD83D\uDE00""#).expect("valid surrogate pair");
    assert_eq!(pair.as_str(), Some("\u{1F600}"));
}
"##;
        std::fs::write(&src_path, harness).expect("write test harness");

        let mut compile = std::process::Command::new("rustc");
        compile
            .args(["--edition=2021", "-A", "warnings"])
            .arg(&src_path)
            .arg("-o")
            .arg(&bin_path);
        let compile_out =
            rusty_grid_core::process_spawn::output_std(&mut compile).expect("run rustc");
        assert!(
            compile_out.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&compile_out.stderr)
        );

        let mut run = std::process::Command::new(&bin_path);
        let run_out =
            rusty_grid_core::process_spawn::output_std(&mut run).expect("run helper test");
        assert!(
            run_out.status.success(),
            "JParser surrogate test failed: {}",
            String::from_utf8_lossy(&run_out.stderr)
        );
    }

    #[test]
    fn validate_cargo_manifest_rejects_empty_or_nul_test_names() {
        use rusty_grid_core::blob::BlobId;

        let manifest = CargoBuildOnceManifest {
            binaries: vec![CargoTestBinaryEntry {
                rel_path: ".oxideswarm-bo/bins/demo".into(),
                target_name: "demo".into(),
                package_name: "demo".into(),
                manifest_dir: ".".into(),
                tests: vec!["ok::test".into(), "bad\0name".into()],
            }],
        };
        let raw = serde_json::to_vec(&manifest).unwrap();
        let outputs = vec![
            BlobFile {
                path: ".oxideswarm-bo/runner".into(),
                id: BlobId::of(b"r"),
                size: 1,
                executable: true,
            },
            BlobFile {
                path: ".oxideswarm-bo/bins/demo".into(),
                id: BlobId::of(b"b"),
                size: 1,
                executable: true,
            },
        ];
        let err = validate_cargo_manifest_and_blobs(
            &raw,
            &outputs,
            ".oxideswarm-bo",
            ".oxideswarm-bo/runner",
        )
        .expect_err("NUL in test name must be rejected");
        assert!(err.contains("test name"), "got: {err}");
    }

    #[test]
    fn build_cargo_shard_plan_handles_zero_or_out_of_range_shard_without_panic() {
        let manifest = CargoBuildOnceManifest {
            binaries: vec![CargoTestBinaryEntry {
                rel_path: ".oxideswarm-bo/bins/demo".into(),
                target_name: "demo".into(),
                package_name: "demo".into(),
                manifest_dir: ".".into(),
                tests: vec!["t1".into()],
            }],
        };
        let empty = build_cargo_shard_plan(&manifest, 1, 0, None, &[]);
        assert!(empty.entries.is_empty());
        let oob = build_cargo_shard_plan(&manifest, 3, 2, None, &[]);
        assert!(oob.entries.is_empty());
    }

    #[test]
    fn shared_etxtbsy_retry_helper_sync_and_embedded_parity_test120() {
        use std::time::Duration;

        // Embedded standalone helper reuses the single crates/cli/src/etxtbsy_retry.rs source.
        assert!(CARGO_BUILD_ONCE_HELPER_RS.contains("fn run_output_retry_etxtbsy"));
        assert!(CARGO_BUILD_ONCE_HELPER_RS.contains("const ETXTBSY_MAX_RETRIES: u32 = 5;"));

        let mut attempts = 0u32;
        let mut sleeps = Vec::new();
        let val = crate::etxtbsy_retry::retry_etxtbsy_with_sleep(
            || {
                attempts += 1;
                if attempts <= 3 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ExecutableFileBusy,
                        "busy",
                    ))
                } else {
                    Ok(42u32)
                }
            },
            |d| sleeps.push(d),
        )
        .expect("transient ETXTBSY must succeed on retry");
        assert_eq!(val, 42);
        assert_eq!(attempts, 4);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(40),
            ]
        );

        let mut non_busy_attempts = 0u32;
        let mut non_busy_sleeps = Vec::new();
        let err = crate::etxtbsy_retry::retry_etxtbsy_with_sleep(
            || -> std::io::Result<()> {
                non_busy_attempts += 1;
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
            },
            |d| non_busy_sleeps.push(d),
        )
        .expect_err("NotFound must not retry");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(non_busy_attempts, 1);
        assert!(non_busy_sleeps.is_empty());

        let mut exhaust_attempts = 0u32;
        let mut exhaust_sleeps = Vec::new();
        let err = crate::etxtbsy_retry::retry_etxtbsy_with_sleep(
            || -> std::io::Result<()> {
                exhaust_attempts += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::ExecutableFileBusy,
                    "still busy",
                ))
            },
            |d| exhaust_sleeps.push(d),
        )
        .expect_err("persistent ETXTBSY must fail after max retries");
        assert_eq!(err.kind(), std::io::ErrorKind::ExecutableFileBusy);
        assert_eq!(
            exhaust_attempts,
            crate::etxtbsy_retry::ETXTBSY_MAX_RETRIES + 1
        );
        assert_eq!(
            exhaust_sleeps,
            vec![
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(40),
                Duration::from_millis(80),
                Duration::from_millis(160),
            ]
        );

        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "echo etxtbsy-ok"]);
            c
        } else {
            let mut c = std::process::Command::new("/bin/echo");
            c.arg("etxtbsy-ok");
            c
        };
        let out = crate::etxtbsy_retry::run_output_retry_etxtbsy(&mut cmd)
            .expect("run_output_retry_etxtbsy must succeed on real command");
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("etxtbsy-ok"));
    }
}
