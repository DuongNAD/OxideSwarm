//! Cross-version tests of the compatibility window (design 0083 D7, design 0131 D1).
//!
//! `tests/data/wire_layout_previous.txt` is the `wire_layout.txt` of the latest release that speaks
//! `PROTOCOL_VERSION_CURRENT - 1` (`v0.5.1`, protocol 12), copied verbatim. It is the oracle:
//! the bytes a v12 peer really sent and really read, so no encoder written here can drift from
//! them. Both the previous file and the current file record the trailing four-byte stamp of
//! `ClientMessage` and `ClientResponse` as `0`.

use std::collections::BTreeMap;
use std::path::Path;

use crate::protocol::{
    deserialize_message, deserialize_message_as_v12, deserialize_message_with_version,
    serialize_message_for_peer, ClientMessage, ClientResponse, MasterMessage, WireCodec,
    WorkerMessage, PROTOCOL_VERSION_CURRENT, PROTOCOL_VERSION_MIN_COMPATIBLE, WIRE_FORMAT_BINCODE,
};
use crate::task::Task;
use crate::wire_layout_tests::{
    client_messages, client_responses, current_wire_layout, layout_differences, master_messages,
    parse_wire_layout_from, to_hex, verify_previous_layout_file, verify_window_range,
    worker_messages, PREVIOUS_WIRE_LAYOUT_FILE, RECORDED_STAMP,
};

/// The version the previous file records.
const PREVIOUS: u32 = 12;

/// Entries of the current layout that differ from the previous release's, with the reason. A
/// new entry that changes without being listed fails the test, and so does a listed one that no
/// longer differs (design 0083 D7.3).
const DIFFERS_FROM_PREVIOUS: &[(&str, &str)] = &[
    (
        "ClientMessage::SetWorkerPause",
        "added in protocol 13 (P13-D, design 0131 D4) at end of enum",
    ),
    (
        "ClientResponse::Hello",
        "canonical sample carries PROTOCOL_VERSION_MIN_COMPATIBLE (12 in protocol 13 vs 11 in protocol 12); wire layout is unchanged",
    ),
    (
        "ClientResponse::WorkerPauseResult",
        "added in protocol 13 (P13-D, design 0131 D4) at end of enum; never sent to v12 peers",
    ),
    (
        "MasterMessage::SetPause",
        "added in protocol 13 (P13-D, design 0131 D4) at end of enum; gated on REMOTE_PAUSE bit, never sent to v12 workers",
    ),
    (
        "WorkerMessage::PauseState",
        "added in protocol 13 (P13-D, design 0131 D4) at end of enum",
    ),
];

/// Message variants introduced in protocol 13 that did not exist in the frozen v12 layout.
const ADDED_IN_CURRENT: &[&str] = &[
    "ClientMessage::SetWorkerPause",
    "ClientResponse::WorkerPauseResult",
    "MasterMessage::SetPause",
    "WorkerMessage::PauseState",
];

fn previous_text() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(PREVIOUS_WIRE_LAYOUT_FILE);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn previous_layout() -> BTreeMap<String, String> {
    parse_wire_layout_from(&previous_text(), PREVIOUS_WIRE_LAYOUT_FILE)
}

/// `0x02` plus the recorded bytes: the frame a peer sent.
fn frame_of(hex: &str) -> Vec<u8> {
    let mut frame = vec![WIRE_FORMAT_BINCODE];
    frame.extend(
        (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()),
    );
    frame
}

/// The recorded hex without its trailing four-byte version stamp.
fn without_stamp(hex: &str) -> &str {
    &hex[..hex.len() - 8]
}

fn is_stamped(key: &str) -> bool {
    key.starts_with("ClientMessage::") || key.starts_with("ClientResponse::")
}

#[test]
fn previous_file_is_the_release_the_window_reaches_back_to() {
    let text = previous_text();
    verify_previous_layout_file(
        PROTOCOL_VERSION_CURRENT,
        PROTOCOL_VERSION_MIN_COMPATIBLE,
        Some(&text),
    )
    .unwrap();
    assert_eq!(PROTOCOL_VERSION_MIN_COMPATIBLE, PREVIOUS);
}

