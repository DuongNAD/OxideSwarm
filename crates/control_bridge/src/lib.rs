//! Android JNI bridge crate (`liboxidecontrol.so`, design 0130 CT2).
//!
//! Separated from `rusty_grid_control` (`crates/control`) so desktop/server builds of
//! `rusty_grid_cli` do not compile `jni` or emit a `cdylib`.
//!
//! Deliberately carries no dependency on `rusty_grid_master` or `rusty_grid_worker`.

#![deny(unsafe_code)]

pub mod jni_bridge;

pub use jni_bridge::*;
