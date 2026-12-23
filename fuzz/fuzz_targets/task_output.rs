#![no_main]
//! E4 target: what another machine's task printed or wrote, read by hand on this side
//! (`crates/cli/src/{verify_gate,pr_body,cargo_build_once,cli_app/logs}.rs`,
//! `crates/master/src/mapreduce.rs`, `crates/worker/src/gen3d/runner.rs`).
//!
//! Input: the first byte picks the mode (modulo 5).
//! - 0: compiler JSON, libtest and nextest output of a verify cell, and the report cut to 4 KiB;
//! - 1: verify records (`oxideswarm pr-body` / `done`) and the Markdown table rendered from them;
//! - 2: the manifest of a native Cargo build-once builder and the shard plans made from it;
//! - 3: the standalone build-once helper's JSON and libtest readers (the helper's own source,
//!   compiled into this target), with `serde_json` as the reference for the JSON reader;
//! - 4: progress and engine markers, mapper output, the live-output UTF-8 decoder and the header
//!   of a `.glb` asset a task returned.

use libfuzzer_sys::fuzz_target;
use rusty_grid_cli::cargo_build_once::{build_cargo_shard_plan, validate_cargo_manifest_and_blobs};
use rusty_grid_cli::cli_app::{fuzzing::decode_output, validate_glb_header};
use rusty_grid_cli::pr_body::{
    escape_md_cell, parse_verify_record, parse_verify_records, render_verify_table,
};
use rusty_grid_cli::verify_gate::{
    extract_failures, failure_fingerprint, fit_report_to_budget, parse_cargo_json_failures,
    parse_libtest_failures, parse_nextest_failures, VerifyGateReport, MAX_FAILURES_PER_CELL,
    MAX_FAILURE_MESSAGE_LINES,
};
use rusty_grid_core::blob::{validate_blob_path, BlobFile, BlobId};
use rusty_grid_master::mapreduce::fuzzing::map_output;
use rusty_grid_worker::gen3d::runner::{parse_engine_marker, parse_progress_marker};
use serde_json::{json, Value};

#[allow(dead_code)]
#[path = "../../crates/cli/src/etxtbsy_retry.rs"]
mod etxtbsy_retry;

/// The source that `shard --build-once` sends to a worker and compiles there with `rustc`.
#[allow(dead_code, unused_imports, clippy::all)]
mod helper {
    use super::etxtbsy_retry::*;
    include!("../../crates/cli/src/cargo_build_once_helper.rs");

    /// Runs the helper's readers and writers over `text` and asserts what they promise.
    pub fn check(text: &str) {
        let reference = serde_json::from_str::<serde_json::Value>(text);
        match parse_json(text) {
            Ok(value) => {
                if let Ok(reference) = &reference {
                    assert_same(&value, reference);
                }
            }
            Err(e) => assert!(reference.is_err(), "helper refused valid JSON: {e}"),
        }

        let quoted: String = serde_json::from_str(&json_str(text)).expect("json_str is JSON");
        assert_eq!(quoted, text);
        let xml = xml_escape(text);
        assert!(
            !xml.contains(['<', '>', '"', '\'']),
            "unescaped XML: {xml:?}"
        );
        let name = sanitize_name(text);
        assert!(!name.is_empty());
        assert!(name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));

        let (assigned, stdout) = text.split_once('\x1e').unwrap_or((text, text));
        let assigned: Vec<String> = assigned.lines().map(str::to_string).collect();
        for name in parse_libtest_outcomes(stdout, &assigned).keys() {
            assert!(assigned.contains(name), "outcome for an unassigned test");
        }
    }

    fn assert_same(value: &JVal, reference: &serde_json::Value) {
        use serde_json::Value;
        match (value, reference) {
            (JVal::Null, Value::Null) => {}
            (JVal::Bool(a), Value::Bool(b)) => assert_eq!(a, b),
            (JVal::Num(a), Value::Number(b)) => {
                if let Some(b) = b.as_u64() {
                    assert_eq!(a.parse::<u64>().ok(), Some(b));
                }
            }
            (JVal::Str(a), Value::String(b)) => assert_eq!(a, b),
            (JVal::Arr(a), Value::Array(b)) => {
                assert_eq!(a.len(), b.len());
                a.iter().zip(b).for_each(|(a, b)| assert_same(a, b));
            }
            (JVal::Obj(a), Value::Object(b)) => {
                assert_eq!(a.len(), b.len());
                for (key, b) in b {
                    assert_same(a.get(key).expect("same keys"), b);
                }
            }
            other => panic!("helper and serde_json differ: {other:?}"),
        }
    }
}

