#![no_main]
//! E4 / MA4 target: master HTTP/WebSocket dashboard JSON, query, auth, and member-management
//! parsers (`crates/master/src/{web_ui.rs,web_ui/members.rs,auth.rs}`).
//!
//! Input: first byte selects a parser mode (`data[0] % 5`); the remaining bytes are untrusted
//! HTTP/WebSocket request bytes. No real HTTP server, socket, or filesystem path is touched.
//!
//! Checks, besides no panic:
//! - Mode 0 (`parse_submit_task_payload` + `parse_run_mode_payload`): `POST /api/tasks` and
//!   `POST /api/modes/run` JSON payloads, including `into_task()` and `Task::validate()`;
//! - Mode 1 (`parse_discovery_probe_nonce`): unauthenticated `GET /api/discovery/probe?nonce=...`
//!   32-hex-char nonce decoding (including non-ASCII 32-byte UTF-8 inputs — `BUG-58`);
//! - Mode 2 (`parse_ws_client_action`): `/ws` WebSocket client text message JSON parsing;
//! - Mode 3 (`parse_member_payloads`): `ApproveMemberPayload`, `RenameMemberPayload`,
//!   `CreateInvitePayload`, `normalize_pairing_code`, `normalize_fingerprint`, `field_ok`, and
//!   `base64url_encode`;
//! - Mode 4 (`fuzz_auth_and_routes`): Bearer / `X-API-Key` / `?token=` extraction and
//!   `route_required_scope` classification across HTTP methods and paths.

use libfuzzer_sys::fuzz_target;
use rusty_grid_master::web_ui::fuzzing::{
    fuzz_auth_and_routes, parse_discovery_probe_nonce, parse_member_payloads,
    parse_run_mode_payload, parse_submit_task_payload, parse_ws_client_action,
};

fuzz_target!(|data: &[u8]| {
    let data = &data[..data.len().min(4096)];
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 5 {
        0 => {
            if let Ok(task) = parse_submit_task_payload(rest) {
                assert!(task.requirements.cpu_cores >= 1);
                assert!(task.requirements.cpu_cores <= 4096);
            }
            let _ = parse_run_mode_payload(rest);
        }
        1 => {
            let text = String::from_utf8_lossy(rest);
            let _ = parse_discovery_probe_nonce(&text);
        }
        2 => {
            let text = String::from_utf8_lossy(rest);
            let _ = parse_ws_client_action(&text);
        }
        3 => {
            parse_member_payloads(rest);
        }
        _ => {
            let Some((&sel, body)) = rest.split_first() else {
                return;
            };
            let text = String::from_utf8_lossy(body);
            let mut parts = text.splitn(4, '\n');
            let h_name = parts.next().unwrap_or("authorization");
            let h_val = parts.next().unwrap_or("");
            let query = parts.next();
            let path = parts.next().unwrap_or("/api/status");
            fuzz_auth_and_routes(h_name, h_val, query, sel, path);
        }
    }
});
