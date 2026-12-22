#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use rusty_grid_worker::control::fuzzing::{fuzz_control_parsers, fuzz_control_stream};

static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > 32 * 1024 {
        return;
    }
    fuzz_control_parsers(data);
    let rt = RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("tokio current_thread runtime")
    });
    rt.block_on(fuzz_control_stream(data));
});
