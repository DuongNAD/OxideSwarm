# 0040: Real protocol versioning (`FEAT-8`)

Status: Implemented
Created: 2026-11-08    Updated: 2026-11-10

## Summary

Bump the wire protocol version from `2` to `3`, enforce `PROTOCOL_VERSION_CURRENT` and
`PROTOCOL_VERSION_MIN_COMPATIBLE` bumps in `wire_layout_tests.rs` whenever recorded bincode bytes
change, gate worker runtime capabilities on the `ProtocolCapabilities` bits acknowledged in
`MasterMessage::RegisterAck`, and add `protocol_version: u32` to `ClientMessage` and
`ClientResponse` so mismatched clients, workers, and masters refuse each other with a clear version
error on both sides.

## Context

Before this change:

1. `crates/core/src/wire_layout_tests.rs` pinned canonical bincode encodings in
   `crates/core/tests/data/wire_layout.txt`, but regenerating the file with `UPDATE_WIRE_LAYOUT=1`
   did not verify that `PROTOCOL_VERSION_CURRENT` (`crates/core/src/protocol.rs:31`) or
   `PROTOCOL_VERSION_MIN_COMPATIBLE` (`crates/core/src/protocol.rs:33`) had been incremented.
2. Both Master (`crates/master/src/server.rs`) and Worker (`crates/worker/src/client.rs`) checked
   only `protocol_version < PROTOCOL_VERSION_MIN_COMPATIBLE`, accepting peers with a newer,
   incompatible `protocol_version > PROTOCOL_VERSION_CURRENT`.
3. `WorkerClient::perform_handshake` ignored the `features` field of `MasterMessage::RegisterAck`,
   never intersecting or checking acknowledged `ProtocolCapabilities` bits before sending
   `MobileTelemetry`, `Checkpoint`, or `BlobRequest` frames, scaling keepalives with
   `ADAPTIVE_KEEPALIVE`, or running tasks with `staged_files` or `inputs`.
4. `ClientMessage` and `ClientResponse` carried no `protocol_version` field in either
   `BinaryClientMessage` / `BinaryClientResponse` or `HumanClientMessage` / `HumanClientResponse`.
   A client and Master from different protocol versions failed with an opaque bincode decode or EOF
   error.

## Goals

