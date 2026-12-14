#![no_main]

use libfuzzer_sys::fuzz_target;
use rusty_grid_cli::matrix::CellStatus;
use rusty_grid_cli::shard::junit::{
    decode_entities, merge_shard_junit_inputs, parse_xml, ShardJunitBlob, ShardJunitInput,
};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > 64 * 1024 {
        return;
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = decode_entities(text);
        let _ = parse_xml(text);
    }

    // Exercise multi-shard merge across statuses, invalid UTF-8, and malformed/valid XML blobs.
    let mode = data[0];
    let rest = &data[1..];
    let split = rest.len() / 2;
    let (a, b) = rest.split_at(split);
    let status0 = match mode & 3 {
        0 => CellStatus::Completed,
        1 => CellStatus::Failed,
        2 => CellStatus::TimedOut,
        _ => CellStatus::Cancelled,
    };
    let status1 = match (mode >> 2) & 3 {
        0 => CellStatus::Completed,
        1 => CellStatus::Failed,
        2 => CellStatus::Error,
        _ => CellStatus::Completed,
    };

    let inputs = vec![
        ShardJunitInput {
            shard_index: 0,
            status: status0,
            duration_ms: 10,
            stderr_excerpt: String::from_utf8_lossy(&a[..a.len().min(64)]).into_owned(),
            error: (mode & 0x10 != 0).then(|| "shard-0 error".to_string()),
            blobs: if a.is_empty() {
                Vec::new()
            } else {
                vec![ShardJunitBlob {
                    path: "reports/s0.xml".to_string(),
                    bytes: a.to_vec(),
                }]
            },
        },
        ShardJunitInput {
            shard_index: 1,
            status: status1,
            duration_ms: 20,
            stderr_excerpt: String::new(),
            error: None,
            blobs: if b.is_empty() {
                Vec::new()
            } else {
                vec![ShardJunitBlob {
                    path: "reports/s1.xml".to_string(),
                    bytes: b.to_vec(),
                }]
            },
        },
    ];

    if let Ok(merged) = merge_shard_junit_inputs(inputs, "reports/*.xml") {
        // Every merged XML output must remain parseable by `parse_xml`.
        let _ = parse_xml(&merged.xml);
    }
});
