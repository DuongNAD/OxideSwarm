//! Zero-dependency pure-`std` JUnit XML parser, merger, and symlink-safe atomic writer.

use std::fmt::Write as _;
use std::path::Path;

use crate::matrix::CellStatus;

/// Maximum JUnit XML input size per blob (64 MiB).
pub const MAX_JUNIT_XML_BYTES: usize = 64 * 1024 * 1024;
/// Maximum cumulative JUnit XML bytes downloaded across all shards in a single run (128 MiB).
pub const MAX_TOTAL_JUNIT_XML_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum XML element nesting depth.
const MAX_XML_DEPTH: usize = 256;

/// Returns true if `meta` is a symbolic link or (on Windows) any NTFS reparse point
/// such as a directory junction or mount point.
pub fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
    rusty_grid_core::fs_safety::is_link_or_reparse(meta)
}

/// Checks whether downloading a JUnit XML blob of `output_size` bytes stays within both
/// the per-blob limit ([`MAX_JUNIT_XML_BYTES`]) and the cumulative per-run limit
/// ([`MAX_TOTAL_JUNIT_XML_BYTES`]). Updates `cumulative_bytes` only on success.
pub fn check_junit_blob_budget(output_size: u64, cumulative_bytes: &mut u64) -> Result<(), String> {
    if output_size > MAX_JUNIT_XML_BYTES as u64 {
        return Err(format!(
            "JUnit XML blob size {output_size} bytes exceeds maximum allowed {MAX_JUNIT_XML_BYTES} bytes"
        ));
    }
    let next = cumulative_bytes
        .checked_add(output_size)
        .ok_or_else(|| "cumulative JUnit XML download size overflow".to_string())?;
    if next > MAX_TOTAL_JUNIT_XML_BYTES {
        return Err(format!(
            "cumulative JUnit XML download size {next} bytes exceeds maximum allowed {MAX_TOTAL_JUNIT_XML_BYTES} bytes"
        ));
    }
    *cumulative_bytes = next;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XmlNode {
    Element(XmlElement),
    Text(String),
    CData(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlElement {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<XmlNode>,
}

impl XmlElement {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            attrs: Vec::new(),
            children: Vec::new(),
        }
    }

    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn set_attr(&mut self, key: impl Into<String>, val: impl Into<String>) {
        let key = key.into();
        let val = val.into();
        if let Some((_, existing)) = self.attrs.iter_mut().find(|(k, _)| *k == key) {
            *existing = val;
        } else {
            self.attrs.push((key, val));
        }
    }

    pub fn child_elements(&self) -> impl Iterator<Item = &XmlElement> {
        self.children.iter().filter_map(|n| match n {
            XmlNode::Element(el) => Some(el),
            _ => None,
        })
    }
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        let trimmed = src.strip_prefix('\u{FEFF}').unwrap_or(src);
        Self {
            src: trimmed,
            pos: 0,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_ascii_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn starts_with(&self, pat: &str) -> bool {
        self.rest().starts_with(pat)
    }

    fn advance(&mut self, n: usize) {
        self.pos += n;
    }

    fn expect_char(&mut self, expected: char) -> Result<(), String> {
        match self.rest().chars().next() {
            Some(ch) if ch == expected => {
                self.pos += ch.len_utf8();
                Ok(())
            }
            Some(ch) => Err(format!(
                "expected '{expected}' at byte {}, found '{ch}'",
                self.pos
            )),
            None => Err(format!(
                "unexpected end of XML while expecting '{expected}'"
            )),
        }
    }

    fn skip_misc(&mut self) -> Result<(), String> {
        loop {
            self.skip_ws();
            if self.starts_with("<?") {
                self.advance(2);
                let Some(end) = self.rest().find("?>") else {
                    return Err("unclosed XML processing instruction '<?...?>'".to_string());
                };
                self.advance(end + 2);
            } else if self.starts_with("<!--") {
                self.advance(4);
                let Some(end) = self.rest().find("-->") else {
                    return Err("unclosed XML comment '<!--...-->'".to_string());
                };
                self.advance(end + 3);
            } else if self.starts_with("<!DOCTYPE") {
                self.skip_doctype()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_doctype(&mut self) -> Result<(), String> {
        self.advance("<!DOCTYPE".len());
        let mut bracket_depth = 0usize;
        let mut in_quote: Option<char> = None;
        while let Some(ch) = self.rest().chars().next() {
            self.pos += ch.len_utf8();
            if let Some(q) = in_quote {
                if ch == q {
                    in_quote = None;
                }
                continue;
            }
            match ch {
                '"' | '\'' => in_quote = Some(ch),
                '[' => bracket_depth += 1,
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                '>' if bracket_depth == 0 => return Ok(()),
                _ => {}
            }
        }
        Err("unclosed <!DOCTYPE declaration".to_string())
    }

    fn parse_name(&mut self) -> Result<String, String> {
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_ascii_alphanumeric()
                || matches!(ch, '_' | '-' | ':' | '.')
                || (!ch.is_ascii() && !ch.is_whitespace())
            {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(format!("expected XML name at byte {}", self.pos));
        }
        Ok(self.src[start..self.pos].to_string())
    }

    fn parse_attr_value(&mut self) -> Result<String, String> {
        let quote = match self.rest().chars().next() {
            Some(q @ ('"' | '\'')) => {
                self.pos += 1;
                q
            }
            _ => {
                return Err(format!(
                    "expected quote starting XML attribute value at byte {}",
                    self.pos
                ))
            }
        };
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch == quote {
                let raw = &self.src[start..self.pos];
                self.pos += 1;
                return decode_entities(raw);
            }
            if ch == '<' {
                return Err(format!(
                    "unescaped '<' inside XML attribute value at byte {}",
                    self.pos
                ));
            }
            self.pos += ch.len_utf8();
        }
        Err("unclosed XML attribute value".to_string())
    }

    fn parse_element(&mut self, depth: usize) -> Result<XmlElement, String> {
        if depth > MAX_XML_DEPTH {
            return Err(format!("XML nesting exceeds maximum depth {MAX_XML_DEPTH}"));
        }
        self.expect_char('<')?;
        let name = self.parse_name()?;
        let mut el = XmlElement::new(name.clone());

        loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.advance(2);
                return Ok(el);
            }
            if self.starts_with(">") {
                self.advance(1);
                break;
            }
            let attr_name = self.parse_name()?;
            self.skip_ws();
            self.expect_char('=')?;
            self.skip_ws();
            let attr_val = self.parse_attr_value()?;
            if el.attrs.iter().any(|(k, _)| k == &attr_name) {
                return Err(format!(
                    "duplicate XML attribute '{attr_name}' on '<{name}>'"
                ));
            }
            el.attrs.push((attr_name, attr_val));
        }

        loop {
            if self.is_eof() {
                return Err(format!("unclosed XML element '<{name}>'"));
            }
            if self.starts_with("</") {
                self.advance(2);
                let close_name = self.parse_name()?;
                if close_name != name {
                    return Err(format!(
                        "mismatched closing tag '</{close_name}>' for '<{name}>'"
                    ));
                }
                self.skip_ws();
                self.expect_char('>')?;
                return Ok(el);
            } else if self.starts_with("<![CDATA[") {
                self.advance("<![CDATA[".len());
                let Some(end) = self.rest().find("]]>") else {
                    return Err("unclosed <![CDATA[...]]> section".to_string());
                };
                let body = self.rest()[..end].to_string();
                self.advance(end + 3);
                el.children.push(XmlNode::CData(body));
            } else if self.starts_with("<!--") {
                self.advance(4);
                let Some(end) = self.rest().find("-->") else {
                    return Err("unclosed XML comment '<!--...-->'".to_string());
                };
                self.advance(end + 3);
            } else if self.starts_with("<?") {
                self.advance(2);
                let Some(end) = self.rest().find("?>") else {
                    return Err("unclosed XML processing instruction '<?...?>'".to_string());
                };
                self.advance(end + 2);
            } else if self.starts_with("<") {
                let child = self.parse_element(depth + 1)?;
                el.children.push(XmlNode::Element(child));
            } else {
                let start = self.pos;
                while let Some(ch) = self.rest().chars().next() {
                    if ch == '<' {
                        break;
                    }
                    self.pos += ch.len_utf8();
                }
                let text = decode_entities(&self.src[start..self.pos])?;
                el.children.push(XmlNode::Text(text));
            }
        }
    }
}

/// Decodes standard XML entities (`&lt;`, `&gt;`, `&amp;`, `&quot;`, `&apos;`, `&#...;`,
/// `&#x...;`). Unknown named entities are preserved or rejected cleanly.
pub fn decode_entities(raw: &str) -> Result<String, String> {
    if !raw.contains('&') {
        return Ok(raw.to_string());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let Some(semi) = after_amp.find(';') else {
            return Err("unterminated XML entity reference '&...'".to_string());
        };
        let entity = &after_amp[..semi];
        match entity {
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "amp" => out.push('&'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                let hex = &entity[2..];
                let code = u32::from_str_radix(hex, 16)
                    .map_err(|_| format!("invalid hex XML entity '&#x{hex};'"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| format!("invalid Unicode scalar in XML entity '&{entity};'"))?;
                out.push(ch);
            }
            _ if entity.starts_with('#') => {
                let dec = &entity[1..];
                let code = dec
                    .parse::<u32>()
                    .map_err(|_| format!("invalid decimal XML entity '&#{dec};'"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| format!("invalid Unicode scalar in XML entity '&{entity};'"))?;
                out.push(ch);
            }
            _ => {
                return Err(format!("unknown XML entity '&{entity};'"));
            }
        }
        rest = &after_amp[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn sanitize_xml_text(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            let code = c as u32;
            code == 0x09 || code == 0x0A || code == 0x0D || code >= 0x20
        })
        .collect()
}

fn escape_xml_text(s: &str) -> String {
    let clean = sanitize_xml_text(s);
    let mut out = String::with_capacity(clean.len());
    for ch in clean.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_xml_attr(s: &str) -> String {
    let clean = sanitize_xml_text(s);
    let mut out = String::with_capacity(clean.len());
    for ch in clean.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn serialize_element(el: &XmlElement, indent: usize, out: &mut String) {
    for _ in 0..indent {
        out.push_str("  ");
    }
    out.push('<');
    out.push_str(&el.name);
    for (k, v) in &el.attrs {
        let _ = write!(out, " {k}=\"{}\"", escape_xml_attr(v));
    }
    if el.children.is_empty() {
        out.push_str("/>\n");
        return;
    }
    out.push('>');

    let has_element_child = el.children.iter().any(|c| matches!(c, XmlNode::Element(_)));
    if has_element_child {
        out.push('\n');
        for child in &el.children {
            match child {
                XmlNode::Element(sub) => serialize_element(sub, indent + 1, out),
                XmlNode::Text(txt) => {
                    let trimmed = txt.trim();
                    if !trimmed.is_empty() {
                        for _ in 0..(indent + 1) {
                            out.push_str("  ");
                        }
                        out.push_str(&escape_xml_text(trimmed));
                        out.push('\n');
                    }
                }
                XmlNode::CData(raw) => {
                    for _ in 0..(indent + 1) {
                        out.push_str("  ");
                    }
                    let clean = sanitize_xml_text(raw).replace("]]>", "]]]]><![CDATA[>");
                    let _ = writeln!(out, "<![CDATA[{clean}]]>");
                }
            }
        }
        for _ in 0..indent {
            out.push_str("  ");
        }
    } else {
        for child in &el.children {
            match child {
                XmlNode::Text(txt) => out.push_str(&escape_xml_text(txt)),
                XmlNode::CData(raw) => {
                    let clean = sanitize_xml_text(raw).replace("]]>", "]]]]><![CDATA[>");
                    let _ = write!(out, "<![CDATA[{clean}]]>");
                }
                XmlNode::Element(_) => unreachable!(),
            }
        }
    }
    let _ = writeln!(out, "</{}>", el.name);
}

/// Serializes an [`XmlElement`] tree into `out`.
pub fn serialize_root(root: &XmlElement, out: &mut String) {
    serialize_element(root, 0, out);
}

/// Parses a single root XML document.
pub fn parse_xml(input: &str) -> Result<XmlElement, String> {
    if input.len() > MAX_JUNIT_XML_BYTES {
        return Err(format!(
            "JUnit XML exceeds maximum allowed size of {MAX_JUNIT_XML_BYTES} bytes"
        ));
    }
    let mut parser = Parser::new(input);
    parser.skip_misc()?;
    if parser.is_eof() {
        return Err("empty XML document".to_string());
    }
    let root = parser.parse_element(0)?;
    parser.skip_misc()?;
    if !parser.is_eof() {
        return Err(format!(
            "unexpected trailing content after root XML element '</{}>'",
            root.name
        ));
    }
    Ok(root)
}

/// Extracts `<testsuite>` elements from a parsed JUnit XML root (`<testsuites>` or `<testsuite>`).
pub fn extract_suites(root: &XmlElement) -> Result<Vec<XmlElement>, String> {
    fn collect_from_testsuites(
        el: &XmlElement,
        suites: &mut Vec<XmlElement>,
        stray_cases: &mut Vec<XmlNode>,
    ) {
        for child in el.child_elements() {
            match child.name.as_str() {
                "testsuite" => suites.push(child.clone()),
                "testcase" => stray_cases.push(XmlNode::Element(child.clone())),
                "testsuites" => collect_from_testsuites(child, suites, stray_cases),
                _ => {}
            }
        }
    }

    match root.name.as_str() {
        "testsuite" => Ok(vec![root.clone()]),
        "testsuites" => {
            let mut suites = Vec::new();
            let mut stray_cases = Vec::new();
            collect_from_testsuites(root, &mut suites, &mut stray_cases);
            if !stray_cases.is_empty() {
                let mut wrapper = XmlElement::new("testsuite");
                wrapper.set_attr("name", "default");
                wrapper.children = stray_cases;
                suites.push(wrapper);
            }
            Ok(suites)
        }
        other => Err(format!(
            "unexpected JUnit root element '<{other}>' (expected <testsuites> or <testsuite>)"
        )),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct SuiteCounts {
    tests: u64,
    failures: u64,
    errors: u64,
    skipped: u64,
    time_secs: f64,
}

fn compute_suite_counts(suite: &XmlElement) -> SuiteCounts {
    let mut child_tests = 0u64;
    let mut child_failures = 0u64;
    let mut child_errors = 0u64;
    let mut child_skipped = 0u64;
    let mut child_time = 0.0f64;

    for child in suite.child_elements() {
        if child.name == "testcase" {
            child_tests = child_tests.saturating_add(1);
            if let Some(t) = child
                .attr("time")
                .and_then(|s| s.trim().parse::<f64>().ok())
            {
                if t.is_finite() && t >= 0.0 {
                    child_time += t;
                }
            }
            for tc_child in child.child_elements() {
                match tc_child.name.as_str() {
                    "failure" => child_failures = child_failures.saturating_add(1),
                    "error" => child_errors = child_errors.saturating_add(1),
                    "skipped" => child_skipped = child_skipped.saturating_add(1),
                    _ => {}
                }
            }
        } else if child.name == "testsuite" {
            let sub = compute_suite_counts(child);
            child_tests = child_tests.saturating_add(sub.tests);
            child_failures = child_failures.saturating_add(sub.failures);
            child_errors = child_errors.saturating_add(sub.errors);
            child_skipped = child_skipped.saturating_add(sub.skipped);
            child_time += sub.time_secs;
        }
    }

    let tests = suite
        .attr("tests")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(child_tests);
    let failures = suite
        .attr("failures")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(child_failures);
    let errors = suite
        .attr("errors")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(child_errors);
    let skipped = suite
        .attr("skipped")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(child_skipped);
    let time_secs = suite
        .attr("time")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|t| t.is_finite() && *t >= 0.0)
        .unwrap_or(child_time);

    SuiteCounts {
        tests,
        failures,
        errors,
        skipped,
        time_secs,
    }
}

fn synthesize_shard_error_suite(
    shard_index: usize,
    case_name: &str,
    message: &str,
    body: &str,
    duration_ms: u64,
) -> XmlElement {
    let time_str = format!("{:.6}", duration_ms as f64 / 1000.0);
    let mut err_el = XmlElement::new("error");
    err_el.set_attr("message", message);
    err_el.set_attr("type", "ShardFailure");
    if !body.trim().is_empty() {
        err_el.children.push(XmlNode::Text(body.trim().to_string()));
    }

    let mut tc = XmlElement::new("testcase");
    tc.set_attr("name", case_name);
    tc.set_attr("classname", format!("oxideswarm.shard.{shard_index}"));
    tc.set_attr("time", time_str.clone());
    tc.children.push(XmlNode::Element(err_el));

    let mut suite = XmlElement::new("testsuite");
    suite.set_attr("name", format!("oxideswarm.shard.{shard_index}"));
    suite.set_attr("tests", "1");
    suite.set_attr("failures", "0");
    suite.set_attr("errors", "1");
    suite.set_attr("skipped", "0");
    suite.set_attr("time", time_str);
    suite.children.push(XmlNode::Element(tc));
    suite
}

/// One downloaded JUnit XML blob from a shard.
#[derive(Debug, Clone)]
pub struct ShardJunitBlob {
    pub path: String,
    pub bytes: Vec<u8>,
}

/// All JUnit XML blobs and metadata collected for one shard.
#[derive(Debug, Clone)]
pub struct ShardJunitInput {
    pub shard_index: usize,
    pub status: CellStatus,
    pub duration_ms: u64,
    pub stderr_excerpt: String,
    pub error: Option<String>,
    pub blobs: Vec<ShardJunitBlob>,
}

/// Result of merging per-shard JUnit XML documents.
#[derive(Debug, Clone)]
pub struct MergedJunit {
    pub xml: String,
    pub tests: u64,
    pub failures: u64,
    pub errors: u64,
    pub skipped: u64,
    pub time_secs: f64,
    pub suites: usize,
    pub synthesized_shards: Vec<usize>,
    pub parse_errors: Vec<String>,
}

/// Merges JUnit XML inputs across shards in ascending shard order.
///
/// - If all shards completed (`CellStatus::Completed`) and zero JUnit XML blobs were
///   collected across all shards, returns `Err(...)`.
/// - If a failed/timed-out/errored/cancelled shard produced zero JUnit XML blobs, synthesizes
///   an error `<testsuite>` entry for that shard.
/// - If a JUnit XML blob is invalid UTF-8 or malformed XML, records the error in
///   `parse_errors` and synthesizes an error `<testsuite>` for that shard.
pub fn merge_shard_junit_inputs(
    mut inputs: Vec<ShardJunitInput>,
    junit_glob_desc: &str,
) -> Result<MergedJunit, String> {
    inputs.sort_by_key(|s| s.shard_index);

    let all_completed = inputs.iter().all(|s| s.status == CellStatus::Completed);
    let total_blobs: usize = inputs.iter().map(|s| s.blobs.len()).sum();
    if all_completed && total_blobs == 0 {
        return Err(format!(
            "all {} shard(s) completed without producing any JUnit XML files matching '{junit_glob_desc}'",
            inputs.len()
        ));
    }

    let mut collected_suites: Vec<XmlElement> = Vec::new();
    let mut synthesized_shards: Vec<usize> = Vec::new();
    let mut parse_errors: Vec<String> = Vec::new();

    for shard in &inputs {
        if shard.blobs.is_empty() {
            if shard.status != CellStatus::Completed {
                let msg = shard.error.clone().unwrap_or_else(|| {
                    format!(
                        "Shard {} {} without producing JUnit XML",
                        shard.shard_index,
                        shard.status.as_str()
                    )
                });
                collected_suites.push(synthesize_shard_error_suite(
                    shard.shard_index,
                    &format!("shard-{}", shard.shard_index),
                    &msg,
                    &shard.stderr_excerpt,
                    shard.duration_ms,
                ));
                synthesized_shards.push(shard.shard_index);
            }
            continue;
        }

        if let Some(ref err_msg) = shard.error {
            if shard.status != CellStatus::Completed {
                collected_suites.push(synthesize_shard_error_suite(
                    shard.shard_index,
                    &format!("shard-{}", shard.shard_index),
                    err_msg,
                    &shard.stderr_excerpt,
                    shard.duration_ms,
                ));
                synthesized_shards.push(shard.shard_index);
            }
        }

        for blob in &shard.blobs {
            let text = match std::str::from_utf8(&blob.bytes) {
                Ok(t) => t,
                Err(e) => {
                    let msg = format!(
                        "shard {} JUnit file '{}' is not valid UTF-8: {e}",
                        shard.shard_index, blob.path
                    );
                    parse_errors.push(msg.clone());
                    collected_suites.push(synthesize_shard_error_suite(
                        shard.shard_index,
                        "junit-parse",
                        &msg,
                        "",
                        shard.duration_ms,
                    ));
                    synthesized_shards.push(shard.shard_index);
                    continue;
                }
            };
            let parsed = parse_xml(text).and_then(|root| extract_suites(&root));
            match parsed {
                Ok(suites) => {
                    collected_suites.extend(suites);
                }
                Err(e) => {
                    let msg = format!(
                        "shard {} malformed JUnit XML '{}': {e}",
                        shard.shard_index, blob.path
                    );
                    parse_errors.push(msg.clone());
                    collected_suites.push(synthesize_shard_error_suite(
                        shard.shard_index,
                        "junit-parse",
                        &msg,
                        "",
                        shard.duration_ms,
                    ));
                    synthesized_shards.push(shard.shard_index);
                }
            }
        }
    }

    let mut totals = SuiteCounts::default();
    for suite in &collected_suites {
        let c = compute_suite_counts(suite);
        totals.tests = totals.tests.saturating_add(c.tests);
        totals.failures = totals.failures.saturating_add(c.failures);
        totals.errors = totals.errors.saturating_add(c.errors);
        totals.skipped = totals.skipped.saturating_add(c.skipped);
        totals.time_secs += c.time_secs;
    }

    let mut root = XmlElement::new("testsuites");
    root.set_attr("name", "oxideswarm-shard");
    root.set_attr("tests", totals.tests.to_string());
    root.set_attr("failures", totals.failures.to_string());
    root.set_attr("errors", totals.errors.to_string());
    root.set_attr("skipped", totals.skipped.to_string());
    root.set_attr("time", format!("{:.6}", totals.time_secs));
    let suite_count = collected_suites.len();
    root.children = collected_suites.into_iter().map(XmlNode::Element).collect();

    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    serialize_element(&root, 0, &mut xml);

    synthesized_shards.sort_unstable();
    synthesized_shards.dedup();

    Ok(MergedJunit {
        xml,
        tests: totals.tests,
        failures: totals.failures,
        errors: totals.errors,
        skipped: totals.skipped,
        time_secs: totals.time_secs,
        suites: suite_count,
        synthesized_shards,
        parse_errors,
    })
}

fn has_trailing_sep_or_dot(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return true;
    }
    let is_sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    if is_sep(bytes[bytes.len() - 1]) {
        return true;
    }
    if bytes == b"." || bytes == b".." {
        return true;
    }
    if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'.' && is_sep(bytes[bytes.len() - 2]) {
        return true;
    }
    if bytes.len() >= 3
        && bytes[bytes.len() - 1] == b'.'
        && bytes[bytes.len() - 2] == b'.'
        && is_sep(bytes[bytes.len() - 3])
    {
        return true;
    }
    false
}

fn inspect_junit_target_path(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse_point(&meta) {
                return Err(format!(
                    "--junit-out '{}': path is a symbolic link or reparse point, which is refused",
                    path.display()
                ));
            }
            if meta.is_dir() {
                return Err(format!(
                    "--junit-out '{}': path exists and is a directory",
                    path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "--junit-out '{}': path exists and is not a regular file",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "--junit-out '{}': cannot inspect target path: {e}",
            path.display()
        )),
    }
}

/// Checks that `path` and its existing ancestor directories are not symbolic links, creates
/// missing parent directories safely, and atomically writes `xml` via a sibling temp file.
pub fn write_junit_atomic(path: &Path, xml: &str) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("--junit-out path cannot be empty".to_string());
    }
    if has_trailing_sep_or_dot(path) {
        return Err(format!(
            "--junit-out '{}': path has a trailing separator or invalid final component",
            path.display()
        ));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("--junit-out '{}': invalid file name", path.display()))?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let mut cur = std::path::PathBuf::new();
            for comp in parent.components() {
                cur.push(comp);
                match comp {
                    std::path::Component::Prefix(_) | std::path::Component::RootDir => continue,
                    _ => {}
                }
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        let is_macos_root_alias = cfg!(target_os = "macos")
                            && matches!(cur.to_str(), Some("/var" | "/tmp" | "/etc"));
                        if is_symlink_or_reparse_point(&meta) && !is_macos_root_alias {
                            return Err(format!(
                                "--junit-out '{}': parent '{}' is a symbolic link or reparse point, which is refused",
                                path.display(),
                                cur.display()
                            ));
                        }
                        if !(meta.is_dir() || (is_macos_root_alias && cur.is_dir())) {
                            return Err(format!(
                                "--junit-out '{}': parent '{}' exists and is not a directory",
                                path.display(),
                                cur.display()
                            ));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        match std::fs::create_dir(&cur) {
                            Ok(()) => {}
                            Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(ce) => {
                                return Err(format!(
                                    "--junit-out '{}': cannot create parent directory '{}': {ce}",
                                    path.display(),
                                    cur.display()
                                ));
                            }
                        }
                        let meta = std::fs::symlink_metadata(&cur).map_err(|me| {
                            format!(
                                "--junit-out '{}': cannot verify parent '{}': {me}",
                                path.display(),
                                cur.display()
                            )
                        })?;
                        if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
                            return Err(format!(
                                "--junit-out '{}': parent '{}' is a symbolic link, reparse point, or non-directory",
                                path.display(),
                                cur.display()
                            ));
                        }
                    }
                    Err(e) => {
                        return Err(format!(
                            "--junit-out '{}': cannot inspect parent '{}': {e}",
                            path.display(),
                            cur.display()
                        ));
                    }
                }
            }
        }
    }

    inspect_junit_target_path(path)?;

    let tmp = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let write_res = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(xml.as_bytes())?;
        f.flush()
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "--junit-out '{}': failed writing temp file: {e}",
            path.display()
        ));
    }
    if let Err(e) = inspect_junit_target_path(path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "--junit-out '{}': failed renaming temp file into place: {e}",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod e5_junit_tests {
    use super::*;

    #[test]
    fn e5_check_junit_blob_budget_enforces_per_blob_and_cumulative_caps() {
        let mut total = 0u64;
        // Single blob exceeding 64 MiB is rejected without advancing total.
        let err = check_junit_blob_budget(MAX_JUNIT_XML_BYTES as u64 + 1, &mut total).unwrap_err();
        assert!(err.contains("exceeds maximum allowed"), "{err}");
        assert_eq!(total, 0);

        // Two 64 MiB blobs fit within the 128 MiB cumulative cap.
        check_junit_blob_budget(MAX_JUNIT_XML_BYTES as u64, &mut total).unwrap();
        check_junit_blob_budget(MAX_JUNIT_XML_BYTES as u64, &mut total).unwrap();
        assert_eq!(total, MAX_TOTAL_JUNIT_XML_BYTES);

        // Even 1 more byte exceeds cumulative cap without changing total.
        let err = check_junit_blob_budget(1, &mut total).unwrap_err();
        assert!(err.contains("cumulative"), "{err}");
        assert_eq!(total, MAX_TOTAL_JUNIT_XML_BYTES);
    }

    #[cfg(windows)]
    #[test]
    fn e5_write_junit_atomic_refuses_windows_junction_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let junction = tmp.path().join("junc");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J should succeed");

        let target = junction.join("report.xml");
        let err = write_junit_atomic(&target, "<testsuites/>").unwrap_err();
        assert!(
            err.contains("symbolic link") || err.contains("reparse"),
            "junction parent must be refused, got: {err}"
        );
        assert!(!outside.join("report.xml").exists());
    }

    #[test]
    fn parse_xml_rejects_oversized_empty_unclosed_and_trailing_inputs() {
        let oversized = " ".repeat(MAX_JUNIT_XML_BYTES + 1);
        let err = parse_xml(&oversized).unwrap_err();
        assert!(err.contains("exceeds maximum allowed size"), "{err}");
        drop(oversized);

        for empty in ["", "   \n\t ", "\u{FEFF}", "\u{FEFF} \r\n "] {
            let err = parse_xml(empty).unwrap_err();
            assert!(err.contains("empty XML document"), "{empty:?} -> {err}");
        }

        let err = parse_xml("<?xml version=\"1.0\"").unwrap_err();
        assert!(err.contains("unclosed XML processing instruction"), "{err}");

        let err = parse_xml("<!-- unclosed comment").unwrap_err();
        assert!(err.contains("unclosed XML comment"), "{err}");

        let err = parse_xml("<!DOCTYPE suite [ <!ENTITY x \">\"> ").unwrap_err();
        assert!(err.contains("unclosed <!DOCTYPE"), "{err}");

        for trailing in ["<testsuite/><extra/>", "<testsuite/>trailing"] {
            let err = parse_xml(trailing).unwrap_err();
            assert!(
                err.contains("unexpected trailing content"),
                "{trailing} -> {err}"
            );
        }

        // Valid BOM + PI + comment + DOCTYPE with quoted '>' inside internal subset parses cleanly.
        let valid = "\u{FEFF}<?xml version=\"1.0\"?>\n<!-- ok --><!DOCTYPE testsuite [ <!ENTITY gt \">\"> ]><testsuite name='ok'/>";
        let root = parse_xml(valid).unwrap();
        assert_eq!(root.name, "testsuite");
        assert_eq!(root.attr("name"), Some("ok"));
    }

    #[test]
    fn parse_xml_rejects_malformed_elements_attributes_cdata_and_depth_limit() {
        let mut at_limit = String::new();
        for _ in 0..=MAX_XML_DEPTH {
            at_limit.push_str("<a>");
        }
        for _ in 0..=MAX_XML_DEPTH {
            at_limit.push_str("</a>");
        }
        assert!(parse_xml(&at_limit).is_ok());

        let over_limit = format!("<a>{at_limit}</a>");
        let err = parse_xml(&over_limit).unwrap_err();
        assert!(err.contains("maximum depth"), "{err}");

        let err = parse_xml("<testsuite></other>").unwrap_err();
        assert!(err.contains("mismatched closing tag"), "{err}");

        let err = parse_xml("<testsuite><testcase/>").unwrap_err();
        assert!(err.contains("unclosed XML element"), "{err}");

        let err = parse_xml("<testsuite><![CDATA[never closed").unwrap_err();
        assert!(err.contains("unclosed <![CDATA["), "{err}");

        let err = parse_xml("<testsuite><!-- inner unclosed").unwrap_err();
        assert!(err.contains("unclosed XML comment"), "{err}");

        let err = parse_xml("<testsuite><?pi inner unclosed").unwrap_err();
        assert!(err.contains("unclosed XML processing instruction"), "{err}");

        let err = parse_xml("<testsuite name=\"bad<val\"/>").unwrap_err();
        assert!(err.contains("unescaped '<'"), "{err}");

        let err = parse_xml("<testsuite name=unquoted/>").unwrap_err();
        assert!(err.contains("expected quote"), "{err}");

        let err = parse_xml("<testsuite name=\"unclosed").unwrap_err();
        assert!(err.contains("unclosed XML attribute value"), "{err}");

        // CDATA containing `]]>` must be split during serialization and re-parse cleanly.
        let mut root = XmlElement::new("testsuite");
        root.children
            .push(XmlNode::CData("before]]>after".to_string()));
        let mut serialized = String::new();
        serialize_root(&root, &mut serialized);
        assert!(serialized.contains("]]]]><![CDATA[>"), "{serialized}");
        let reparsed = parse_xml(&serialized).unwrap();
        let combined: String = reparsed
            .children
            .iter()
            .filter_map(|n| match n {
                XmlNode::CData(s) | XmlNode::Text(s) => Some(s.as_str()),
                XmlNode::Element(_) => None,
            })
            .collect();
        assert_eq!(combined, "before]]>after");
    }

    #[test]
    fn decode_entities_rejects_unterminated_unknown_and_invalid_numeric_refs() {
        assert_eq!(
            decode_entities("&lt;&gt;&amp;&quot;&apos;&#65;&#x42;&#X43;").unwrap(),
            "<>&\"'ABC"
        );

        let err = decode_entities("prefix &amp").unwrap_err();
        assert!(err.contains("unterminated XML entity"), "{err}");

        let err = decode_entities("&nbsp;").unwrap_err();
        assert!(err.contains("unknown XML entity"), "{err}");

        for bad_hex in ["&#x;", "&#xZZ;", "&#xFFFFFFFFF;"] {
            let err = decode_entities(bad_hex).unwrap_err();
            assert!(err.contains("invalid hex XML entity"), "{bad_hex} -> {err}");
        }

        for bad_dec in ["&#;", "&#abc;", "&#99999999999999999999;"] {
            let err = decode_entities(bad_dec).unwrap_err();
            assert!(
                err.contains("invalid decimal XML entity"),
                "{bad_dec} -> {err}"
            );
        }

        for bad_scalar in ["&#xD800;", "&#55296;", "&#x110000;", "&#1114112;"] {
            let err = decode_entities(bad_scalar).unwrap_err();
            assert!(
                err.contains("invalid Unicode scalar"),
                "{bad_scalar} -> {err}"
            );
        }
    }

    #[test]
    fn extract_suites_and_merge_handle_invalid_root_utf8_and_non_finite_time() {
        let wrong_root = parse_xml("<report/>").unwrap();
        let err = extract_suites(&wrong_root).unwrap_err();
        assert!(err.contains("unexpected JUnit root element"), "{err}");

        // Stray <testcase> directly inside <testsuites> is wrapped into a "default" testsuite.
        let stray_root =
            parse_xml("<testsuites><testcase name=\"loose\" time=\"1.25\"/></testsuites>").unwrap();
        let suites = extract_suites(&stray_root).unwrap();
        assert_eq!(suites.len(), 1);
        assert_eq!(suites[0].name, "testsuite");
        assert_eq!(suites[0].attr("name"), Some("default"));

        // Non-finite or negative suite time falls back to finite non-negative testcase times.
        let weird_time = parse_xml(
            "<testsuite name=\"s\" time=\"NaN\"><testcase name=\"a\" time=\"-5.0\"/><testcase name=\"b\" time=\"inf\"/><testcase name=\"c\" time=\"0.75\"/></testsuite>",
        )
        .unwrap();
        let counts = compute_suite_counts(&weird_time);
        assert_eq!(counts.tests, 3);
        assert!((counts.time_secs - 0.75).abs() < 1e-9);

        // Invalid UTF-8 blob synthesizes an error suite and records a parse error.
        let merged = merge_shard_junit_inputs(
            vec![ShardJunitInput {
                shard_index: 2,
                status: CellStatus::Completed,
                duration_ms: 500,
                stderr_excerpt: String::new(),
                error: None,
                blobs: vec![ShardJunitBlob {
                    path: "bad.xml".to_string(),
                    bytes: vec![0xFF, 0xFE, 0x80],
                }],
            }],
            "*.xml",
        )
        .unwrap();
        assert_eq!(merged.parse_errors.len(), 1);
        assert!(merged.parse_errors[0].contains("not valid UTF-8"));
        assert_eq!(merged.synthesized_shards, vec![2]);
        assert_eq!(merged.errors, 1);
        assert!(parse_xml(&merged.xml).is_ok());
    }

    #[test]
    fn write_junit_atomic_and_budget_overflow_reject_unsafe_inputs() {
        let mut total = u64::MAX;
        let err = check_junit_blob_budget(1, &mut total).unwrap_err();
        assert!(err.contains("overflow"), "{err}");
        assert_eq!(total, u64::MAX);

        let err = write_junit_atomic(Path::new(""), "<testsuites/>").unwrap_err();
        assert!(err.contains("cannot be empty"), "{err}");

        let tmp = tempfile::tempdir().unwrap();
        let dir_target = tmp.path().join("existing_dir");
        std::fs::create_dir(&dir_target).unwrap();
        let err = write_junit_atomic(&dir_target, "<testsuites/>").unwrap_err();
        assert!(err.contains("exists and is a directory"), "{err}");

        let file_parent = tmp.path().join("not_a_dir");
        std::fs::write(&file_parent, b"x").unwrap();
        let err = write_junit_atomic(&file_parent.join("report.xml"), "<testsuites/>").unwrap_err();
        assert!(err.contains("is not a directory"), "{err}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside = tmp.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            let outside_file = outside.join("victim.xml");
            std::fs::write(&outside_file, b"original").unwrap();

            let link_file = tmp.path().join("link.xml");
            symlink(&outside_file, &link_file).unwrap();
            let err = write_junit_atomic(&link_file, "<testsuites/>").unwrap_err();
            assert!(err.contains("symbolic link"), "{err}");
            assert_eq!(std::fs::read(&outside_file).unwrap(), b"original");

            let link_dir = tmp.path().join("link_dir");
            symlink(&outside, &link_dir).unwrap();
            let err = write_junit_atomic(&link_dir.join("new.xml"), "<testsuites/>").unwrap_err();
            assert!(err.contains("symbolic link"), "{err}");
            assert!(!outside.join("new.xml").exists());
        }
    }

    #[test]
    fn bug113_write_junit_atomic_refuses_trailing_sep_before_creating_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let missing_dir = tmp.path().join("must_not_be_created");
        let trailing_slash =
            std::path::PathBuf::from(format!("{}/", missing_dir.join("report.xml").display()));
        let err = write_junit_atomic(&trailing_slash, "<testsuites/>").unwrap_err();
        assert!(
            err.contains("trailing") || err.contains("directory") || err.contains("invalid"),
            "expected trailing-separator refusal, got: {err}"
        );
        assert!(
            !missing_dir.exists(),
            "trailing-separator --junit-out must be rejected before creating parent directories"
        );

        let trailing_dot =
            std::path::PathBuf::from(format!("{}/.", missing_dir.join("report.xml").display()));
        let _ = write_junit_atomic(&trailing_dot, "<testsuites/>").unwrap_err();
        assert!(
            !missing_dir.exists(),
            "trailing '/.' --junit-out must be rejected before creating parent directories"
        );

        #[cfg(windows)]
        {
            let trailing_bslash =
                std::path::PathBuf::from(format!("{}\\", missing_dir.join("report.xml").display()));
            let _ = write_junit_atomic(&trailing_bslash, "<testsuites/>").unwrap_err();
            assert!(
                !missing_dir.exists(),
                "trailing-backslash --junit-out must be rejected before creating parent directories"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bug113_write_junit_atomic_refuses_fifo_and_trailing_sep_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("report.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed: {status:?}");

        let err = write_junit_atomic(&fifo, "<testsuites/>").unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "FIFO target must be refused, got: {err}"
        );
        // FIFO must still exist intact (not replaced by rename).
        let meta = std::fs::symlink_metadata(&fifo).unwrap();
        assert!(!meta.is_file(), "FIFO must not have been overwritten");

        // Dangling symlink with trailing slash must also be refused cleanly.
        let dangling = tmp.path().join("dangling_link");
        std::os::unix::fs::symlink(tmp.path().join("missing_target"), &dangling).unwrap();
        let dangling_slash = std::path::PathBuf::from(format!("{}/", dangling.display()));
        let err = write_junit_atomic(&dangling_slash, "<testsuites/>").unwrap_err();
        assert!(
            err.contains("trailing") || err.contains("symbolic link"),
            "trailing-sep dangling symlink must be refused, got: {err}"
        );
        assert!(!tmp.path().join("missing_target").exists());
    }
}
