//! Library exports for `rusty_grid_cli`.

#![deny(unsafe_code)]

pub mod blobs;
pub mod cargo_build_once;
pub mod cli_app;
pub mod config;
pub mod connect;
pub mod doctor;
pub(crate) mod etxtbsy_retry;
pub mod handover;
pub mod handover_follow;
// LV-4: Windows console mode / Unix termios calls for no-echo password prompts.
#[allow(unsafe_code)]
pub mod join;
pub mod matrix;
pub mod mcp;
pub mod members_cmd;
pub mod mode_cli;
pub mod pair;
pub mod plan;
pub mod pr_body;
pub mod rendezvous_cmd;
pub mod run_summary;
pub mod secret_cmd;
pub mod shard;
pub mod size_check;
pub mod update;
pub mod usb_kit;
pub mod verify;
pub mod verify_gate;
pub mod wordlist;

pub use cli_app::{run_cli, run_cli_for};
pub use connect::{connect_master, DEFAULT_MASTER_ADDR, DEFAULT_MASTER_PORT};
pub use mcp::{run_mcp, McpArgs};
pub use mode_cli as mode;
pub use mode_cli::{run_mode_cli, ModeCliArgs};

/// Process-wide test synchronization and panic-safe environment guards for `rusty_grid_cli` tests
/// that mutate or depend on `std::env` variables (`TEST-94`, `TEST-110`).
#[cfg(test)]
pub(crate) mod test_env_lock {
    use std::ffi::{OsStr, OsString};
    use std::sync::OnceLock;
    use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    static ENV_LOCK: OnceLock<RwLock<()>> = OnceLock::new();

    /// Acquires an exclusive lock for async unit tests that mutate process-wide environment
    /// variables or global test toggles (e.g. `RUSTY_GRID_WIRE_CODEC`).
    pub(crate) async fn lock_async() -> RwLockWriteGuard<'static, ()> {
        ENV_LOCK.get_or_init(|| RwLock::new(())).write().await
    }

    /// Acquires a shared read lock for async unit tests that depend on process-wide environment
    /// variables (e.g. `connect_master` reading `RUSTY_GRID_WIRE_CODEC`) without mutating them,
    /// allowing read-only tests to run in parallel while excluding concurrent mutators (`TEST-110`).
    pub(crate) async fn lock_read_async() -> RwLockReadGuard<'static, ()> {
        ENV_LOCK.get_or_init(|| RwLock::new(())).read().await
    }

    /// Acquires an exclusive lock for synchronous unit tests that mutate process-wide environment
    /// variables.
    ///
    /// Call only outside an active Tokio runtime; async tests must use [`lock_async`].
    pub(crate) fn lock_blocking() -> RwLockWriteGuard<'static, ()> {
        ENV_LOCK.get_or_init(|| RwLock::new(())).blocking_write()
    }

    /// Sets or removes a process-wide environment variable and restores its previous value on drop.
    #[must_use = "keep the ScopedEnvVar guard alive until the env mutation scope ends"]
    pub(crate) struct ScopedEnvVar {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl ScopedEnvVar {
        pub(crate) fn set(key: &'static str, val: impl AsRef<OsStr>) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }

        pub(crate) fn remove(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}
