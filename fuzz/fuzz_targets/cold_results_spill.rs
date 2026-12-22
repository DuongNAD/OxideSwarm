#![no_main]

use libfuzzer_sys::fuzz_target;
use rusty_grid_master::cold_results::fuzzing::{decode_raw, decode_with_valid_header};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > 64 * 1024 {
        return;
    }
    let mode = data[0] & 1;
    let rest = &data[1..];
    if mode == 0 {
        let _ = decode_raw(rest);
    } else {
        let _ = decode_with_valid_header(rest);
    }
});