/// D7.1: every message a v11 peer sends is read by the current decoder, and what comes out is the
/// canonical sample.
#[test]
fn peer_to_master_previous_bytes_decode_to_the_canonical_samples() {
    let previous = previous_layout();
    let mut checked = 0;

    for (variant, expected) in worker_messages() {
        let key = format!("WorkerMessage::{variant}");
        if ADDED_IN_CURRENT.contains(&key.as_str()) {
            assert!(
                !previous.contains_key(&key),
                "{key} is listed in ADDED_IN_CURRENT but exists in the previous file"
            );
            continue;
        }
        let hex = previous
            .get(&key)
            .unwrap_or_else(|| panic!("{key} is not in the previous file"));
        let (decoded, codec) = deserialize_message::<WorkerMessage>(&frame_of(hex))
            .unwrap_or_else(|e| panic!("{key}: {e}"));
        assert_eq!(codec, WireCodec::Bincode);
        assert_eq!(decoded, expected, "{key}");
        checked += 1;
    }

    for (variant, expected) in client_messages() {
        let key = format!("ClientMessage::{variant}");
        if ADDED_IN_CURRENT.contains(&key.as_str()) {
            assert!(
                !previous.contains_key(&key),
                "{key} is listed in ADDED_IN_CURRENT but exists in the previous file"
            );
            continue;
        }
        let hex = previous
            .get(&key)
            .unwrap_or_else(|| panic!("{key} is not in the previous file"));
        assert!(
            hex.ends_with(&to_hex(&RECORDED_STAMP.to_le_bytes())),
            "{key}: previous release file records stamp {RECORDED_STAMP}"
        );
        // A live v11 client stamps 11 at the end of the frame instead of RECORDED_STAMP (0).
        let wire_hex = format!("{}{}", without_stamp(hex), to_hex(&PREVIOUS.to_le_bytes()));
        let (decoded, codec, stamp) =
            deserialize_message_with_version::<ClientMessage>(&frame_of(&wire_hex))
                .unwrap_or_else(|e| panic!("{key}: {e}"));
        assert_eq!(codec, WireCodec::Bincode);
        assert_eq!(stamp, Some(PREVIOUS), "{key}: the stamp of the v11 peer");
        assert_eq!(decoded, expected, "{key}");
        checked += 1;
    }
    assert!(checked > 25, "only {checked} previous entries were decoded");
}

