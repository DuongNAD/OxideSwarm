#![no_main]
//! E4 / MA4 target: LAN short-code pairing (`oxideswarm invite --code` / `join --code`,
//! design 0052, `crates/cli/src/{pair,wordlist}.rs`). Closes Open Target #1 of `fuzz/README.md`.
//!
//! Input: first byte selects a parser mode (`data[0] % 5`); the remaining bytes are untrusted
//! LAN UDP or TCP peer bytes. All streams run in-memory (`FuzzIo`) on a paused-clock runtime
//! (`rusty_grid_fuzz::block_on`); no real sockets or `~/.oxideswarm` files are touched.
//!
//! Checks, besides no panic:
//! - Mode 0 (`run_inviter_on_io`): inviter-side SPAKE2 + HMAC + AEAD + `PairPendingNotice`
//!   exchange reading arbitrary untrusted joiner frames;
//! - Mode 1 (`run_joiner_on_io`): joiner-side SPAKE2 + HMAC + AEAD invite decryption reading
//!   arbitrary untrusted inviter frames;
//! - Mode 2 (`parse_discovery_query`, `parse_discovery_reply`, `PairPendingNotice` JSON):
//!   untrusted UDP port 8087 discovery packets and decrypted pending notices;
//! - Mode 3 (`PairCode::parse`, `parse_pair_host`): pairing code `<nameplate>-<word>-<word>`
//!   parsing (any accepted `PairCode` round-trips through `display_code`) and `--pair-host`
//!   sanitization;
//! - Mode 4 (`try_open_aead`): HKDF session key derivation + ChaCha20-Poly1305 AEAD open on
//!   arbitrary key material, sequence numbers, AAD, and ciphertexts.

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use rusty_grid_cli::pair::fuzzing::{
    parse_discovery_query, parse_discovery_reply, parse_pair_host, run_inviter_on_io,
    run_joiner_on_io, try_open_aead,
};
use rusty_grid_cli::pair::PairPendingNotice;
use rusty_grid_cli::wordlist::PairCode;
use rusty_grid_fuzz::{block_on, FuzzIo};

fn test_pair_code() -> &'static PairCode {
    static CODE: OnceLock<PairCode> = OnceLock::new();
    CODE.get_or_init(|| PairCode::parse("42-abandon-ability").expect("fixed test pair code"))
}

fn fuzz_inviter(rest: &[u8]) {
    block_on(async {
        let mut io = FuzzIo::new(rest);
        let _ = run_inviter_on_io(&mut io, test_pair_code(), "oxs1-invite:fuzz-placeholder").await;
    });
}

fn fuzz_joiner(rest: &[u8]) {
    block_on(async {
        let io = FuzzIo::new(rest);
        let _ = run_joiner_on_io(io, test_pair_code()).await;
    });
}

fn fuzz_udp_and_notice(rest: &[u8]) {
    let _ = parse_discovery_query(rest);
    let _ = parse_discovery_reply(rest);
    let _ = serde_json::from_slice::<PairPendingNotice>(rest);
}

fn fuzz_code_and_host(rest: &[u8]) {
    let text = String::from_utf8_lossy(rest);
    if let Ok(code) = PairCode::parse(&text) {
        let rendered = code.to_string();
        let reparsed = PairCode::parse(&rendered).expect("rendered PairCode must re-parse");
        assert_eq!(reparsed, code);
    }
    if let Ok(host_port) = parse_pair_host(&text) {
        assert!(!host_port.is_empty());
        assert!(host_port.contains(':'));
    }
}

fn fuzz_aead(rest: &[u8]) {
    if rest.len() < 10 {
        return;
    }
    let seq = u64::from_le_bytes(rest[..8].try_into().expect("8 bytes"));
    let split = (rest[8] as usize) % (rest.len() - 9).max(1);
    let body = &rest[9..];
    let (key_mat, ct) = body.split_at(split.min(body.len()));
    let mut buf = ct.to_vec();
    let _ = try_open_aead(key_mat, seq, b"oxideswarm-pair-v1:invite", &mut buf);
}

fuzz_target!(|data: &[u8]| {
    let data = &data[..data.len().min(4096)];
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 5 {
        0 => fuzz_inviter(rest),
        1 => fuzz_joiner(rest),
        2 => fuzz_udp_and_notice(rest),
        3 => fuzz_code_and_host(rest),
        _ => fuzz_aead(rest),
    }
});