fn check_verify_output(text: &str) {
    for failure in parse_cargo_json_failures(text)
        .into_iter()
        .chain(parse_libtest_failures(text))
    {
        assert!(failure.message.lines().count() <= MAX_FAILURE_MESSAGE_LINES);
        assert_eq!(failure_fingerprint(&failure).len(), 64);
    }
    let _ = parse_nextest_failures(text);

    let (stdout, stderr) = text.split_once('\x1e').unwrap_or((text, ""));
    assert!(extract_failures(0, stdout, stderr, None).0.is_empty());
    let (failures, _) = extract_failures(101, stdout, stderr, None);
    assert!((1..=MAX_FAILURES_PER_CELL).contains(&failures.len()));

    let mut report: VerifyGateReport = serde_json::from_value(json!({
        "task": "T", "commit": "0123456789ab", "ok": false, "untrusted_data": true,
        "omitted": 0, "plan_source": "base",
        "cells": [{"profile": "p", "exit": 101, "secs": 1.0}, {"profile": "q", "exit": 0, "secs": 1.0}],
    }))
    .expect("report");
    report.cells[0].failures = failures;
    let json = fit_report_to_budget(&mut report, 4096);
    assert!(json.len() <= 4096, "report over budget: {}", json.len());
    serde_json::from_str::<VerifyGateReport>(&json).expect("report parses back");
}

/// Pipes that end a GFM table cell: those after an even number of backslashes.
fn cell_delimiters(row: &str) -> usize {
    let mut backslashes = 0usize;
    let mut delimiters = 0usize;
    for c in row.chars() {
        if c == '|' && backslashes.is_multiple_of(2) {
            delimiters += 1;
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
    }
    delimiters
}

fn check_records(text: &str) {
    let cell = escape_md_cell(text);
    assert!(!cell.contains(['\n', '\r']));
    assert_eq!(cell_delimiters(&cell), 0, "a cell opens a column: {cell:?}");

    let single = parse_verify_record(text);
    let Ok(records) = parse_verify_records(text) else {
        assert!(single.is_err() || text.trim() != text);
        return;
    };
    if single.is_ok() {
        assert_eq!(records.len(), 1);
    }
    let table = render_verify_table(&records, None);
    let cells: usize = records.iter().map(|r| r.cells.len()).sum();
    if cells > 0 {
        assert_eq!(table.lines().count(), cells + 2, "{table}");
        for row in table.lines() {
            assert_eq!(cell_delimiters(row), 9, "{row}");
        }
    }
}

fn check_manifest(raw: &[u8]) {
    let blob = |path: &str| BlobFile {
        path: path.to_string(),
        id: BlobId::of(path.as_bytes()),
        size: 1,
        executable: true,
    };
    // The builder returns what its manifest names, so that the checks past the lookup run.
    let named: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    let mut outputs = vec![blob("out/runner")];
    for entry in named["binaries"].as_array().into_iter().flatten().take(64) {
        if let Some(path) = entry["rel_path"].as_str() {
            outputs.push(blob(path));
        }
    }
    let Ok((manifest, _, blobs, total)) =
        validate_cargo_manifest_and_blobs(raw, &outputs, "out", "out/runner")
    else {
        return;
    };
    assert_eq!(blobs.len(), manifest.binaries.len());
    assert_eq!(
        total,
        manifest
            .binaries
            .iter()
            .map(|b| b.tests.len())
            .sum::<usize>()
    );
    let mut expected = Vec::new();
    for bin in &manifest.binaries {
        assert!(bin.rel_path.starts_with("out/bins/"));
        validate_blob_path(&bin.rel_path).expect("accepted path");
        let mut tests = bin.tests.clone();
        tests.sort();
        tests.dedup();
        expected.extend(tests.into_iter().map(|t| (bin.rel_path.clone(), t)));
    }
    for shards in [1usize, 3] {
        let mut planned = Vec::new();
        for index in 1..=shards {
            for entry in build_cargo_shard_plan(&manifest, index, shards, None, &[]).entries {
                let path = entry.rel_path;
                planned.extend(entry.tests.into_iter().map(|t| (path.clone(), t)));
            }
        }
        planned.sort();
        expected.sort();
        assert_eq!(planned, expected, "every test runs in exactly one shard");
    }
}

fn check_lines(raw: &[u8]) {
    let text = String::from_utf8_lossy(raw);
    for line in text.lines() {
        if let Some((fraction, _)) = parse_progress_marker(line) {
            assert!((0.0..=1.0).contains(&fraction), "progress {fraction}");
        }
        if let Some(label) = parse_engine_marker(line) {
            assert!(!label.is_empty() && label.trim() == label);
        }
    }
    let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
    assert_eq!(map_output(raw).len(), lines, "one pair for each line");

    let chunk = raw.first().map_or(1, |b| usize::from(*b % 7) + 1);
    assert_eq!(decode_output(raw, chunk), text, "chunks of {chunk}");

    if validate_glb_header(raw).is_ok() {
        assert!(raw.starts_with(b"glTF"));
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    if rest.len() > 64 * 1024 {
        return;
    }
    let text = String::from_utf8_lossy(rest);
    match mode % 5 {
        0 => check_verify_output(&text),
        1 => check_records(&text),
        2 => check_manifest(rest),
        3 => helper::check(&text),
        _ => check_lines(rest),
    }
});