/// D7.2: what the master sends a v11 peer is exactly what v0.4.9 recorded (with `Hello`
/// reporting the master's current `PROTOCOL_VERSION_MIN_COMPATIBLE`), byte for byte.
#[test]
fn master_to_peer_current_samples_encode_as_the_previous_bytes() {
    let previous = previous_layout();
    let mut checked = 0;

    for (variant, msg) in master_messages() {
        let key = format!("MasterMessage::{variant}");
        if ADDED_IN_CURRENT.contains(&key.as_str()) {
            assert!(
                !previous.contains_key(&key),
                "{key} is listed in ADDED_IN_CURRENT but exists in the previous file"
            );
            // Protocol-13-only master messages are gated on worker capabilities and rejected by v12.
            let frame = serialize_message_for_peer(&msg, WireCodec::Bincode, PREVIOUS).unwrap();
            assert!(
                deserialize_message_as_v12::<MasterMessage>(&frame).is_err(),
                "{key}: frozen v12 worker reader must reject protocol-13-only MasterMessage"
            );
            continue;
        }
        let recorded = previous
            .get(&key)
            .unwrap_or_else(|| panic!("{key} is not in the previous file"));
        let frame = serialize_message_for_peer(&msg, WireCodec::Bincode, PREVIOUS).unwrap();
        let mut expected = recorded.clone();
        if let MasterMessage::RegisterAck {
            accepted: true,
            protocol_version,
            ..
        } = &msg
        {
            // The sample's `protocol_version` is a marker; the ack echoes the peer's version.
            let marker = to_hex(&protocol_version.to_le_bytes());
            assert_eq!(
                expected.matches(&marker).count(),
                1,
                "{key}: version marker"
            );
            expected = expected.replace(&marker, &to_hex(&PREVIOUS.to_le_bytes()));
        }
        assert_eq!(to_hex(&frame[1..]), expected, "{key}");

        // The frozen v12 reader reads it back with the echoed peer version.
        let (read, _) = deserialize_message_as_v12::<MasterMessage>(&frame).unwrap();
        let mut want = msg.clone();
        match &mut want {
            MasterMessage::RegisterAck {
                accepted: true,
                protocol_version,
                ..
            } => *protocol_version = PREVIOUS,
            MasterMessage::AssignTask { task }
            | MasterMessage::AssignTaskWithCheckpoint { task, .. } => {
                *task = task.for_peer(PREVIOUS)
            }
            MasterMessage::RoleHandoverAck {
                task_queue_snapshot,
                ..
            } => {
                for t in task_queue_snapshot {
                    *t = t.for_peer(PREVIOUS)
                }
            }
            _ => {}
        }
        assert_eq!(read, want, "{key}: the v11 reader");
        checked += 1;
    }

    for (variant, resp) in client_responses() {
        let key = format!("ClientResponse::{variant}");
        if ADDED_IN_CURRENT.contains(&key.as_str()) {
            assert!(
                !previous.contains_key(&key),
                "{key} is listed in ADDED_IN_CURRENT but exists in the previous file"
            );
            // Protocol-13-only responses must never reach a v12 peer (downgrade to Error).
            let frame = serialize_message_for_peer(&resp, WireCodec::Bincode, PREVIOUS).unwrap();
            let (read, _) = deserialize_message_as_v12::<ClientResponse>(&frame)
                .unwrap_or_else(|e| panic!("{key}: the v12 reader: {e}"));
            assert!(
                matches!(read, ClientResponse::Error { .. }),
                "{key}: expected v12 downgrade to Error, got {read:?}"
            );
            assert_eq!(read, resp.for_peer(PREVIOUS), "{key}: the v12 reader");
            continue;
        }
        let recorded = previous
            .get(&key)
            .unwrap_or_else(|| panic!("{key} is not in the previous file"));
        assert!(
            recorded.ends_with(&to_hex(&RECORDED_STAMP.to_le_bytes())),
            "{key}: previous release file records stamp {RECORDED_STAMP}"
        );
        let frame = serialize_message_for_peer(&resp, WireCodec::Bincode, PREVIOUS).unwrap();
        let stamp_hex = if matches!(resp, ClientResponse::Error { .. }) {
            // `Error` keeps stamping the current version, which a v12 peer reads without a check.
            to_hex(&PROTOCOL_VERSION_CURRENT.to_le_bytes())
        } else {
            to_hex(&PREVIOUS.to_le_bytes())
        };
        let body = if let ClientResponse::Hello {
            min_compatible_version,
        } = &resp
        {
            // v0.5.1's canonical `Hello` carried `min_compatible_version = 11`; protocol 13's master
            // reports its own `min_compatible_version = 12` in the unchanged field slot.
            let prev_body = without_stamp(recorded);
            let old_min = to_hex(&11u32.to_le_bytes());
            assert!(prev_body.ends_with(&old_min), "{key}: v0.5.1 Hello min");
            format!(
                "{}{}",
                &prev_body[..prev_body.len() - 8],
                to_hex(&min_compatible_version.to_le_bytes())
            )
        } else {
            without_stamp(recorded).to_string()
        };
        let expected = format!("{body}{stamp_hex}");
        assert_eq!(to_hex(&frame[1..]), expected, "{key}");

        let (read, _) = deserialize_message_as_v12::<ClientResponse>(&frame)
            .unwrap_or_else(|e| panic!("{key}: the v12 reader: {e}"));
        assert_eq!(read, resp.for_peer(PREVIOUS), "{key}: the v12 reader");
        checked += 1;
    }
    assert!(checked > 25, "only {checked} previous entries were encoded");
}

