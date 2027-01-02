//! OxideSwarm Control library (`rusty_grid_control`, design 0130 CT2).
//!
//! Plain Rust library (no `jni`, no `cdylib`) holding the single shared client connection and
//! authenticated handover-follow engine used by both `rusty_grid_cli` and
//! `rusty_grid_control_bridge` (`crates/control_bridge`, `liboxidecontrol.so`), together with:
//! - [`invite`]: `oxs1-invite:...` encoding and checksummed parsing.
//! - [`client::ControlClient`]: persistent-connection, raced LAN/P2P, pinned-key control RPCs
//!   returning plain data and structured errors (with handover updates preserved on errors too).
//!
//! Deliberately carries no dependency on `rusty_grid_master`, `rusty_grid_worker`, or `jni`.

#![deny(unsafe_code)]

pub mod client;
pub mod connect;
pub mod handover;
pub mod invite;
pub mod types;

pub use client::{
    derive_device_identity, enroll_with_invite, generate_device_keypair, parse_invite_token,
    ControlClient, EnrollSession, CONTROL_MUTATE_RPC_TIMEOUT, CONTROL_READ_RPC_TIMEOUT,
    DEFAULT_IDLE_TIMEOUT,
};
pub use connect::DEFAULT_LAN_HEAD_START;
pub use handover::{
    reset_client_follow_state_for_testing, set_default_client_handover_callback,
    with_client_handover_callback, ClientHandoverCallback, ClientHandoverEvent,
};
pub use invite::{InviteToken, InviteTokenError, INVITE_PREFIX};
pub use types::{
    ApprovedMember, CancelTaskOutcome, ClusterSummary, ConnectionKind, ControlCallMeta,
    ControlError, ControlErrorKind, ControlOutcome, ControlResult, ControlTarget, CreatedInvite,
    DeviceIdentity, EnrollState, EnrolledResult, GeneratedKeypair, HandoverUpdate, InviteItem,
    MemberItem, PairingPromptInfo, ParsedInvitePreview, PendingRequestItem, RenameOutcome,
    RevokeOutcome, WorkerInfoData,
};
