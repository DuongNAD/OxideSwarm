#![no_main]

use libfuzzer_sys::fuzz_target;
use rusty_grid_cli::plan::{fuzzing::fuzz_lease_inputs, parse_plan};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > 64 * 1024 {
        return;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let _ = parse_plan(text);
    fuzz_lease_inputs(text);
});