/// D7.3: the entries that differ are the ones listed, and only those.
#[test]
fn only_the_listed_entries_differ_from_the_previous_release() {
    let previous = previous_layout();
    let normalise = |layout: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        layout
            .iter()
            .map(|(k, v)| {
                let v = if is_stamped(k) {
                    without_stamp(v).to_string()
                } else {
                    v.clone()
                };
                (k.clone(), v)
            })
            .collect()
    };
    for (key, hex) in &previous {
        if is_stamped(key) {
            assert!(
                hex.ends_with(&to_hex(&RECORDED_STAMP.to_le_bytes())),
                "{key}: the previous file records the stamp {RECORDED_STAMP}"
            );
        }
    }
    let current = current_wire_layout();
    for (key, hex) in &current {
        if is_stamped(key) {
            assert!(
                hex.ends_with(&to_hex(&RECORDED_STAMP.to_le_bytes())),
                "{key}: the current file records the stamp {RECORDED_STAMP}"
            );
        }
    }
    let current_n = normalise(&current);
    let previous_n = normalise(&previous);
    // `layout_differences` prints `Enum::Variant: ...`; keep `Enum::Variant`.
    let mut differing: Vec<String> = layout_differences(&previous_n, &current_n)
        .iter()
        .map(|d| d.split(": ").next().unwrap().to_string())
        .collect();
    differing.sort();
    let mut listed: Vec<String> = DIFFERS_FROM_PREVIOUS
        .iter()
        .map(|(k, _)| k.to_string())
        .collect();
    listed.sort();
    assert_eq!(
        differing, listed,
        "the entries that differ from {PREVIOUS_WIRE_LAYOUT_FILE} must be exactly the \
         DIFFERS_FROM_PREVIOUS list: a new difference needs a reason there, a listed entry that \
         no longer differs must go"
    );
}

/// D1.4 / D7.4: the window rule as unit tests.
#[test]
fn window_rule_and_previous_file_rule() {
    let previous = previous_text();
    let closed_current = "# protocol_version: 11\n".to_string();

    // Window open (MIN = CURRENT - 1) with the previous file: fine.
    verify_previous_layout_file(13, 12, Some(&previous)).unwrap();
    // Window open without a previous file: refused, and the message says what to copy.
    let err = verify_previous_layout_file(13, 12, None).unwrap_err();
    assert!(err.contains("git show"), "{err}");
    // Window closed with a previous file left over: refused.
    let err = verify_previous_layout_file(13, 13, Some(&previous)).unwrap_err();
    assert!(err.contains("must be deleted"), "{err}");
    // Window closed without one: fine.
    verify_previous_layout_file(13, 13, None).unwrap();
    // A previous file for the wrong version: refused.
    assert!(verify_previous_layout_file(13, 12, Some(&closed_current)).is_err());
    // More than one version back: refused.
    assert!(verify_window_range(13, 11).is_err());
    assert!(verify_previous_layout_file(13, 11, Some(&previous)).is_err());
    // MIN above CURRENT: refused.
    assert!(verify_window_range(13, 14).is_err());
}

/// Defense in depth (design 0083, M1): a task with a critical `Worker`/`Both` extension is
/// withheld from a peer below protocol 10, whose copy would lose the restriction.
#[test]
fn critical_worker_extensions_are_withheld_from_a_v9_peer() {
    use crate::task::{Extension, TaskRequirements, TaskSpec};
    let ext = |id: u16, critical: bool| Extension {
        id,
        critical,
        bytes: vec![1],
    };
    let mut task = Task::new(
        TaskSpec::command("echo", vec![]),
        TaskRequirements::generic(1, 10),
    );
    assert!(!task.withheld_from_peer(9));
    // Non-critical, and critical with Master scope: neither restricts a worker.
    task.extensions = vec![ext(0x8001, false), ext(0x8003, true)];
    assert!(!task.withheld_from_peer(9));
    // Critical, Worker scope.
    task.extensions.push(ext(0x8002, true));
    assert!(task.withheld_from_peer(9));
    assert!(!task.withheld_from_peer(10));
    // Critical, Both scope, in the requirements list.
    task.extensions.clear();
    task.requirements.extensions = vec![ext(0x8004, true)];
    assert!(task.withheld_from_peer(9));
}
