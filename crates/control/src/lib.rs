//! OxideSwarm Control library (`oxidecontrol` / `rusty_grid_control`, design 0130 CT2).
//!
//! Holds the single shared client connection and handover-follow engine used by both the CLI
//! (`rusty_grid_cli`) and the Android Control app (`com.oxideswarm.control`), together with:
//! - [`invite`]: `oxs1-invite:...` encoding and checksummed parsing.
//! - [`client::ControlClient`]: typed, plain-data admin/control RPCs over LAN-first or P2P with a
//!   pinned master key and automatic authenticated handover follow (design 0127 D6).
//! - [`jni_bridge`]: JNI exported functions (`liboxidecontrol.so`) for Android Control.
//!
//! Deliberately carries no dependency on `rusty_grid_master` or `rusty_grid_worker` so work never
//! meets the owner's keys (design 0130 D1).

#![deny(unsafe_code)]

pub mod client;
pub mod connect;
pub mod handover;
pub mod invite;
pub mod jni_bridge;
pub mod types;

pub use client::{
    derive_device_identity, enroll_with_invite, generate_device_keypair, parse_invite_token,
    ControlClient, EnrollSession,
};
pub use handover::{
    reset_client_follow_state_for_testing, set_default_client_handover_callback,
    with_client_handover_callback, ClientHandoverCallback, ClientHandoverEvent,
};
pub use invite::{InviteToken, InviteTokenError, INVITE_PREFIX};
pub use types::{
    ApprovedMember, CancelTaskOutcome, ClusterSummary, ConnectionKind, ControlCallMeta,
    ControlOutcome, ControlTarget, CreatedInvite, DeviceIdentity, EnrollState, EnrolledResult,
    GeneratedKeypair, HandoverUpdate, InviteItem, MemberItem, PairingPromptInfo,
    ParsedInvitePreview, PendingRequestItem, RenameOutcome, RevokeOutcome, WorkerInfoData,
};
