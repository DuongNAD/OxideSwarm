//! Standalone binary entry point for `ox-mode`.
//!
//! Provides direct access to OxideSwarm's workflow modes:
//! - `ox-mode test`: Testing & quality verification
//! - `ox-mode dev`: Development & local cluster
//! - `ox-mode doc`: Documentation & architecture spec
//! - `ox-mode research`: Research & performance benchmarking
//! - `ox-mode`: Interactive terminal selection menu

#![forbid(unsafe_code)]

use clap::Parser;
use rusty_grid_cli::cli_app::exit_code_from_i32;
use rusty_grid_cli::mode_cli::{run_mode_cli, ModeCliArgs};
use std::process::ExitCode;

fn mode_exit_code(code: i32) -> ExitCode {
    exit_code_from_i32(code)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = ModeCliArgs::parse();
    mode_exit_code(run_mode_cli(args).await)
}

#[cfg(test)]
mod tests {
    use super::mode_exit_code;
    use std::process::ExitCode;

    fn exit_debug(code: ExitCode) -> String {
        format!("{code:?}")
    }

    #[test]
    fn mode_exit_code_never_wraps_nonzero_to_zero() {
        assert_eq!(exit_debug(mode_exit_code(0)), exit_debug(ExitCode::SUCCESS));
        assert_eq!(
            exit_debug(mode_exit_code(42)),
            exit_debug(ExitCode::from(42))
        );
        assert_ne!(
            exit_debug(mode_exit_code(256)),
            exit_debug(ExitCode::SUCCESS),
            "256 must not wrap via `as u8` to ExitCode::SUCCESS"
        );
        assert_eq!(
            exit_debug(mode_exit_code(256)),
            exit_debug(ExitCode::from(255))
        );
        assert_eq!(
            exit_debug(mode_exit_code(-256)),
            exit_debug(ExitCode::from(1))
        );
        assert_eq!(
            exit_debug(mode_exit_code(-1)),
            exit_debug(ExitCode::from(1))
        );
        assert_eq!(
            exit_debug(mode_exit_code(i32::MIN)),
            exit_debug(ExitCode::from(1))
        );
        assert_eq!(
            exit_debug(mode_exit_code(i32::MAX)),
            exit_debug(ExitCode::from(255))
        );
    }
}
