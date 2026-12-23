
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

const MAX_TESTS_PER_BATCH: usize = 128;
/// Deepest JSON nesting read: the parser recurses, and Cargo's messages are far shallower.
const MAX_JSON_DEPTH: usize = 128;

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
    depth: usize,
}

impl<'a> JParser<'a> {
    fn new(s: &'a str) -> Self { Self { bytes: s.as_bytes(), pos: 0, depth: 0 } }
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
            Some(open @ (b'{' | b'[')) => {
                if self.depth == MAX_JSON_DEPTH {
                    return Err(format!("json nested deeper than {MAX_JSON_DEPTH}"));
                }
                self.depth += 1;
                let value = if open == b'{' { self.parse_obj() } else { self.parse_arr() };
                self.depth -= 1;
                value
            }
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