- **G1:** Changing `Task` or any protocol message's bincode layout fails `wire_layout_tests` (even
  under `UPDATE_WIRE_LAYOUT=1`) unless `PROTOCOL_VERSION_CURRENT` (and
  `PROTOCOL_VERSION_MIN_COMPATIBLE` when an existing variant's bytes change) is bumped.
- **G2:** A worker and Master with incompatible `protocol_version` values (`< PROTOCOL_VERSION_MIN_COMPATIBLE`
  or `> PROTOCOL_VERSION_CURRENT`) refuse registration with an explicit version message on both
  sides.
- **G3:** A client and Master with incompatible `protocol_version` values refuse the request with
  an explicit version message on both sides rather than an opaque bincode error.
- **G4:** `WorkerClient` stores the acknowledged `RegisterAck.features` intersection and checks the
  relevant `ProtocolCapabilities` bit before using each feature.
- **G5:** Record the migration plan off unmaintained `bincode` 1.x (`RUSTSEC-2025-0141`).

## Non-goals

- Rolling multi-version wire compatibility across different protocol versions: because both sides
  enforce `PROTOCOL_VERSION_MIN_COMPATIBLE..=PROTOCOL_VERSION_CURRENT` (`3..=3`), **every bump of
  `PROTOCOL_VERSION_CURRENT` breaks older peers** (an older v3 peer will refuse a v4 peer even if
  the change was purely additive). All nodes in a cluster must run matching builds.
  **Changed from protocol 10 on:** the master accepts one version back
  (`PROTOCOL_VERSION_MIN_COMPATIBLE = CURRENT - 1`) and a pull request that cannot keep the window
  closes it; see [design 0083](0083-one-version-window.md). This non-goal and the `MIN` bullets of D1
  below describe protocols 3 to 9.
- Replacing `bincode` 1.x in this pull request (see D4 for the migration plan).

## Design

### D1: Golden-bytes version-bump enforcement (`crates/core/src/wire_layout_tests.rs`, `.github/workflows/ci.yml`)

`render_wire_layout` writes `# protocol_version: 3` and `# protocol_version_min_compatible: 3` at
the top of `crates/core/tests/data/wire_layout.txt`. Both header lines are mandatory in normal and
`UPDATE_WIRE_LAYOUT=1` runs (`try_parse_wire_layout_versions` fails if either header or the file
itself is missing in update mode, preventing bypass via `rm wire_layout.txt` or header deletion).
`verify_version_bump_for_layout_change` compares the recorded layout and versions against
`current_wire_layout()`, `PROTOCOL_VERSION_CURRENT`, and `PROTOCOL_VERSION_MIN_COMPATIBLE` during
normal test runs, in `UPDATE_WIRE_LAYOUT=1` mode, and against the git baseline copy in
`wire_layout_file_bumps_version_when_body_differs_from_origin_master`:

- In CI (`.github/workflows/ci.yml`), the baseline step fetches `+${{ github.event.before }}` on a
  `push` run and `+${{ github.base_ref || 'master' }}` on a `pull_request` run into the dedicated
  ref `refs/remotes/ci/wire-layout-base` (`WIRE_LAYOUT_BASELINE_REF`), so a `push` to `master`
  compares with the previous `master` commit and a pull request into a non-`master` branch compares
  with its target branch.
- Under `UPDATE_WIRE_LAYOUT=1`, `wire_layout_file_bumps_version_when_body_differs_from_origin_master`
  skips its standalone run so it never reads a half-written file, and
  `bincode_encoding_matches_the_recorded_wire_layout` runs `check_wire_layout_against_git_baseline`
  after writing `crates/core/tests/data/wire_layout.txt`.
- If any canonical encoding differs from `wire_layout.txt` (or the baseline ref's copy, named as
  `<baseline_ref>:crates/core/tests/data/wire_layout.txt` in the failure message) and
  `PROTOCOL_VERSION_CURRENT <= recorded_version`, the test fails and refuses to overwrite
  `wire_layout.txt`.
- If any previously recorded variant changed its bytes or was removed and
  `PROTOCOL_VERSION_MIN_COMPATIBLE < PROTOCOL_VERSION_CURRENT`, the test fails and requires bumping
  `PROTOCOL_VERSION_MIN_COMPATIBLE` to `PROTOCOL_VERSION_CURRENT`. (Protocols 3 to 9. From protocol 10 on
  `MIN` is `CURRENT - 1` or `CURRENT`, and the window is proved by `window_tests.rs`: design 0083 D1.)

### D2: Acknowledged feature-bit enforcement (`crates/worker/src/client.rs`)

`WorkerClient` stores `(features & ProtocolCapabilities::all_supported()).bits()` from an accepted
`MasterMessage::RegisterAck` in `negotiated_features: AtomicU64`, exposed via
`WorkerClient::negotiated_features(&self) -> ProtocolCapabilities`:

- `MOBILE_TELEMETRY`: required (alongside `master_features::MOBILE_TELEMETRY`) before sending
  session `WorkerMessage::MobileTelemetry` frames.
- `BLOB_TRANSFER`: required (alongside `master_features::BLOBS`) before creating the session
  `BlobClient`, and checked in `handle_assign_task_with_checkpoint` before running tasks with
  `inputs` or `output_globs`.
- `FILE_STAGING`: checked in `handle_assign_task_with_checkpoint` before running tasks with
  `staged_files` or `expected_outputs`.
- `CHECKPOINT_DELTA`: gates passing `Some(outbound_tx)` as `checkpoint_tx` to
  `TaskRunner::execute_task_with_checkpoint`.
- `ADAPTIVE_KEEPALIVE`: gates cellular/idle keepalive scaling in `run_session` and
  `spawn_adaptive_heartbeat_task`.

### D3: Client-path protocol versioning (`crates/core/src/protocol.rs`, `crates/master/src/server.rs`, `crates/cli/src/connect.rs`)

- Every variant of `BinaryClientMessage` and `BinaryClientResponse` appends
  `protocol_version: u32`, and every variant of `HumanClientMessage` and `HumanClientResponse`
  carries `#[serde(default = "default_protocol_version")] protocol_version: u32`.
- `default_protocol_version()` returns `LEGACY_UNVERSIONED_PROTOCOL_VERSION = 2`, so any JSON peer
  that omits `"protocol_version"` — whether in `ClientMessage`, `ClientResponse`,
  `WorkerMessage::Register`, or `MasterMessage::RegisterAck` — is treated as protocol version `2`
  and refused (`ProtocolError::IncompatibleVersion { peer_version: 2, .. }` on the client path, or
  `!is_protocol_version_compatible(2)` during the worker registration handshake).
- `deserialize_message` uses `bincode_exact_deserialize` (`.with_fixint_encoding().reject_trailing_bytes()`)
  and checks `is_protocol_version_compatible(ver)` on `ClientMessage`, `ClientResponse` (except
  `ClientResponse::Error`, which is always decoded so refusal messages reach the caller), and
  `InboundMessage`.
- `LegacyV2BinaryClientMessage` and `LegacyV2BinaryClientResponse` allow a v3 Master or v3 client
  to recognize an unversioned v2 bincode frame and return
  `ProtocolError::IncompatibleVersion { peer_version: 2, current_version: 3, min_compatible_version: 3 }`
  (mapped to `GridError::IncompatibleVersion` without the worker `"Registration handshake failed:"`
  prefix) instead of a raw bincode EOF error.
- In `connect_master` (`crates/cli/src/connect.rs`), before returning the connected transport to
  any command (`submit`, `cancel`, `status`, `doctor`, `mcp`, ...), the client sends a
  side-effect-free probe and verifies the reply. Because a legacy v2 Master's bincode fallback
  ignores trailing bytes on `SubmitTask` and `CancelTask`, probing inside `connect_master`
  guarantees a v3 client refuses a v2 Master before any state-changing frame is ever transmitted.
  The probe was `ClientMessage::ClusterStatus` up to protocol version 5. Because `ClusterStatus`
  builds the worker list on every connection (including blob and MCP pool connections, and twice
  for `status`), protocol version 6 replaced it with `ClientMessage::Hello`, answered by
  `ClientResponse::Hello { min_compatible_version }` (both appended last; see the status log).
- When `authenticate_and_read_first_message` or `handle_client_connection` on the Master receives
  `ProtocolError::IncompatibleVersion { peer_version, .. }`, it replies with
  `ClientResponse::Error { message: format_incompatible_version_error("client", peer_version) }`
  in the client's detected wire codec before closing the connection.

### D4: Migration plan off `bincode` 1.x (`RUSTSEC-2025-0141`)

`bincode` 1.3.3 is unmaintained (`RUSTSEC-2025-0141`, currently listed in `deny.toml` `ignore`).
Because `WireCodec` and the 1-byte frame discriminator (`0x01` JSON, `0x02` Bincode, `0x03` Auth,
`0x04` AEAD) isolate payload serialization inside `serialize_message` and `deserialize_message` in
`crates/core/src/protocol.rs`, the workspace can migrate off `bincode` 1.x in a single crate
(`rusty_grid_core`):

1. **Drop-in wire-compatible upgrade (`bincode` 2.x):** Replace `bincode = "1.3"` in
   `crates/core/Cargo.toml` with `bincode` 2.x configured with
   `bincode::config::standard().with_fixed_int_encoding()`. In fixed-int little-endian mode,
   `bincode` 2.x produces the exact byte layout pinned in `crates/core/tests/data/wire_layout.txt`,
   verified by `bincode_encoding_matches_the_recorded_wire_layout`.
2. **Alternative compact format (`postcard`):** If replacing `bincode` with `postcard`, bump
   `PROTOCOL_VERSION_CURRENT` and `PROTOCOL_VERSION_MIN_COMPATIBLE` and regenerate
   `wire_layout.txt`. With D1–D3 in place, any mixed-version peer is refused at handshake with an
   explicit version mismatch error.

## Compatibility

- `PROTOCOL_VERSION_CURRENT` and `PROTOCOL_VERSION_MIN_COMPATIBLE` are bumped from `2` to `3`.
  Every bump of `PROTOCOL_VERSION_CURRENT` breaks older peers (`MIN == CURRENT`); all nodes in a
  cluster must run the same protocol version.
- **Upgrade order — master first:** Always upgrade and restart the Master before upgrading workers
  and clients:
  - An upgraded v3 Master immediately refuses v2 workers (`RegisterAck { accepted: false }`) and v2
    clients (`ClientResponse::Error`) before registering the worker or accepting any client task.
  - Conversely, a v3 worker connecting to an un-upgraded v2 Master sends `Register { protocol_version: 3 }`,
    which the v2 Master accepts (`protocol_version >= 2`) before replying with
    `RegisterAck { accepted: true, protocol_version: 2 }`. The v3 worker then rejects version `2`
    in `perform_handshake`, drops the connection, and retries with backoff; during that window the
    worker briefly appears in the v2 Master's `workers` list and any task the v2 Master assigns to
    it is requeued when the socket closes.
- A v2 worker connecting to a v3 Master (or a v3 worker connecting to a v2/v4 Master) is refused
  with `Incompatible protocol version <N> from worker/Master (supported: 3..=3; upgrade both master and worker to matching builds)`.
- A v2 client connecting to a v3 Master (or a v3 client connecting to a v2/v4 Master) is refused
  during `connect_master`'s pre-flight `ClusterStatus` check with `ClientResponse::Error` /
  `GridError::IncompatibleVersion` naming both the peer version and the supported version range
  `3..=3`, before any state-changing request (`SubmitTask`, `CancelTask`) is sent.

## Security

- `bincode_exact_deserialize` enforces `.reject_trailing_bytes()` and `.with_limit(slice.len())`,
  removing the trailing-bytes fallback in `InboundMessage` that could misclassify truncated worker
  frames as `ClientMessage`.
- Unauthenticated malformed or truncated frames continue to be dropped immediately without sending
  a response body.

## Test plan

- `crates/core/src/wire_layout_tests.rs`: `changed_task_layout_fails_without_version_bump` and
  `bincode_encoding_matches_the_recorded_wire_layout`.
- `crates/core/src/protocol.rs`: unit tests for client/response version skew in Bincode and JSON,
  legacy v2 bincode client/response recognition, and `ClientResponse::Error` pass-through.
- `crates/worker/src/client.rs`: unit tests for worker handshake refusal on lower (`1`) and higher
  (`99`) Master protocol versions and for `RegisterAck` feature-bit gating (`FILE_STAGING`,
  `BLOB_TRANSFER`, `CHECKPOINT_DELTA`, `MOBILE_TELEMETRY`).
- `crates/master/src/server.rs`: integration tests for bilateral worker/Master and client/Master
  protocol version mismatch refusal.

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| `FEAT-8` | Real protocol versioning, golden-bytes version-bump check, `RegisterAck` feature-bit gating, client-path versioning | `crates/core/src/protocol.rs`, `crates/core/src/error.rs`, `crates/core/src/wire_layout_tests.rs`, `crates/core/tests/data/wire_layout.txt`, `crates/worker/src/client.rs`, `crates/master/src/server.rs`, `crates/cli/src/connect.rs` | All 4 `FEAT-8` checks in `docs/BACKLOG.md` pass | Implemented |

## Status log

- 2026-11-08: Implemented in protocol version 3 (`FEAT-8`).
- 2026-11-08: `FEAT-8b` follow-ups: fetch `+${{ github.event.before }}` (push) or
  `+${{ github.base_ref || 'master' }}` (PR) into `refs/remotes/ci/wire-layout-base` in CI, run the
  baseline check after regeneration under `UPDATE_WIRE_LAYOUT=1` and name the baseline ref in
  failure messages, document JSON `Register` / `RegisterAck` refusal when `"protocol_version"` is
  omitted, and schedule the lightweight `Hello` version probe variant for `0039` W1.
- 2026-11-08: Protocol version 4 (pull request #141, `FEAT-1` `F1-b wire`): added
  `WorkerMessage::ResumeSession`, `ProtocolCapabilities::SESSION_RESUME`, and `master_features`
  `session-resume=<secs>`, and removed deprecated `TaskSpec::GpuCompute::compute_intensity`.
- 2026-11-08: Protocol version 5 (pull request #147, `FEAT-1` `F1-a` wiring): added
  `store_error: Option<String>` to `ClientResponse::ClusterStatus` (plus `LegacyV3V4BinaryClientResponse`
  fallback so a v5 client reports a clear `Incompatible protocol version 4` error from a v4 master)
  and regenerated `crates/core/tests/data/wire_layout.txt`.
- 2026-11-08: Protocol version 6 (design 0039 `W1`): added `Task::workspace: Option<WorkspaceRef>`
  (appended last in `Task`), `ClientMessage::Hello` and `ClientResponse::Hello { min_compatible_version }`
  (appended last), and `ProtocolCapabilities::WORKSPACES` (`1 << 10`, kept out of `all_supported()`
  until `0039` W2 and W3 land). `connect_master` now probes with `Hello` instead of `ClusterStatus`.
  Older peers get a clear error in both directions: a v5 `SubmitTask` changes layout with the new
  `Task` field, so `LegacyV5BinaryClientMessage` (with `LegacyV5Task`) lets a v6 master answer it
  with `Incompatible protocol version 5` instead of an opaque decode error; the other v5 requests and
  every v5 response keep the v6 layout (`Hello` was appended, nothing moved) and are refused by the
  version check. A v6 client against a v5 master cannot be answered: the v5 master cannot decode
  `Hello` and drops the connection; `connect_master` reports `ConnectionClosed`, an I/O error, or (for an
  unreadable reply to the probe only) a `ConnectionFailed` that carries the "older or newer build" hint. The master journal (`store.rs`) embeds `Task`, so `STORE_FORMAT_VERSION` is 2;
  version 1 files still open when they hold no records (`docs/design/0046-master-durability.md`).
  Regenerated `crates/core/tests/data/wire_layout.txt`.
- 2026-11-09: Review fixes for protocol version 6: `required_features` adds `WORKSPACES` to a task
  with a workspace, so it waits with `ClusterLacksCapability` until workers advertise the bit (`0039`
  W2, W3); the upgrade hint of `connect_master` also covers an undecodable reply to the `Hello` probe.
- 2026-11-09: Protocol version 7 (design 0039 `W5`): added `ClientMessage::ListWorkspaces` and
  `ClientResponse::Workspaces { workspaces: Vec<WorkspaceAffinity> }` (both appended last, so every
  v6 request and response keeps the v7 layout and is refused by the version check with a clear
  `Incompatible protocol version 6` error in both directions), and regenerated
  `crates/core/tests/data/wire_layout.txt`.
- 2026-11-10: Protocol version 8 (design 0051 `ENROLL-1b`): added `ClientMessage` variants
  (`Enroll`, `CreateInvite`, `ListInvites`, `RevokeInvite`, `ListMembers`, `ListPendingEnrollments`,
  `ApproveEnrollment { pending_id, pairing_code }`, `RejectEnrollment`, `RevokeMember`,
  `RenameMember`, `ReleaseWorkerId`) and `ClientResponse` variants (`EnrollPending`,
  `EnrollKeepalive`, `Enrolled`, `EnrollRejected`, `InviteCreated`, `InvitesList`, `InviteRevoked`,
  `MembersList`, `PendingEnrollmentsList`, `EnrollmentApproved`, `EnrollmentRejected`,
  `MemberRevoked`, `MemberRenamed`, `WorkerIdReleased`), all appended after `ListWorkspaces` /
  `Workspaces` so every v7 request and response keeps the v8 layout and is refused by the version
  check with a clear `Incompatible protocol version 7` error in both directions. Regenerated
  `crates/core/tests/data/wire_layout.txt`.
- 2026-11-15: Protocol version 9 (design 0068 `FEAT-9a` / `Q56`): appended `vram_mb: Option<u64>`
  last in `TaskRequirements`, which shifts the layout of `Task` inside `ClientMessage::SubmitTask`.
  `LegacyPreV9TaskRequirements` and `LegacyV6ToV8Task` / `LegacyV6ToV8BinaryClientMessage` let a
  v9 master recognize `SubmitTask` frames from v5 and v6..=v8 clients and reply with an explicit
  `Incompatible protocol version` error instead of an opaque EOF error; every other v8 request and
  response keeps the v9 layout and is refused by the version check in both directions. The master
  journal (`store.rs`) embeds `Task`, so `STORE_FORMAT_VERSION` is 3; clean-shutdown format 1 and
  format 2 files still upgrade (`docs/design/0046-master-durability.md`). Regenerated
  `crates/core/tests/data/wire_layout.txt`.
- 2026-11-17: Protocol version 10 (design 0082 `PROTO-3`): appended `extensions: Vec<Extension>` last in
  `TaskRequirements` and last in `Task`, which shifts the layout of every message that embeds a
  task (`SubmitTask`, `AssignTask`, `AssignTaskWithCheckpoint`). `PROTOCOL_VERSION_CURRENT` and
  `PROTOCOL_VERSION_MIN_COMPATIBLE` are both 10 (PROTO-4 later lowers the minimum to 9).
  `LegacyV9TaskRequirements` / `LegacyV9Task` / `LegacyV9BinaryClientMessage` let a v10 master
  recognize a v9 `SubmitTask` and reply with an explicit `Incompatible protocol version` error;
  every other v9 request and response keeps the v10 layout and is refused by the version check in
  both directions. `STORE_FORMAT_VERSION` is 4; clean-shutdown format 1, 2 and 3 files still
  upgrade. The registry of extension ids is recorded in `crates/core/tests/data/wire_layout.txt`
  (none yet). From version 10 on, a new optional field of `Task` or `TaskRequirements` is an
  extension, which moves `PROTOCOL_VERSION_CURRENT` only when a build wants it and never
  `PROTOCOL_VERSION_MIN_COMPATIBLE`. Regenerated `crates/core/tests/data/wire_layout.txt`.
- 2026-11-17: Rule change by [design 0083](0083-one-version-window.md) (PROTO-4, pull request 274): from protocol 10 on the master accepts one version back (`PROTOCOL_VERSION_MIN_COMPATIBLE = CURRENT - 1`, now 9). The non-goal "every bump breaks older peers" and the `MIN` bullets of D1 describe protocols 3 to 9. The layout test (`wire_layout_tests.rs`) requires `CURRENT - 1 <= MIN <= CURRENT`, records the `ClientMessage` / `ClientResponse` entries with a fixed stamp `0`, and requires `crates/core/tests/data/wire_layout_previous.txt` (the layout file of the release one version back) while `MIN < CURRENT`; `window_tests.rs` replays it against the current codec. A worker or client takes only an echo of its own version from the master (`is_master_echo_acceptable`); a newer peer is still refused by an older master.
- 2026-11-19: Protocol 11 train base by [design 0098](0098-protocol-11-train.md) (`BUG-22`, draft pull request): bumps `PROTOCOL_VERSION_CURRENT` to `11` and `PROTOCOL_VERSION_MIN_COMPATIBLE` to `10`, promotes release `v0.4.4`'s wire layout to `crates/core/tests/data/wire_layout_previous.txt`, appends `cancelled_tasks` to `ClientResponse::ClusterStatus`, serves protocol `10` peers via `ClientResponse::for_peer(10)` and `LegacyV10BinaryClientResponse` / `HumanLegacyV10ClientResponse` (folding `cancelled_tasks` into `failed_tasks`), keeps `LegacyV9*` refusal-only, and holds as a draft base for Planned `NET-10` and `ECO-9` wire pull requests until the stability release ships.
- 2026-12-08: Protocol 12 train base by [design 0123](0123-protocol-12-train.md) (owner Option A decision, draft pull request): bumps `PROTOCOL_VERSION_CURRENT` to `12` and `PROTOCOL_VERSION_MIN_COMPATIBLE` to `11`, promotes release `v0.4.9`'s Protocol `11` wire layout to `crates/core/tests/data/wire_layout_previous.txt`, keeps `LegacyV10BinaryClientResponse` / `LegacyV9*` refusal-only, and updates `wire_layout_tests.rs` + `.github/workflows/ci.yml` to compare against the latest `v*` release tag whenever the base branch carries an unreleased bump (`0076 D1` rule 3) so `#516`, `#412`, `#487`, and `#488` share Protocol `12` inside one `0.5.0` release window.
- 2027-01-02: Protocol 13 train base (`P13-A`, design 0131 D1, branch `win/p13-base`): bumps `PROTOCOL_VERSION_CURRENT` to `13` and `PROTOCOL_VERSION_MIN_COMPATIBLE` to `12`, promotes tag `v0.5.1`'s Protocol `12` `wire_layout.txt` byte-for-byte to `crates/core/tests/data/wire_layout_previous.txt`, updates `PREVIOUS_PROTOCOL_RELEASE` to `v0.5.1`, makes Protocol `11` refusal-only, and replaces `>= PROTOCOL_VERSION_CURRENT` feature-floor checks with named constants (`PROTOCOL_VERSION_LIVE_OUTPUT_SINCE = 12`, `PROTOCOL_VERSION_CANCELLED_TASKS_SINCE = 11`) so `v0.5.0`/`v0.5.1` peers retain live output streaming and `TaskResult::cached` without adding any new wire message yet.
